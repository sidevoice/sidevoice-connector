//! Grok Build 2.0's agent-host daemon, the process that runs every conversation of the CLI and of the Agents Window
//! (the same code in both): `agent.v1.AgentHostService`, called as Connect unary JSON over HTTP/2 on the endpoint the
//! daemon listens at (a Unix socket, a named pipe on Windows). Every call opens its own connection.

use crate::platform::foreign::{Foreign, Foreigners};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::Cursor;
use std::time::Duration;

const SERVICE: &str = "agent.v1.AgentHostService";
const TIMEOUT: Duration = Duration::from_secs(10);

/// The endpoint a daemon's command line says it listens at (`--listen unix:///path`, `--listen npipe://name`), when
/// that is an agent-host daemon's command line at all.
pub fn listen_route(command: &str) -> Option<OsString> {
    if !command.contains("agent-host") {
        return None;
    }
    let mut words = command.split_whitespace();
    words.find(|word| *word == "--listen")?;
    let address = words.next()?;
    if let Some(path) = address.strip_prefix("unix://") {
        return Some(path.into());
    }
    let pipe = address.strip_prefix("npipe://")?;
    Some(format!(r"\\.\pipe\{pipe}").into())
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

/// One session of the daemon.
pub async fn session(route: &OsString, id: &str) -> Result<Option<Value>> {
    Ok(sessions(route)
        .await?
        .into_iter()
        .find(|session| session["sessionId"] == id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemons_endpoint_is_its_listen_argument() {
        let cli = "/h/.grok/runtime/x/node --use-system-ca /h/.grok/runtime/x/host-dist/bin/xai-grok-agent-host.cjs --listen unix:///h/.grok/agent-host/daemon-7.sock --admission local";
        assert_eq!(
            listen_route(cli),
            Some("/h/.grok/agent-host/daemon-7.sock".into())
        );
        let desktop = "node /u/extensions/cursor-agent-host/dist/agent-host-daemon/dist/bin/daemon.cjs --listen npipe://grok-build-desktop-a";
        assert_eq!(
            listen_route(desktop),
            Some(r"\\.\pipe\grok-build-desktop-a".into())
        );
    }

    #[test]
    fn other_programs_are_no_daemon() {
        assert_eq!(listen_route("node server.js --listen unix:///x.sock"), None);
        assert_eq!(listen_route("node agent-host.cjs --stdio"), None);
    }
}
