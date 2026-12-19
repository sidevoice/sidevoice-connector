//! Pi (`@earendil-works/pi-coding-agent`, a terminal agent) as a harness. A conversation is a Pi session, named in the
//! environment of the MCP server Pi starts for it, and followed through the session's own JSONL.
//!
//! Pi has no way to put a message into a running session from outside. Its public extension API has one, from inside:
//! `pi.sendUserMessage`. The connector writes one extension (`extensions/sidevoice/index.js` in Pi's home), which
//! registers the connector's MCP server for each session with the session's id in its environment, and hands each file
//! of the session's inbox beside it to `sendUserMessage`. A message that arrives during a turn is steered: Pi puts it
//! into the running turn after the tool calls in flight, and answers it in that turn.
//!
//! Registration is that one file; Pi needs nothing else. Pi's desktop form (Pi Roam) is a different product and is not
//! covered.

use super::envelope;
use super::harness::{Agent, CallContext, Conversation, Harness, Inbound, Limit, Sent, State};
use super::markers::{Marker, Root};
use super::registration::{
    installed, no_fallbacks, AgentError, AgentHost, Launch, Manual, ManualStep, Programs,
    Registered, Registration, RegistrationState,
};
use super::transcript::{self, Observed, TranscriptReader};
use super::watch::Watches;
use crate::platform::fs::{Files, Fs};
use crate::profile::{AgentHome, HomeDefault, Profile};
use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Pi, as the adapters' module root lists it. Its client name is its own, whole: "pi" is inside other agents' names.
pub const ADAPTER: super::Adapter = super::Adapter {
    id: "pi",
    display_name: "Pi",
    is_client: |client| super::client_name(client) == CLIENT,
    homes: &[HOME],
    programs: &PROGRAMS,
    private_id_prefixes: &[],
    build: |profile| std::sync::Arc::new(Sessions::new(profile.clone())),
};

/// The MCP client name Pi announces, and the variable the extension names the session in for its MCP server.
const CLIENT: &str = "pi";
const SESSION_VAR: &str = "SIDEVOICE_PI_SESSION";
/// The extension's directory under `extensions/`, and the MCP server's name in Pi.
const SERVER: &str = "sidevoice";

/// Pi's home: its settings, extensions and sessions. Passed on only when the person's environment sets it.
pub const HOME: AgentHome = AgentHome {
    var: "PI_CODING_AGENT_DIR",
    default: HomeDefault::Home(".pi/agent"),
    always_passed: false,
    config: true,
    check_parent: false,
};

/// The extension, with `CONFIG` filled in: how to start the connector's MCP server, and the inbox directory. Pi
/// shows MCP tools to the model through a code tool unless the server is `direct`. It rewrites `alive` in the
/// inbox on every poll: an inbox whose `alive` is older than `STALE` is a killed Pi's.
const EXTENSION: &str = r#"import fs from "node:fs";
import path from "node:path";

const CONFIG = __CONFIG__;

export default function (pi) {
  let inbox;
  let timer;
  const close = () => clearInterval(timer);
  pi.on("session_start", (_event, ctx) => {
    close();
    const id = ctx.sessionManager.getSessionId();
    inbox = path.join(CONFIG.inbox, id);
    const alive = path.join(inbox, "alive");
    try {
      // What a killed Pi left is stale: its messages are not this session's. A reload's are fresh and kept.
      if (Date.now() - fs.statSync(alive).mtimeMs > __STALE_MS__) fs.rmSync(inbox, { recursive: true, force: true });
    } catch {
      fs.rmSync(inbox, { recursive: true, force: true });
    }
    pi.registerMcpServer("sidevoice", {
      command: CONFIG.command,
      args: CONFIG.args,
      env: { ...CONFIG.env, SIDEVOICE_PI_SESSION: id },
      exposure: "direct",
    });
    const poll = () => {
      try {
        fs.mkdirSync(inbox, { recursive: true, mode: 0o700 });
        fs.writeFileSync(alive, String(Date.now()));
        for (const name of fs.readdirSync(inbox).filter((name) => name.endsWith(".msg")).sort()) {
          const file = path.join(inbox, name);
          const text = fs.readFileSync(file, "utf8");
          fs.unlinkSync(file);
          pi.sendUserMessage(text, { deliverAs: "steer" });
        }
      } catch {}
    };
    poll();
    timer = setInterval(poll, 200);
    timer.unref();
  });
  pi.on("session_shutdown", close);
}
"#;

