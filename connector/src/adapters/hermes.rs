//! Hermes Agent (Nous Research) as a harness. Every form of Hermes (the classic CLI, the TUI, the desktop app, the web
//! app) is a thin client of one gateway daemon that owns the conversations, and a conversation is a Hermes session.
//!
//! The way in is the gateway's own authenticated API: its control socket (`$HERMES_HOME/gateway.sock`, a named pipe on
//! Windows) gives a single-use ticket, and the ticket opens the JSON-RPC WebSocket (`/api/ws`) on loopback. A message
//! is `prompt.submit`; when the session is busy that only queues it for the next turn, so it is then handed to the
//! running turn with `prompt.steer_queued` (Hermes shows it to the model after the tool call in flight), and stays
//! queued when Hermes cannot steer yet. State is `session.list`.
//!
//! Hermes names no session to the MCP server it starts (one server serves every session of the daemon), so the
//! session is the one whose `voice_connect` call is in flight: the gateway's `tool.start` event, which is only seen by
//! a client attached before the call, is also recorded in Hermes's `state.db`, read here after it. The same database
//! tells which messages the session has, since the API's own history shows a turn only when it ends.
//!
//! Registration is the `sidevoice` entry under `mcp_servers` in `config.yaml`, written as one line of flow mapping so a
//! comment-keeping text edit finds and replaces it (`hermes mcp add` asks questions).

use super::envelope;
use super::harness::{
    Agent, CallContext, Conversation, Harness, Inbound, Limit, Model, Sent, State, Status,
};
use super::markers::{Marker, Root};
use super::registration::{
    installed, no_fallbacks, read_profile_file, AgentError, AgentHost, Launch, Manual, Programs,
    Registered, Registration, RegistrationState,
};
use super::transcript::voice_headers;
use crate::log_safe::IdHash;
use crate::platform::foreign::{Foreign, Foreigners};
use crate::platform::fs::{Files, Fs};
use crate::profile::{AgentHome, HomeDefault, Profile};
use anyhow::{bail, Context, Result};
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

/// The MCP client name Hermes announces, and the name of Sidevoice's entry (it names the tools `mcp__<name>__<tool>`).
const CLIENT: &str = "hermes-agent";
const SERVER: &str = "sidevoice";
const JOIN_TOOL: &str = "mcp__sidevoice__voice_connect";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Hermes's home: its configuration, its database and the gateway's socket. Hermes passes it to the MCP servers it
/// starts, and on Windows keeps it elsewhere (`%LOCALAPPDATA%\hermes`): there the person's environment must name it.
pub const HOME: AgentHome = AgentHome {
    var: "HERMES_HOME",
    default: HomeDefault::Home(".hermes"),
    always_passed: false,
    config: true,
    check_parent: false,
};

pub(crate) const PROGRAMS: Programs = Programs {
    names: &["hermes"],
    fallbacks: no_fallbacks,
    npm: None,
};

const MARKERS: &[Marker] = &[
    Marker {
        os: "linux",
        kind: "home_dir",
        root: Root::Home,
        path: ".hermes",
    },
    Marker {
        os: "macos",
        kind: "home_dir",
        root: Root::Home,
        path: ".hermes",
    },
    Marker {
        os: "windows",
        kind: "home_dir",
        root: Root::LocalAppData,
        path: "hermes",
    },
];

/// Whether an MCP client is Hermes. One server of Hermes serves all the sessions of its daemon.
pub fn is_client(client: &Value) -> bool {
    client.get("name").and_then(Value::as_str) == Some(CLIENT)
}

/// Hermes, as Sidevoice is installed in it (its [`Registration`]).
pub struct Hermes;

/// Hermes's sessions, as the connector reaches them.
pub struct Sessions {
    profile: Profile,
}

impl Sessions {
    pub fn new(profile: Profile) -> Self {
        Self { profile }
    }

