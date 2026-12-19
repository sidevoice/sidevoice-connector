//! Grok Build 2.0 as a harness: a conversation is a session of an agent-host daemon, found from the daemon that
//! started this MCP server, reached with the daemon's `SendMessage` (idle or busy; a busy one is queued), and followed
//! through its `ListSessions` and `ListQueuedTurns`.

use super::daemon::{call, listen_route, session, sessions};
use crate::adapters::envelope;
use crate::adapters::harness::{
    Agent, CallContext, Conversation, Harness, Inbound, Limit, Model, Sent, State, Status,
};
use crate::adapters::registration::Registration;
use crate::platform::process::{Process, Processes};
use crate::profile::Profile;
use anyhow::{bail, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::ffi::OsString;
use std::future::Future;
use std::path::Path;

/// What the daemon names itself to its clients.
const CLIENT: &str = "sidevoice";
const IDLE: &str = "AGENT_HOST_SESSION_STATUS_IDLE";
const RUNNING: &str = "AGENT_HOST_SESSION_STATUS_RUNNING";

/// Grok's sessions, as the connector follows them.
pub struct Sessions {
    profile: Profile,
}

impl Sessions {
    pub fn new(profile: Profile) -> Self {
        Self { profile }
    }
}

/// The endpoint the agent-host daemon `pid` listens at, when `pid` is one of this user's.
fn route_of(pid: u32) -> Option<OsString> {
    let route = RefCell::new(None);
    Processes::is_process(pid, |process| {
        *route.borrow_mut() = listen_route(&process.command);
        route.borrow().is_some()
    });
    route.into_inner()
}

/// The agent-host daemon that started this process, and where it listens: the parent of every MCP server of Grok, the
/// CLI's and the Agents Window's alike, and of nothing else.
fn daemon() -> Option<(u32, OsString)> {
    let pid = Processes::parent(std::process::id())?;
    Some((pid, route_of(pid)?))
}

/// Whether this process is an MCP server of Grok's daemon.
pub fn served_by_daemon() -> bool {
    daemon().is_some()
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

/// Runs `future` to its end on a runtime of its own: identify is not async.
fn block<T: Send>(future: impl Future<Output = T> + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime")
                    .block_on(future)
            })
            .join()
            .expect("the daemon call did not panic")
    })
}

/// The one session of the daemon running a turn in `cwd`: the join call is made inside a turn, and the daemon, in a
/// shared one or the Agents Window's, serves every window and lists the sessions of past ones too.
fn running_in(listed: &[Value], cwd: &Path) -> Result<String> {
    let mut here = listed.iter().filter(|session| {
        session["status"] == RUNNING
            && session["workspace"]["workspacePaths"]
                .as_array()
                .is_some_and(|paths| {
                    paths
                        .iter()
                        .any(|path| path.as_str().map(Path::new) == Some(cwd))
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
    fn identify(&self, _: &CallContext) -> Result<Option<Conversation>> {
        let Some((daemon, route)) = daemon() else {
            return Ok(None);
        };
        let id = match Processes::parent(daemon)
            .and_then(|window| window_session(self.profile.agent_home(super::HOME.var), window))
        {
            Some(id) => id,
            None => {
                let listed = block(sessions(&route))?;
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
            let Some(route) = conversation.agent.pid.and_then(route_of) else {
                return Sent::Refused(Limit::Unreachable("Grok's daemon is not running".into()));
            };
            let Ok(text) = envelope(message) else {
                return Sent::Refused(Limit::Failed("the message has no envelope".into()));
            };
            // A turn without a model runs on the default one: the session's own is named again.
            let model = session(&route, &conversation.id)
                .await
                .ok()
                .flatten()
                .and_then(|session| {
                    session["requestedModel"]["modelId"]
                        .as_str()
                        .map(str::to_owned)
                });
            let request = json!({"sessionId":conversation.id,"text":text,"modelId":model,
                "clientInstanceId":CLIENT,"messageId":message["message_id"]});
            match call(&route, "SendMessage", &request).await {
                Ok(_) => Sent::Accepted,
                Err(error) => Sent::Refused(Limit::Failed(error.to_string())),
            }
        })
    }

    fn state<'a>(&'a self, conversation: &'a Conversation) -> BoxFuture<'a, State> {
        Box::pin(async move {
            let Some(route) = conversation.agent.pid.and_then(route_of) else {
                return State::unknown(Inbound::Blocked(Limit::Unreachable(
                    "Grok's daemon is not running".into(),
                )));
            };
            let Ok(Some(session)) = session(&route, &conversation.id).await else {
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

    /// The daemon queues a message behind a running turn and takes it from the queue when it starts the turn: what
    /// is not queued any more, the agent has.
    fn received<'a>(
        &'a self,
        conversation: &'a Conversation,
        ids: &'a [String],
    ) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move {
            let Some(route) = conversation.agent.pid.and_then(route_of) else {
                return Vec::new();
            };
            let queued = call(
                &route,
                "ListQueuedTurns",
                &json!({"sessionId":conversation.id}),
            )
            .await;
            let Ok(queued) = queued else {
                return Vec::new();
            };
            let waiting: Vec<&str> = queued["turns"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|turn| {
                    turn.pointer("/action/userMessageAction/userMessage/messageId")?
                        .as_str()
                })
                .collect();
            ids.iter()
                .filter(|id| !waiting.contains(&id.as_str()))
                .cloned()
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
