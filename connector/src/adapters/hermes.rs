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
//! session is the one whose `voice_connect` call is in flight: the gateway keeps a replay buffer of each session's
//! events (`session.events.since`, which a client attaching after the call can read), holding the call's `tool.start`
//! until its `tool.complete`. The same buffer tells which messages the session has taken in (`session.info` pending).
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
/// The frames of a session's replay buffer (`event_replay.py`): the most a read can ask for.
const REPLAY_FRAMES: u64 = 512;
const STEER_TRIES: u32 = 8;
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

/// Hermes Agent, as the adapters' module root lists it.
pub const ADAPTER: super::Adapter = super::Adapter {
    id: "hermes",
    display_name: "Hermes Agent",
    is_client,
    homes: &[HOME],
    programs: &PROGRAMS,
    private_id_prefixes: &[],
    build: |profile| std::sync::Arc::new(Sessions::new(profile.clone())),
};

/// Whether an MCP client is Hermes. One server of Hermes serves all the sessions of its daemon.
fn is_client(client: &Value) -> bool {
    client.get("name").and_then(Value::as_str) == Some(CLIENT)
}

/// Hermes, as Sidevoice is installed in it (its [`Registration`]).
pub struct Hermes;

/// Hermes's sessions, as the connector reaches them. One gateway connection per Hermes home is kept between calls
/// (the state is polled twice a second per conversation), and made again when it fails.
pub struct Sessions {
    profile: Profile,
    gateways: tokio::sync::Mutex<BTreeMap<PathBuf, Gateway>>,
}

impl Sessions {
    pub fn new(profile: Profile) -> Self {
        Self {
            profile,
            gateways: Default::default(),
        }
    }

    fn home(&self, conversation: &Conversation) -> PathBuf {
        (conversation.agent.home.clone())
            .unwrap_or_else(|| self.profile.agent_home(HOME.var).to_owned())
    }

    /// The connection to `home`'s gateway, made when there is none or the last one failed.
    async fn gateway(&self, home: &Path) -> Result<tokio::sync::MappedMutexGuard<'_, Gateway>> {
        let mut gateways = self.gateways.lock().await;
        if gateways.get(home).is_none_or(|gateway| gateway.failed) {
            gateways.insert(home.to_owned(), Gateway::connect(home).await?);
        }
        Ok(tokio::sync::MutexGuard::map(gateways, |gateways| {
            gateways.get_mut(home).expect("just connected")
        }))
    }
}

// ---- The gateway ----

/// A client of the gateway's JSON-RPC API.
pub struct Gateway {
    socket: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    id: u64,
    /// A request failed: the connection is not trusted again.
    failed: bool,
}

impl Gateway {
    /// Connects to the gateway of the Hermes home `home`: control socket, ticket, WebSocket. No credential exists to
    /// read: Hermes lets a client in by who it is on this computer (the control endpoint is the user's own, the
    /// ticket it mints is single-use and 30 s, and the WebSocket is on loopback), so a failure here is one of those
    /// checks and says which.
    pub async fn connect(home: &Path) -> Result<Self> {
        // Hermes refuses any spelling of a home but the plain absolute one (no `..`, no trailing separator), and
        // names its control endpoint after the home's real path.
        let home = dunce::canonicalize(home).unwrap_or_else(|_| home.to_owned());
        let mut attempt = Self::dial(&home).await;
        // The gateway restarted between the two questions: ask again.
        if attempt
            .as_ref()
            .is_err_and(|error| format!("{error:#}").contains("stale runtime instance"))
        {
            attempt = Self::dial(&home).await;
        }
        attempt
    }

