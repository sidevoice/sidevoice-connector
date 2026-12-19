//! OpenClaw (`openclaw`, its TUI, Control UI and apps) as a harness. Every OpenClaw form is a client of one Gateway
//! process, and a conversation is a session of it, named by its key. The connector speaks the Gateway's WebSocket
//! protocol (v4) as a local operator: `chat.send` puts a message in (steering a running turn), `sessions.describe`
//! tells busy from idle and the model, `chat.history` shows what the session has. Registration edits `mcp.servers` in
//! `openclaw.json`.
//!
//! OpenClaw tells its MCP servers nothing about the session calling, so a join finds it from the Gateway's side: the
//! one running session whose last assistant message calls `voice_connect` still without its result. Two sessions joining
//! at the same moment cannot be told apart: both calls fail, and each agent calls `voice_connect` again. A restarted
//! MCP server does not rejoin by itself (it has no call of its own to match): the agent calls `voice_connect`.
//!
//! Not covered: OpenClaw run without a Gateway (`openclaw chat`, `tui --local`, `agent --local`): nothing outside
//! its process can reach it. A Gateway that keeps its token or password anywhere but `openclaw.json` (a SecretRef, an
//! environment variable) is not read.

use super::envelope;
use super::harness::{
    Agent, CallContext, Conversation, Harness, Inbound, Limit, Model, Sent, State, Status,
};
use super::registration::{
    installed, no_fallbacks, read_profile_file, AgentError, AgentHost, Entry, Launch, Manual,
    Programs, Registered, Registration, RegistrationState,
};
use crate::platform::fs::{Files, Fs};
use crate::profile::{AgentHome, HomeDefault, Profile};
use anyhow::{bail, Context, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;
use tokio_tungstenite::tungstenite::{self, Message, WebSocket};

/// The MCP client name OpenClaw announces, and the server's name in it (so the tool is `sidevoice__voice_connect`).
const CLIENT: &str = "openclaw-bundle-mcp";
const SERVER: &str = "sidevoice";
const JOIN_TOOL: &str = "sidevoice__voice_connect";
const DEFAULT_PORT: u16 = 18789;
const LIMIT: Duration = Duration::from_secs(10);

/// OpenClaw's state directory: `openclaw.json` (the Gateway's port and token among it) is in it.
pub const STATE_DIR: AgentHome = AgentHome {
    var: "OPENCLAW_STATE_DIR",
    default: HomeDefault::Home(".openclaw"),
    always_passed: false,
    config: true,
    check_parent: false,
};

pub(crate) const PROGRAMS: Programs = Programs {
    names: &["openclaw"],
    fallbacks: no_fallbacks,
    npm: None,
};

/// OpenClaw, as the adapters' module root lists it.
pub const ADAPTER: super::Adapter = super::Adapter {
    id: "openclaw",
    display_name: "OpenClaw",
    is_client: |client| client.get("name").and_then(Value::as_str) == Some(CLIENT),
    homes: &[STATE_DIR],
    programs: &PROGRAMS,
    private_id_prefixes: &[],
    build: |profile| std::sync::Arc::new(Sessions::new(profile.clone())),
};

/// OpenClaw, as Sidevoice is installed in it (its [`Registration`]).
pub struct OpenClaw;

/// OpenClaw's sessions, as the connector reaches them.
pub struct Sessions {
    profile: Profile,
}

impl Sessions {
    pub fn new(profile: Profile) -> Self {
        Self { profile }
    }

    /// Runs `work` on a connection to the Gateway, off the async threads.
    async fn gateway<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Link) -> Result<T> + Send + 'static,
    ) -> Result<T, Limit> {
        let profile = self.profile.clone();
        tokio::task::spawn_blocking(move || work(&mut Link::to_gateway(&profile)?))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the request was cut short")))
            .map_err(|error| Limit::Unreachable(format!("OpenClaw's Gateway: {error:#}")))
    }
}

