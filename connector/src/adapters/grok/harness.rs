//! Grok Build 2.0 as a harness: a conversation is a session of an agent-host daemon, found from the daemon that
//! started this MCP server, reached with the daemon's `SendMessage` (idle or busy; a busy one is queued), and followed
//! through its `ListSessions` and `ListQueuedTurns`.

use super::{call, canonical, delivery, listen_route, sessions, HOME};
use crate::adapters::envelope;
use crate::adapters::harness::{
    Agent, CallContext, Conversation, Harness, Inbound, Limit, Model, Sent, State, Status,
};
use crate::adapters::registration::Registration;
use crate::platform::process::{Process, Processes};
use crate::profile::Profile;
use anyhow::{anyhow, bail, ensure, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::future::Future;
use std::path::Path;

/// What the daemon names itself to its clients.
const CLIENT: &str = "sidevoice";
const IDLE: &str = "AGENT_HOST_SESSION_STATUS_IDLE";
const RUNNING: &str = "AGENT_HOST_SESSION_STATUS_RUNNING";
/// Why a client named "Cursor" that Grok does not serve is not joined.
const NOT_GROK: &str = "This client calls itself Cursor but Grok Build is not serving it (Sidevoice no longer supports the Cursor editor or cursor-agent), so Sidevoice cannot tell which conversation this is";

/// Grok's sessions, as the connector follows them.
pub struct Sessions {
    profile: Profile,
}

impl Sessions {
    pub fn new(profile: Profile) -> Self {
        Self { profile }
    }

    /// Where the daemon of the conversation's window listens.
    fn route(&self, conversation: &Conversation) -> Option<OsString> {
        route_of(conversation.agent.pid?, self.profile.agent_home(HOME.var))
    }
}

/// The endpoint the Grok agent-host daemon `pid` listens at, when `pid` is one of this user's.
fn route_of(pid: u32, home: &Path) -> Option<OsString> {
    listen_route(&Processes::arguments(pid)?, home)
}

/// The agent-host daemon that started this process, and where it listens: the parent of every MCP server of Grok, the
/// CLI's and the Agents Window's alike, and of nothing else.
fn daemon(home: &Path) -> Option<(u32, OsString)> {
    let pid = Processes::parent(std::process::id())?;
    Some((pid, route_of(pid, home)?))
}

/// The session of the CLI window `window` (its process), as `active_sessions.json` in Grok's home lists it.
fn window_session(home: &Path, window: u32) -> Option<String> {
    let text = std::fs::read_to_string(home.join("active_sessions.json")).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .as_array()?
        .iter()
        .find(|entry| entry["pid"].as_u64() == Some(u64::from(window)))?["session_id"]
        .as_str()
        .map(str::to_owned)
}

/// The session of the CLI window that started the daemon `daemon`: its own daemon is the child of the window. Any other
/// daemon (shared, or the Agents Window's) starts one MCP server per folder for several chats.
fn window(home: &Path, daemon: u32) -> Option<String> {
    window_session(home, Processes::parent(daemon)?)
}

/// Whether this process is the MCP server of one CLI window, which serves one conversation.
fn served_by_window(profile: &Profile) -> bool {
    let home = profile.agent_home(HOME.var);
    daemon(home).is_some_and(|(daemon, _)| window(home, daemon).is_some())
}

/// Whether the MCP client calls itself "Cursor" (Grok's does; so does the Cursor editor).
fn is_cursor_named(client: &Value) -> bool {
    client
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name.strip_prefix("cursor").is_some_and(|rest| {
                rest.is_empty()
                    || !rest.as_bytes()[0].is_ascii_alphanumeric() && rest.as_bytes()[0] != b'_'
            })
        })
}

/// Whether the client declares MCP Apps support (the `io.modelcontextprotocol/ui` extension, HTML views).
fn declares_apps(capabilities: &Value) -> bool {
    capabilities
        .pointer("/extensions/io.modelcontextprotocol~1ui")
        .is_some_and(|ui| {
            ui.get("mimeTypes")
                .and_then(Value::as_array)
                .is_none_or(|types| {
                    types.iter().any(|value| {
                        value
                            .as_str()
                            .is_some_and(|name| name.to_ascii_lowercase().starts_with("text/html"))
                    })
                })
        })
}

