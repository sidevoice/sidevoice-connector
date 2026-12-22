//! Grok Build 2.0 as a harness: a conversation is a session of an agent-host daemon, found from the daemon that
//! started this MCP server, reached with the daemon's `SendMessage` (idle) or a steer into its running turn, and followed
//! through its `ListSessions` and `ListQueuedTurns`.

use super::{call, canonical, delivery, desktop_route, listen_route, sessions, stored, HOME};
use crate::adapters::envelope;
use crate::adapters::client_name;
use crate::adapters::harness::{
    Agent, CallContext, Conversation, Harness, Inbound, Limit, Model, Sent, State, Status,
};
use crate::adapters::registration::Registration;
use crate::platform::process::{Process, Processes};
use crate::profile::Profile;
use anyhow::{anyhow, bail, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::ffi::OsString;
use std::sync::Mutex;
use std::future::Future;
use std::path::Path;

const IDLE: &str = "AGENT_HOST_SESSION_STATUS_IDLE";
const RUNNING: &str = "AGENT_HOST_SESSION_STATUS_RUNNING";

/// Grok's sessions, as the connector follows them.
pub struct Sessions {
    profile: Profile,
    /// The tags this server gave joins it could not tell the chat of, not yet found in one.
    tags: Mutex<HashSet<String>>,
}

impl Sessions {
    pub fn new(profile: Profile) -> Self {
        Self {
            profile,
            tags: Mutex::default(),
        }
    }

    /// The one of `several` running chats that makes `call`: the one whose stored turns hold the tag the call names,
    /// when this server gave it; else a fresh tag, in the refusal the agent calls again with.
    fn tagged(&self, call: &CallContext, route: &OsString, several: &[String]) -> Result<String> {
        let mut tags = self.tags.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let named = call.arguments["tag"].as_str().map(str::trim);
        let Some(tag) = named.filter(|tag| tags.contains(*tag)).map(str::to_owned) else {
            let tag = uuid::Uuid::new_v4().to_string();
            tags.insert(tag.clone());
            tracing::info!(chats = several.len(), "several Grok chats run here: the join asks for a tag");
            bail!("{}", ask_for_tag(&tag));
        };
        drop(tags);
        let home = self.profile.agent_home(HOME.var);
        let found = block(holding(several, &tag, |id| async move { stored(route, home, &id).await }))?;
        if found.is_ok() {
            self.tags.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&tag);
        }
        found
    }

    /// Where the daemon of the conversation's window listens.
    fn route(&self, conversation: &Conversation) -> Option<OsString> {
        route_of(conversation.agent.pid?, self.profile.agent_home(HOME.var))
    }
}