impl Harness for Sessions {
    fn id(&self) -> &'static str {
        "openclaw"
    }

    fn registration(&self) -> &dyn Registration {
        &OpenClaw
    }

    fn identify(&self, call: &CallContext) -> Result<Option<Conversation>> {
        if call.tool != Some("voice_connect")
            || call.client.get("name").and_then(Value::as_str) != Some(CLIENT)
        {
            return Ok(None);
        }
        let mut link = Link::to_gateway(&self.profile).context(
            "OpenClaw's Gateway cannot be reached: Sidevoice joins OpenClaw through its Gateway, not `openclaw chat` or `--local`",
        )?;
        let mut joining = Vec::new();
        for session in link.call("sessions.list", json!({}))?["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|session| session["hasActiveRun"] == true)
        {
            let Some(key) = session["key"].as_str() else {
                continue;
            };
            let history = link.call("chat.history", json!({"sessionKey":key,"limit":50}))?;
            if is_joining(&history) {
                joining.push(key.to_owned());
            }
        }
        match <[String; 1]>::try_from(joining) {
            Ok([id]) => Ok(Some(Conversation {
                harness: self.id().into(),
                id,
                agent: Agent::default(),
            })),
            Err(joining) if joining.is_empty() => bail!(
                "OpenClaw did not say which session is calling: none of its Gateway's sessions is calling voice_connect"
            ),
            Err(joining) => bail!(
                "OpenClaw did not say which session is calling: {} sessions of its Gateway are calling voice_connect at the same moment. None joined; call voice_connect again",
                joining.len()
            ),
        }
    }

    fn send<'a>(
        &'a self,
        conversation: &'a Conversation,
        message: &'a Value,
    ) -> BoxFuture<'a, Sent> {
        Box::pin(async move {
            let (Ok(text), Some(id)) = (envelope(message), message["message_id"].as_str()) else {
                return Sent::Refused(Limit::Failed("the message has no text or id".into()));
            };
            // The same message id is the same message, whatever its redelivery.
            let params = json!({"sessionKey":conversation.id,"message":text,"queueMode":"steer",
                "idempotencyKey":format!("sidevoice:{}:{id}", conversation.id)});
            match self
                .gateway(move |link| link.call("chat.send", params))
                .await
            {
                Ok(_) => Sent::Accepted,
                Err(limit) => Sent::Refused(limit),
            }
        })
    }

    fn state<'a>(&'a self, conversation: &'a Conversation) -> BoxFuture<'a, State> {
        Box::pin(async move {
            let key = conversation.id.clone();
            match self
                .gateway(move |link| link.call("sessions.describe", json!({"key":key})))
                .await
            {
                Ok(described) => {
                    let session = &described["session"];
                    State {
                        status: if session["hasActiveRun"] == true {
                            Status::Working
                        } else {
                            Status::Idle
                        },
                        model: session["model"].as_str().map(|name| Model {
                            name: name.to_owned(),
                            effort: None,
                            thinking: None,
                        }),
                        inbound: Inbound::Open,
                    }
                }
                Err(limit) => State::unknown(Inbound::Blocked(limit)),
            }
        })
    }

    fn received<'a>(
        &'a self,
        conversation: &'a Conversation,
        ids: &'a [String],
    ) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move {
            let key = conversation.id.clone();
            let Ok(history) = self
                .gateway(move |link| {
                    link.call("chat.history", json!({"sessionKey":key,"limit":50}))
                })
                .await
            else {
                return Vec::new();
            };
            let text = history["messages"].to_string();
            ids.iter()
                .filter(|id| text.contains(&format!("message_id={id} ")))
                .cloned()
                .collect()
        })
    }
}

/// Whether a session's last assistant message calls `voice_connect` and it has no result yet (the other tools called
/// beside it may already have theirs).
fn is_joining(history: &Value) -> bool {
    let messages = history["messages"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let Some(last) = messages
        .iter()
        .rposition(|message| message["role"] == "assistant")
    else {
        return false;
    };
    messages[last]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| {
            block["type"] == "toolCall"
                && block["name"].as_str().is_some_and(|name| name == JOIN_TOOL)
        })
        .any(|call| {
            !messages[last..].iter().any(|message| {
                message["role"] == "toolResult" && message["toolCallId"] == call["id"]
            })
        })
}