/// Whether the MCP client is the one of Grok's Agents Window, which serves several chats through one server: Grok's
/// client calls itself "Cursor" and declares MCP Apps support, and its CLI window, which serves one conversation
/// (`served_by_window`), is told apart by its daemon.
pub(crate) fn is_agents_window(client: &Value, capabilities: &Value, profile: &Profile) -> bool {
    is_cursor_named(client) && declares_apps(capabilities) && !served_by_window(profile)
}

/// Runs `future` to its end on a runtime of its own: identify is not async. Blocks its caller up to the call's timeout.
fn block<T: Send>(future: impl Future<Output = T> + Send) -> Result<T> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                Ok(tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(future))
            })
            .join()
            .map_err(|_| anyhow!("the daemon call panicked"))?
    })
}

/// The session `id` as the daemon lists it.
async fn session(route: &OsString, id: &str) -> Option<Value> {
    sessions(route)
        .await
        .ok()?
        .into_iter()
        .find(|session| session["sessionId"] == id)
}

/// The one session of the daemon running a turn in `cwd`: the join call is made inside a turn, and the daemon, in a
/// shared one or the Agents Window's, serves every window and lists the sessions of past ones too.
fn running_in(listed: &[Value], cwd: &Path) -> Result<String> {
    let cwd = canonical(cwd);
    let mut here = listed.iter().filter(|session| {
        session["status"] == RUNNING
            && session["workspace"]["workspacePaths"]
                .as_array()
                .is_some_and(|paths| {
                    paths.iter().any(|path| {
                        path.as_str().map(|path| canonical(Path::new(path))) == Some(cwd.clone())
                    })
                })
    });
    match (here.next(), here.next()) {
        (Some(only), None) => Ok(only["sessionId"].as_str().unwrap_or_default().to_owned()),
        (None, _) => bail!("Grok has no running turn in this folder to tell which conversation this is"),
        _ => bail!("Grok has several turns running in this folder: Sidevoice cannot tell which conversation this is"),
    }
}