    fn home(&self, conversation: &Conversation) -> PathBuf {
        (conversation.agent.home.clone())
            .unwrap_or_else(|| self.profile.agent_home(HOME.var).to_owned())
    }
}

// ---- The gateway ----

/// A client of the gateway's JSON-RPC API.
pub struct Gateway {
    socket: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    id: u64,
}

impl Gateway {
    /// Connects to the gateway of the Hermes home `home`: control socket, ticket, WebSocket.
    pub async fn connect(home: &Path) -> Result<Self> {
        tokio::time::timeout(TIMEOUT, async {
            let route = control_route(home);
            let resolved = control(
                &route,
                "resolve-profile",
                json!({"home":home.to_string_lossy()}),
            )
            .await?;
            let endpoint = &resolved["endpoint"];
            if resolved["attachable"] != true {
                bail!("the Hermes gateway is not ready");
            }
            let text = |key: &str| endpoint[key].as_str().context("the Hermes gateway's endpoint");
            let ticket = control(
                &route,
                "session-ticket",
                json!({"profile_id":text("profile_id")?,"instance_id":text("instance_id")?,"purpose":"interactive"}),
            )
            .await?;
            let mut request = text("ws_url")?.into_client_request()?;
            request.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                format!(
                    "{}, {}{}",
                    text("ws_protocol")?,
                    text("ticket_protocol_prefix")?,
                    ticket["ticket"].as_str().context("the Hermes gateway's ticket")?
                )
                .parse()?,
            );
            let (socket, _) = tokio_tungstenite::connect_async(request).await?;
            Ok(Self { socket, id: 0 })
        })
        .await
        .context("the Hermes gateway did not answer")?
    }

    /// One request and its answer; the events and requests the gateway sends meanwhile are not ours. Only the error's
    /// code is kept: its text may quote the message.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        let frame = json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params});
        tokio::time::timeout(TIMEOUT, async {
            self.socket.send(Message::text(frame.to_string())).await?;
            while let Some(message) = self.socket.next().await {
                let Message::Text(text) = message? else {
                    continue;
                };
                let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                if frame.get("id") != Some(&json!(self.id)) || frame.get("method").is_some() {
                    continue;
                }
                if let Some(error) = frame.get("error") {
                    bail!("Hermes refused {method} (code {})", error["code"]);
                }
                return Ok(frame["result"].clone());
            }
            bail!("the Hermes gateway closed the connection")
        })
        .await
        .context("the Hermes gateway did not answer")?
    }

    /// The live sessions: `{session_id, running, model, ...}`.
    pub async fn sessions(&mut self) -> Result<Vec<Value>> {
        let list = self.call("session.list", json!({})).await?;
        Ok(list["sessions"].as_array().cloned().unwrap_or_default())
    }
}

/// Where the gateway's control endpoint is: `gateway.sock`, or the file `gateway.sock.path` names when the socket's
/// own path was too long for a socket; on Windows the pipe named by the home.
fn control_route(home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use sha2::{Digest, Sha256};
        let home = dunce::canonicalize(home).unwrap_or_else(|_| home.to_owned());
        let hash = hex::encode(Sha256::digest(home.to_string_lossy().to_lowercase()));
        PathBuf::from(format!(r"\\.\pipe\hermes-gateway-{}", &hash[..16]))
    }
    #[cfg(not(windows))]
    {
        let direct = home.join("gateway.sock");
        match std::fs::read_to_string(home.join("gateway.sock.path")) {
            Ok(pointer) if !direct.exists() => PathBuf::from(pointer.trim()),
            _ => direct,
        }
    }
}

/// One request to the control endpoint, which answers one line and closes.
async fn control(route: &Path, verb: &str, params: Value) -> Result<Value> {
    let mut stream = Foreigners::connect(route).await?;
    let line = json!({"protocol":1,"id":1,"verb":verb,"params":params});
    stream.write_all(format!("{line}\n").as_bytes()).await?;
    let mut reply = Vec::new();
    (&mut stream).take(1 << 20).read_to_end(&mut reply).await?;
    let reply: Value = serde_json::from_slice(&reply)?;
    if reply["ok"] != true {
        bail!("the Hermes gateway refused {verb}");
    }
    Ok(reply["result"].clone())
}

