//! GitHub Copilot CLI (`@github/copilot`) as a harness, and the forms that run the same runtime on the same home (VS
//! Code's Copilot agent host, the GitHub Copilot app). A conversation is a Copilot session, named in the environment of
//! the MCP server Copilot starts for it (`COPILOT_AGENT_SESSION_ID`), and followed through the session's own
//! `events.jsonl`.
//!
//! Copilot has no API to put a message into a running session from outside. Its way in is a user extension (an
//! experimental, public feature): `~/.copilot/extensions/sidevoice/extension.mjs`, which Copilot starts with each
//! session and which joins it with the SDK's `joinSession`. The connector writes each message as a file into the
//! session's inbox beside it, and the extension hands it to `session.send` with `mode: "immediate"`: a message that
//! arrives during a turn steers it (Copilot adds it to the running turn), as the harness suite proves.
//!
//! Registration is Copilot's own: `copilot mcp add`, `copilot config experimental on`, and the person's consent to
//! the extension in `permissions-config.json`. Without the CLI (only VS Code or the app, which read the same home), the
//! same entry and setting are written into `mcp-config.json` and `settings.json`.

use super::envelope;
use super::harness::{Agent, CallContext, Conversation, Harness, Inbound, Limit, Sent, State};
use super::markers::{Marker, Root};
use super::registration::{
    cli_step, installed, read_profile_file, run_required, strings, AgentError,
    AgentHost, Entry, Launch, Manual, ManualStep, Programs, Registered, Registration,
    RegistrationState,
};
use super::transcript::{self, Observed, TranscriptReader};
use super::watch::Watches;
use crate::platform::fs::{Files, Fs};
use crate::platform::target;
use crate::profile::{AgentHome, HomeDefault, Profile};
use anyhow::{bail, Context, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// GitHub Copilot CLI, as the adapters' module root lists it.
pub const ADAPTER: super::Adapter = super::Adapter {
    id: "copilot",
    display_name: "GitHub Copilot CLI",
    // The Copilot icon of GitHub's Octicons, https://github.com/primer/octicons/blob/main/icons/copilot-24.svg, unchanged.
    // Trademark: GitHub, Inc. Shown only to identify the agent, small; not an endorsement, and removed if GitHub asks.
    logo: Some(include_str!("copilot/logo.svg")),
    is_client: |client| super::client_name(client).contains("copilot"),
    homes: &[HOME],
    programs: &PROGRAMS,
    private_id_prefixes: &[],
    build: |profile| std::sync::Arc::new(Sessions::new(profile.clone())),
};

/// The MCP client name Copilot announces, and the variable that names the session in its MCP servers' environment.
const CLIENT: &str = "copilot-cli";
const SESSION_VAR: &str = "COPILOT_AGENT_SESSION_ID";
/// The entry's name in `mcp-config.json`, and the extension's directory under `extensions/` (Copilot names the
/// extension `user:sidevoice`).
const SERVER: &str = "sidevoice";

/// Copilot's home: its settings, MCP servers, extensions and sessions. Passed on only when the person's environment
/// sets it: Copilot uses `~/.copilot` otherwise.
pub const HOME: AgentHome = AgentHome {
    var: "COPILOT_HOME",
    default: HomeDefault::Home(".copilot"),
    always_passed: false,
    config: true,
    check_parent: false,
};

/// The extension: it joins the session Copilot started it for, and sends each file of the session's inbox, in name
/// order, as a prompt. It touches `alive` in the inbox on every poll: Copilot stops an extension with a signal, so
/// nothing can be cleaned up on exit, and an inbox whose `alive` is older than `STALE` is a dead session's.
const EXTENSION_SOURCE: &str = r#"import { joinSession } from "@microsoft/copilot-sdk/extension";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const session = await joinSession({});
const inbox = path.join(path.dirname(fileURLToPath(import.meta.url)), "inbox", session.sessionId);
const alive = path.join(inbox, "alive");
try {
  // What a killed session left is stale: its messages are not this one's. A reload's are fresh and kept.
  if (Date.now() - fs.statSync(alive).mtimeMs > __STALE_MS__) fs.rmSync(inbox, { recursive: true, force: true });
} catch {
  fs.rmSync(inbox, { recursive: true, force: true });
}
fs.mkdirSync(inbox, { recursive: true });
for (;;) {
  try {
    fs.writeFileSync(alive, String(Date.now()));
  } catch {}
  await new Promise((resume) => setTimeout(resume, 200));
  for (const name of fs.readdirSync(inbox).filter((name) => name.endsWith(".msg")).sort()) {
    const file = path.join(inbox, name);
    try {
      await session.send({ prompt: fs.readFileSync(file, "utf8"), mode: "immediate", source: "system" });
      fs.unlinkSync(file);
    } catch {
      // A message that cannot be sent is set aside, not retried for ever in front of the rest.
      try {
        fs.renameSync(file, file + ".failed");
      } catch {}
    }
  }
}
"#;

/// How long an inbox's `alive` file may go untouched and still be a running session's (the extension rewrites it
/// every 200 ms). The extension gets the same number.
const STALE: Duration = Duration::from_secs(2);

/// The extension this Sidevoice carries.
fn extension() -> String {
    EXTENSION_SOURCE.replace("__STALE_MS__", &STALE.as_millis().to_string())
}

/// Whether the extension is running for this inbox: it touched `alive` lately (a time in the future counts as fresh).
fn joined(inbox: &std::path::Path) -> bool {
    fs::metadata(inbox.join("alive"))
        .and_then(|meta| meta.modified())
        .is_ok_and(|touched| {
            touched.elapsed().is_ok_and(|age| age < STALE) || touched > SystemTime::now()
        })
}

/// Counts the messages this process sends, so two in the same instant get two files.
static SENT: AtomicU64 = AtomicU64::new(0);

/// Where Copilot's CLI is: `copilot` on the person's PATH, else where its install script puts it (the script adds that
/// directory to the shell's profile only when the person agrees).
pub(crate) const PROGRAMS: Programs = Programs {
    names: &["copilot"],
    fallbacks: |roots| vec![roots.home.join(".local/bin").join(target::exe_name("copilot"))],
    npm: None,
};

/// What marks Copilot installed without its CLI: the GitHub Copilot app, and the home every form of the runtime
/// keeps its sessions in (VS Code's agent host included).
const MARKERS: &[Marker] = &[
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Absolute,
        path: "/Applications/GitHub Copilot.app",
    },
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Home,
        path: "Applications/GitHub Copilot.app",
    },
    Marker {
        os: "macos",
        kind: "session_state",
        root: Root::Home,
        path: ".copilot/session-state",
    },
    Marker {
        os: "linux",
        kind: "session_state",
        root: Root::Home,
        path: ".copilot/session-state",
    },
    Marker {
        os: "windows",
        kind: "session_state",
        root: Root::Home,
        path: ".copilot/session-state",
    },
];

