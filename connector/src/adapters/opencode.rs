//! OpenCode 2 (`@opencode/cli`, and the desktop app, which runs the same service) as a harness. Every OpenCode 2 on a
//! machine is a client of one background service whose address and password are in its `service.json`; a conversation
//! is a session of it, named in each tool call's `_meta`. Messages go in with `POST /api/session/{id}/prompt`, and
//! state and receipt are read from the same API. OpenCode 1 serves nothing of the kind and is not supported.
//!
//! Registration edits `mcp.sidevoice` in `opencode.json` (OpenCode has no `mcp remove`).

use super::envelope;
use super::harness::{
    Agent, CallContext, Conversation, Harness, Inbound, Limit, Model, Sent, State, Status,
};
use super::markers::{Marker, Root};
use super::registration::{
    installed, read_profile_file, AgentError, AgentHost, Entry, Launch, Level, Manual, Programs,
    Registered, Registration, RegistrationState, Warning,
};
use crate::platform::fs::{Files, Fs};
use crate::platform::process::{Process, Processes};
use crate::profile::{AgentHome, HomeDefault, Profile};
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;

/// The MCP client name OpenCode announces, and the key of `_meta` that names the session.
const CLIENT: &str = "opencode";
const SESSION_META: &str = "ai.opencode/sessionID";
/// The entry's name in `opencode.json`.
const SERVER: &str = "sidevoice";
const SERVICE_FILE: &str = "opencode/service.json";
const REQUEST_LIMIT: Duration = Duration::from_secs(10);

/// Where OpenCode keeps its state, `service.json` among it (`$XDG_STATE_HOME`, below `HOME` on every OS).
pub const STATE_HOME: AgentHome = AgentHome {
    var: "XDG_STATE_HOME",
    default: HomeDefault::Home(".local/state"),
    always_passed: false,
    config: false,
    check_parent: false,
};

/// OpenCode, as Sidevoice is installed in it (its [`Registration`]).
pub struct OpenCode;

/// OpenCode 2's sessions, as the connector reaches them.
pub struct Sessions {
    profile: Profile,
}

impl Sessions {
    pub fn new(profile: Profile) -> Self {
        Self { profile }
    }

    /// The service of this machine, unless the conversation's OpenCode is not a client of it: one run with
    /// `--standalone` has a private server, and its MCP server is a child of the OpenCode, not of the service.
    fn reach(&self, conversation: &Conversation) -> Result<Service, Limit> {
        let service = Service::read(&self.profile).map_err(|error| {
            Limit::Unreachable(format!("OpenCode's background service: {error:#}"))
        })?;
        match conversation.agent.pid {
            Some(parent) if parent != service.pid => Err(Limit::NoRoute(
                "this OpenCode runs with --standalone: its private server cannot be reached".into(),
            )),
            _ => Ok(service),
        }
    }
}

