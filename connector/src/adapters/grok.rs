//! Grok Build 2.0's agent-host daemon, the process that runs every conversation of the CLI and of the Agents Window
//! (the same code in both): `agent.v1.AgentHostService`, called as Connect unary JSON over HTTP/2 on the endpoint the
//! daemon listens at (a Unix socket, a named pipe on Windows). Every call opens its own connection.

mod harness;
mod registration;

pub use harness::Sessions;

use crate::platform::foreign::{Foreign, Foreigners};
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Grok Build 2.0, as the adapters' module root lists it. Its MCP client calls itself Cursor: it is Grok's when the
/// daemon that started this server is Grok's (see [`harness::is_client`]). Listed before Cursor, whose answer to
/// "several chats?" it must precede.
pub const ADAPTER: super::Adapter = super::Adapter {
    id: "grok",
    display_name: "Grok Build",
    is_client: harness::is_client,
    homes: &[HOME],
    programs: &registration::PROGRAMS,
    private_id_prefixes: &[],
    build: |profile| std::sync::Arc::new(Sessions::new(profile.clone())),
};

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

/// The endpoint of the Grok agent-host daemon whose command line is `args`: the `--listen` or `--socket` it names, when
/// it is Grok's own (a socket under Grok's `home`, or a pipe of a `grok…` name). A daemon with no address listens where
/// its environment says, and Cursor's, the same program, is never Grok's.
pub fn listen_route(args: &[String], home: &Path) -> Option<OsString> {
    if !args.iter().any(|arg| arg.contains("agent-host")) {
        return None;
    }
    let address = args
        .windows(2)
        .find(|pair| pair[0] == "--listen" || pair[0] == "--socket")?[1]
        .as_str();
    if let Some(pipe) = address.strip_prefix("npipe://") {
        return pipe
            .starts_with("grok")
            .then(|| format!(r"\\.\pipe\{pipe}").into());
    }
    let path = Path::new(address.strip_prefix("unix://").unwrap_or(address));
    canonical(path)
        .starts_with(canonical(home))
        .then(|| path.into())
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

/// Where each message of `ids` is in `session`: `Some(true)` still queued, `Some(false)` taken by the agent (the
/// session's stored turns hold it), `None` unknown to the daemon (or it did not answer).
pub async fn delivery(route: &OsString, session: &str, ids: &[&str]) -> Vec<Option<bool>> {
    let request = json!({"sessionId":session});
    // Queued first: a later failure of the stored turns must not make a queued message read as unknown (and be sent again).
    let Ok(queued) = call(route, "ListQueuedTurns", &request).await else {
        return vec![None; ids.len()];
    };
    let queued: Vec<&str> = queued["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|turn| {
            turn.pointer("/action/userMessageAction/userMessage/messageId")
                .and_then(Value::as_str)
        })
        .collect();
    // A turn's stored blobs carry the message id.
    let turns = call(route, "ListSessionTurns", &request)
        .await
        .unwrap_or(Value::Null);
    let stored: Vec<Vec<u8>> = turns["page"]["blobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|blob| {
            base64::engine::general_purpose::STANDARD
                .decode(blob["data"].as_str()?)
                .ok()
        })
        .collect();
    ids.iter()
        .map(|id| {
            if queued.contains(id) {
                Some(true)
            } else if !id.is_empty()
                && stored.iter().any(|bytes| {
                    bytes
                        .windows(id.len())
                        .any(|window| window == id.as_bytes())
                })
            {
                Some(false)
            } else {
                None
            }
        })
        .collect()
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
        let socket = words("node agent-host.cjs --socket /h/.grok/agent-host/daemon.sock");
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