// ---- Hermes's database ----

/// Hermes's database, opened to read: it keeps it live in WAL mode.
fn database(home: &Path) -> Result<rusqlite::Connection> {
    let connection = rusqlite::Connection::open_with_flags(
        home.join("state.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    connection.busy_timeout(Duration::from_millis(500))?;
    Ok(connection)
}

/// The session whose `voice_connect` call is in flight: an assistant row of the last thousand holds the call, and no
/// tool row answers it.
fn calling(home: &Path) -> Result<String> {
    let mut sessions: Vec<String> = database(home)?
        .prepare(
            "SELECT DISTINCT m.session_id FROM messages m, json_each(m.tool_calls) c
             WHERE m.role = 'assistant' AND json_valid(m.tool_calls)
               AND m.id > (SELECT max(id) - 1000 FROM messages)
               AND json_extract(c.value, '$.function.name') = ?1
               AND NOT EXISTS (SELECT 1 FROM messages t WHERE t.session_id = m.session_id
                               AND t.role = 'tool' AND t.tool_call_id = json_extract(c.value, '$.id'))",
        )?
        .query_map([JOIN_TOOL], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    match (sessions.pop(), sessions.is_empty()) {
        (Some(session), true) => Ok(session),
        (None, _) => bail!("Hermes has not recorded which session is joining"),
        _ => bail!("several Hermes sessions are joining at once: try again"),
    }
}

/// Which of `ids` the session has: user rows carry the envelopes as they were sent.
fn seen(home: &Path, session: &str, ids: &[String]) -> Result<Vec<String>> {
    let database = database(home)?;
    let mut rows = database.prepare(
        "SELECT content FROM messages WHERE session_id = ?1 AND role = 'user' AND instr(content, '[sidevoice ') > 0",
    )?;
    let texts: Vec<String> = rows
        .query_map([session], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let headers: Vec<Value> = texts.iter().flat_map(|text| voice_headers(text)).collect();
    Ok(ids
        .iter()
        .filter(|id| headers.iter().any(|header| header["message_id"] == **id))
        .cloned()
        .collect())
}

// ---- The harness ----

impl Harness for Sessions {
    fn id(&self) -> &'static str {
        "hermes"
    }

    fn registration(&self) -> &dyn Registration {
        &Hermes
    }

    fn identify(&self, call: &CallContext) -> Result<Option<Conversation>> {
        if !is_client(call.client) {
            return Ok(None);
        }
        let home = PathBuf::from(
            call.var(HOME.var)
                .context("Hermes did not say where its home is")?,
        );
        Ok(Some(Conversation {
            harness: self.id().into(),
            id: calling(&home)?,
            agent: Agent {
                pid: None,
                home: Some(home),
            },
        }))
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
            let mut gateway = match Gateway::connect(&self.home(conversation)).await {
                Ok(gateway) => gateway,
                Err(error) => return Sent::Refused(Limit::Unreachable(format!("{error:#}"))),
            };
            let session = &conversation.id;
            let busy = match gateway.sessions().await {
                Ok(sessions) => sessions
                    .iter()
                    .any(|row| row["session_id"] == *session && row["running"] == true),
                Err(error) => return Sent::Refused(Limit::Failed(error.to_string())),
            };
            if let Err(error) = gateway
                .call("session.resume", json!({"session_id":session}))
                .await
            {
                return Sent::Refused(Limit::Failed(error.to_string()));
            }
            // The message id names the submission, so a message sent twice is one message.
            let receipt = gateway
                .call(
                    "prompt.submit",
                    json!({"session_id":session,"submission_id":id,"text":text}),
                )
                .await;
            let admission = match receipt {
                Ok(receipt) => receipt["admission_id"].clone(),
                Err(error) => return Sent::Refused(Limit::Failed(error.to_string())),
            };
            let route = if !busy {
                "started"
            } else if gateway
                .call(
                    "prompt.steer_queued",
                    json!({"session_id":session,"admission_id":admission}),
                )
                .await
                .is_ok()
            {
                "steered"
            } else {
                "queued"
            };
            tracing::info!(route, conversation = %IdHash(session), "the message was handed to the Hermes session");
            Sent::Accepted
        })
    }

    fn state<'a>(&'a self, conversation: &'a Conversation) -> BoxFuture<'a, State> {
        Box::pin(async move {
            let listed = async {
                Gateway::connect(&self.home(conversation))
                    .await?
                    .sessions()
                    .await
            };
            let row = match listed.await {
                Ok(sessions) => sessions
                    .into_iter()
                    .find(|row| row["session_id"] == conversation.id.as_str()),
                Err(error) => {
                    return State::unknown(Inbound::Blocked(Limit::Unreachable(format!(
                        "{error:#}"
                    ))))
                }
            };
            let Some(row) = row else {
                return State::unknown(Inbound::Blocked(Limit::Unreachable(
                    "this Hermes session is not open: open it in Hermes again".into(),
                )));
            };
            State {
                status: if row["running"] == true {
                    Status::Working
                } else {
                    Status::Idle
                },
                model: Model::from_engine(&json!({"model":row["model"]})),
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
            let (home, session, ids) = (
                self.home(conversation),
                conversation.id.clone(),
                ids.to_vec(),
            );
            tokio::task::spawn_blocking(move || seen(&home, &session, &ids))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        })
    }
}

// ---- Registration ----

const KEY: &str = "mcp_servers:";

/// Where Sidevoice's entry is in `config.yaml`: the line of `mcp_servers:`, the indentation of its entries, and the
/// line of ours with what follows its name.
struct Placed<'a> {
    header: usize,
    indent: &'a str,
    entry: Option<(usize, &'a str)>,
}

/// `Ok(None)` when the file has no `mcp_servers`; an error for a shape that is not edited as text.
fn place(text: &str) -> Result<Option<Placed<'_>>> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(header) = lines.iter().position(|line| line.starts_with(KEY)) else {
        return Ok(None);
    };
    let rest = lines[header][KEY.len()..].trim();
    if !(rest.is_empty() || rest.starts_with('#') || rest == "{}") {
        bail!("`mcp_servers` is not a block");
    }
    let (mut indent, mut entry) = ("  ", None);
    let mut first = true;
    for (at, line) in lines.iter().enumerate().skip(header + 1) {
        let body = line.trim_start();
        if body.is_empty() || body.starts_with('#') {
            continue;
        }
        if body.len() == line.len() {
            break;
        }
        let this = &line[..line.len() - body.len()];
        if std::mem::take(&mut first) {
            indent = this;
        }
        if this == indent {
            if let Some(rest) = body
                .strip_prefix(SERVER)
                .and_then(|rest| rest.strip_prefix(':'))
            {
                entry = Some((at, rest));
            }
        }
    }
    Ok(Some(Placed {
        header,
        indent,
        entry,
    }))
}