impl Harness for Sessions {
    fn id(&self) -> &'static str {
        "opencode"
    }

    fn registration(&self) -> &dyn Registration {
        &OpenCode
    }

    /// OpenCode 2 names the session in each tool call's `_meta`. A client that says it is OpenCode and is not 2 (its
    /// version, or the `OPENCODE_PID` only 1 gives its servers) is told so, never taken for another agent.
    fn identify(&self, call: &CallContext) -> Result<Option<Conversation>> {
        let client = |key: &str| call.client.get(key).and_then(Value::as_str);
        if !client("name").is_some_and(|name| name.eq_ignore_ascii_case(CLIENT)) {
            return Ok(None);
        }
        if !is_v2(client("version")) || call.var("OPENCODE_PID").is_some() {
            bail!(
                "OpenCode 1 is not supported: Sidevoice joins OpenCode 2 (npm i -g @opencode/cli)"
            );
        }
        let session = call
            .meta
            .get(SESSION_META)
            .and_then(Value::as_str)
            .filter(|id| {
                !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
            .context("OpenCode did not say which session is calling")?;
        Ok(Some(Conversation {
            harness: self.id().into(),
            id: session.to_owned(),
            agent: Agent {
                pid: Processes::parent(std::process::id()),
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
            let service = match self.reach(conversation) {
                Ok(service) => service,
                Err(limit) => return Sent::Refused(limit),
            };
            let body = match (envelope(message), message["message_id"].as_str()) {
                (Ok(text), Some(id)) => {
                    json!({"id":opencode_id(id),"text":text,"delivery":"steer"})
                }
                _ => return Sent::Refused(Limit::Failed("the message has no text or id".into())),
            };
            let path = format!("/api/session/{}/prompt", conversation.id);
            match service.call("POST", path, Some(body)).await {
                Ok(_) => Sent::Accepted,
                Err(error) => Sent::Refused(Limit::Failed(format!("OpenCode: {error:#}"))),
            }
        })
    }

    fn state<'a>(&'a self, conversation: &'a Conversation) -> BoxFuture<'a, State> {
        Box::pin(async move {
            let service = match self.reach(conversation) {
                Ok(service) => service,
                Err(limit) => return State::unknown(Inbound::Blocked(limit)),
            };
            let session = service
                .call("GET", format!("/api/session/{}", conversation.id), None)
                .await;
            let active = service
                .call("GET", "/api/session/active".into(), None)
                .await;
            let (Ok(session), Ok(active)) = (session, active) else {
                return State::unknown(Inbound::Blocked(Limit::Unreachable(
                    "OpenCode's background service did not answer".into(),
                )));
            };
            State {
                status: if active["data"].get(&conversation.id).is_some() {
                    Status::Working
                } else {
                    Status::Idle
                },
                model: Model::from_engine(&json!({"model":session["data"]["model"]["id"]})),
                inbound: Inbound::Open,
            }
        })
    }

    fn received<'a>(
        &'a self,
        conversation: &'a Conversation,
        ids: &'a [String],
    ) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move {
            let Ok(service) = self.reach(conversation) else {
                return Vec::new();
            };
            let path = format!("/api/session/{}/message", conversation.id);
            let Ok(list) = service.call("GET", path, None).await else {
                return Vec::new();
            };
            let items = list["data"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            ids.iter()
                .filter(|id| items.iter().any(|item| item["id"] == opencode_id(id)))
                .cloned()
                .collect()
        })
    }
}

/// The id OpenCode keeps a message under: it requires the `msg_` prefix, and the same id is the same message.
fn opencode_id(id: &str) -> String {
    format!("msg_{id}")
}

/// Whether a client version is OpenCode 2's.
fn is_v2(version: Option<&str>) -> bool {
    version.is_some_and(|version| version.trim_start_matches('v').starts_with("2."))
}

/// The background service of OpenCode 2, as its `service.json` names it.
struct Service {
    url: String,
    password: String,
    pid: u32,
}

impl Service {
    fn read(profile: &Profile) -> Result<Self> {
        let file = profile.agent_home(STATE_HOME.var).join(SERVICE_FILE);
        let text = read_profile_file(&file, 1 << 16).context("is not running")?;
        let record: Value = serde_json::from_str(&text).context("record unreadable")?;
        let text = |key: &str| record[key].as_str().map(str::to_owned);
        Ok(Self {
            url: text("url").context("record has no url")?,
            password: text("password").context("record has no password")?,
            pid: record["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .context("record has no pid")?,
        })
    }

    /// `method path` with `body`: the answer's JSON when it is a success. Neither the body nor the answer is ever
    /// put in an error: they hold what the person said.
    async fn call(&self, method: &'static str, path: String, body: Option<Value>) -> Result<Value> {
        let url = format!("{}{path}", self.url.trim_end_matches('/'));
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("opencode:{}", self.password))
        );
        tokio::task::spawn_blocking(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(REQUEST_LIMIT))
                .http_status_as_error(false)
                .build()
                .into();
            let answer = match (method, body) {
                ("POST", Some(body)) => agent
                    .post(&url)
                    .header("Authorization", &auth)
                    .header("Content-Type", "application/json")
                    .send(body.to_string().as_bytes()),
                _ => agent.get(&url).header("Authorization", &auth).call(),
            };
            let mut answer = answer.map_err(|_| anyhow::anyhow!("did not answer"))?;
            let status = answer.status();
            if !status.is_success() {
                bail!("answered {status}");
            }
            let text = answer.body_mut().read_to_string()?;
            Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
        })
        .await?
    }
}

// ---- Registration ----

/// Where OpenCode's CLI is outside PATH: its installer's directory.
fn fallbacks(roots: &Roots) -> Vec<PathBuf> {
    vec![roots
        .home
        .join(".opencode/bin")
        .join(crate::platform::target::exe_name("opencode"))]
}

use super::markers::Roots;

pub(crate) const PROGRAMS: Programs = Programs {
    names: &["opencode"],
    fallbacks,
    npm: None,
};

/// Where OpenCode keeps its data, on every OS (below `HOME`).
const MARKERS: &[Marker] = &[
    Marker {
        os: "linux",
        kind: "data_dir",
        root: Root::Home,
        path: ".local/share/opencode",
    },
    Marker {
        os: "macos",
        kind: "data_dir",
        root: Root::Home,
        path: ".local/share/opencode",
    },
    Marker {
        os: "windows",
        kind: "data_dir",
        root: Root::Home,
        path: ".local/share/opencode",
    },
];