/// The endpoint the Grok agent-host daemon `pid` listens at, when `pid` is one of this user's.
fn route_of(pid: u32, home: &Path) -> Option<OsString> {
    Processes::arguments(pid)
        .and_then(|args| listen_route(&args, home))
        .or_else(|| desktop_route(pid, home))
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

/// Whether an MCP client is Grok's. Its client says "Cursor", so the daemon that started this server tells: Grok's own
/// has Grok in its command line. `identify` then checks where it listens.
pub(crate) fn is_client(client: &Value) -> bool {
    client_name(client).starts_with("cursor")
        && Processes::parent(std::process::id())
            .and_then(Processes::arguments)
            .is_some_and(|args| {
                let has = |word: &str| args.iter().any(|arg| arg.to_ascii_lowercase().contains(word));
                // The CLI's daemon names itself `agent-host`; the desktop's renames its process title to `grok-agents`.
                has("grok") && has("agent")
            })
}

/// Whether this process is the MCP server of one CLI window, which serves one conversation.
fn served_by_window(profile: &Profile) -> bool {
    let home = profile.agent_home(HOME.var);
    daemon(home).is_some_and(|(daemon, _)| window(home, daemon).is_some())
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

/// `text` with its `%XX` escapes decoded.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
            }
            (byte, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A workspace path as a folder: the daemon may give a plain path or a `file://` URI.
fn folder(path: &str) -> std::path::PathBuf {
    let plain = path.strip_prefix("file://").map(|rest| {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        percent_decoded(rest)
    });
    canonical(Path::new(plain.as_deref().unwrap_or(path)))
}

fn paths(session: &Value) -> Vec<&str> {
    session["workspace"]["workspacePaths"]
        .as_array()
        .map(|paths| paths.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// The sessions of the daemon that may be running the turn that makes the join call: those running in `cwd`, else,
/// when the daemon starts this server elsewhere (the Agents Window's does, in its own folder), every one running. The
/// daemon serves every window and lists the sessions of past ones too.
fn running_in(listed: &[Value], cwd: &Path) -> Vec<String> {
    let cwd = canonical(cwd);
    let running: Vec<&Value> = listed
        .iter()
        .filter(|session| session["status"] == RUNNING)
        .collect();
    let here: Vec<&Value> = running
        .iter()
        .copied()
        .filter(|session| paths(session).into_iter().any(|path| folder(path) == cwd))
        .collect();
    let id = |session: &&Value| session["sessionId"].as_str().unwrap_or_default().to_owned();
    if here.is_empty() { running.iter().map(id).collect() } else { here.iter().map(id).collect() }
}

/// What a join answers when several chats run here and the call names no tag of this server's: a fresh `tag` for
/// the agent to call again with. The answer is recorded in the chat's turn, and so is the tag, which then tells it.
fn ask_for_tag(tag: &str) -> String {
    format!(
        "Grok has several chats running in this folder, so Sidevoice cannot tell yet which one this is. Call \
         voice_connect again now, with the same title and tag \"{tag}\": this answer, recorded in this chat, lets \
         Sidevoice find it by that tag."
    )
}

/// The one of `candidates` whose stored turns hold `tag`; `stored` reads a session's. The daemon stores a step's tool
/// answers once the step ends, and writes them to disk without waiting, so a chat calling again right away may not
/// have them yet: asked again for up to half a minute, as the Cursor marker was waited for.
async fn holding<F, Fut>(candidates: &[String], tag: &str, stored: F) -> Result<String>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Vec<Vec<u8>>>,
{
    for attempt in 0..TAG_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(TAG_RETRY).await;
        }
        let mut holders = Vec::new();
        for id in candidates {
            if super::holds(&stored(id.clone()).await, tag) {
                holders.push(id.clone());
            }
        }
        match holders.as_slice() {
            [only] => return Ok(only.clone()),
            [] => continue,
            _ => bail!("several running Grok chats hold this tag: Sidevoice cannot tell which one this is"),
        }
    }
    bail!("no running Grok chat in this folder holds this tag yet: call voice_connect again with the same title and tag")
}

/// How often, and how far apart, the chats' stored turns are read for a tag.
const TAG_ATTEMPTS: u32 = 60;
const TAG_RETRY: std::time::Duration = std::time::Duration::from_millis(500);

/// The `SendMessage` of `text` into `session`. It names no `clientInstanceId`: the daemon runs a turn with the pushed
/// sign-in of the client it names (`enterTurnOwner`), and Sidevoice pushes none, so naming one fails the turn with
/// "the account that owns this agent signed out". Unnamed, the turn runs as the session's own owner, the app or CLI
/// window the person signed in with.
fn message_request(session: &str, text: &str, model: Option<String>, message_id: &Value) -> Value {
    json!({"sessionId":session,"text":text,"modelId":model,"messageId":message_id})
}

/// The call that delivers `text` to the session `listed` (as the daemon lists it, when it does), and its request. A
/// running turn is steered: `SendAction` with an `injectContextAction` naming that turn (`runningTurnId`) hands the
/// message to it (the action the daemon builds for its own send-now steer); the daemon queues it as the next turn
/// when that turn has ended by then. Else, or with no message id to inject it as, `SendMessage` ([`message_request`]).
/// Neither names a `clientInstanceId`, for the reason `message_request` gives.
fn delivery_request(
    session: &str,
    listed: Option<&Value>,
    text: &str,
    message_id: &Value,
) -> (&'static str, Value) {
    let running = listed
        .filter(|listed| listed["status"] == RUNNING)
        .and_then(|listed| listed["runningTurnId"].as_str())
        .filter(|turn| !turn.is_empty());
    match (running, message_id.as_str().filter(|id| !id.is_empty())) {
        (Some(turn), Some(id)) => (
            "SendAction",
            json!({"sessionId":session,"action":{"injectContextAction":{
                "injectionId":id,
                "expectedRunId":turn,
                "userContext":{"userMessage":{"text":text,"messageId":id}},
            }}}),
        ),
        // A turn without a model runs on the default one: the session's own is named again.
        _ => {
            let model = listed.and_then(|listed| listed["requestedModel"]["modelId"].as_str());
            ("SendMessage", message_request(session, text, model.map(str::to_owned), message_id))
        }
    }
}

/// What the daemon listed when no conversation could be told: each session's status and folders, never its messages,
/// and the folder this server runs in.
fn log_listed(listed: &[Value], cwd: &Path) {
    let sessions: Vec<String> = listed
        .iter()
        .map(|session| format!("{} {:?}", session["status"].as_str().unwrap_or("?"), paths(session)))
        .collect();
    tracing::info!(cwd = %cwd.display(), sessions = ?sessions, "no Grok conversation could be told from the daemon's sessions");
}

impl Harness for Sessions {
    fn id(&self) -> &'static str {
        super::ADAPTER.id
    }

    /// A CLI window's own server serves one conversation, whatever its client says it is (it says "Cursor").
    fn hosts_several_chats(&self, _client: &Value, _client_capabilities: &Value) -> Option<bool> {
        served_by_window(&self.profile).then_some(false)
    }

    fn registration(&self) -> &dyn Registration {
        &super::Grok
    }

    /// Grok's MCP servers are children of its agent-host daemon (its MCP client says "Cursor", so that says nothing).
    /// A CLI window's own daemon is the child of the window, which `active_sessions.json` names the session of; else
    /// it is the session running a turn in this server's folder.
    fn identify(&self, call: &CallContext) -> Result<Option<Conversation>> {
        // Only a join names a conversation: a later call is the binding's.
        if call.tool.is_some_and(|tool| tool != "voice_connect") {
            return Ok(None);
        }
        let home = self.profile.agent_home(HOME.var);
        let Some((daemon, route)) = daemon(home) else {
            return Ok(None);
        };
        let id = match window(home, daemon) {
            Some(id) => id,
            None => {
                let listed = block(sessions(&route))??;
                let cwd = std::env::current_dir()?;
                match running_in(&listed, &cwd).as_slice() {
                    [only] => only.clone(),
                    [] => {
                        log_listed(&listed, &cwd);
                        bail!("Grok has no running turn in this folder to tell which conversation this is")
                    }
                    several if call.tool == Some("voice_connect") => self.tagged(call, &route, several)?,
                    _ => bail!("Grok has several turns running in this folder: Sidevoice cannot tell which conversation this is"),
                }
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
            let listed = session(&route, &conversation.id).await;
            let (method, request) =
                delivery_request(&conversation.id, listed.as_ref(), &text, &message["message_id"]);
            match call(&route, method, &request).await {
                Ok(_) => Sent::Accepted,
                // A call that timed out after its body went may have been taken: refusing it would have the turn sent twice.
                Err(error) => match message["message_id"].as_str() {
                    Some(id) if delivery(&route, self.profile.agent_home(HOME.var), &conversation.id, &[id]).await[0].is_some() => {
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

    /// A queued message leaves the daemon's queue when its turn starts, and a steered one opens a turn inside the running
    /// run when the agent takes it: a message not queued and held by the session's turns is one the agent has.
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
            let found = delivery(&route, self.profile.agent_home(HOME.var), &conversation.id, &wanted).await;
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

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn the_running_sessions_of_the_folder_are_the_candidates() {
        let listed = [
            session("old", IDLE, "/work"),
            session("now", RUNNING, "/work"),
            session("elsewhere", RUNNING, "/other"),
        ];
        assert_eq!(running_in(&listed, Path::new("/work")), ids(&["now"]));
        let two = [
            session("a", RUNNING, "/work"),
            session("b", RUNNING, "/work"),
            session("c", RUNNING, "/other"),
        ];
        assert_eq!(running_in(&two, Path::new("/work")), ids(&["a", "b"]));
        assert!(running_in(&[session("old", IDLE, "/work")], Path::new("/work")).is_empty());
    }

    #[test]
    fn a_file_uri_names_the_folder_percent_decoded() {
        let listed = [
            session("now", RUNNING, "file:///my%20work"),
            session("other", IDLE, "/my work"),
        ];
        assert_eq!(running_in(&listed, Path::new("/my work")), ids(&["now"]));
        let two = [session("a", RUNNING, "file:///w"), session("b", RUNNING, "/w")];
        assert_eq!(running_in(&two, Path::new("/w")), ids(&["a", "b"]));
    }

    #[test]
    fn every_running_turn_is_a_candidate_when_none_is_in_the_folder() {
        let one = [session("old", IDLE, "/a"), session("now", RUNNING, "/b")];
        assert_eq!(running_in(&one, Path::new("/")), ids(&["now"]));
        let bare = json!({"sessionId":"x","status":RUNNING,"workspace":{}});
        assert_eq!(running_in(&[bare], Path::new("/")), ids(&["x"]));
        let two = [session("a", RUNNING, "/a"), session("b", RUNNING, "/b")];
        assert_eq!(running_in(&two, Path::new("/")), ids(&["a", "b"]));
    }

    #[test]
    fn the_ask_names_the_tag_to_call_again_with() {
        let ask = ask_for_tag("t-1");
        assert!(ask.contains("voice_connect again"));
        assert!(ask.contains("tag \"t-1\""));
    }

    /// Stored turns as a daemon would give them: each session's blobs, by id.
    fn turns<'a>(by_session: &'a [(&'a str, &'a str)]) -> impl Fn(String) -> std::future::Ready<Vec<Vec<u8>>> + 'a {
        move |id| {
            std::future::ready(
                by_session
                    .iter()
                    .filter(|(session, _)| *session == id)
                    .map(|(_, blob)| blob.as_bytes().to_vec())
                    .collect(),
            )
        }
    }

    #[tokio::test]
    async fn the_chat_whose_turns_hold_the_tag_is_the_conversation() {
        let candidates = ids(&["a", "b"]);
        let stored = [("a", "step: other answer"), ("b", "step: tag \"t-1\" in answer")];
        assert_eq!(holding(&candidates, "t-1", turns(&stored)).await.unwrap(), "b");
        let both = [("a", "t-1"), ("b", "t-1")];
        let error = holding(&candidates, "t-1", turns(&both)).await.unwrap_err();
        assert!(error.to_string().contains("several"));
        let none = [("a", "x"), ("b", "y")];
        let error = holding(&candidates, "t-1", turns(&none)).await.unwrap_err();
        assert!(error.to_string().contains("call voice_connect again"));
    }

    #[tokio::test]
    async fn a_tag_stored_a_moment_later_is_still_found() {
        let candidates = ids(&["a", "b"]);
        let reads = std::sync::atomic::AtomicU32::new(0);
        let stored = |id: String| {
            let read = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Each attempt reads both sessions: the tag lands in b's turns by the third attempt.
            std::future::ready(if id == "b" && read >= 4 { vec![b"t-1".to_vec()] } else { vec![] })
        };
        assert_eq!(holding(&candidates, "t-1", stored).await.unwrap(), "b");
    }

    #[test]
    fn the_failure_log_lists_status_and_folders_but_no_text() {
        let mut listed = session("a", RUNNING, "/a");
        listed["title"] = json!("secret words");
        log_listed(&[listed], Path::new("/"));
    }

    #[test]
    fn a_message_runs_as_the_sessions_owner_and_keeps_its_model_and_id() {
        let request = message_request("s1", "hi", Some("m".into()), &json!("id-1"));
        assert_eq!(
            request,
            json!({"sessionId":"s1","text":"hi","modelId":"m","messageId":"id-1"})
        );
        assert!(request.get("clientInstanceId").is_none());
    }

    #[test]
    fn a_message_steers_the_running_turn_as_the_sessions_owner() {
        let running = json!({"sessionId":"s1","status":RUNNING,"runningTurnId":"t1","requestedModel":{"modelId":"m"}});
        let (method, request) = delivery_request("s1", Some(&running), "hi", &json!("id-1"));
        assert_eq!(method, "SendAction");
        assert_eq!(
            request,
            json!({"sessionId":"s1","action":{"injectContextAction":{"injectionId":"id-1","expectedRunId":"t1",
                "userContext":{"userMessage":{"text":"hi","messageId":"id-1"}}}}})
        );
        assert!(request.get("clientInstanceId").is_none());
    }

    #[test]
    fn a_message_is_sent_as_a_turn_when_no_turn_runs_or_it_has_no_id() {
        let idle = json!({"sessionId":"s1","status":IDLE,"runningTurnId":"t0","requestedModel":{"modelId":"m"}});
        let turn = message_request("s1", "hi", Some("m".into()), &json!("id-1"));
        assert_eq!(delivery_request("s1", Some(&idle), "hi", &json!("id-1")), ("SendMessage", turn));
        let running = json!({"sessionId":"s1","status":RUNNING});
        assert_eq!(delivery_request("s1", Some(&running), "hi", &json!("id-1")).0, "SendMessage");
        let running = json!({"sessionId":"s1","status":RUNNING,"runningTurnId":"t1"});
        assert_eq!(delivery_request("s1", Some(&running), "hi", &Value::Null).0, "SendMessage");
        assert_eq!(delivery_request("s1", None, "hi", &json!("id-1")).0, "SendMessage");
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