/// Copilot, as Sidevoice is installed in it (its [`Registration`]).
pub struct Copilot;

/// Copilot's sessions, as the connector reaches them.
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
        extension_dir(&self.profile).join("inbox").join(id)
    }
}

fn home(profile: &Profile) -> &std::path::Path {
    profile.agent_home(HOME.var)
}

fn extension_dir(profile: &Profile) -> PathBuf {
    home(profile).join("extensions").join(SERVER)
}

impl Harness for Sessions {
    fn id(&self) -> &'static str {
        ADAPTER.id
    }

    fn registration(&self) -> &dyn Registration {
        &Copilot
    }

    /// Copilot's MCP servers run with the id of the session they serve. The id names a directory: it is a UUID. The
    /// CLI announces itself as `copilot-cli`; a host of the same runtime may name itself otherwise, and is taken when
    /// its server has the session's id. Another Copilot client (an IDE's language server) names no session: not ours.
    fn identify(&self, call: &CallContext) -> Result<Option<Conversation>> {
        let cli = call.client.get("name").and_then(Value::as_str) == Some(CLIENT);
        if !cli && !((ADAPTER.is_client)(call.client) && call.var(SESSION_VAR).is_some()) {
            return Ok(None);
        }
        let id = call
            .var(SESSION_VAR)
            .filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
            .context("Copilot did not say which session is calling")?;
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
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let n = SENT.fetch_add(1, Ordering::Relaxed);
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
                state.inbound = Inbound::Blocked(Limit::InboundBlockedByPermissions {
                    reason: NOT_JOINED.into(),
                    remedy: "Copilot starts it with experimental mode on, after the person allows the extension \
                             \"user:sidevoice\" (connect Copilot again in Sidevoice, then start a new session). In VS \
                             Code and the Copilot app, allow it once when the chat asks to launch it; VS Code runs \
                             extensions only while its setting chat.canvases.enabled is on."
                        .into(),
                });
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

const NOT_JOINED: &str = "Sidevoice's extension has not joined this Copilot session";

impl Sessions {
    fn watch(&self, id: &str) -> std::sync::Arc<super::watch::Watch> {
        self.watches.get(id, |watch| {
            transcript::follow(
                watch.clone(),
                Events {
                    path: home(&self.profile)
                        .join("session-state")
                        .join(id)
                        .join("events.jsonl"),
                    final_message: false,
                },
            );
        })
    }
}

/// A session's `events.jsonl`. It records no idle marker: a turn ends with `assistant.turn_end`, but a tool call ends
/// one turn and starts the next, so the conversation is idle after the turn end that follows a message with no tool
/// requests.
struct Events {
    path: PathBuf,
    final_message: bool,
}

impl TranscriptReader for Events {
    fn path(&self) -> Option<PathBuf> {
        self.path.is_file().then(|| self.path.clone())
    }

    fn item(&mut self, item: &Value) -> Vec<Observed> {
        // A subagent's events are forwarded into the session's file, marked with its id: they are not the session's.
        if !item["agentId"].is_null() || !item["data"]["agentId"].is_null() {
            return Vec::new();
        }
        let data = &item["data"];
        match item["type"].as_str() {
            Some("user.message") => {
                let text = data["content"].as_str().unwrap_or_default();
                std::iter::once(Observed::Working(true))
                    .chain(
                        transcript::voice_headers(text)
                            .into_iter()
                            .map(Observed::Read),
                    )
                    .collect()
            }
            Some("assistant.turn_start") => {
                self.final_message = false;
                vec![Observed::Working(true)]
            }
            Some("assistant.message") => {
                self.final_message = data["toolRequests"]
                    .as_array()
                    .is_none_or(|requests| requests.is_empty());
                data["model"]
                    .as_str()
                    .filter(|model| !model.is_empty())
                    .map(|model| {
                        Observed::Engine(json!({"model":model,"effort":null,"thinking":null}))
                    })
                    .into_iter()
                    .collect()
            }
            Some("assistant.turn_end") if self.final_message => vec![Observed::Working(false)],
            // Esc during a tool call, or a turn that ends in an error, has no final message.
            Some("abort" | "session.error") => vec![Observed::Working(false)],
            _ => Vec::new(),
        }
    }
}

// ---- Registration ----

/// The entry for this installation, as `copilot mcp add` writes it.
fn args_to_add(host: &dyn AgentHost) -> Vec<String> {
    let mut args = strings(&["mcp", "add", SERVER]);
    for (key, value) in host.mcp_env() {
        args.extend(["--env".into(), format!("{key}={value}")]);
    }
    args.push("--".into());
    args.push(host.command().to_owned());
    args.extend(host.args().iter().cloned());
    args
}

const REMOVE: [&str; 3] = ["mcp", "remove", SERVER];
const EXPERIMENTAL: [&str; 3] = ["config", "experimental", "on"];

/// A JSON object of Copilot's home, `None` when there is no such file; an error when it cannot be read as one.
fn read_object(profile: &Profile, name: &str) -> Result<Option<Value>> {
    profile.validate_for_agent(home(profile))?;
    let file = home(profile).join(name);
    match fs::symlink_metadata(&file) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let value: Value = serde_json::from_str(&read_profile_file(&file, 1 << 20)?)?;
    if !value.is_object() {
        bail!("{name} is not an object");
    }
    Ok(Some(value))
}

/// What `mcp-config.json` says of the entry: its state and how Copilot starts it. Outdated also when the extension
/// is not the one this Sidevoice carries.
fn registration_state(host: &dyn AgentHost) -> Entry {
    let Ok(config) = read_object(host.profile(), "mcp-config.json") else {
        return Entry::bare("invalid");
    };
    let Some(current) = config
        .as_ref()
        .and_then(|config| config.pointer("/mcpServers/sidevoice"))
    else {
        return Entry::bare("not-connected");
    };
    let args: Option<Vec<String>> = current["args"].as_array().and_then(|args| {
        args.iter()
            .map(|arg| arg.as_str().map(str::to_owned))
            .collect()
    });
    let (Some(command), Some(args)) = (current["command"].as_str(), args) else {
        return Entry::bare("invalid");
    };
    let env: BTreeMap<String, String> = current["env"]
        .as_object()
        .map(|env| {
            env.iter()
                .map(|(key, value)| (key.clone(), value.as_str().unwrap_or("").to_owned()))
                .collect()
        })
        .unwrap_or_default();
    let extension = fs::read_to_string(extension_dir(host.profile()).join("extension.mjs"));
    let state = if !host.owns(command, &args) {
        "foreign"
    } else if command == host.command()
        && args == host.args()
        && env == host.mcp_env()
        && extension.is_ok_and(|text| text == self::extension())
    {
        "connected"
    } else {
        "outdated"
    };
    Entry::with(
        state,
        Launch {
            command: command.to_owned(),
            args,
            env,
            cwd: None,
        },
    )
}

/// The person's consent to the extension, as Copilot's own prompt records it.
fn approval() -> Value {
    json!({"kind":"extension-permission-access","extensionName":format!("user:{SERVER}")})
}

/// Adds or removes the approval in `permissions-config.json`; nothing is written when it changes nothing.
fn set_approval(profile: &Profile, approved: bool) -> Result<()> {
    let mut config = read_object(profile, "permissions-config.json")?.unwrap_or_else(|| json!({}));
    let before = config.clone();
    let mut all = config
        .pointer("/cross_location_approvals/*/tool_approvals")
        .and_then(Value::as_array)
        .cloned();
    if let Some(all) = all.as_mut() {
        all.retain(|each| *each != approval());
    }
    if approved {
        all.get_or_insert_with(Vec::new).push(approval());
    }
    if let Some(all) = all {
        config["cross_location_approvals"]["*"]["tool_approvals"] = json!(all);
    }
    if config != before {
        let file = home(profile).join("permissions-config.json");
        let mut bytes = serde_json::to_vec_pretty(&config)?;
        bytes.push(b'\n');
        Files::replace(&file.canonicalize().unwrap_or(file), &bytes)?;
    }
    Ok(())
}

/// The entry as `copilot mcp add` writes it into `mcp-config.json`.
fn entry(host: &dyn AgentHost) -> Value {
    json!({"type":"local","command":host.command(),"args":host.args(),"env":host.mcp_env(),"tools":["*"]})
}

/// Sets (`Some`) or removes (`None`) a key of a JSON object of Copilot's home, keeping the rest; nothing is written
/// when it changes nothing.
fn edit_object(profile: &Profile, name: &str, pointer: &[&str], value: Option<Value>) -> Result<()> {
    let mut config = read_object(profile, name)?.unwrap_or_else(|| json!({}));
    let before = config.clone();
    let (last, parents) = pointer.split_last().context("an empty pointer")?;
    let mut at = &mut config;
    for key in parents {
        if at.get(*key).is_none() {
            if value.is_none() {
                return Ok(());
            }
            at[*key] = json!({});
        }
        at = at.get_mut(*key).filter(|at| at.is_object()).context("not an object")?;
    }
    let object = at.as_object_mut().context("not an object")?;
    match value {
        Some(value) => {
            object.insert((*last).to_owned(), value);
        }
        None => {
            object.remove(*last);
        }
    }
    if config != before {
        let file = home(profile).join(name);
        let mut bytes = serde_json::to_vec_pretty(&config)?;
        bytes.push(b'\n');
        Files::replace(&file.canonicalize().unwrap_or(file), &bytes)?;
    }
    Ok(())
}

async fn connect_entry(host: &dyn AgentHost) -> Result<(), AgentError> {
    let binary = host.program();
    let invalid = |_| AgentError::Key("agents.invalid");
    let profile = host.profile();
    match registration_state(host).registration.as_str() {
        "foreign" => return Err(AgentError::Key("agents.foreign")),
        "invalid" => return Err(AgentError::Key("agents.invalid")),
        _ => {}
    }
    profile.validate_for_agent(home(profile)).map_err(invalid)?;
    Files::ensure_private_dir(home(profile)).map_err(|_| AgentError::Key("agents.invalid"))?;
    let state = registration_state(host).registration;
    match binary {
        Some(binary) => {
            if state != "connected" {
                if state == "outdated" {
                    run_required(host, home(profile), binary, &strings(&REMOVE)).await?;
                }
                run_required(host, home(profile), binary, &args_to_add(host)).await?;
            }
            run_required(host, home(profile), binary, &strings(&EXPERIMENTAL)).await?;
        }
        // No CLI: what it would write, written here.
        None => {
            if state != "connected" {
                edit_object(profile, "mcp-config.json", &["mcpServers", SERVER], Some(entry(host)))
                    .map_err(invalid)?;
            }
            edit_object(profile, "settings.json", &["experimental"], Some(json!(true)))
                .map_err(invalid)?;
        }
    }
    let dir = extension_dir(profile);
    fs::create_dir_all(&dir).map_err(|_| AgentError::Key("agents.invalid"))?;
    Files::replace(&dir.join("extension.mjs"), extension().as_bytes())
        .map_err(|_| AgentError::Key("agents.invalid"))?;
    set_approval(profile, true).map_err(invalid)
}

async fn disconnect_entry(host: &dyn AgentHost) -> Result<(), AgentError> {
    let profile = host.profile();
    match registration_state(host).registration.as_str() {
        "foreign" => return Err(AgentError::Key("agents.foreign")),
        "invalid" => return Err(AgentError::Key("agents.invalid")),
        "not-connected" => {}
        _ => match host.program() {
            Some(binary) => run_required(host, home(profile), binary, &strings(&REMOVE)).await?,
            None => edit_object(profile, "mcp-config.json", &["mcpServers", SERVER], None)
                .map_err(|_| AgentError::Key("agents.invalid"))?,
        },
    }
    match fs::remove_dir_all(extension_dir(profile)) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(AgentError::Key("agents.invalid"))
        }
        _ => {}
    }
    set_approval(profile, false).map_err(|_| AgentError::Key("agents.invalid"))
}