    async fn dial(home: &Path) -> Result<Self> {
        tokio::time::timeout(TIMEOUT, async {
            let (route, resolved) = resolve(home).await?;
            let endpoint = &resolved["endpoint"];
            if resolved["attachable"] != true {
                bail!(
                    "the Hermes gateway is not ready (state {}, {})",
                    bounded(&resolved["state"]),
                    bounded(&resolved["reason_code"])
                );
            }
            let text = |key: &str| endpoint[key].as_str().context("the Hermes gateway's endpoint");
            // Before a ticket is asked for: it is only ever sent to a loopback address, over plain WebSocket (the
            // gateway never serves its local API over TLS: discovery refuses a non-loopback origin).
            let mut request = text("ws_url")?.into_client_request()?;
            let host = request.uri().host().unwrap_or_default().trim_matches(['[', ']']);
            if request.uri().scheme_str() != Some("ws")
                || !host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
            {
                bail!("the Hermes gateway named an address that is not plain loopback WebSocket ({}): no ticket was asked for", request.uri());
            }
            let ticket = control(
                &route,
                "session-ticket",
                json!({"profile_id":text("profile_id")?,"instance_id":text("instance_id")?,"purpose":"interactive","restart_wait":"refuse"}),
            )
            .await?;
            if ticket["profile_id"] != endpoint["profile_id"]
                || ticket["instance_id"] != endpoint["instance_id"]
                || ticket["runtime_protocol"] != 1
            {
                bail!("the Hermes gateway's ticket is not for the gateway it was asked about");
            }
            let protocol = text("ws_protocol")?;
            request.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                format!(
                    "{protocol}, {}{}",
                    text("ticket_protocol_prefix")?,
                    ticket["ticket"].as_str().context("the Hermes gateway's ticket")?
                )
                .parse()?,
            );
            let (socket, response) = tokio_tungstenite::connect_async(request).await?;
            if response.headers().get("Sec-WebSocket-Protocol").map(|value| value.as_bytes())
                != Some(protocol.as_bytes())
            {
                bail!("the Hermes gateway did not accept the ticket's protocol");
            }
            Ok(Self {
                socket,
                id: 0,
                failed: false,
            })
        })
        .await
        .context("the Hermes gateway did not answer")?
    }

    /// One request and its answer; the events and requests the gateway sends meanwhile are not ours. Only the error's
    /// code is kept: its text may quote the message.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let result = self.request(method, params).await;
        self.failed |= result.is_err();
        result
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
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
                    bail!("Hermes refused {method} (code {}): {error}", error["code"]);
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

    /// What the gateway still holds of a session's recent events (its replay buffer), oldest first. The replay is
    /// empty for a client that does not name the session's own `replay_epoch`, which the first answer returns, and
    /// refused (`snapshot_required`) from a point the buffer has already evicted (it holds 512 frames, tokens
    /// included): so the read starts that many frames back from the newest and halves when refused.
    async fn events(&mut self, session: &str) -> Result<Vec<Value>> {
        let since = |from: u64, epoch: &Value| json!({"session_id":session,"last_sequence":from,"replay_epoch":epoch});
        let first = self
            .call("session.events.since", since(0, &Value::Null))
            .await?;
        let (epoch, latest) = (
            first["replay_epoch"].clone(),
            first["latest_seq"].as_u64().unwrap_or(0),
        );
        let mut window = REPLAY_FRAMES;
        loop {
            let replay = self
                .call(
                    "session.events.since",
                    since(latest.saturating_sub(window), &epoch),
                )
                .await?;
            if replay["snapshot_required"] != true || window == 0 {
                return Ok(replay["events"].as_array().cloned().unwrap_or_default());
            }
            window /= 2;
        }
    }

    /// The session whose `voice_connect` call is in flight. A call an interrupted turn left unanswered does not count:
    /// only a running session is asked.
    async fn joining(&mut self) -> Result<String> {
        let mut joining = Vec::new();
        for row in self.sessions().await? {
            let Some(session) = row["session_id"].as_str() else {
                continue;
            };
            if row["running"] == true
                && self
                    .events(session)
                    .await
                    .is_ok_and(|events| call_in_flight(&events))
            {
                joining.push(session.to_owned());
            }
        }
        match (joining.pop(), joining.is_empty()) {
            (Some(session), true) => Ok(session),
            (None, _) => bail!("Hermes has not shown which session is joining"),
            _ => bail!("several Hermes sessions are joining at once: try again"),
        }
    }
}

/// Whether a `voice_connect` call started and was not answered. Hermes announces the call under its own name, or,
/// behind its Tool Search (the default), as the entries of a `tool_call`.
fn call_in_flight(events: &[Value]) -> bool {
    let mut open = Vec::new();
    for event in events {
        let payload = &event["payload"];
        match event["type"].as_str() {
            Some("tool.start")
                if payload["name"] == JOIN_TOOL
                    || (payload["args"]["calls"].as_array()).is_some_and(|calls| {
                        calls.iter().any(|call| call["name"] == JOIN_TOOL)
                    }) =>
            {
                open.push(&payload["tool_id"]);
            }
            Some("tool.complete") => open.retain(|id| **id != payload["tool_id"]),
            _ => {}
        }
    }
    !open.is_empty()
}

/// Which of `ids` the session took in, as its `session.info` events list the `pending` admissions: one `started` as
/// its own turn, or handed to the running turn (`steering`) and gone from the last list (settled, not back in the
/// queue). Not one still `queued` or `steering` (it may go back to the queue), nor one only ever queued and gone
/// (cancelled or cleared). A message seen `started` is the turn's input, whatever becomes of the turn.
fn taken(events: &[Value], ids: &[String]) -> Vec<String> {
    let infos: Vec<Vec<&Value>> = events
        .iter()
        .filter(|e| e["type"] == "session.info")
        .map(|e| {
            e["payload"]["pending"]
                .as_array()
                .map(|rows| rows.iter().collect())
                .unwrap_or_default()
        })
        .collect();
    ids.iter()
        .filter(|id| {
            let (mut started, mut steered) = (false, false);
            for row in infos
                .iter()
                .flatten()
                .filter(|p| p["input_id"] == id.as_str())
            {
                if row["steering"] == true {
                    steered = true;
                } else {
                    // Back in the queue (the steer was withdrawn): not handed over any more.
                    steered = false;
                    started |= row["status"] == "started";
                }
            }
            started
                || (steered
                    && !infos
                        .last()
                        .is_some_and(|last| last.iter().any(|p| p["input_id"] == id.as_str())))
        })
        .cloned()
        .collect()
}

