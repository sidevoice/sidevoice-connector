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
/// daemon that started this server is Grok's (see [`harness::is_client`]).
pub const ADAPTER: super::Adapter = super::Adapter {
    id: "grok",
    display_name: "Grok Build",
    // Grok's own icon, https://grok.com/images/favicon.svg, unchanged. Trademark: xAI Corp. Shown only to identify the
    // agent, small; not an endorsement, and removed if xAI asks.
    logo: Some(include_str!("grok/logo.svg")),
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
/// its environment says, and another host's daemon of the same program is never Grok's.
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

/// Every directory of Grok's `home` that a desktop agent-host daemon keeps its files in: `agent-host-daemon`,
/// `agent-host-daemon-<channel>`, and the `backends/*` of each.
fn daemon_roots(home: &Path) -> Vec<PathBuf> {
    let children = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect()
    };
    let mut roots = Vec::new();
    for root in children(home).into_iter().filter(|path| {
        path.file_name().and_then(|name| name.to_str()).is_some_and(|name| {
            name == "agent-host-daemon" || name.starts_with("agent-host-daemon-")
        })
    }) {
        roots.extend(children(&root.join("backends")));
        roots.push(root);
    }
    roots
}

/// The process a daemon root says is serving it: the first field of `molten-daemon.pid` (`<pid> <start time>`), else
/// the `pid` of `daemon.json`.
fn root_pid(root: &Path) -> Option<u32> {
    std::fs::read_to_string(root.join("molten-daemon.pid"))
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse().ok())
        .or_else(|| {
            let text = std::fs::read_to_string(root.join("daemon.json")).ok()?;
            u32::try_from(serde_json::from_str::<Value>(&text).ok()?["pid"].as_u64()?).ok()
        })
}

/// The socket of the desktop app's agent-host daemon, process `pid`. The daemon renames its process title (to
/// `grok-agents`), so its command line names no endpoint; the root it keeps its files in says which process it is.
/// Unix only: the Windows pipe name (`grok-build-desktop-<user>-<hash of the root>`) is not verified against a real
/// install, so there a desktop daemon is not found.
pub fn desktop_route(pid: u32, home: &Path) -> Option<OsString> {
    if !cfg!(unix) {
        return None;
    }
    daemon_roots(home)
        .into_iter()
        .filter(|root| root_pid(root) == Some(pid))
        .map(|root| root.join("daemon.sock"))
        .find(|socket| socket.exists())
        .map(Into::into)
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

/// The blobs of `session`'s latest stored turns, as `ListSessionTurns` gives them (none when the daemon does not
/// answer), and the session's files in Grok's `home` ([`on_disk`]): the listing does not serve a running turn's
/// latest steps yet (the turn a steered or just started message opens, a tool answer just given), the files have them.
pub async fn stored(route: &OsString, home: &Path, session: &str) -> Vec<Vec<u8>> {
    let turns = call(route, "ListSessionTurns", &json!({"sessionId":session}))
        .await
        .unwrap_or(Value::Null);
    let mut blobs: Vec<Vec<u8>> = turns["page"]["blobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|blob| {
            base64::engine::general_purpose::STANDARD
                .decode(blob["data"].as_str()?)
                .ok()
        })
        .collect();
    blobs.extend(on_disk(home, session));
    blobs
}

/// Every directory of Grok's `home` a daemon keeps its sessions in: the desktop app's ([`daemon_roots`]), and the one
/// a daemon of the CLI or of `grok agent-host run` keeps them in (its blobs folder: `agent-host`, or `daemon/run/*`
/// under strict and custom profiles).
fn session_roots(home: &Path) -> Vec<PathBuf> {
    let profiles = std::fs::read_dir(home.join("daemon/run"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path());
    let mut roots = vec![home.join("agent-host")];
    roots.extend(profiles);
    roots.extend(daemon_roots(home));
    roots
}

/// The files `session` is stored in on disk, under any of the daemon folders of Grok's `home` ([`session_roots`]): its
/// database and that database's write-ahead log, where a running turn's latest steps sit before the daemon's own
/// listing serves them.
pub fn on_disk(home: &Path, session: &str) -> Vec<Vec<u8>> {
    if session.is_empty() || !session.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Vec::new();
    }
    session_roots(home)
        .into_iter()
        .flat_map(|root| {
            let dir = root.join("sessions").join(session);
            ["session.sqlite", "session.sqlite-wal"].map(|name| dir.join(name))
        })
        .filter_map(|file| std::fs::read(file).ok())
        .collect()
}

/// Whether any of `stored` holds `text`, which is not empty.
pub fn holds(stored: &[Vec<u8>], text: &str) -> bool {
    !text.is_empty()
        && stored.iter().any(|bytes| {
            bytes
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        })
}