/// Where Pi's CLI is: `pi` on the person's PATH.
pub(crate) const PROGRAMS: Programs = Programs {
    names: &["pi"],
    fallbacks: no_fallbacks,
    npm: None,
};

/// Where Pi keeps its home, on every OS (below `HOME`).
const MARKERS: &[Marker] = &[
    Marker {
        os: "linux",
        kind: "home_dir",
        root: Root::Home,
        path: ".pi/agent",
    },
    Marker {
        os: "macos",
        kind: "home_dir",
        root: Root::Home,
        path: ".pi/agent",
    },
    Marker {
        os: "windows",
        kind: "home_dir",
        root: Root::Home,
        path: ".pi/agent",
    },
];

/// Pi, as Sidevoice is installed in it (its [`Registration`]).
pub struct Pi;

/// Pi's sessions, as the connector reaches them.
pub struct Sessions {
    profile: Profile,
    watches: Watches,
}

impl Sessions {
    pub fn new(profile: Profile) -> Self {
        Self {
            profile,
            watches: Watches::default(),
        }
    }

    /// The directory the extension of session `id` takes messages from; see [`joined`].
    fn inbox(&self, id: &str) -> PathBuf {
        inbox_dir(&self.profile).join(id)
    }
}

/// Counts the messages this process sends, so two in the same instant get two files.
static SENT: AtomicU64 = AtomicU64::new(0);

/// How long an inbox's `alive` file may go untouched and still be a running session's (the extension rewrites it
/// every 200 ms). The extension gets the same number.
const STALE: Duration = Duration::from_secs(2);

/// Whether the extension is running for this inbox: it touched `alive` lately (a time in the future counts as
/// fresh). The inbox itself says nothing: the connector's own sends change it.
fn joined(inbox: &std::path::Path) -> bool {
    fs::metadata(inbox.join("alive"))
        .and_then(|meta| meta.modified())
        .is_ok_and(|touched| {
            touched.elapsed().is_ok_and(|age| age < STALE) || touched > SystemTime::now()
        })
}

fn home(profile: &Profile) -> &std::path::Path {
    profile.agent_home(HOME.var)
}

fn extension_dir(profile: &Profile) -> PathBuf {
    home(profile).join("extensions").join(SERVER)
}

fn inbox_dir(profile: &Profile) -> PathBuf {
    extension_dir(profile).join("inbox")
}

impl Harness for Sessions {
    fn id(&self) -> &'static str {
        ADAPTER.id
    }

    fn registration(&self) -> &dyn Registration {
        &Pi
    }

    /// The extension gives Pi's MCP server the id of the session it serves. The id names a directory: it is a UUID.
    fn identify(&self, call: &CallContext) -> Result<Option<Conversation>> {
        if call.client.get("name").and_then(Value::as_str) != Some(CLIENT) {
            return Ok(None);
        }
        let id = call
            .var(SESSION_VAR)
            .filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
            .context(
                "Pi did not say which session is calling: is Sidevoice's extension installed?",
            )?;
        Ok(Some(Conversation {
            harness: self.id().into(),
            id,
            agent: Agent::default(),
        }))
    }

    fn send<'a>(
        &'a self,
        conversation: &'a Conversation,
        message: &'a Value,
    ) -> BoxFuture<'a, Sent> {
        Box::pin(async move {
            let Ok(text) = envelope(message) else {
                return Sent::Refused(Limit::Failed("the message has no text".into()));
            };
            let inbox = self.inbox(&conversation.id);
            if !joined(&inbox) {
                return Sent::Refused(Limit::Unreachable(NOT_JOINED.into()));
            }
            let n = SENT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            match Files::replace(&inbox.join(format!("{nanos:040}-{n}.msg")), text.as_bytes()) {
                Ok(()) => Sent::Accepted,
                Err(error) => Sent::Refused(Limit::Failed(format!("the inbox: {error}"))),
            }
        })
    }

    fn state<'a>(&'a self, conversation: &'a Conversation) -> BoxFuture<'a, State> {
        Box::pin(async move {
            let mut state = self.watch(&conversation.id).state();
            if !joined(&self.inbox(&conversation.id)) {
                state.inbound = Inbound::Blocked(Limit::Unreachable(NOT_JOINED.into()));
            }
            state
        })
    }

    fn received<'a>(
        &'a self,
        conversation: &'a Conversation,
        ids: &'a [String],
    ) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move { self.watch(&conversation.id).received(ids) })
    }
}

