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
    installed, read_profile_file, AgentError, AgentHost, Entry, Launch, Manual,
    Programs, Registered, Registration, RegistrationState,
};
use crate::platform::fs::{Files, Fs};
use crate::platform::target;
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

/// Whether the MCP client is OpenCode. OpenCode 2 runs one MCP server per directory for all its sessions there, so
/// one server hosts several conversations.
fn is_client(client: &Value) -> bool {
    client
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(CLIENT))
}

/// OpenCode 2, as the adapters' module root lists it.
pub const ADAPTER: super::Adapter = super::Adapter {
    id: "opencode",
    display_name: "OpenCode",
    // OpenCode's own icon, https://opencode.ai/favicon.svg, unchanged. Trademark: Anomaly. Shown only to identify the
    // agent, small; not an endorsement, and removed if Anomaly asks.
    logo: Some(include_str!("opencode/logo.svg")),
    is_client,
    homes: &[STATE_HOME],
    programs: &PROGRAMS,
    private_id_prefixes: &[],
    build: |profile| std::sync::Arc::new(Sessions::new(profile.clone())),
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
    /// `--standalone` has a private server (`serve --stdio`), and its MCP server is a child of that server.
    fn reach(&self, conversation: &Conversation) -> Result<Service, Limit> {
        let private = conversation.agent.pid.is_some_and(|parent| {
            Processes::is_process(parent, |identity| is_private_server(&identity.command))
        });
        if private {
            return Err(Limit::NoRoute(
                "this OpenCode runs with --standalone: its private server cannot be reached".into(),
            ));
        }
        Service::read(&self.profile).map_err(|error| {
            Limit::Unreachable(format!("OpenCode's background service: {error:#}"))
        })
    }
}

impl Harness for Sessions {
    fn id(&self) -> &'static str {
        ADAPTER.id
    }

    fn registration(&self) -> &dyn Registration {
        &OpenCode
    }

    /// OpenCode 2 runs one MCP server per directory for all its sessions there.
    fn hosts_several_chats(&self, client: &Value, _client_capabilities: &Value) -> Option<bool> {
        is_client(client).then_some(true)
    }

    /// OpenCode 2 names the session in each tool call's `_meta`, which alone proves version 2 (its MCP client may
    /// announce "unknown" as version). One that announces 1.x is told so, never taken for another agent.
    fn identify(&self, call: &CallContext) -> Result<Option<Conversation>> {
        if !is_client(call.client) {
            return Ok(None);
        }
        let version = call.client.get("version").and_then(Value::as_str);
        if version.is_some_and(|version| version.trim_start_matches('v').starts_with("1.")) {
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
                    json!({"id":opencode_id(conversation, id),"text":text,"delivery":"steer"})
                }
                _ => return Sent::Refused(Limit::Failed("the message has no text or id".into())),
            };
            let path = format!("/api/session/{}/prompt", conversation.id);
            match service.call("POST", path, Some(body)).await {
                Ok(_) => Sent::Accepted,
                Err(limit) => Sent::Refused(limit),
            }
        })
    }

    fn state<'a>(&'a self, conversation: &'a Conversation) -> BoxFuture<'a, State> {
        Box::pin(async move {
            let service = match self.reach(conversation) {
                Ok(service) => service,
                Err(limit) => return State::unknown(Inbound::Blocked(limit)),
            };
            let path = format!("/api/session/{}", conversation.id);
            let (session, active) = match (
                service.call("GET", path, None).await,
                service
                    .call("GET", "/api/session/active".into(), None)
                    .await,
            ) {
                (Ok(session), Ok(active)) => (session, active),
                (Err(limit), _) | (_, Err(limit)) => {
                    return State::unknown(Inbound::Blocked(limit))
                }
            };
            State {
                status: if active["data"].get(&conversation.id).is_some() {
                    Status::Working
                } else {
                    Status::Idle
                },
                model: session["data"]["model"]["id"].as_str().map(|name| Model {
                    name: name.to_owned(),
                    effort: None,
                    thinking: None,
                }),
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
            let mut received = Vec::new();
            for id in ids {
                let path = format!(
                    "/api/session/{}/message/{}",
                    conversation.id,
                    opencode_id(conversation, id)
                );
                if service.call("GET", path, None).await.is_ok() {
                    received.push(id.clone());
                }
            }
            received
        })
    }
}