/// Where each message of `ids` is in `session`: `Some(true)` still queued, `Some(false)` taken by the agent (the
/// session's stored turns, as [`stored`] reads them from the daemon and Grok's `home`, hold it), `None` unknown to
/// the daemon (or it did not answer).
pub async fn delivery(route: &OsString, home: &Path, session: &str, ids: &[&str]) -> Vec<Option<bool>> {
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
    // A turn's stored blobs carry the message id (its `user_message_id`, a steered message's turn too).
    let stored = stored(route, home, session).await;
    ids.iter()
        .map(|id| {
            if queued.contains(id) {
                Some(true)
            } else if holds(&stored, id) {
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

    #[test]
    fn a_session_on_disk_is_read_from_its_database_and_log_and_only_by_a_plain_id() {
        let scratch = crate::test_support::temp_dir("grok-on-disk");
        let home = scratch.path();
        let dir = home.join("agent-host-daemon/sessions/e2b95cff-af10");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("session.sqlite"), "older steps").unwrap();
        std::fs::write(dir.join("session.sqlite-wal"), "a step holding tag-1 so far").unwrap();
        assert!(holds(&on_disk(home, "e2b95cff-af10"), "tag-1"));
        assert!(!holds(&on_disk(home, "other"), "tag-1"));
        assert!(on_disk(home, "../agent-host-daemon/sessions/e2b95cff-af10").is_empty());
    }

    #[test]
    fn a_session_of_a_cli_or_standalone_daemon_is_read_from_its_blobs_folder() {
        let scratch = crate::test_support::temp_dir("grok-cli-on-disk");
        let home = scratch.path();
        for (root, id) in [("agent-host", "cli-1"), ("daemon/run/strict", "strict-1")] {
            let dir = home.join(root).join("sessions").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("session.sqlite-wal"), format!("a step holding tag of {id}")).unwrap();
            assert!(holds(&on_disk(home, id), &format!("tag of {id}")));
        }
    }

    #[tokio::test]
    async fn a_running_turns_message_is_stored_when_only_its_session_files_hold_it() {
        let scratch = crate::test_support::temp_dir("grok-stored");
        let home = scratch.path();
        let dir = home.join("agent-host-daemon-nightly/sessions/s-1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("session.sqlite-wal"), "turn of message id-1").unwrap();
        let no_daemon = home.join("daemon.sock").into_os_string();
        assert!(holds(&stored(&no_daemon, home, "s-1").await, "id-1"));
        assert!(!holds(&stored(&no_daemon, home, "s-2").await, "id-1"));
    }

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
    fn other_programs_and_foreign_daemon_are_no_grok_daemon() {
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

    /// A daemon root as the desktop app leaves it: `daemon.sock` and the pid file.
    #[cfg(unix)]
    fn daemon_root(home: &Path, name: &str, pid_file: Option<&str>, json_pid: Option<u32>) {
        let root = home.join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("daemon.sock"), "").unwrap();
        if let Some(text) = pid_file {
            std::fs::write(root.join("molten-daemon.pid"), text).unwrap();
        }
        if let Some(pid) = json_pid {
            std::fs::write(root.join("daemon.json"), format!(r#"{{"pid":{pid}}}"#)).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_desktop_daemon_is_found_by_the_pid_its_root_names() {
        let home = crate::test_support::temp_dir("grok-desktop");
        let home = home.path();
        daemon_root(home, "agent-host-daemon", Some("73669 Sat Dec 19 15:43:31 2026"), Some(1));
        daemon_root(home, "agent-host-daemon-nightly", Some("200 x"), None);
        daemon_root(home, "agent-host-daemon-dev/backends/0123456789abcdef", None, Some(300));
        daemon_root(home, "unrelated", Some("400 x"), None);
        let socket = |pid| desktop_route(pid, home);
        // The pid file wins over daemon.json, which may be stale.
        assert_eq!(socket(73669), Some(home.join("agent-host-daemon/daemon.sock").into()));
        assert_eq!(socket(1), None);
        assert_eq!(socket(200), Some(home.join("agent-host-daemon-nightly/daemon.sock").into()));
        assert_eq!(
            socket(300),
            Some(home.join("agent-host-daemon-dev/backends/0123456789abcdef/daemon.sock").into())
        );
        assert_eq!(socket(400), None);
    }

    #[cfg(unix)]
    #[test]
    fn no_root_naming_the_pid_or_no_socket_is_no_desktop_daemon() {
        let home = crate::test_support::temp_dir("grok-desktop-none");
        let home = home.path();
        assert_eq!(desktop_route(5, home), None);
        daemon_root(home, "agent-host-daemon", Some("6 x"), None);
        assert_eq!(desktop_route(5, home), None);
        std::fs::remove_file(home.join("agent-host-daemon/daemon.sock")).unwrap();
        assert_eq!(desktop_route(6, home), None);
        std::fs::write(home.join("agent-host-daemon/molten-daemon.pid"), "garbage").unwrap();
        assert_eq!(desktop_route(6, home), None);
    }
}