fn config_file(profile: &Profile) -> PathBuf {
    profile.xdg_config.join("opencode").join("opencode.json")
}

/// The configuration, `None` when there is no file; an error when it cannot be read as a JSON object (OpenCode also
/// accepts comments, which this does not edit).
fn read_config(profile: &Profile) -> Result<Option<Value>> {
    profile.validate_existing_private()?;
    let file = config_file(profile);
    match std::fs::symlink_metadata(&file) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    Files::check_user_directory(file.parent().context("config directory")?)?;
    let config: Value = serde_json::from_str(&read_profile_file(&file, 1 << 20)?)?;
    if !config.is_object() {
        bail!("OpenCode configuration is not an object");
    }
    Ok(Some(config))
}

fn write_config(profile: &Profile, config: &Value) -> Result<()> {
    let file = config_file(profile);
    let dir = file.parent().context("config directory")?;
    std::fs::create_dir_all(dir)?;
    Files::check_user_directory(dir)?;
    let target = file.canonicalize().unwrap_or(file);
    let mut bytes = serde_json::to_vec_pretty(config)?;
    bytes.push(b'\n');
    Files::replace(&target, &bytes)?;
    Ok(())
}

/// The entry for this installation: OpenCode 2 reads the OpenCode 1 shape too, and `codemode: false` keeps the
/// tools out of its `execute` wrapper so the agent sees `voice_say` itself.
fn entry(host: &dyn AgentHost) -> Value {
    let command: Vec<&str> = std::iter::once(host.command())
        .chain(host.args().iter().map(String::as_str))
        .collect();
    json!({"type":"local","command":command,"environment":host.mcp_env(),"codemode":false})
}

/// What `mcp.sidevoice` says: its state and how it starts the server.
fn registration_state(host: &dyn AgentHost) -> Result<Entry> {
    let Some(config) = read_config(host.profile())? else {
        return Ok(Entry::bare("not-connected"));
    };
    let Some(current) = config.get("mcp").and_then(|mcp| mcp.get(SERVER)) else {
        return Ok(Entry::bare("not-connected"));
    };
    let words: Option<Vec<String>> = current["command"].as_array().and_then(|words| {
        words
            .iter()
            .map(|word| word.as_str().map(str::to_owned))
            .collect()
    });
    let Some([command, args @ ..]) = words.as_deref() else {
        return Ok(Entry::bare("invalid"));
    };
    let env: BTreeMap<String, String> = current["environment"]
        .as_object()
        .map(|env| {
            env.iter()
                .map(|(key, value)| (key.clone(), value.as_str().unwrap_or("").to_owned()))
                .collect()
        })
        .unwrap_or_default();
    let state = if !host.owns(command, args) {
        "foreign"
    } else if entry(host) == *current
        || (current["enabled"] != false && current["disabled"] != true)
            && current["codemode"] == false
            && command == host.command()
            && args == host.args()
            && env == host.mcp_env()
    {
        "connected"
    } else {
        "outdated"
    };
    Ok(Entry::with(
        state,
        Launch {
            command: command.clone(),
            args: args.to_vec(),
            env,
            cwd: None,
        },
    ))
}

fn connect_entry(host: &dyn AgentHost) -> Result<(), AgentError> {
    let invalid = |_| AgentError::Key("agents.invalid");
    match registration_state(host)
        .map_err(invalid)?
        .registration
        .as_str()
    {
        "connected" => return Ok(()),
        "foreign" => return Err(AgentError::Key("agents.foreign")),
        _ => {}
    }
    let profile = host.profile();
    let mut config = read_config(profile).map_err(invalid)?.unwrap_or(json!({}));
    let mcp = config["mcp"].take();
    config["mcp"] = if mcp.is_null() { json!({}) } else { mcp };
    let Some(servers) = config["mcp"].as_object_mut() else {
        return Err(AgentError::Key("agents.invalid"));
    };
    servers.insert(SERVER.into(), entry(host));
    write_config(profile, &config).map_err(invalid)
}

fn disconnect_entry(host: &dyn AgentHost) -> Result<(), AgentError> {
    let invalid = |_| AgentError::Key("agents.invalid");
    match registration_state(host)
        .map_err(invalid)?
        .registration
        .as_str()
    {
        "not-connected" => return Ok(()),
        "foreign" => return Err(AgentError::Key("agents.foreign")),
        _ => {}
    }
    let profile = host.profile();
    let mut config = read_config(profile).map_err(invalid)?.unwrap_or(json!({}));
    if let Some(servers) = config["mcp"].as_object_mut() {
        servers.remove(SERVER);
    }
    write_config(profile, &config).map_err(invalid)
}