impl Harness for Sessions {
    fn id(&self) -> &'static str {
        "grok"
    }

    fn registration(&self) -> &dyn Registration {
        &super::Grok
    }

    /// Grok's MCP servers are children of its agent-host daemon (its MCP client says "Cursor", so that says nothing).
    /// A CLI window's own daemon is the child of the window, which `active_sessions.json` names the session of; else
    /// it is the session running a turn in this server's folder.
    /// A client that calls itself "Cursor" and is not served by Grok (the Cursor editor, or `cursor-agent`, which may
    /// have inherited another agent's environment) is refused here, before the agents that read the environment.
    fn identify(&self, call: &CallContext) -> Result<Option<Conversation>> {
        let home = self.profile.agent_home(HOME.var);
        let cursor = is_cursor_named(call.client);
        let Some((daemon, route)) = daemon(home) else {
            ensure!(!cursor, NOT_GROK);
            return Ok(None);
        };
        let id = match window(home, daemon) {
            Some(id) => id,
            None => {
                ensure!(!cursor || declares_apps(call.client_capabilities), NOT_GROK);
                let listed = block(sessions(&route))??;
                running_in(&listed, &std::env::current_dir()?)?
            }
        };
        Ok(Some(Conversation {
            harness: self.id().into(),
            id,
            agent: Agent {
                pid: Some(daemon),
                home: None,
            },
        }))
    }

    fn send<'a>(
        &'a self,
        conversation: &'a Conversation,
        message: &'a Value,
    ) -> BoxFuture<'a, Sent> {
        Box::pin(async move {
            let Some(route) = self.route(conversation) else {
                return Sent::Refused(Limit::Unreachable("Grok's daemon is not running".into()));
            };
            let Ok(text) = envelope(message) else {
                return Sent::Refused(Limit::Failed("the message has no envelope".into()));
            };
            // A turn without a model runs on the default one: the session's own is named again.
            let model = session(&route, &conversation.id).await.and_then(|session| {
                session["requestedModel"]["modelId"]
                    .as_str()
                    .map(str::to_owned)
            });
            let request = json!({"sessionId":conversation.id,"text":text,"modelId":model,
                "clientInstanceId":CLIENT,"messageId":message["message_id"]});
            match call(&route, "SendMessage", &request).await {
                Ok(_) => Sent::Accepted,
                // A call that timed out after its body went may have been taken: refusing it would have the turn sent twice.
                Err(error) => match message["message_id"].as_str() {
                    Some(id) if delivery(&route, &conversation.id, &[id]).await[0].is_some() => {
                        Sent::Accepted
                    }
                    _ => Sent::Refused(Limit::Failed(error.to_string())),
                },
            }
        })
    }

    fn state<'a>(&'a self, conversation: &'a Conversation) -> BoxFuture<'a, State> {
        Box::pin(async move {
            let Some(route) = self.route(conversation) else {
                return State::unknown(Inbound::Blocked(Limit::Unreachable(
                    "Grok's daemon is not running".into(),
                )));
            };
            let Some(session) = session(&route, &conversation.id).await else {
                return State::unknown(Inbound::Blocked(Limit::Unreachable(
                    "Grok's daemon does not answer for this conversation".into(),
                )));
            };
            State {
                status: match session["status"].as_str() {
                    Some(IDLE) => Status::Idle,
                    Some(RUNNING) => Status::Working,
                    _ => Status::Unknown,
                },
                model: session["requestedModel"]["modelId"]
                    .as_str()
                    .map(|name| Model {
                        name: name.to_owned(),
                        effort: None,
                        thinking: None,
                    }),
                inbound: Inbound::Open,
            }
        })
    }

    /// The daemon queues a message behind a running turn and takes it from the queue when it starts the turn: a
    /// message no longer queued and held by the session's turns is one the agent has.
    fn received<'a>(
        &'a self,
        conversation: &'a Conversation,
        ids: &'a [String],
    ) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move {
            let Some(route) = self.route(conversation) else {
                return Vec::new();
            };
            let wanted: Vec<&str> = ids.iter().map(String::as_str).collect();
            let found = delivery(&route, &conversation.id, &wanted).await;
            ids.iter()
                .zip(found)
                .filter(|(_, found)| *found == Some(false))
                .map(|(id, _)| id.clone())
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, status: &str, folder: &str) -> Value {
        json!({"sessionId":id,"status":status,"workspace":{"workspacePaths":[folder]}})
    }

    #[test]
    fn the_running_session_of_the_folder_is_the_conversation() {
        let listed = [
            session("old", IDLE, "/work"),
            session("now", RUNNING, "/work"),
            session("elsewhere", RUNNING, "/other"),
        ];
        assert_eq!(running_in(&listed, Path::new("/work")).unwrap(), "now");
    }

    #[test]
    fn no_running_turn_or_two_is_no_conversation() {
        let idle = [session("old", IDLE, "/work")];
        assert!(running_in(&idle, Path::new("/work")).is_err());
        let two = [
            session("a", RUNNING, "/work"),
            session("b", RUNNING, "/work"),
        ];
        assert!(running_in(&two, Path::new("/work")).is_err());
    }

    #[test]
    fn a_cursor_client_grok_does_not_serve_is_refused() {
        let dir = crate::test_support::temp_dir("grok-cursor");
        let profile = Profile::for_test(dir.path(), &[HOME]);
        let apps = json!({"extensions":{"io.modelcontextprotocol/ui":{"mimeTypes":["text/html;profile=mcp-app"]}}});
        let call = |client: &Value, capabilities: &Value| {
            let env = |_: &str| None;
            let call = CallContext {
                env: &env,
                meta: &json!({}),
                client,
                client_capabilities: capabilities,
            };
            Sessions::new(profile.clone()).identify(&call)
        };
        // No Grok daemon: a real Cursor editor (apps too) is refused, not left to the environment-based agents.
        let cursor = json!({"name":"Cursor"});
        assert!(call(&cursor, &apps).is_err());
        assert!(call(&json!({"name":"cursor-vscode"}), &json!({})).is_err());
        // Any other client is not Grok's to judge.
        assert!(call(&json!({"name":"claude-code"}), &json!({}))
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_cli_window_names_its_session() {
        let dir = crate::test_support::temp_dir("grok-active");
        std::fs::write(
            dir.path().join("active_sessions.json"),
            r#"[{"session_id":"s1","pid":10,"cwd":"/a"},{"session_id":"s2","pid":20,"cwd":"/b"}]"#,
        )
        .unwrap();
        assert_eq!(window_session(dir.path(), 20), Some("s2".into()));
        assert_eq!(window_session(dir.path(), 30), None);
        assert_eq!(window_session(&dir.path().join("none"), 10), None);
    }
}