impl Registration for Copilot {
    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(connect_entry(host))
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(disconnect_entry(host))
    }

    fn state<'a>(
        &'a self,
        host: &'a dyn AgentHost,
    ) -> BoxFuture<'a, Result<RegistrationState, AgentError>> {
        Box::pin(async move {
            let entry = registration_state(host);
            let program = host.find_program(&PROGRAMS);
            Ok(RegistrationState {
                installed: installed(host.profile(), program.as_deref(), MARKERS),
                registered: Registered::from_name(&entry.registration),
                automatic: true,
                warnings: Vec::new(),
                launch: entry.launch,
                program,
            })
        })
    }

    fn manual(&self, host: &dyn AgentHost, registered: Registered) -> Manual {
        let profile = host.profile();
        let cli = host.program().unwrap_or("copilot");
        let step = |args: &[String], file: &str| {
            cli_step(profile, HOME.var, cli, args, &home(profile).join(file))
        };
        let remove = step(&strings(&REMOVE), "mcp-config.json");
        let mut manual = Manual::by_cli(
            registered.as_str(),
            step(&args_to_add(host), "mcp-config.json"),
            remove.clone(),
            remove,
        );
        // The extension, and experimental mode it needs; Copilot asks the person to allow the extension itself.
        let extension = [
            step(&strings(&EXPERIMENTAL), "settings.json"),
            ManualStep {
                command: None,
                snippet: Some(extension()),
                file: Some(
                    extension_dir(profile)
                        .join("extension.mjs")
                        .to_string_lossy()
                        .into_owned(),
                ),
            },
        ];
        for steps in [&mut manual.connect, &mut manual.update, &mut manual.replace] {
            steps.extend(extension.clone());
        }
        manual
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::registration::TestHost;

    fn profile() -> (Profile, tempfile::TempDir) {
        let scratch = crate::test_support::temp_dir("copilot");
        let profile = Profile::for_test(scratch.path(), &super::super::Registry::homes());
        Files::ensure_private_dir(home(&profile)).unwrap();
        (profile, scratch)
    }

    fn call<'a>(
        client: &'a Value,
        env: &'a (dyn Fn(&str) -> Option<String> + Sync),
    ) -> CallContext<'a> {
        CallContext {
            env,
            meta: &Value::Null,
            client,
            client_capabilities: &Value::Null,
            ..Default::default()
        }
    }

    #[test]
    fn a_session_is_named_by_the_environment_of_copilots_server() {
        let (profile, _scratch) = profile();
        let sessions = Sessions::new(profile);
        let client = json!({"name":"copilot-cli","version":"1.0.128"});
        let env = |name: &str| (name == SESSION_VAR).then(|| "7ef6e053-1".to_owned());
        let conversation = sessions.identify(&call(&client, &env)).unwrap().unwrap();
        assert_eq!(
            (conversation.harness.as_str(), conversation.id.as_str()),
            ("copilot", "7ef6e053-1")
        );
        let other = json!({"name":"claude-code"});
        assert!(sessions.identify(&call(&other, &env)).unwrap().is_none());
        // A host of the same runtime under its own name, with the session's id: the same session.
        let host = json!({"name":"vscode-agent-host (via GitHub Copilot)"});
        assert_eq!(
            sessions.identify(&call(&host, &env)).unwrap().unwrap().id,
            "7ef6e053-1"
        );
        let none = |_: &str| None;
        assert!(sessions.identify(&call(&client, &none)).is_err());
        let odd = |_: &str| Some("../x".to_owned());
        assert!(sessions.identify(&call(&client, &odd)).is_err());
        // Another Copilot client that names no session (an IDE's language server) is not this agent's.
        let ide = json!({"name":"GitHub Copilot"});
        assert!(sessions.identify(&call(&ide, &none)).unwrap().is_none());
    }

    /// With no CLI (only VS Code or the Copilot app), connecting writes what the CLI would: the entry, experimental
    /// mode, the extension and its approval, keeping the rest of each file; disconnecting removes them.
    #[tokio::test]
    async fn without_the_cli_the_entry_is_written_and_removed_in_the_files() {
        let (profile, _scratch) = profile();
        let host = TestHost(profile);
        let config = home(host.profile()).join("mcp-config.json");
        let settings = home(host.profile()).join("settings.json");
        let other = json!({"type":"local","command":"/elsewhere/other","args":[]});
        fs::write(&config, json!({"mcpServers":{"other":other}}).to_string()).unwrap();
        fs::write(&settings, json!({"model":"m"}).to_string()).unwrap();
        // The sessions any form of the runtime kept mark it installed.
        fs::create_dir_all(host.profile().home.join(".copilot/session-state")).unwrap();
        let state = Copilot.state(&host).await.unwrap();
        assert!(state.automatic);
        assert_eq!(state.installed, vec!["session_state"]);
        Copilot.connect(&host).await.unwrap();
        assert_eq!(registration_state(&host).registration, "connected");
        let read = |file: &PathBuf| serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap();
        assert_eq!(read(&config)["mcpServers"]["other"], other);
        assert_eq!(read(&config)["mcpServers"][SERVER]["tools"], json!(["*"]));
        assert_eq!(read(&settings), json!({"model":"m","experimental":true}));
        let approvals = read(&home(host.profile()).join("permissions-config.json"));
        assert_eq!(
            approvals["cross_location_approvals"]["*"]["tool_approvals"],
            json!([approval()])
        );
        Copilot.disconnect(&host).await.unwrap();
        assert_eq!(registration_state(&host).registration, "not-connected");
        assert_eq!(read(&config), json!({"mcpServers":{"other":other}}));
        assert!(!extension_dir(host.profile()).exists());
    }

    /// A tool call ends one turn and starts the next: only the turn end after a message without tool requests is idle.
    /// A message sent mid-turn is written when the turn ends, and reads as received then.
    #[test]
    fn a_session_is_idle_after_the_final_message_and_reads_what_it_is_sent() {
        let mut events = Events {
            path: PathBuf::new(),
            final_message: false,
        };
        let mut working = |item: Value| {
            events
                .item(&item)
                .into_iter()
                .filter_map(|seen| match seen {
                    Observed::Working(state) => Some(state),
                    _ => None,
                })
                .next_back()
        };
        let message = |tools: Value| json!({"type":"assistant.message","data":{"model":"m","toolRequests":tools}});
        assert_eq!(
            working(json!({"type":"user.message","data":{"content":"hi"}})),
            Some(true)
        );
        assert_eq!(
            working(json!({"type":"assistant.turn_start","data":{}})),
            Some(true)
        );
        assert_eq!(working(message(json!([{"name":"t"}]))), None);
        assert_eq!(
            working(json!({"type":"assistant.turn_end","data":{}})),
            None
        );
        assert_eq!(
            working(json!({"type":"assistant.turn_start","data":{}})),
            Some(true)
        );
        assert_eq!(working(message(json!([]))), None);
        assert_eq!(
            working(json!({"type":"assistant.turn_end","data":{}})),
            Some(false)
        );
        let sent = envelope(
            &json!({"channel":"voice","session_id":"s","revision":1,"epoch":1,
            "message_id":"m1","text":"words"}),
        )
        .unwrap();
        let read = events.item(&json!({"type":"user.message","data":{"content":sent}}));
        assert!(read
            .iter()
            .any(|seen| matches!(seen, Observed::Read(header) if header["message_id"] == "m1")));
        let engine = events.item(&message(json!([])));
        assert!(matches!(&engine[0], Observed::Engine(engine) if engine["model"] == "m"));
    }

    #[test]
    fn the_approval_is_added_and_removed_without_touching_the_rest() {
        let (profile, _scratch) = profile();
        let file = home(&profile).join("permissions-config.json");
        let other = json!({"kind":"mcp","serverName":"x","toolName":"y"});
        fs::write(
            &file,
            json!({"locations":{"/p":{}},"cross_location_approvals":{"*":{"tool_approvals":[other]}}}).to_string(),
        )
        .unwrap();
        for _ in 0..2 {
            set_approval(&profile, true).unwrap();
        }
        let config: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            config["cross_location_approvals"]["*"]["tool_approvals"],
            json!([other, approval()])
        );
        assert_eq!(config["locations"], json!({"/p":{}}));
        set_approval(&profile, false).unwrap();
        let config: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            config["cross_location_approvals"]["*"]["tool_approvals"],
            json!([other])
        );
        // Nothing to remove, nothing written: no file appears.
        fs::remove_file(&file).unwrap();
        set_approval(&profile, false).unwrap();
        assert!(!file.exists());
    }

    /// A killed Copilot stops touching `alive`: its inbox is not a session any more, whatever is sent to it.
    #[tokio::test]
    async fn an_inbox_is_live_only_while_its_extension_touches_it() {
        let (profile, _scratch) = profile();
        let sessions = Sessions::new(profile);
        let conversation = Conversation {
            harness: "copilot".into(),
            id: "s1".into(),
            agent: Agent::default(),
        };
        let message = json!({"channel":"voice","session_id":"s","revision":1,"epoch":1,"message_id":"m1","text":"hi"});
        let inbox = sessions.inbox("s1");
        Files::ensure_private_dir(&extension_dir(&sessions.profile)).unwrap();
        fs::create_dir_all(&inbox).unwrap();
        assert!(matches!(
            sessions.send(&conversation, &message).await,
            Sent::Refused(Limit::Unreachable(_))
        ));
        let touch = |ago: i64| {
            let alive = fs::File::create(inbox.join("alive")).unwrap();
            let time = if ago >= 0 {
                SystemTime::now() - Duration::from_secs(ago as u64)
            } else {
                SystemTime::now() + Duration::from_secs(60)
            };
            alive.set_modified(time).unwrap();
        };
        touch(0);
        assert_eq!(sessions.send(&conversation, &message).await, Sent::Accepted);
        assert_eq!(sessions.send(&conversation, &message).await, Sent::Accepted);
        assert_eq!(fs::read_dir(&inbox).unwrap().count(), 3);
        touch(-1);
        assert!(joined(&inbox));
        touch(10);
        assert!(matches!(
            sessions.send(&conversation, &message).await,
            Sent::Refused(Limit::Unreachable(_))
        ));
    }

    #[test]
    fn the_entry_is_judged_by_who_wrote_it_and_by_the_extension() {
        let (profile, _scratch) = profile();
        let host = TestHost(profile);
        assert_eq!(registration_state(&host).registration, "not-connected");
        let file = home(host.profile()).join("mcp-config.json");
        let write = |command: &str| {
            fs::write(&file, json!({"mcpServers":{SERVER:{"type":"local","command":command,"args":[],"env":{}}}}).to_string()).unwrap();
        };
        write("/elsewhere/other");
        assert_eq!(registration_state(&host).registration, "foreign");
        write("/nowhere/sidevoice");
        // Ours, but its extension is not there: not current.
        assert_eq!(registration_state(&host).registration, "outdated");
        let dir = extension_dir(host.profile());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("extension.mjs"), extension()).unwrap();
        assert_eq!(registration_state(&host).registration, "connected");
        fs::write(&file, "{ not json").unwrap();
        assert_eq!(registration_state(&host).registration, "invalid");
    }
}