/// Sidevoice's entry as the one line it is written in: a flow mapping, which is also JSON.
fn entry_text(host: &dyn AgentHost) -> String {
    json!({"command":host.command(),"args":host.args(),"env":host.mcp_env()}).to_string()
}

/// `text` with Sidevoice's entry set to `entry`, or removed when there is none.
fn edited(text: &str, entry: Option<&str>) -> Result<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    match (place(text)?, entry) {
        (None, Some(entry)) => lines.extend([KEY.into(), format!("  {SERVER}: {entry}")]),
        (None, None) => {}
        (Some(placed), entry) => match (placed.entry, entry) {
            (Some((at, _)), Some(entry)) => {
                lines[at] = format!("{}{SERVER}: {entry}", placed.indent)
            }
            (Some((at, _)), None) => {
                lines.remove(at);
            }
            (None, Some(entry)) => {
                let line = format!("{}{SERVER}: {entry}", placed.indent);
                if lines[placed.header].trim_end().ends_with("{}") {
                    lines[placed.header] = KEY.into();
                }
                lines.insert(placed.header + 1, line);
            }
            (None, None) => {}
        },
    }
    Ok(lines.join("\n") + "\n")
}

fn config_file(profile: &Profile) -> PathBuf {
    profile.agent_home(HOME.var).join("config.yaml")
}