/// One request to the Gateway at `port`, for the round-trip suite (tests/roundtrip): not the connector's API.
#[cfg(feature = "test-support")]
pub fn request(port: u16, token: &str, method: &str, params: Value) -> Result<Value> {
    Link::open(port, Some(("token", token)))?.call(method, params)
}

/// A connection to the Gateway, as a local operator (`client.mode` `backend` needs no device pairing on loopback).
struct Link {
    socket: WebSocket<TcpStream>,
    requests: u64,
}

impl Link {
    /// The Gateway of this profile's OpenClaw: its port and token or password are in `openclaw.json`.
    fn to_gateway(profile: &Profile) -> Result<Self> {
        let file = profile.agent_home(STATE_DIR.var).join("openclaw.json");
        let config: Value = serde_json::from_str(&read_profile_file(&file, 1 << 20)?)
            .context("openclaw.json is not plain JSON")?;
        let port = match &config["gateway"]["port"] {
            Value::Null => DEFAULT_PORT,
            port => port
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .context("gateway.port")?,
        };
        // The Gateway checks the secret its `auth.mode` names: the password in password mode, the token otherwise.
        let (kind, secret) = match config["gateway"]["auth"]["mode"].as_str() {
            Some("password") => ("password", &config["gateway"]["auth"]["password"]),
            _ => ("token", &config["gateway"]["auth"]["token"]),
        };
        let auth = match secret {
            Value::Null => None,
            Value::String(secret) => Some((kind, secret.as_str())),
            _ => bail!("the Gateway's {kind} is not written in openclaw.json"),
        };
        Self::open(port, auth)
    }

    /// Connects to the Gateway at `127.0.0.1:port` and signs in with `auth`, a `token` or a `password`.
    fn open(port: u16, auth: Option<(&str, &str)>) -> Result<Self> {
        let stream =
            TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), LIMIT)?;
        stream.set_read_timeout(Some(LIMIT))?;
        stream.set_write_timeout(Some(LIMIT))?;
        let (socket, _) = tungstenite::client(format!("ws://127.0.0.1:{port}"), stream)?;
        let mut link = Self {
            socket,
            requests: 0,
        };
        link.frame()?; // the Gateway's challenge, which a local token needs not answer
        let mut params = json!({"minProtocol":4,"maxProtocol":4,"role":"operator","scopes":["operator.read","operator.write"],
            "caps":[],"commands":[],"permissions":{},"userAgent":"sidevoice-connector",
            "client":{"id":"gateway-client","version":env!("CARGO_PKG_VERSION"),"platform":std::env::consts::OS,"mode":"backend"}});
        if let Some((kind, secret)) = auth {
            params["auth"] = json!({ kind: secret });
        }
        link.call("connect", params)?;
        Ok(link)
    }

    fn frame(&mut self) -> Result<Value> {
        loop {
            match self.socket.read()? {
                Message::Text(text) => return Ok(serde_json::from_str(text.as_str())?),
                Message::Close(_) => bail!("the connection was closed"),
                _ => {}
            }
        }
    }

    /// One request and its answer's payload; events the Gateway sends meanwhile are not ours. A refusal names its code
    /// only: its message may quote what was sent.
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.requests += 1;
        let id = format!("r{}", self.requests);
        self.socket.send(Message::text(
            json!({"type":"req","id":id,"method":method,"params":params}).to_string(),
        ))?;
        loop {
            let frame = self.frame()?;
            if frame["type"] == "res" && frame["id"] == id.as_str() {
                if frame["ok"] == true {
                    return Ok(frame["payload"].clone());
                }
                bail!(
                    "{method} was refused ({})",
                    frame["error"]["code"].as_str().unwrap_or("no code")
                );
            }
        }
    }
}

// ---- Registration ----

