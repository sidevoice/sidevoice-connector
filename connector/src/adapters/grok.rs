//! Grok Build 2.0's agent-host daemon, the process that runs every conversation of the CLI and of the Agents Window
//! (the same code in both): `agent.v1.AgentHostService`, called as Connect unary JSON over HTTP/2 on the endpoint the
//! daemon listens at (a Unix socket, a named pipe on Windows). Every call opens its own connection.

mod harness;
mod registration;

pub(crate) use harness::served_by_window;
pub use harness::Sessions;

use crate::platform::foreign::{Foreign, Foreigners};
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Grok Build 2.0, the CLI and the Agents Window, as Sidevoice is installed in it (its
/// [`Registration`](super::registration::Registration)).
pub struct Grok;

/// Grok's home (`active_sessions.json`, the daemons' sockets).
pub const HOME: crate::profile::AgentHome = crate::profile::AgentHome {
    var: "GROK_HOME",
    default: crate::profile::HomeDefault::Home(".grok"),
    always_passed: true,
    config: true,
    check_parent: false,
};

const SERVICE: &str = "agent.v1.AgentHostService";
const TIMEOUT: Duration = Duration::from_secs(10);

/// `path` as the file system names it (macOS `/private`, Windows `\\?\` and case), as given when it does not exist.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The endpoint of the Grok agent-host daemon whose command line is `args`: the `--listen` or `--socket` it names, else
/// the Agents Window daemon's default socket. Only Grok's own: a socket under Grok's `home` or in a directory named for
/// Grok, or a pipe of a `grok…` name, never Cursor's daemon, which is the
/// same program.
pub fn listen_route(args: &[String], home: &Path) -> Option<OsString> {
    if !args.iter().any(|arg| arg.contains("agent-host")) {
        return None;
    }
    let address = args
        .windows(2)
        .find(|pair| pair[0] == "--listen" || pair[0] == "--socket")
        .map(|pair| pair[1].as_str());
    let Some(address) = address else {
        let default = home.join("agent-host-daemon/daemon.sock");
        return default.exists().then(|| default.into_os_string());
    };
    if let Some(pipe) = address.strip_prefix("npipe://") {
        return pipe
            .starts_with("grok")
            .then(|| format!(r"\\.\pipe\{pipe}").into());
    }
    let path = Path::new(address.strip_prefix("unix://").unwrap_or(address));
    // The connector's own process may not see a custom `GROK_HOME`: a directory named for Grok (`.grok`, or the
    // `grok-<uid>` one a long home falls back to) is Grok's too.
    let grok_dir = path.components().any(|part| {
        part.as_os_str().to_str().is_some_and(|part| {
            part.trim_start_matches('.')
                .to_lowercase()
                .starts_with("grok")
        })
    });
    (canonical(path).starts_with(canonical(home)) || grok_dir).then(|| path.into())
}

/// One call of the daemon's service: its answer, or why there is none.
pub async fn call(route: &OsString, method: &str, request: &Value) -> Result<Value> {
    tokio::time::timeout(TIMEOUT, async {
        let stream = Foreigners::connect(route).await?;
        let (client, connection) = h2::client::Builder::new()
            .handshake::<_, Cursor<Vec<u8>>>(stream)
            .await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let head = http::Request::post(format!("http://localhost/{SERVICE}/{method}"))
            .header("content-type", "application/json")
            .header("connect-protocol-version", "1")
            .body(())?;
        let (response, mut body) = client.ready().await?.send_request(head, false)?;
        body.send_data(Cursor::new(serde_json::to_vec(request)?), true)?;
        let response = response.await?;
        let status = response.status();
        let mut incoming = response.into_body();
        let mut bytes = Vec::new();
        while let Some(chunk) = incoming.data().await {
            let chunk = chunk?;
            incoming.flow_control().release_capacity(chunk.len())?;
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            // The daemon's message may echo what was sent: only its code is kept.
            let code = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|error| error.get("code").and_then(Value::as_str).map(str::to_owned));
            bail!(
                "the Grok daemon answered {status} ({})",
                code.unwrap_or_default()
            );
        }
        serde_json::from_slice(&bytes).context("the Grok daemon's answer is not JSON")
    })
    .await
    .context("the Grok daemon did not answer in time")?
}

/// Every session the daemon knows, as `ListSessions` lists them.
pub async fn sessions(route: &OsString) -> Result<Vec<Value>> {
    let list = call(route, "ListSessions", &json!({"allWorkspaces":true})).await?;
    Ok(list
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// Where the message `id` is in `session`: `Some(true)` still queued, `Some(false)` taken by the agent (the session's
/// stored turns hold it), `None` unknown to the daemon or it did not answer.
pub async fn delivery(route: &OsString, session: &str, id: &str) -> Option<bool> {
    let queued = call(route, "ListQueuedTurns", &json!({"sessionId":session}))
        .await
        .ok()?;
    if queued["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|turn| {
            turn.pointer("/action/userMessageAction/userMessage/messageId")
                .and_then(Value::as_str)
                == Some(id)
        })
    {
        return Some(true);
    }
    // A turn's stored blobs carry the message id.
    let turns = call(route, "ListSessionTurns", &json!({"sessionId":session}))
        .await
        .ok()?;
    let stored = turns["page"]["blobs"].as_array()?.iter().any(|blob| {
        blob["data"]
            .as_str()
            .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
            .is_some_and(|bytes| {
                bytes
                    .windows(id.len())
                    .any(|window| window == id.as_bytes())
            })
    });
    stored.then_some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn a_daemons_endpoint_is_its_listen_or_socket_argument() {
        let cli = words("node /h/.grok/runtime/x/host-dist/bin/xai-grok-agent-host.cjs --listen unix:///h/.grok/agent-host/daemon-7.sock");
        assert_eq!(
            listen_route(&cli, Path::new("/h/.grok")),
            Some("/h/.grok/agent-host/daemon-7.sock".into())
        );
        let socket = words("node agent-host.cjs --socket /h/.grok/agent-host-daemon/daemon.sock");
        assert!(listen_route(&socket, Path::new("/h/.grok")).is_some());
        let desktop =
            words("node /u/cursor-agent-host/daemon.cjs --listen npipe://grok-build-desktop-a");
        assert_eq!(
            listen_route(&desktop, Path::new("/h/.grok")),
            Some(r"\\.\pipe\grok-build-desktop-a".into())
        );
    }

    #[test]
    fn other_programs_and_cursors_daemon_are_no_grok_daemon() {
        let home = Path::new("/h/.grok");
        assert_eq!(
            listen_route(
                &words("node server.js --listen unix:///h/.grok/x.sock"),
                home
            ),
            None
        );
        assert_eq!(
            listen_route(&words("node agent-host.cjs --stdio"), home),
            None
        );
        let cursor =
            words("node agent-host/daemon.cjs --listen unix:///h/.cursor-agents/daemon.sock");
        assert_eq!(listen_route(&cursor, home), None);
    }
}