/// The text of `config.yaml` (empty when there is none) and the file to write: a link is followed.
fn read_config(profile: &Profile) -> Result<(String, PathBuf)> {
    let file = config_file(profile);
    match std::fs::symlink_metadata(&file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((String::new(), file)),
        Err(error) => Err(error.into()),
        Ok(_) => Ok((read_profile_file(&file, 1 << 20)?, file.canonicalize()?)),
    }
}

/// What the file says of Sidevoice's entry, and how Hermes starts it.
fn registered(host: &dyn AgentHost, text: &str) -> (Registered, Option<Launch>) {
    let Ok(placed) = place(text) else {
        return (Registered::Invalid, None);
    };
    let Some((_, rest)) = placed.and_then(|placed| placed.entry) else {
        return (Registered::Absent, None);
    };
    let strings = |value: &Value| {
        value
            .as_array()?
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
    };
    let entry: Value = serde_json::from_str(rest.trim()).unwrap_or(Value::Null);
    let (Some(command), Some(args)) = (entry["command"].as_str(), strings(&entry["args"])) else {
        return (Registered::Foreign, None);
    };
    if !host.owns(command, &args) {
        return (Registered::Foreign, None);
    }
    let env: BTreeMap<String, String> = entry["env"]
        .as_object()
        .map(|env| {
            env.iter()
                .map(|(key, value)| (key.clone(), value.as_str().unwrap_or("").to_owned()))
                .collect()
        })
        .unwrap_or_default();
    let current = entry["enabled"] != false
        && command == host.command()
        && args == host.args()
        && env == host.mcp_env();
    let launch = Launch {
        command: command.to_owned(),
        args,
        env,
        cwd: None,
    };
    (
        if current {
            Registered::Registered
        } else {
            Registered::Outdated
        },
        Some(launch),
    )
}

/// Sets (`connect`) or removes Sidevoice's entry, never touching one that is not Sidevoice's.
fn write_entry(host: &dyn AgentHost, connect: bool) -> Result<(), AgentError> {
    let invalid = |_| AgentError::Key("agents.invalid");
    let profile = host.profile();
    let home = profile.agent_home(HOME.var);
    profile.validate_for_agent(home).map_err(invalid)?;
    let (text, file) = read_config(profile).map_err(invalid)?;
    match registered(host, &text).0 {
        Registered::Foreign => return Err(AgentError::Key("agents.foreign")),
        Registered::Invalid => return Err(AgentError::Key("agents.invalid")),
        _ => {}
    }
    let text = edited(&text, connect.then(|| entry_text(host)).as_deref()).map_err(invalid)?;
    Files::ensure_private_dir(home).map_err(|_| AgentError::Key("agents.invalid"))?;
    Files::replace(&file, text.as_bytes()).map_err(|_| AgentError::Key("agents.invalid"))
}