/// The entry is edited in `openclaw.json`, not through `openclaw mcp`: that CLI takes several seconds to start, longer
/// than the connector lets an agent's CLI run.
fn config_file(profile: &Profile) -> PathBuf {
    profile.agent_home(STATE_DIR.var).join("openclaw.json")
}

/// The configuration, `None` when there is none; an error when it cannot be read as a JSON object (OpenClaw also
/// accepts JSON5, which this does not edit).
fn read_config(profile: &Profile) -> Result<Option<Value>> {
    profile.validate_for_agent(profile.agent_home(STATE_DIR.var))?;
    let file = config_file(profile);
    match std::fs::symlink_metadata(&file) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let config: Value = serde_json::from_str(&read_profile_file(&file, 1 << 20)?)?;
    if !config.is_object() {
        bail!("openclaw.json is not an object");
    }
    Ok(Some(config))
}

fn write_config(profile: &Profile, config: &Value) -> Result<()> {
    let file = config_file(profile);
    let dir = file.parent().context("state directory")?;
    if !dir.exists() {
        Files::ensure_private_dir(dir)?;
    }
    Files::check_user_directory(dir)?;
    let mut bytes = serde_json::to_vec_pretty(config)?;
    bytes.push(b'\n');
    Files::replace(&file.canonicalize().unwrap_or(file), &bytes)?;
    Ok(())
}

/// The entry for this installation.
fn entry(host: &dyn AgentHost) -> Value {
    json!({"command":host.command(),"args":host.args(),"env":host.mcp_env()})
}

/// What the configuration says of Sidevoice's entry, with the configuration it was read from.
fn registration_state(host: &dyn AgentHost) -> Result<(Entry, Value)> {
    let config = read_config(host.profile())?.unwrap_or_else(|| json!({}));
    let Some(current) = config.pointer("/mcp/servers/sidevoice") else {
        return Ok((Entry::bare("not-connected"), config));
    };
    let args: Option<Vec<String>> = current["args"].as_array().map_or(Some(Vec::new()), |args| {
        args.iter()
            .map(|arg| arg.as_str().map(str::to_owned))
            .collect()
    });
    let (Some(command), Some(args)) = (current["command"].as_str(), args) else {
        return Ok((Entry::bare("invalid"), config));
    };
    let env: BTreeMap<String, String> = current["env"]
        .as_object()
        .map(|env| {
            env.iter()
                .map(|(key, value)| (key.clone(), value.as_str().unwrap_or("").to_owned()))
                .collect()
        })
        .unwrap_or_default();
    let state = if !host.owns(command, &args) {
        "foreign"
    } else if current["disabled"] != true
        && current["enabled"] != false
        && command == host.command()
        && args == host.args()
        && env == host.mcp_env()
    {
        "connected"
    } else {
        "outdated"
    };
    let launch = Launch {
        command: command.to_owned(),
        args,
        env,
        cwd: None,
    };
    Ok((Entry::with(state, launch), config))
}

fn change(host: &dyn AgentHost, add: bool) -> Result<(), AgentError> {
    let invalid = |_| AgentError::Key("agents.invalid");
    let (state, mut config) = registration_state(host).map_err(invalid)?;
    match (state.registration.as_str(), add) {
        ("connected", true) | ("not-connected", false) => return Ok(()),
        ("foreign", _) => return Err(AgentError::Key("agents.foreign")),
        ("invalid", _) => return Err(AgentError::Key("agents.invalid")),
        _ => {}
    }
    let object = config
        .as_object_mut()
        .ok_or(AgentError::Key("agents.invalid"))?;
    let servers = object
        .entry("mcp")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .and_then(|mcp| {
            mcp.entry("servers")
                .or_insert_with(|| json!({}))
                .as_object_mut()
        })
        .ok_or(AgentError::Key("agents.invalid"))?;
    if add {
        servers.insert(SERVER.into(), entry(host));
    } else {
        servers.remove(SERVER);
    }
    write_config(host.profile(), &config).map_err(invalid)
}