/// The control endpoints to ask for `home`'s gateway: its own, then (for a named profile, `<root>/profiles/<name>`)
/// its root's, whose gateway serves the profiles under it.
fn control_homes(home: &Path) -> Vec<PathBuf> {
    let mut homes = vec![home.to_owned()];
    if let (Some(name), Some(profiles)) = (home.file_name(), home.parent()) {
        if profiles.file_name().is_some_and(|dir| dir == "profiles")
            && !name.to_string_lossy().starts_with('.')
        {
            homes.extend(profiles.parent().map(Path::to_owned));
        }
    }
    homes
}

/// Where a home's control endpoint may be, as Hermes's client contract finds it (`gateway-internals.md`, "Local control
/// socket"), in the order to try: none when nothing is there (the next home is asked), an error when what is there is
/// not to be trusted (the search stops). On Windows the pipe named by the home, whose server `Foreigners` checks is
/// this user's.
#[cfg(windows)]
fn control_routes(home: &Path) -> Result<Vec<PathBuf>> {
    use sha2::{Digest, Sha256};
    let hash = hex::encode(Sha256::digest(home.to_string_lossy().to_lowercase()));
    Ok(vec![PathBuf::from(format!(
        r"\\.\pipe\hermes-gateway-{}",
        &hash[..16]
    ))])
}

/// Unix: the home is a directory that others cannot write, and its `gateway.sock` and then the socket of the private
/// pointer file `gateway.sock.path` (made when the socket's path was too long, or its filesystem refuses one, and also
/// the way past a node of a shared mount that is open to everybody). Every socket is served by this user, or nothing
/// is sent to it (`Foreigners`).
#[cfg(unix)]
fn control_routes(home: &Path) -> Result<Vec<PathBuf>> {
    let Some(dir) = open_trusted(home, false)? else {
        return Ok(vec![]);
    };
    if Files::others_of(&dir)? == crate::platform::fs::Others::Change || !Files::owner_of_user_directory_is_trusted(&dir)? {
        bail!("the Hermes home {} is not a directory of this user that others cannot write: it is not trusted", home.display());
    }
    let direct = home.join("gateway.sock");
    let mut routes = Vec::new();
    if std::fs::symlink_metadata(&direct).is_ok() {
        routes.push(direct);
    }
    routes.extend(pointer_target(home)?);
    Ok(routes)
}

/// Opens `path` for reading, a link refused; `None` when it is not there. With `private`, it must also be this user's
/// and closed to everybody else.
#[cfg(unix)]
fn open_trusted(path: &Path, private: bool) -> Result<Option<std::fs::File>> {
    let file = match Files::open_read(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("{}", path.display())),
    };
    if private {
        Files::check_private(&file)
            .with_context(|| format!("{} is not private to this user: it is not trusted", path.display()))?;
    }
    Ok(Some(file))
}

/// The socket the pointer file `gateway.sock.path` names, when the file is private and small, and what it names is
/// Hermes's own leaf for this home (`hermes-gw-<16 hex of the home's SHA-256>/control.sock`) in a directory private to
/// this user.
#[cfg(unix)]
fn pointer_target(home: &Path) -> Result<Option<PathBuf>> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let pointer = home.join("gateway.sock.path");
    let Some(file) = open_trusted(&pointer, true)? else {
        return Ok(None);
    };
    let mut text = String::new();
    file.take(4097).read_to_string(&mut text)?;
    let target = PathBuf::from(text.trim());
    let leaf = format!(
        "hermes-gw-{}",
        &hex::encode(Sha256::digest(home.to_string_lossy().as_bytes()))[..16]
    );
    let dir = target.parent().filter(|_| target.is_absolute());
    let named = target.file_name().is_some_and(|name| name == "control.sock")
        && dir.is_some_and(|dir| dir.file_name().is_some_and(|name| *name == *leaf));
    match dir {
        Some(dir) if text.len() <= 4096 && named && open_trusted(dir, true)?.is_some() => {
            Ok(Some(target))
        }
        _ => bail!("{} names a socket that is not Hermes's private one for this home: it is not trusted", pointer.display()),
    }
}