/// The id OpenCode keeps a message under: it requires the `msg_` prefix and the same id is the same message. Ids are
/// machine-wide there while the core numbers its messages (`note:N`) per conversation, so the conversation is in it.
fn opencode_id(conversation: &Conversation, id: &str) -> String {
    format!("msg_{}_{id}", conversation.id)
}

/// Whether a process command line is the private server of a `--standalone` run.
fn is_private_server(command: &str) -> bool {
    command.contains("serve --stdio")
}

/// One HTTP agent for every request to the service.
static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(REQUEST_LIMIT))
        .http_status_as_error(false)
        .build()
        .into()
});

/// The background service of OpenCode 2, as its `service.json` names it.
struct Service {
    url: String,
    password: String,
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
        })
    }

    /// `method path` with `body`: the answer's JSON when it is a success, else why not. Neither the body nor the
    /// answer is ever put in an error: they hold what the person said.
    async fn call(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
    ) -> Result<Value, Limit> {
        let url = format!("{}{path}", self.url.trim_end_matches('/'));
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("opencode:{}", self.password))
        );
        tokio::task::spawn_blocking(move || {
            let agent = &*AGENT;
            let answer = match (method, body) {
                ("POST", Some(body)) => agent
                    .post(&url)
                    .header("Authorization", &auth)
                    .header("Content-Type", "application/json")
                    .send(body.to_string().as_bytes()),
                _ => agent.get(&url).header("Authorization", &auth).call(),
            };
            let mut answer = answer.map_err(|_| {
                Limit::Unreachable("OpenCode's background service did not answer".into())
            })?;
            let status = answer.status();
            if status == 404 {
                return Err(Limit::ChatNotFound);
            }
            if !status.is_success() {
                return Err(Limit::Failed(format!("OpenCode answered {status}")));
            }
            let text = answer
                .body_mut()
                .read_to_string()
                .map_err(|_| Limit::Failed("OpenCode's answer could not be read".into()))?;
            Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
        })
        .await
        .unwrap_or_else(|_| Err(Limit::Failed("OpenCode's request was cut short".into())))
    }
}

// ---- Registration ----

/// Where OpenCode's CLI is: `opencode` on the person's PATH, else where its installers put it (the install script's
/// `~/.opencode/bin`, Bun's global bin, `~/.local/bin`), as the desktop app itself looks for it.
pub(crate) const PROGRAMS: Programs = Programs {
    names: &["opencode"],
    fallbacks: |roots| {
        let exe = target::exe_name("opencode");
        [".opencode/bin", ".bun/bin", ".local/bin"]
            .map(|dir| roots.home.join(dir).join(&exe))
            .into()
    },
    npm: None,
};

/// Where OpenCode keeps its data, on every OS (below `HOME`), and the desktop app's bundles on macOS, by channel: the
/// app bundles its own CLI and starts the service from it, so a Mac with only the app has no other trace before its
/// first run.
const MARKERS: &[Marker] = &[
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Absolute,
        path: "/Applications/OpenCode.app",
    },
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Absolute,
        path: "/Applications/OpenCode Dev.app",
    },
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Absolute,
        path: "/Applications/OpenCode (Rune) Beta.app",
    },
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Home,
        path: "Applications/OpenCode.app",
    },
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Home,
        path: "Applications/OpenCode Dev.app",
    },
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Home,
        path: "Applications/OpenCode (Rune) Beta.app",
    },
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
    let dir = file.parent().context("config directory")?;
    Files::check_user_directory(dir)?;
    if !file.canonicalize()?.starts_with(dir.canonicalize()?) {
        bail!("OpenCode configuration leads out of its directory");
    }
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

/// Where the entry is: OpenCode 2's own `mcp.servers` when the person's file has it there, else the shape both
/// versions read.
fn slot(config: &Value) -> &'static str {
    if config.pointer("/mcp/servers/sidevoice").is_some() {
        "/mcp/servers"
    } else {
        "/mcp"
    }
}

/// What the entry says: its state and how it starts the server, with the configuration it was read from.
fn registration_state(host: &dyn AgentHost) -> Result<(Entry, Value)> {
    let config = read_config(host.profile())?.unwrap_or_else(|| json!({}));
    let Some(current) = config.pointer(slot(&config)).and_then(|at| at.get(SERVER)) else {
        return Ok((Entry::bare("not-connected"), config));
    };
    let words: Option<Vec<String>> = current["command"].as_array().and_then(|words| {
        words
            .iter()
            .map(|word| word.as_str().map(str::to_owned))
            .collect()
    });
    let Some([command, args @ ..]) = words.as_deref() else {
        return Ok((Entry::bare("invalid"), config));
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
    } else if current["enabled"] != false
        && current["disabled"] != true
        && current["codemode"] == false
        && command == host.command()
        && args == host.args()
        && env == host.mcp_env()
    {
        "connected"
    } else {
        "outdated"
    };
    let launch = Launch {
        command: command.clone(),
        args: args.to_vec(),
        env,
        cwd: None,
    };
    Ok((Entry::with(state, launch), config))
}