impl Registration for OpenClaw {
    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            change(host, true)
        })
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            change(host, false)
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
                installed: installed(host.profile(), program.as_deref(), &[]),
                registered: Registered::from_name(&entry.registration),
                automatic: true,
                warnings: Vec::new(),
                launch: entry.launch,
                program,
            })
        })
    }

    fn manual(&self, host: &dyn AgentHost, _: Registered) -> Manual {
        let snippet =
            serde_json::to_string_pretty(&json!({"mcp":{"servers":{SERVER:entry(host)}}}));
        Manual::by_file(
            &config_file(host.profile()).to_string_lossy(),
            snippet.unwrap_or_default(),
            "mcp.servers",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_of<'a>(
        client: &'a Value,
        none: &'a (dyn Fn(&str) -> Option<String> + Sync),
    ) -> CallContext<'a> {
        CallContext {
            env: none,
            meta: &Value::Null,
            client,
            client_capabilities: &Value::Null,
            tool: Some("voice_connect"),
        }
    }

    #[test]
    fn only_openclaws_own_mcp_client_is_its_call() {
        let scratch = crate::test_support::temp_dir("openclaw");
        let sessions = Sessions::new(Profile::for_test(
            scratch.path(),
            &super::super::Registry::homes(),
        ));
        let none = |_: &str| None;
        for name in ["opencode", "claude-code", "pi"] {
            let client = json!({"name":name});
            assert!(sessions
                .identify(&call_of(&client, &none))
                .unwrap()
                .is_none());
        }
        // OpenClaw's, with no Gateway to ask: an error that says what OpenClaw needs, not another agent's call.
        let client = json!({"name":CLIENT});
        let error = sessions.identify(&call_of(&client, &none)).unwrap_err();
        assert!(
            format!("{error:#}").contains("through its Gateway"),
            "{error:#}"
        );
        // Outside a call of voice_connect (initialize, another tool) nothing is asked of the Gateway: no session is
        // taken for the caller, whatever else is calling a Sidevoice tool.
        for tool in [None, Some("voice_say"), Some("get_messages")] {
            let mut context = call_of(&client, &none);
            context.tool = tool;
            assert!(sessions.identify(&context).unwrap().is_none());
        }
    }

    #[test]
    fn a_session_is_joining_while_a_sidevoice_call_of_its_last_message_has_no_result() {
        let call =
            |name: &str, id: &str| json!({"type":"toolCall","id":id,"name":name,"arguments":{}});
        let said = |blocks: Vec<Value>| json!({"role":"assistant","content":blocks});
        let result = |id: &str| json!({"role":"toolResult","toolCallId":id});
        let history = |messages: Vec<Value>| json!({"messages":messages});
        let join = call("sidevoice__voice_connect", "a");
        assert!(is_joining(&history(vec![
            json!({"role":"user"}),
            said(vec![join.clone()])
        ])));
        // Another session's pending get_messages or voice_say is not a join.
        for tool in ["sidevoice__voice_say", "sidevoice__get_messages"] {
            assert!(!is_joining(&history(vec![said(vec![call(tool, "a")])])));
        }
        // Another tool beside it answered first: the join call is still waiting.
        assert!(is_joining(&history(vec![
            said(vec![call("other__tool", "b"), join.clone()]),
            result("b")
        ])));
        assert!(!is_joining(&history(vec![
            said(vec![join.clone()]),
            result("a")
        ])));
        assert!(!is_joining(&history(vec![said(vec![call(
            "other__voice_say",
            "a"
        )])])));
        assert!(!is_joining(&history(vec![
            json!({"role":"assistant","content":"text"})
        ])));
        assert!(!is_joining(&json!({})));
    }

    /// Reads `config` as `openclaw.json` in the state directory of a profile whose environment is `vars` (the home
    /// directory is always set), puts a fake Gateway at the port the config names, and returns the `auth` that
    /// `Link::to_gateway` sent in its connect frame, or the error it met.
    fn auth_sent(config: &Value, state_dir: Option<&str>) -> Result<Value> {
        let scratch = crate::test_support::temp_dir("openclaw-config");
        let root = scratch.path().canonicalize().unwrap();
        let state = root.join(state_dir.unwrap_or("home/.openclaw"));
        std::fs::create_dir_all(&state).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut config = config.clone();
        if config["gateway"]["port"] == "listener" {
            config["gateway"]["port"] = listener.local_addr().unwrap().port().into();
        }
        std::fs::write(state.join("openclaw.json"), config.to_string()).unwrap();
        let profile = Profile::from_vars(
            |key| match key {
                "HOME" | "USERPROFILE" => Some(root.join("home").into()),
                "SIDEVOICE_DATA_DIR" => Some(root.join("data").into()),
                "OPENCLAW_STATE_DIR" => state_dir.map(|_| state.clone().into()),
                _ => None,
            },
            &[STATE_DIR],
        )
        .unwrap();
        let gateway = std::thread::spawn(move || {
            let (stream, _) = listener.accept().ok()?;
            let mut socket = tungstenite::accept(stream).ok()?;
            socket.send(Message::text(r#"{"type":"event"}"#)).ok()?;
            let frame: Value = serde_json::from_str(socket.read().ok()?.to_text().ok()?).ok()?;
            let reply = json!({"type":"res","id":frame["id"],"ok":true,"payload":{}});
            socket.send(Message::text(reply.to_string())).ok()?;
            Some(frame["params"]["auth"].clone())
        });
        let linked = Link::to_gateway(&profile);
        if linked.is_err() {
            // Nothing was sent: free the fake Gateway, which waits for a client.
            drop(TcpStream::connect(address));
        }
        let sent = gateway.join().unwrap();
        linked.map(|_| sent.unwrap())
    }

    #[test]
    fn each_gateway_auth_configuration_sends_what_the_gateway_checks() {
        let auth = |auth: Value| json!({"gateway":{"port":"listener","auth":auth}});
        for (config, expected) in [
            (auth(json!({"token":"t"})), json!({"token":"t"})),
            (
                auth(json!({"mode":"token","token":"t"})),
                json!({"token":"t"}),
            ),
            (
                auth(json!({"mode":"password","password":"p"})),
                json!({"password":"p"}),
            ),
            // The Gateway checks only the secret its mode names.
            (
                auth(json!({"mode":"password","token":"t","password":"p"})),
                json!({"password":"p"}),
            ),
            (
                auth(json!({"mode":"token","token":"t","password":"p"})),
                json!({"token":"t"}),
            ),
            // No auth configured: nothing is sent.
            (json!({"gateway":{"port":"listener"}}), Value::Null),
            (auth(json!({"mode":"none"})), Value::Null),
        ] {
            assert_eq!(auth_sent(&config, None).unwrap(), expected, "{config}");
        }
    }

    #[test]
    fn openclaw_json_is_read_from_the_default_home_or_the_state_dir_variable() {
        let config = json!({"gateway":{"port":"listener","auth":{"token":"t"}}});
        for state_dir in [None, Some("elsewhere")] {
            let sent = auth_sent(&config, state_dir).unwrap();
            assert_eq!(sent, json!({"token":"t"}), "{state_dir:?}");
        }
    }

    #[test]
    fn a_secret_the_config_does_not_hold_as_plain_text_is_refused_at_once() {
        let reference = json!({"source":"env","provider":"default","id":"OPENCLAW_GATEWAY_TOKEN"});
        for (auth, says) in [
            (json!({"token":reference}), "token is not written"),
            (
                json!({"mode":"password","password":reference}),
                "password is not written",
            ),
            (json!({"token":7}), "token is not written"),
        ] {
            let config = json!({"gateway":{"port":1,"auth":auth}});
            let error = format!("{:#}", auth_sent(&config, None).unwrap_err());
            assert!(error.contains(says), "{error}");
        }
        let config = json!({"gateway":{"port":"x"}});
        let error = format!("{:#}", auth_sent(&config, None).unwrap_err());
        assert!(error.contains("gateway.port"), "{error}");
    }
}