/// Whether the CLI is OpenCode 2 (`opencode v2.6.1`; OpenCode 1 prints `1.19.6`), when it can be asked.
async fn cli_is_v2(host: &dyn AgentHost, program: &str) -> Option<bool> {
    let output = host
        .run(&host.profile().home, program, vec!["--version".into()])
        .await
        .ok()?;
    let version = output.stdout.trim().rsplit(' ').next()?.to_owned();
    Some(is_v2(Some(&version)))
}

impl Registration for OpenCode {
    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            connect_entry(host)
        })
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            disconnect_entry(host)
        })
    }

    fn state<'a>(
        &'a self,
        host: &'a dyn AgentHost,
    ) -> BoxFuture<'a, Result<RegistrationState, AgentError>> {
        Box::pin(async move {
            let entry = registration_state(host).unwrap_or_else(|_| Entry::bare("invalid"));
            let program = host.find_program(&PROGRAMS);
            let mut warnings = Vec::new();
            if let Some(program) = program.as_deref() {
                if cli_is_v2(host, program).await == Some(false) {
                    warnings.push(Warning {
                        level: Level::Unsupported,
                        code: "opencode.v1",
                        message: "This OpenCode is version 1; Sidevoice joins OpenCode 2 (npm i -g @opencode/cli).".into(),
                    });
                }
            }
            Ok(RegistrationState {
                installed: installed(host.profile(), program.as_deref(), MARKERS),
                registered: Registered::from_name(&entry.registration),
                automatic: true,
                warnings,
                launch: entry.launch,
                program,
            })
        })
    }

    fn manual(&self, host: &dyn AgentHost, _: Registered) -> Manual {
        let snippet = serde_json::to_string_pretty(&json!({"mcp":{SERVER:entry(host)}}));
        Manual::by_file(
            &config_file(host.profile()).to_string_lossy(),
            snippet.unwrap_or_default(),
            "mcp",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call<'a>(
        client: &'a Value,
        meta: &'a Value,
        env: &'a (dyn Fn(&str) -> Option<String> + Sync),
    ) -> CallContext<'a> {
        CallContext {
            env,
            meta,
            client,
            client_capabilities: &Value::Null,
        }
    }

    fn sessions() -> Sessions {
        let scratch = crate::test_support::temp_dir("opencode");
        let profile = Profile::for_test(scratch.path(), &super::super::Registry::homes());
        Sessions::new(profile)
    }

    #[test]
    fn a_session_is_named_by_the_tool_calls_meta() {
        let none = |_: &str| None;
        let meta = json!({SESSION_META:"ses_abc123","progressToken":2});
        let client = json!({"name":"opencode","version":"2.6.1"});
        let conversation = sessions()
            .identify(&call(&client, &meta, &none))
            .unwrap()
            .unwrap();
        assert_eq!(
            (conversation.harness.as_str(), conversation.id.as_str()),
            ("opencode", "ses_abc123")
        );
        assert!(sessions()
            .identify(&call(&json!({"name":"zed"}), &meta, &none))
            .unwrap()
            .is_none());
    }

    #[test]
    fn opencode_1_is_unsupported_not_taken_for_another_agent() {
        let none = |_: &str| None;
        let pid = |name: &str| (name == "OPENCODE_PID").then(|| "42".to_owned());
        let meta = json!({SESSION_META:"ses_abc123"});
        for (client, env) in [
            (
                json!({"name":"opencode","version":"1.19.6"}),
                &none as &(dyn Fn(&str) -> Option<String> + Sync),
            ),
            (json!({"name":"opencode","version":"2.6.1"}), &pid),
            (json!({"name":"opencode"}), &none),
        ] {
            let error = sessions().identify(&call(&client, &meta, env)).unwrap_err();
            assert!(
                error.to_string().contains("OpenCode 1 is not supported"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_session_the_call_does_not_name_or_names_oddly_is_an_error() {
        let none = |_: &str| None;
        let client = json!({"name":"opencode","version":"2.6.1"});
        for meta in [
            json!({}),
            json!({SESSION_META:""}),
            json!({SESSION_META:"../x"}),
        ] {
            assert!(
                sessions().identify(&call(&client, &meta, &none)).is_err(),
                "{meta}"
            );
        }
    }
}