impl Registration for Hermes {
    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            write_entry(host, true)
        })
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            write_entry(host, false)
        })
    }

    fn state<'a>(
        &'a self,
        host: &'a dyn AgentHost,
    ) -> BoxFuture<'a, Result<RegistrationState, AgentError>> {
        Box::pin(async move {
            let program = host.find_program(&PROGRAMS);
            let (registered, launch) = match read_config(host.profile()) {
                Ok((text, _)) => registered(host, &text),
                Err(_) => (Registered::Invalid, None),
            };
            Ok(RegistrationState {
                installed: installed(host.profile(), program.as_deref(), MARKERS),
                registered,
                automatic: true,
                warnings: Vec::new(),
                launch,
                program,
            })
        })
    }

    fn manual(&self, host: &dyn AgentHost, _: Registered) -> Manual {
        Manual::by_file(
            &config_file(host.profile()).to_string_lossy(),
            format!("{KEY}\n  {SERVER}: {}", entry_text(host)),
            "mcp_servers",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: &str = r#"{"command":"/bin/sv","args":["mcp"],"env":{}}"#;

    #[test]
    fn the_entry_is_set_replaced_and_removed_as_a_line_keeping_the_rest() {
        let config =
            "model: x # kept\nmcp_servers:\n    other: {\"command\": \"o\"}\n  # note\ntools: {}\n";
        let added = edited(config, Some(ENTRY)).unwrap();
        assert_eq!(
            added,
            format!("model: x # kept\nmcp_servers:\n    sidevoice: {ENTRY}\n    other: {{\"command\": \"o\"}}\n  # note\ntools: {{}}\n")
        );
        assert_eq!(
            place(&added).unwrap().unwrap().entry.map(|(at, _)| at),
            Some(2)
        );
        let changed = edited(&added, Some(r#"{"command":"/n","args":[],"env":{}}"#)).unwrap();
        assert!(changed.contains("sidevoice: {\"command\":\"/n\"") && !changed.contains("/bin/sv"));
        assert_eq!(edited(&added, None).unwrap(), config);
        assert_eq!(edited("", None).unwrap(), "\n");
        assert_eq!(
            edited("a: 1\n", Some(ENTRY)).unwrap(),
            format!("a: 1\nmcp_servers:\n  sidevoice: {ENTRY}\n")
        );
        assert_eq!(
            edited("mcp_servers: {}\nb: 2\n", Some(ENTRY)).unwrap(),
            format!("mcp_servers:\n  sidevoice: {ENTRY}\nb: 2\n")
        );
        assert!(edited("mcp_servers: [a]\n", Some(ENTRY)).is_err());
    }

    /// A session's `voice_connect` call is in flight while an assistant row holds it and no tool row answers it.
    #[test]
    fn the_session_joining_is_the_one_with_an_unanswered_join_call() {
        let dir = crate::test_support::temp_dir("hermes-db");
        let db = rusqlite::Connection::open(dir.path().join("state.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, tool_call_id TEXT, tool_calls TEXT);",
        )
        .unwrap();
        let call = |id: &str| json!([{"id":id,"function":{"name":JOIN_TOOL}}]).to_string();
        let row = |session: &str, role: &str, content: &str, id: &str, calls: &str| {
            db.execute(
                "INSERT INTO messages (session_id, role, content, tool_call_id, tool_calls) VALUES (?1, ?2, ?3, NULLIF(?4, ''), NULLIF(?5, ''))",
                [session, role, content, id, calls],
            )
            .unwrap();
        };
        assert!(calling(dir.path()).is_err(), "nobody is joining");
        row("a", "assistant", "", "", &call("c1"));
        row("a", "tool", "ok", "c1", "");
        row("b", "assistant", "", "", &call("c2"));
        assert_eq!(calling(dir.path()).unwrap(), "b");
        row("c", "assistant", "", "", &call("c3"));
        assert!(calling(dir.path()).is_err(), "two are joining");

        let sent = envelope(
            &json!({"channel":"voice","session_id":"s","revision":1,"epoch":1,"message_id":"m1","text":"words"}),
        )
        .unwrap();
        row("b", "user", &sent, "", "");
        row("b", "user", "no tag here", "", "");
        let ids = ["m1".to_owned(), "m2".to_owned()];
        assert_eq!(seen(dir.path(), "b", &ids).unwrap(), ["m1"]);
        assert!(seen(dir.path(), "a", &ids).unwrap().is_empty());
    }
}