/// The endpoint that answers for `home`, and its answer. A refusal to trust an endpoint ends the search; one that is
/// not there, does not answer, or is for another profile sends it on to the next.
async fn resolve(home: &Path) -> Result<(PathBuf, Value)> {
    let mut last = anyhow::anyhow!("the Hermes gateway is not running");
    for candidate in control_homes(home) {
        for route in control_routes(&candidate)? {
            match control(
                &route,
                "resolve-profile",
                json!({"home":home.to_string_lossy()}),
            )
            .await
            {
                Ok(resolved) if resolved["reason_code"] == "profile_mismatch" => {
                    last = anyhow::anyhow!("the Hermes gateway does not serve the profile {}", home.display());
                    break;
                }
                Ok(resolved) => return Ok((route, resolved)),
                Err(error) => last = error,
            }
        }
    }
    Err(last)
}
/// A short text of a value Hermes sent, for a message.
fn bounded(value: &Value) -> String {
    value.as_str().unwrap_or("-").chars().take(120).collect()
}

/// One request to the control endpoint, which answers one line and closes. A refusal says Hermes's reason (its error
/// strings are part of its contract: "authenticated runtime bootstrap unavailable", "stale runtime instance", ...).
async fn control(route: &Path, verb: &str, params: Value) -> Result<Value> {
    let mut stream = Foreigners::connect(route).await?;
    let line = json!({"protocol":1,"id":1,"verb":verb,"params":params});
    stream.write_all(format!("{line}\n").as_bytes()).await?;
    let mut reply = Vec::new();
    (&mut stream).take(1 << 20).read_to_end(&mut reply).await?;
    let reply: Value = serde_json::from_slice(&reply)?;
    if reply["ok"] != true {
        bail!("the Hermes gateway refused {verb}: {}", bounded(&reply["error"]));
    }
    Ok(reply["result"].clone())
}

// ---- The harness ----