const NOT_JOINED: &str = "Sidevoice's extension is not running in this Pi session";

impl Sessions {
    fn watch(&self, id: &str) -> std::sync::Arc<super::watch::Watch> {
        self.watches.get(id, |watch| {
            transcript::follow(
                watch.clone(),
                Session {
                    sessions: home(&self.profile).join("sessions"),
                    id: id.to_owned(),
                },
            );
        })
    }
}

/// A session's JSONL: `sessions/--<directory>--/<time>_<id>.jsonl`. A user message is a turn begun; an assistant
/// message that is not a tool call ends it.
struct Session {
    sessions: PathBuf,
    id: String,
}

impl TranscriptReader for Session {
    fn path(&self) -> Option<PathBuf> {
        let suffix = format!("_{}.jsonl", self.id);
        fs::read_dir(&self.sessions)
            .ok()?
            .flatten()
            .filter_map(|directory| fs::read_dir(directory.path()).ok())
            .flatten()
            .flatten()
            .map(|file| file.path())
            .find(|file| file.to_string_lossy().ends_with(&suffix))
    }

    fn item(&mut self, item: &Value) -> Vec<Observed> {
        let message = &item["message"];
        if item["type"] != "message" {
            return Vec::new();
        }
        match message["role"].as_str() {
            Some("user") => std::iter::once(Observed::Working(true))
                .chain(
                    transcript::user_text(message, false)
                        .iter()
                        .flat_map(|text| transcript::voice_headers(text))
                        .map(Observed::Read),
                )
                .collect(),
            Some("assistant") => message["model"]
                .as_str()
                .filter(|model| !model.is_empty())
                .map(|model| Observed::Engine(json!({"model":model,"effort":null,"thinking":null})))
                .into_iter()
                .chain((message["stopReason"] != "toolUse").then_some(Observed::Working(false)))
                .collect(),
            _ => Vec::new(),
        }
    }
}

// ---- Registration ----

/// The extension as this installation writes it.
fn extension(host: &dyn AgentHost) -> String {
    let config = json!({
        "command": host.command(),
        "args": host.args(),
        "env": host.mcp_env(),
        "inbox": inbox_dir(host.profile()),
    });
    EXTENSION
        .replace("__CONFIG__", &config.to_string())
        .replace("__STALE_MS__", &STALE.as_millis().to_string())
}

fn extension_file(profile: &Profile) -> PathBuf {
    extension_dir(profile).join("index.js")
}

/// The extension on disk against the one this installation writes.
fn registered(host: &dyn AgentHost) -> Registered {
    match fs::read_to_string(extension_file(host.profile())) {
        Ok(text) if text == extension(host) => Registered::Registered,
        Ok(_) => Registered::Outdated,
        Err(error) if error.kind() == ErrorKind::NotFound => Registered::Absent,
        Err(_) => Registered::Invalid,
    }
}

fn connect_extension(host: &dyn AgentHost) -> Result<()> {
    let profile = host.profile();
    profile.validate_for_agent(home(profile))?;
    Files::ensure_private_dir(&extension_dir(profile))?;
    Files::replace(&extension_file(profile), extension(host).as_bytes())?;
    Ok(())
}