fn connect_entry(host: &dyn AgentHost) -> Result<(), AgentError> {
    let invalid = |_| AgentError::Key("agents.invalid");
    let (state, mut config) = registration_state(host).map_err(invalid)?;
    match state.registration.as_str() {
        "connected" => return Ok(()),
        "foreign" => return Err(AgentError::Key("agents.foreign")),
        _ => {}
    }
    let at = slot(&config);
    if config["mcp"].is_null() {
        config["mcp"] = json!({});
    }
    let Some(servers) = config.pointer_mut(at).and_then(Value::as_object_mut) else {
        return Err(AgentError::Key("agents.invalid"));
    };
    // What the person added to the entry stays; what made it outdated (a switch turning it off) goes.
    let mut merged = servers
        .get(SERVER)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    merged.remove("enabled");
    merged.remove("disabled");
    merged.extend(entry(host).as_object().cloned().unwrap_or_default());
    servers.insert(SERVER.into(), Value::Object(merged));
    write_config(host.profile(), &config).map_err(invalid)
}

fn disconnect_entry(host: &dyn AgentHost) -> Result<(), AgentError> {
    let invalid = |_| AgentError::Key("agents.invalid");
    let (state, mut config) = registration_state(host).map_err(invalid)?;
    match state.registration.as_str() {
        "not-connected" => return Ok(()),
        "foreign" => return Err(AgentError::Key("agents.foreign")),
        _ => {}
    }
    let at = slot(&config);
    if let Some(servers) = config.pointer_mut(at).and_then(Value::as_object_mut) {
        servers.remove(SERVER);
    }
    write_config(host.profile(), &config).map_err(invalid)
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
            let entry = registration_state(host)
                .map_or_else(|_| Entry::bare("invalid"), |(entry, _)| entry);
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
    /// A CLI the person's PATH does not name is found where OpenCode's installers put it.
    #[test]
    fn the_cli_is_found_where_its_installers_put_it() {
        use crate::platform::fs::Create;
        let scratch = crate::test_support::temp_dir("opencode-cli");
        let roots = super::super::markers::Roots {
            home: scratch.path().join("home"),
            local_app_data: None,
            program_files: None,
        };
        assert_eq!(crate::agents::find_binary(&PROGRAMS, None, &roots), None);
        let installed = roots
            .home
            .join(".opencode/bin")
            .join(target::exe_name("opencode"));
        Files::ensure_private_dir(installed.parent().unwrap()).unwrap();
        Files::open_private(&installed, Create::NewProgram).unwrap();
        assert_eq!(
            crate::agents::find_binary(&PROGRAMS, None, &roots).as_deref(),
            installed.to_str()
        );
    }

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
            tool: None,
            arguments: &Value::Null,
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

    #[test]
    fn only_opencode_1_is_unsupported() {
        let none = |_: &str| None;
        let meta = json!({SESSION_META:"ses_abc123"});
        for version in [json!("1.19.6"), json!("v1.0.0")] {
            let client = json!({"name":"opencode","version":version});
            let error = sessions()
                .identify(&call(&client, &meta, &none))
                .unwrap_err();
            assert!(
                error.to_string().contains("OpenCode 1 is not supported"),
                "{error}"
            );
        }
        // The session key proves version 2, whatever its client announces.
        for client in [
            json!({"name":"opencode"}),
            json!({"name":"opencode","version":"unknown"}),
        ] {
            assert!(sessions()
                .identify(&call(&client, &meta, &none))
                .unwrap()
                .is_some());
        }
    }

    #[test]
    fn two_sessions_of_one_directory_are_two_conversations_of_one_server() {
        let none = |_: &str| None;
        let client = json!({"name":"opencode","version":"2.6.1"});
        let id = |session: &str| {
            let meta = json!({SESSION_META:session});
            sessions()
                .identify(&call(&client, &meta, &none))
                .unwrap()
                .unwrap()
        };
        assert_ne!(id("ses_a"), id("ses_b"));
        let harness = sessions();
        assert_eq!(harness.hosts_several_chats(&client, &Value::Null), Some(true));
        assert_eq!(
            harness.hosts_several_chats(&json!({"name":"zed"}), &Value::Null),
            None
        );
    }

    #[test]
    fn a_message_id_carries_its_conversation() {
        let conversation = |id: &str| Conversation {
            harness: "opencode".into(),
            id: id.into(),
            agent: Agent::default(),
        };
        assert_eq!(
            opencode_id(&conversation("ses_a"), "note:9"),
            "msg_ses_a_note:9"
        );
        assert_ne!(
            opencode_id(&conversation("ses_a"), "note:9"),
            opencode_id(&conversation("ses_b"), "note:9")
        );
    }

    #[test]
    fn a_standalone_run_is_the_one_with_a_private_server() {
        assert!(is_private_server(
            "/usr/bin/opencode serve --stdio --port 0"
        ));
        assert!(!is_private_server("/usr/bin/opencode serve --port 4096"));
    }

    /// Whether a request has arrived whole: its head, and as much body as the head says.
    fn is_whole(request: &[u8]) -> bool {
        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            return false;
        };
        let head = String::from_utf8_lossy(&request[..end]).to_lowercase();
        let body: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
            .unwrap_or(0);
        request.len() >= end + 4 + body
    }

    /// A service answering `GET .../message/<id>` with 200 for one id and 404 for the rest.
    fn fake_service(profile: &Profile, known: &'static str) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let file = profile.agent_home(STATE_HOME.var).join(SERVICE_FILE);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, json!({"url":url,"password":"p","pid":1}).to_string()).unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for mut stream in listener.incoming().flatten() {
                // A request can arrive in pieces: read it whole, body included. Closing with bytes still unread resets
                // the connection, and the answer may be lost with it.
                let mut request = Vec::new();
                let mut buffer = [0; 2048];
                while !is_whole(&request) {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buffer[..n]),
                    }
                }
                let status = if String::from_utf8_lossy(&request).contains(known) {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
            }
        });
    }

    #[tokio::test]
    async fn a_message_is_received_when_the_session_has_it() {
        let scratch = crate::test_support::temp_dir("opencode-service");
        let profile = Profile::for_test(scratch.path(), &super::super::Registry::homes());
        fake_service(&profile, "msg_ses_a_note:1 ");
        let sessions = Sessions::new(profile);
        let conversation = Conversation {
            harness: "opencode".into(),
            id: "ses_a".into(),
            agent: Agent::default(),
        };
        let ids = ["note:1".to_owned(), "note:2".to_owned()];
        assert_eq!(sessions.received(&conversation, &ids).await, ["note:1"]);
        let message = json!({"channel":"note","session_id":"s","revision":4,"epoch":2,"message_id":"note:2","text":""});
        assert!(matches!(
            sessions.send(&conversation, &message).await,
            Sent::Refused(Limit::ChatNotFound)
        ));
    }

    #[test]
    fn the_entry_is_kept_edited_and_removed_without_touching_the_rest() {
        let scratch = crate::test_support::temp_dir("opencode-config");
        let host = super::super::registration::TestHost(Profile::for_test(
            scratch.path(),
            &super::super::Registry::homes(),
        ));
        let file = config_file(host.profile());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // The person's entry sits where OpenCode 2 keeps it, turned off, with a field of their own.
        let theirs = json!({"theme":"x","mcp":{"servers":{"sidevoice":{
            "type":"local","command":["/nowhere/sidevoice"],"disabled":true,"timeout":5}, "other":{}}}});
        std::fs::write(&file, theirs.to_string()).unwrap();
        assert_eq!(
            registration_state(&host).unwrap().0.registration,
            "outdated"
        );
        connect_entry(&host).unwrap();
        let config = read_config(host.profile()).unwrap().unwrap();
        assert!(config["mcp"].get(SERVER).is_none(), "registered twice");
        assert_eq!(config["mcp"]["servers"][SERVER]["timeout"], 5);
        assert_eq!(config["theme"], "x");
        assert_eq!(
            registration_state(&host).unwrap().0.registration,
            "connected"
        );
        disconnect_entry(&host).unwrap();
        let config = read_config(host.profile()).unwrap().unwrap();
        assert_eq!(config["mcp"]["servers"], json!({"other":{}}));
        assert_eq!(
            registration_state(&host).unwrap().0.registration,
            "not-connected"
        );
    }
}