impl Harness for Sessions {
    fn id(&self) -> &'static str {
        ADAPTER.id
    }

    /// One server of Hermes serves all the sessions of its daemon.
    fn hosts_several_chats(&self, client: &Value, _client_capabilities: &Value) -> Option<bool> {
        is_client(client).then_some(true)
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
        // The trait is not async, and the call comes from the async MCP server (multi-threaded).
        let id = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(async { self.gateway(&home).await?.joining().await })
        })?;
        Ok(Some(Conversation {
            harness: self.id().into(),
            id,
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
            let session = &conversation.id;
            let sent = async {
                let mut gateway = self.gateway(&self.home(conversation)).await?;
                // No transcript: only the attachment is wanted, and it could pass the frame limit.
                gateway
                    .call(
                        "session.resume",
                        json!({"session_id":session,"omit_messages":true}),
                    )
                    .await?;
                // The message id names the submission, so a message sent twice is one message.
                let receipt = gateway
                    .call(
                        "prompt.submit",
                        json!({"session_id":session,"submission_id":id,"text":text}),
                    )
                    .await?;
                // Submitted to a running turn it only waits for the next: hand it to the turn.
                if receipt["status"] != "queued" {
                    return anyhow::Ok("started");
                }
                // Early in a turn Hermes has no agent to take it yet (`steer_unavailable`): asked again a moment later.
                let mut steered = false;
                for attempt in 0..STEER_TRIES {
                    if attempt > 0 {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    match gateway
                        .call(
                            "prompt.steer_queued",
                            json!({"session_id":session,"admission_id":receipt["admission_id"]}),
                        )
                        .await
                    {
                        Ok(_) => {
                            steered = true;
                            break;
                        }
                        // Refusals asking again cannot change: it already started, or Hermes cannot steer.
                        Err(error)
                            if ["admission_started", "unsupported_control"]
                                .iter()
                                .any(|reason| format!("{error:#}").contains(reason)) =>
                        {
                            break;
                        }
                        Err(_) => {}
                    }
                }
                Ok(if steered { "steered" } else { "queued" })
            }
            .await;
            match sent {
                Ok(route) => {
                    tracing::info!(route, conversation = %IdHash(session), "the message was handed to the Hermes session");
                    Sent::Accepted
                }
                Err(error) => Sent::Refused(Limit::Unreachable(format!("{error:#}"))),
            }
        })
    }

    fn state<'a>(&'a self, conversation: &'a Conversation) -> BoxFuture<'a, State> {
        Box::pin(async move {
            let listed = async {
                self.gateway(&self.home(conversation))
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
            let events = async {
                let mut gateway = self.gateway(&self.home(conversation)).await?;
                gateway.events(&conversation.id).await
            };
            events
                .await
                .map_or_else(|_| Vec::new(), |events| taken(&events, ids))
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

    #[test]
    fn a_join_call_is_in_flight_from_its_start_to_its_answer_under_either_name() {
        let start = |id: &str, name: &str, args: Value| json!({"type":"tool.start","payload":{"tool_id":id,"name":name,"args":args}});
        let done = |id: &str| json!({"type":"tool.complete","payload":{"tool_id":id}});
        let bridged = json!({"calls":[{"name":JOIN_TOOL,"arguments":{}}]});
        assert!(!call_in_flight(&[start("a", "terminal", json!({}))]));
        assert!(call_in_flight(&[start("a", JOIN_TOOL, json!({}))]));
        assert!(call_in_flight(&[start("a", "tool_call", bridged.clone())]));
        assert!(!call_in_flight(&[
            start("a", JOIN_TOOL, json!({})),
            done("a")
        ]));
        assert!(call_in_flight(&[
            start("a", JOIN_TOOL, json!({})),
            done("a"),
            start("b", "tool_call", bridged),
        ]));
    }

    #[test]
    fn a_message_is_taken_once_started_or_settled_from_a_steer() {
        let info = |status: &str, steering: bool| json!({"type":"session.info","payload":{"pending":[{"input_id":"m1","status":status,"steering":steering}]}});
        let empty = json!({"type":"session.info","payload":{"pending":[]}});
        let ids = ["m1".to_owned(), "m2".to_owned()];
        let none = |events: &[Value]| taken(events, &ids).is_empty();
        assert!(none(std::slice::from_ref(&empty)), "never admitted");
        assert!(none(&[info("queued", false)]), "waiting");
        assert!(none(&[info("queued", false), empty.clone()]), "cancelled");
        assert!(
            none(&[info("queued", false), info("started", true)]),
            "in transfer: it may go back to the queue"
        );
        assert!(
            none(&[info("started", true), info("queued", false)]),
            "back in the queue"
        );
        assert_eq!(
            taken(&[info("queued", false), info("started", false)], &ids),
            ["m1"],
            "its own turn"
        );
        assert_eq!(
            taken(
                &[info("queued", false), info("started", true), empty.clone()],
                &ids
            ),
            ["m1"],
            "steered and settled"
        );
        assert!(
            none(&[info("started", true), info("queued", false), empty]),
            "steered, back in the queue, then cancelled"
        );
        assert_eq!(
            taken(
                &[
                    info("started", true),
                    info("queued", false),
                    info("started", false)
                ],
                &ids
            ),
            ["m1"],
            "steered, back in the queue, then started"
        );
    }

    #[test]
    fn a_named_profile_falls_back_to_the_gateway_of_its_root() {
        let homes = |path: &str| control_homes(Path::new(path));
        assert_eq!(homes("/h/.hermes"), [Path::new("/h/.hermes")]);
        assert_eq!(
            homes("/h/.hermes/profiles/work"),
            [
                Path::new("/h/.hermes/profiles/work"),
                Path::new("/h/.hermes")
            ]
        );
        assert_eq!(homes("/h/.hermes/profiles/.x").len(), 1);
    }

    /// Gateway security: Hermes has no password or key for its local API. A client is let in by who it is on this
    /// computer, in three steps, each of which is tested here against a stand-in that speaks Hermes's documented
    /// protocol (`gateway-internals.md`, "Local control socket"): the control endpoint (a Unix socket in the home, or the
    /// one its private pointer names), the single-use ticket, and the loopback WebSocket the ticket opens.
    #[cfg(unix)]
    // A dead gateway's node is made with the std listener, which leaves it when dropped; the callback is `tungstenite`'s.
    #[allow(clippy::disallowed_types, clippy::result_large_err)]
    mod security {
        use super::*;
        use crate::platform::ipc::{Channel, Channels, Endpoint};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        const PROTOCOL: &str = "hermes.gateway.v1";
        const PREFIX: &str = "hermes-gateway-ticket.";

        /// What the stand-in gateway does, and what it was asked.
        #[derive(Clone, Default)]
        struct Fake {
            /// The control requests seen: `{verb, params}`.
            asked: Arc<Mutex<Vec<Value>>>,
            /// The `Sec-WebSocket-Protocol` each WebSocket upgrade offered.
            offered: Arc<Mutex<Vec<String>>>,
            /// Replaces the `resolve-profile` result's keys.
            resolve: Value,
            /// The `session-ticket` refusals to give before answering.
            refuse_ticket: Arc<Mutex<Vec<&'static str>>>,
            /// A `ws_url` other than the stand-in's own.
            ws_url: Option<String>,
            /// The ticket names another instance.
            wrong_instance: bool,
            /// The WebSocket selects the ticket entry, not the protocol.
            ticket_subprotocol: bool,
        }

        fn mode(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        /// A home of this user, closed to others.
        fn private_home(root: &Path, name: &str) -> PathBuf {
            let home = root.join(name);
            std::fs::create_dir_all(&home).unwrap();
            mode(&home, 0o700);
            dunce::canonicalize(home).unwrap()
        }

        impl Fake {
            /// The WebSocket the gateway offers on loopback, on a port of its own: its URL.
            async fn websocket(&self) -> String {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("ws://{}/api/ws", listener.local_addr().unwrap());
                let (offered, ticket_subprotocol) = (self.offered.clone(), self.ticket_subprotocol);
                tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        let offered = offered.clone();
                        tokio::spawn(async move {
                            let callback = |request: &Request, mut response: Response| {
                                let asked = request.headers()["Sec-WebSocket-Protocol"].to_str().unwrap();
                                offered.lock().unwrap().push(asked.to_owned());
                                let selected = if ticket_subprotocol { format!("{PREFIX}T1") } else { PROTOCOL.into() };
                                    response.headers_mut().insert("Sec-WebSocket-Protocol", selected.parse().unwrap());
                                Ok(response)
                            };
                            let Ok(mut socket) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
                                return;
                            };
                            while let Some(Ok(Message::Text(text))) = socket.next().await {
                                let frame: Value = serde_json::from_str(text.as_str()).unwrap();
                                let answer = json!({"jsonrpc":"2.0","id":frame["id"],"result":{"sessions":[{"session_id":"s1","running":false}]}});
                                socket.send(Message::text(answer.to_string())).await.unwrap();
                            }
                        });
                    }
                });
                url
            }

            /// The control endpoint at `socket`, for the homes its answers name.
            async fn control(&self, socket: &Path) {
                let ws_url = match &self.ws_url {
                    Some(url) => url.clone(),
                    None => self.websocket().await,
                };
                let listener = Channels::listen(&socket.to_string_lossy().parse::<Endpoint>().unwrap()).unwrap();
                let fake = self.clone();
                tokio::spawn(async move {
                    while let Ok(stream) = listener.accept().await {
                        let (fake, ws_url) = (fake.clone(), ws_url.clone());
                        tokio::spawn(async move {
                            let mut stream = BufReader::new(stream);
                            let mut line = String::new();
                            stream.read_line(&mut line).await.unwrap();
                            let request: Value = serde_json::from_str(&line).unwrap();
                            fake.asked.lock().unwrap().push(json!({"verb":request["verb"],"params":request["params"]}));
                            let reply = match request["verb"].as_str().unwrap() {
                                "resolve-profile" => {
                                    let mut result = json!({"state":"ready","reason_code":null,"attachable":true,"endpoint":{
                                        "profile_id":"default","instance_id":"i1","ws_url":ws_url,
                                        "ws_protocol":PROTOCOL,"ticket_protocol_prefix":PREFIX}});
                                    for (key, value) in fake.resolve.as_object().into_iter().flatten() {
                                        result[key] = value.clone();
                                    }
                                    json!({"ok":true,"protocol":1,"id":1,"result":result})
                                }
                                "session-ticket" if !fake.refuse_ticket.lock().unwrap().is_empty() => {
                                    let error = fake.refuse_ticket.lock().unwrap().remove(0);
                                    json!({"ok":false,"protocol":1,"id":1,"error":error})
                                }
                                "session-ticket" => json!({"ok":true,"protocol":1,"id":1,"result":{
                                    "ticket":"T1","expires_in_seconds":30,"profile_id":request["params"]["profile_id"],
                                    "instance_id":if fake.wrong_instance {"other"} else {"i1"},"runtime_protocol":1}}),
                                _ => json!({"ok":false,"protocol":1,"id":1,"error":"unknown verb"}),
                            };
                            let _ = stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await;
                        });
                    }
                });
            }

            fn verbs(&self) -> Vec<String> {
                let asked = self.asked.lock().unwrap();
                asked.iter().map(|ask| ask["verb"].as_str().unwrap().to_owned()).collect()
            }
        }

        /// Connects, and asks the gateway what it lists: the whole way in, bounded so that a hang is a failure.
        async fn enter(home: &Path) -> Result<Vec<Value>> {
            tokio::time::timeout(Duration::from_secs(20), async {
                Gateway::connect(home).await?.sessions().await
            })
            .await
            .expect("a hang, not an error")
        }

        fn refusal(result: Result<Vec<Value>>) -> String {
            format!("{:#}", result.expect_err("it was let in"))
        }

        #[tokio::test]
        async fn the_default_home_is_let_in_with_a_ticket_and_no_credential() {
            let root = tempfile::tempdir().unwrap();
            let home = private_home(root.path(), ".hermes");
            let fake = Fake::default();
            fake.control(&home.join("gateway.sock")).await;
            mode(&home.join("gateway.sock"), 0o600);
            assert_eq!(enter(&home).await.unwrap().len(), 1);
            let asked = fake.asked.lock().unwrap().clone();
            assert_eq!(
                asked,
                [
                    json!({"verb":"resolve-profile","params":{"home":home.to_string_lossy()}}),
                    json!({"verb":"session-ticket","params":{"profile_id":"default","instance_id":"i1","purpose":"interactive","restart_wait":"refuse"}}),
                ]
            );
            assert_eq!(*fake.offered.lock().unwrap(), [format!("{PROTOCOL}, {PREFIX}T1")]);
        }

        #[tokio::test]
        async fn a_custom_home_is_named_plainly_whatever_way_it_was_spelled() {
            let root = tempfile::tempdir().unwrap();
            let home = private_home(root.path(), "elsewhere/agent");
            let fake = Fake::default();
            fake.control(&home.join("gateway.sock")).await;
            mode(&home.join("gateway.sock"), 0o600);
            std::os::unix::fs::symlink(&home, root.path().join("link")).unwrap();
            let spellings = [
                format!("{}/", home.display()),
                format!("{}/../agent", home.display()),
                root.path().join("link").display().to_string(),
            ];
            for spelling in &spellings {
                enter(Path::new(spelling)).await.unwrap();
            }
            for ask in fake.asked.lock().unwrap().iter().filter(|ask| ask["verb"] == "resolve-profile") {
                assert_eq!(ask["params"]["home"], home.to_string_lossy().as_ref());
            }
        }

        #[tokio::test]
        async fn a_gateway_on_another_port_or_a_wildcard_bind_is_dialled_where_it_says() {
            // Hermes answers with the numeric loopback origin of its listener (`--listen`, `webapp.port`, a
            // `0.0.0.0` bind gets its loopback companion), on any port: the stand-in's is an ephemeral one.
            let root = tempfile::tempdir().unwrap();
            let home = private_home(root.path(), ".hermes");
            let fake = Fake::default();
            fake.control(&home.join("gateway.sock")).await;
            mode(&home.join("gateway.sock"), 0o600);
            enter(&home).await.unwrap();
            let url = fake.websocket().await;
            assert!(url.starts_with("ws://127.0.0.1:") && !url.ends_with(":9120/api/ws"));
        }

        #[tokio::test]
        async fn an_ipv6_loopback_address_is_a_loopback_address() {
            let root = tempfile::tempdir().unwrap();
            let home = private_home(root.path(), ".hermes");
            let fake = Fake {
                ws_url: Some("ws://[::1]:1/api/ws".into()),
                ..Default::default()
            };
            fake.control(&home.join("gateway.sock")).await;
            mode(&home.join("gateway.sock"), 0o600);
            // Nothing listens there: the way in fails at the WebSocket, after a ticket, not before it.
            assert!(refusal(enter(&home).await).contains("onnect"));
            assert_eq!(fake.verbs(), ["resolve-profile", "session-ticket"]);
        }

        #[tokio::test]
        async fn a_long_home_is_reached_through_its_private_pointer() {
            let root = tempfile::tempdir().unwrap();
            let home = private_home(root.path(), ".hermes");
            let hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(home.to_string_lossy().as_bytes()));
            let dir = private_home(root.path(), &format!("run/hermes-gw-{}", &hash[..16]));
            let fake = Fake::default();
            fake.control(&dir.join("control.sock")).await;
            mode(&dir.join("control.sock"), 0o600);
            let pointer = home.join("gateway.sock.path");
            std::fs::write(&pointer, dir.join("control.sock").to_string_lossy().as_bytes()).unwrap();
            mode(&pointer, 0o600);
            enter(&home).await.unwrap();
            // A dead node in the home (a shared mount that ignores chmod, a crashed gateway's) is passed over for the pointer's.
            drop(std::os::unix::net::UnixListener::bind(home.join("gateway.sock")).unwrap());
            enter(&home).await.unwrap();
            assert_eq!(fake.verbs().len(), 4);
        }

        #[tokio::test]
        async fn an_endpoint_that_is_not_private_to_this_user_is_refused_unasked() {
            let root = tempfile::tempdir().unwrap();
            let hash = |home: &Path| hex::encode(<sha2::Sha256 as sha2::Digest>::digest(home.to_string_lossy().as_bytes()));
            let fake = Fake::default();
            // A home others can write.
            let shared = private_home(root.path(), "shared");
            fake.control(&shared.join("gateway.sock")).await;
            mode(&shared, 0o702);
            assert!(refusal(enter(&shared).await).contains("not trusted"));
            // A pointer to a socket that is not Hermes's for the home, in a directory others can enter, or a
            // pointer others can read.
            for (what, pointer_mode, leaf, dir_mode) in [
                ("wrong name", 0o600, "hermes-gw-0123456789abcdef", 0o700),
                ("open directory", 0o600, "", 0o755),
                ("open pointer", 0o644, "", 0o700),
            ] {
                let home = private_home(root.path(), &format!("p-{}", what.replace(' ', "-")));
                let name = if leaf.is_empty() { format!("hermes-gw-{}", &hash(&home)[..16]) } else { leaf.into() };
                let dir = private_home(root.path(), &format!("{what}/{name}").replace(' ', "-"));
                fake.control(&dir.join("control.sock")).await;
                mode(&dir, dir_mode);
                let pointer = home.join("gateway.sock.path");
                std::fs::write(&pointer, dir.join("control.sock").to_string_lossy().as_bytes()).unwrap();
                mode(&pointer, pointer_mode);
                assert!(refusal(enter(&home).await).contains("not trusted"), "{what}");
            }
            assert!(fake.verbs().is_empty(), "nothing was asked of an endpoint that is not trusted");
        }

        #[tokio::test]
        async fn a_named_profile_is_served_by_its_own_gateway_or_by_its_roots() {
            let root = tempfile::tempdir().unwrap();
            let base = private_home(root.path(), ".hermes");
            let work = private_home(root.path(), ".hermes/profiles/work");
            let own = Fake::default();
            let multiplexer = Fake::default();
            multiplexer.control(&base.join("gateway.sock")).await;
            mode(&base.join("gateway.sock"), 0o600);
            // No gateway of its own: the root's, which is asked about the profile's home.
            enter(&work).await.unwrap();
            assert_eq!(
                multiplexer.asked.lock().unwrap()[0],
                json!({"verb":"resolve-profile","params":{"home":work.to_string_lossy()}})
            );
            // A gateway of its own that says the profile is not its own: the root's again.
            let own = Fake { resolve: json!({"attachable":false,"reason_code":"profile_mismatch"}), ..own };
            own.control(&work.join("gateway.sock")).await;
            mode(&work.join("gateway.sock"), 0o600);
            enter(&work).await.unwrap();
            assert_eq!(own.verbs(), ["resolve-profile"]);
            assert_eq!(multiplexer.verbs().len(), 4);
        }

        #[tokio::test]
        async fn no_gateway_running_is_an_error_not_a_wait() {
            let root = tempfile::tempdir().unwrap();
            let home = private_home(root.path(), ".hermes");
            assert!(refusal(enter(&home).await).contains("not running"));
            assert!(refusal(enter(&root.path().join("absent")).await).contains("not running"));
            // The leftover socket of a gateway that died.
            drop(std::os::unix::net::UnixListener::bind(home.join("gateway.sock")).unwrap());
            mode(&home.join("gateway.sock"), 0o600);
            assert!(!refusal(enter(&home).await).is_empty());
        }

        #[tokio::test]
        async fn a_gateway_that_is_not_ready_says_its_state() {
            let root = tempfile::tempdir().unwrap();
            let home = private_home(root.path(), ".hermes");
            let fake = Fake {
                resolve: json!({"state":"starting","reason_code":"idle_exit","attachable":false}),
                ..Default::default()
            };
            fake.control(&home.join("gateway.sock")).await;
            mode(&home.join("gateway.sock"), 0o600);
            let refused = refusal(enter(&home).await);
            assert!(refused.contains("starting") && refused.contains("idle_exit"), "{refused}");
            assert_eq!(fake.verbs(), ["resolve-profile"]);
        }

        #[tokio::test]
        async fn a_ticket_is_asked_for_only_for_plain_loopback_websocket() {
            for url in ["ws://192.0.2.7:9120/api/ws", "wss://127.0.0.1:9120/api/ws", "ws://localhost:9120/api/ws", "http://127.0.0.1:1/api/ws"] {
                let root = tempfile::tempdir().unwrap();
                let home = private_home(root.path(), ".hermes");
                let fake = Fake { ws_url: Some(url.into()), ..Default::default() };
                fake.control(&home.join("gateway.sock")).await;
                mode(&home.join("gateway.sock"), 0o600);
                assert!(refusal(enter(&home).await).contains("no ticket was asked for"), "{url}");
                assert_eq!(fake.verbs(), ["resolve-profile"], "{url}");
            }
        }

        #[tokio::test]
        async fn a_refused_ticket_says_hermes_reason_and_a_restart_in_between_is_asked_again() {
            let root = tempfile::tempdir().unwrap();
            let home = private_home(root.path(), ".hermes");
            let fake = Fake::default();
            fake.control(&home.join("gateway.sock")).await;
            mode(&home.join("gateway.sock"), 0o600);
            *fake.refuse_ticket.lock().unwrap() = vec!["PermissionError: authenticated runtime bootstrap unavailable"];
            let refused = refusal(enter(&home).await);
            assert!(refused.contains("refused session-ticket") && refused.contains("authenticated runtime bootstrap unavailable"), "{refused}");
            *fake.refuse_ticket.lock().unwrap() = vec!["PermissionError: stale runtime instance"];
            enter(&home).await.unwrap();
            *fake.refuse_ticket.lock().unwrap() = vec!["PermissionError: bootstrap capacity exhausted"; 1];
            assert!(refusal(enter(&home).await).contains("capacity exhausted"));
        }

        #[tokio::test]
        async fn a_ticket_for_another_gateway_or_a_websocket_that_does_not_take_it_is_refused() {
            for (wrong_instance, ticket_subprotocol, expected) in [(true, false, "not for the gateway"), (false, true, "did not accept")] {
                let root = tempfile::tempdir().unwrap();
                let home = private_home(root.path(), ".hermes");
                let fake = Fake { wrong_instance, ticket_subprotocol, ..Default::default() };
                fake.control(&home.join("gateway.sock")).await;
                mode(&home.join("gateway.sock"), 0o600);
                let refused = refusal(enter(&home).await);
                assert!(refused.contains(expected), "{refused}");
            }
        }
    }
}