fn disconnect_extension(host: &dyn AgentHost) -> Result<()> {
    let profile = host.profile();
    profile.validate_for_agent(home(profile))?;
    match fs::remove_dir_all(extension_dir(profile)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

impl Registration for Pi {
    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            connect_extension(host).map_err(|_| AgentError::Key("agents.invalid"))
        })
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            disconnect_extension(host).map_err(|_| AgentError::Key("agents.invalid"))
        })
    }

    fn state<'a>(
        &'a self,
        host: &'a dyn AgentHost,
    ) -> BoxFuture<'a, Result<RegistrationState, AgentError>> {
        Box::pin(async move {
            let program = host.find_program(&PROGRAMS);
            let registered = registered(host);
            Ok(RegistrationState {
                installed: installed(host.profile(), program.as_deref(), MARKERS),
                registered,
                automatic: true,
                warnings: Vec::new(),
                launch: (registered != Registered::Absent).then(|| Launch {
                    command: host.command().to_owned(),
                    args: host.args().to_vec(),
                    env: host.mcp_env(),
                    cwd: None,
                }),
                program,
            })
        })
    }

    fn manual(&self, host: &dyn AgentHost, _: Registered) -> Manual {
        let write = ManualStep {
            command: None,
            snippet: Some(extension(host)),
            file: Some(
                extension_file(host.profile())
                    .to_string_lossy()
                    .into_owned(),
            ),
        };
        let delete = ManualStep {
            command: None,
            snippet: None,
            file: Some(extension_dir(host.profile()).to_string_lossy().into_owned()),
        };
        Manual {
            connect: vec![write.clone()],
            update: vec![write.clone()],
            disconnect: vec![delete],
            replace: vec![write],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::registration::{CliError, CliOutput};
    use std::collections::BTreeMap;
    use std::path::Path;

    /// A host with no CLI to run: Pi's registration never asks for one.
    struct Host(Profile);

    impl AgentHost for Host {
        fn profile(&self) -> &Profile {
            &self.0
        }
        fn command(&self) -> &str {
            "/nowhere/sidevoice"
        }
        fn args(&self) -> &[String] {
            &[]
        }
        fn owns(&self, _: &str, _: &[String]) -> bool {
            true
        }
        fn mcp_env(&self) -> BTreeMap<String, String> {
            BTreeMap::new()
        }
        fn find_program(&self, _: &Programs) -> Option<String> {
            None
        }
        fn program(&self) -> Option<&str> {
            None
        }
        fn run<'a>(
            &'a self,
            _: &'a Path,
            _: &'a str,
            _: Vec<String>,
        ) -> BoxFuture<'a, Result<CliOutput, CliError>> {
            panic!("the CLI was asked")
        }
        fn live(&self) -> Result<(), AgentError> {
            Ok(())
        }
    }

    fn profile() -> (Profile, tempfile::TempDir) {
        let scratch = crate::test_support::temp_dir("pi");
        let profile = Profile::for_test(scratch.path(), &super::super::Registry::homes());
        (profile, scratch)
    }

    #[test]
    fn a_session_is_named_by_the_environment_of_pis_server() {
        let (profile, _scratch) = profile();
        let sessions = Sessions::new(profile);
        let call = |client: &Value, id: Option<&str>| {
            let env = |name: &str| id.filter(|_| name == SESSION_VAR).map(str::to_owned);
            sessions.identify(&CallContext {
                env: &env,
                meta: &Value::Null,
                client,
                client_capabilities: &Value::Null,
                ..Default::default()
            })
        };
        let pi = json!({"name":"pi","version":"x"});
        let found = call(&pi, Some("01a28b57-5134")).unwrap().unwrap();
        assert_eq!(
            (found.harness.as_str(), found.id.as_str()),
            ("pi", "01a28b57-5134")
        );
        assert!(call(&json!({"name":"claude-code"}), Some("x"))
            .unwrap()
            .is_none());
        assert!(call(&pi, None).is_err());
        assert!(call(&pi, Some("../x")).is_err());
    }

    /// A tool call ends a message, not the turn: only an assistant message that is not one is idle. A message sent
    /// during a turn is in the transcript once Pi has steered it into the turn, and reads as received then.
    #[test]
    fn a_session_is_idle_after_a_message_that_is_not_a_tool_call_and_reads_what_it_is_sent() {
        let mut session = Session {
            sessions: PathBuf::new(),
            id: String::new(),
        };
        let mut working = |item: Value| {
            session
                .item(&item)
                .into_iter()
                .filter_map(|seen| match seen {
                    Observed::Working(state) => Some(state),
                    _ => None,
                })
                .next_back()
        };
        let assistant = |reason: &str| json!({"type":"message","message":{"role":"assistant","model":"m","stopReason":reason}});
        let sent = envelope(
            &json!({"channel":"voice","session_id":"s","revision":1,"epoch":1,"message_id":"m1","text":"words"}),
        )
        .unwrap();
        let user = json!({"type":"message","message":{"role":"user","content":[{"type":"text","text":sent}]}});
        assert_eq!(working(user.clone()), Some(true));
        assert_eq!(working(assistant("toolUse")), None);
        assert_eq!(
            working(json!({"type":"message","message":{"role":"toolResult"}})),
            None
        );
        assert_eq!(working(assistant("stop")), Some(false));
        assert_eq!(working(json!({"type":"model_change"})), None);
        let seen = session.item(&user);
        assert!(seen
            .iter()
            .any(|seen| matches!(seen, Observed::Read(header) if header["message_id"] == "m1")));
        let engine = session.item(&assistant("stop"));
        assert!(matches!(&engine[0], Observed::Engine(engine) if engine["model"] == "m"));
    }

    #[tokio::test]
    async fn the_extension_is_written_judged_by_its_text_and_removed() {
        let (profile, _scratch) = profile();
        let host = Host(profile);
        assert_eq!(registered(&host), Registered::Absent);
        Pi.connect(&host).await.unwrap();
        assert_eq!(registered(&host), Registered::Registered);
        let text = fs::read_to_string(extension_file(host.profile())).unwrap();
        assert!(
            text.contains("/nowhere/sidevoice")
                && !text.contains("__CONFIG__")
                && !text.contains("__STALE_MS__")
        );
        fs::write(extension_file(host.profile()), "// an older Sidevoice").unwrap();
        assert_eq!(registered(&host), Registered::Outdated);
        Pi.connect(&host).await.unwrap();
        assert_eq!(registered(&host), Registered::Registered);
        Pi.disconnect(&host).await.unwrap();
        assert_eq!(registered(&host), Registered::Absent);
        Pi.disconnect(&host).await.unwrap();
    }

    #[tokio::test]
    async fn a_message_goes_to_the_inbox_of_a_session_the_extension_joined() {
        let (profile, _scratch) = profile();
        let sessions = Sessions::new(profile.clone());
        let conversation = Conversation {
            harness: "pi".into(),
            id: "abc-1".into(),
            agent: Agent::default(),
        };
        let message = json!({"channel":"voice","session_id":"s","revision":1,"epoch":1,"message_id":"m1","text":"words"});
        assert!(matches!(
            sessions.send(&conversation, &message).await,
            Sent::Refused(Limit::Unreachable(_))
        ));
        let inbox = sessions.inbox("abc-1");
        Files::ensure_private_dir(&extension_dir(&profile)).unwrap();
        Files::ensure_private_dir(&inbox_dir(&profile)).unwrap();
        Files::ensure_private_dir(&inbox).unwrap();
        assert!(matches!(
            sessions.send(&conversation, &message).await,
            Sent::Refused(Limit::Unreachable(_))
        ));
        let alive = fs::File::create(inbox.join("alive")).unwrap();
        assert_eq!(sessions.send(&conversation, &message).await, Sent::Accepted);
        assert_eq!(sessions.send(&conversation, &message).await, Sent::Accepted);
        assert_eq!(fs::read_dir(&inbox).unwrap().count(), 3);
        // Sends change the inbox, not `alive`; a time in the future is fresh.
        alive
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        assert!(joined(&inbox));
        // A killed Pi stops touching `alive`: the session is not reachable any more.
        alive
            .set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        assert!(matches!(
            sessions.send(&conversation, &message).await,
            Sent::Refused(Limit::Unreachable(_))
        ));
    }
}
