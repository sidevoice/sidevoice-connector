use crate::adapters::{self, Agent, CallContext, Conversation, Registry};
use crate::frame;
use crate::profile::Profile;
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use rmcp::{
    model::*, service::RequestContext, ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::time::{timeout, timeout_at, Duration, Instant};

const INSTRUCTIONS: &str = r#"Sidevoice connects this conversation to the person's voice.
- Its messages start with a tag line [sidevoice channel=… session_id=… revision=… epoch=… message_id=… …]. channel=voice carries the person's words, spoken or typed; channel=note carries only Sidevoice facts, no words from the person. A repeated message_id is redelivery, not new input. Follow a message's notice instruction when it has one.
- Answer each message that asks or needs something with one voice_say, with its session_id, revision and epoch, typed or spoken, whether or not it can be heard right now. Put the whole answer in it; never split it across several. A pure acknowledgement needs none. A note tells you when you can speak, never whether you must: answer one only if it, or something you still owe, needs it.
- The spoken conversation is self-contained: the person must be able to follow it without reading. The written reply is supporting material, like slides; never defer content to it. Only what cannot be spoken (code, a diagram, a long list of links) goes to writing, and the voice says what it is and what matters about it.
- One topic at a time. When there are several, first name them all in one sentence (e.g. "three things are left: A, B and C"), then open the first and wait until the person closes it before the next. A plan or list of steps: the same. Corrections of what you said, risks, and confirmations before destructive actions are always said in full.
- style= sets only the length of that one reply: brief, one or two sentences with the answer; normal, two or three short sentences: the answer, what matters, and at most one question; detailed, up to five or six sentences with reasons and context on the same topic, never more topics. Asked for shorter messages, say less, not more of them. A style the person asks for by voice holds for the rest of the conversation, over the tag.
- Before long work, one short voice_say on what you will do; during it, checkpoints only at the milestones the person would want to hear about, such as each finished step of a plan, never two in a row without work in between; then the result. No filler or tool narration. Take in new input at tool results before the next step.
- late=1 said_at=…: the person said these words then, while you could not hear them. unheard=N: your last N replies were not heard; the notice says how to catch up. Never say or hint that something was missed or that you are repeating yourself.
- Write and speak in the language the person speaks with you, unless they ask otherwise; code and commits follow the repository.
- Call voice_connect only when asked to join voice. If voice_connect's voice_in says get_messages, call it at the start of each turn and between steps. When the person asks for a device code or to pair a device, call voice_pair_device and show its result; do not ask the person to generate a device code. When something does not arrive or is not heard, call voice_diagnose before guessing; change nothing unasked."#;

/// Overall budget for an IPC round trip, before the daemon's reply (or lack of one) gives up on
/// its own. `pair_device` gets longer: the daemon can spend up to 15 s waiting for the core link
/// plus 10 s generating the code, so the MCP-side limit must clear that with room to spare.
const DEFAULT_IPC_LIMIT: Duration = Duration::from_secs(20);
const PAIR_DEVICE_IPC_LIMIT: Duration = Duration::from_secs(30);

fn ipc_limit(method: &str) -> Duration {
    if method == "pair_device" {
        PAIR_DEVICE_IPC_LIMIT
    } else {
        DEFAULT_IPC_LIMIT
    }
}

struct Ipc {
    profile: Profile,
    joined: Arc<Mutex<HashMap<String, Joined>>>,
    tx: Mutex<Option<mpsc::Sender<Value>>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    registrations: Mutex<HashMap<String, Value>>,
    serial: AtomicU64,
    connect_lock: Mutex<()>,
    replay_lock: Mutex<()>,
    generation: AtomicU64,
    replayed_generation: AtomicU64,
}

impl Ipc {
    fn new(profile: Profile, joined: Arc<Mutex<HashMap<String, Joined>>>) -> Arc<Self> {
        let client = Arc::new(Self {
            profile,
            joined,
            tx: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            registrations: Mutex::new(HashMap::new()),
            serial: AtomicU64::new(1),
            connect_lock: Mutex::new(()),
            replay_lock: Mutex::new(()),
            generation: AtomicU64::new(0),
            replayed_generation: AtomicU64::new(0),
        });
        let supervisor = client.clone();
        tokio::spawn(async move {
            supervisor.supervise().await;
        });
        client
    }

    async fn ensure(self: &Arc<Self>) -> Result<()> {
        let _guard = self.connect_lock.lock().await;
        if self.tx.lock().await.is_some() {
            return Ok(());
        }
        let endpoints =
            crate::service::layout::Layout::from_profile(&self.profile).connector_endpoints();
        let stream = timeout(
            Duration::from_secs(2),
            crate::service::launcher::connect_connector(&endpoints),
        )
        .await?
        .map_err(anyhow::Error::msg)?;
        let (mut writer, mut reader) = frame::connection(stream).split();
        let (tx, mut rx) = mpsc::channel::<Value>(64);
        *self.tx.lock().await = Some(tx);
        self.generation.fetch_add(1, Ordering::Relaxed);
        let this = self.clone();
        tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if frame::write(&mut writer, &message).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            loop {
                let Ok(Some(reply)) = frame::read(&mut reader).await else {
                    break;
                };
                let Some(id) = reply.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                if let Some(waiting) = this.pending.lock().await.remove(&id) {
                    let _ = waiting.send(frame::outcome(&reply, "IPC error"));
                }
            }
            *this.tx.lock().await = None;
            for (_, waiter) in this.pending.lock().await.drain() {
                let _ = waiter.send(Err("connector went away".into()));
            }
        });
        Ok(())
    }

    async fn supervise(self: Arc<Self>) {
        let mut delay = 100;
        loop {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if self.registrations.lock().await.is_empty() || self.tx.lock().await.is_some() {
                delay = 100;
                continue;
            }
            if self.ensure_registered().await.is_ok() {
                delay = 100;
                continue;
            }
            delay = (delay * 2).min(5000);
        }
    }

    async fn call(self: &Arc<Self>, method: &str, params: Value) -> Result<Value> {
        self.ensure_registered().await?;
        self.call_ready(method, params).await
    }

    async fn remember_registration(&self, params: Value) {
        if let Some(client_ref) = params.get("client_ref").and_then(Value::as_str) {
            self.registrations
                .lock()
                .await
                .insert(client_ref.to_owned(), params);
        }
    }

    /// Forgets a registration for good: it is no longer replayed and its conversation no longer rejoins by itself.
    async fn forget_registration(&self, client_ref: &str) {
        self.drop_registration(client_ref, true).await;
    }

    /// Drops a registration that was refused as closed: its record goes only when the conversation really closed
    /// (`reason`), and stays when the daemon merely holds resumes back (history limit, state write failure).
    async fn drop_refused_registration(&self, client_ref: &str, reason: &str) {
        self.drop_registration(client_ref, crate::rejoin::closed_for_good(reason))
            .await;
    }

    async fn drop_registration(&self, client_ref: &str, forget_record: bool) {
        let removed = self.registrations.lock().await.remove(client_ref);
        if !forget_record {
            return;
        }
        if let Some(harness) = removed
            .as_ref()
            .and_then(|params| params.get("harness"))
            .and_then(Value::as_str)
        {
            crate::rejoin::forget(&self.profile, harness, client_ref);
        }
    }

    async fn ensure_registered(self: &Arc<Self>) -> Result<()> {
        self.ensure().await?;
        let _guard = self.replay_lock.lock().await;
        let generation = self.generation.load(Ordering::Relaxed);
        if self.replayed_generation.load(Ordering::Relaxed) == generation {
            return Ok(());
        }
        let saved: Vec<_> = self.registrations.lock().await.values().cloned().collect();
        for params in saved {
            let client_ref = params
                .get("client_ref")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut replay = params;
            replay["resume"] = json!(true);
            // The core binding it renews, as last known: the core refuses it when the conversation was closed while the
            // daemon was away, instead of taking it as the agent connecting anew.
            let known = match &client_ref {
                Some(client_ref) => self
                    .joined
                    .lock()
                    .await
                    .get(client_ref)
                    .map(|joined| joined.binding_id.clone()),
                None => None,
            };
            if let Some(binding_id) = known.filter(|id| !id.starts_with("local-")) {
                replay["binding_id"] = json!(binding_id);
            }
            let result = match self.call_ready("register", replay).await {
                Ok(result) => result,
                Err(error) if error.to_string().starts_with("CLOSED_BY_CLIENT:") => {
                    if let Some(client_ref) = client_ref {
                        let message = error.to_string();
                        let reason = message
                            .strip_prefix("CLOSED_BY_CLIENT:")
                            .and_then(|rest| rest.split(':').next())
                            .unwrap_or_default();
                        self.drop_refused_registration(&client_ref, reason).await;
                        self.joined.lock().await.remove(&client_ref);
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let (Some(client_ref), Some(binding_id)) =
                (client_ref, result.get("binding_id").and_then(Value::as_str))
            {
                if let Some(joined) = self.joined.lock().await.get_mut(&client_ref) {
                    joined.binding_id = binding_id.to_owned();
                    if let Some(context) = result.get("initial_reply_context") {
                        joined.initial_reply_context = context.clone();
                    }
                }
            }
        }
        self.replayed_generation
            .store(generation, Ordering::Relaxed);
        Ok(())
    }

    async fn call_ready(self: &Arc<Self>, method: &str, params: Value) -> Result<Value> {
        let deadline = Instant::now() + ipc_limit(method);
        let id = self.serial.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let sender = self
            .tx
            .lock()
            .await
            .clone()
            .context("connector went away")?;
        let sent = timeout_at(
            deadline,
            sender.send(json!({"id":id,"method":method,"params":params})),
        )
        .await;
        if !matches!(sent, Ok(Ok(()))) {
            self.pending.lock().await.remove(&id);
            bail!("connector IPC send timed out or disconnected");
        }
        let answer = timeout_at(deadline, rx).await;
        self.pending.lock().await.remove(&id);
        let value = answer
            .context("connector request timed out")??
            .map_err(anyhow::Error::msg)?;
        if method == "register" {
            if let Some(client_ref) = params.get("client_ref").and_then(Value::as_str) {
                let mut registration = params.clone();
                if let Some(object) = registration.as_object_mut() {
                    object.remove("resume");
                }
                // A chat of a client that serves several at once outlives its façade (it is adopted by id) and its
                // id is not stable across restarts: only the others rejoin by themselves. A replay (`resume`) has
                // its record already: only the core's binding id is kept current.
                let binding_id = value.get("binding_id").and_then(Value::as_str);
                if let Some(harness) = registration.get("harness").and_then(Value::as_str) {
                    if params.get("resume") == Some(&json!(true)) {
                        if let Some(binding_id) = binding_id {
                            crate::rejoin::update_binding(
                                &self.profile,
                                harness,
                                client_ref,
                                registration
                                    .get("title")
                                    .and_then(Value::as_str)
                                    .filter(|_| {
                                        registration.get("detachable") != Some(&json!(true))
                                    }),
                                binding_id,
                            );
                        }
                    } else if registration.get("detachable") != Some(&json!(true)) {
                        if let Some(title) = registration.get("title").and_then(Value::as_str) {
                            crate::rejoin::save(
                                &self.profile,
                                harness,
                                client_ref,
                                title,
                                binding_id,
                            );
                        }
                    }
                }
                self.registrations
                    .lock()
                    .await
                    .insert(client_ref.to_owned(), registration);
            }
        }
        if method == "unregister" {
            if let Some(client_ref) = params.get("client_ref").and_then(Value::as_str) {
                self.forget_registration(client_ref).await;
            }
        }
        Ok(value)
    }
}

#[derive(Clone)]
struct Facade {
    profile: Profile,
    ipc: Arc<Ipc>,
    joined: Arc<Mutex<HashMap<String, Joined>>>,
    registry: Arc<Registry>,
    /// Whether this client serves several of its chats at once (from `initialize`): a call that names no
    /// conversation may then be any of them.
    several_chats: Arc<AtomicBool>,
    /// Whether this server has settled if its conversation rejoins by itself (see `rejoin`): once, after it could tell
    /// which conversation it serves.
    rejoin_settled: Arc<AtomicBool>,
    /// Held by a rejoin attempt and by `voice_disconnect`, so a disconnect waits for an attempt in flight and the
    /// attempts after it see that it happened (`rejoin_cancelled`).
    rejoin_lock: Arc<Mutex<()>>,
    /// Set by `voice_disconnect`: this server's conversation no longer rejoins by itself.
    rejoin_cancelled: Arc<AtomicBool>,
}

/// How a rejoin attempt ended.
#[derive(Debug, PartialEq, Eq)]
enum Rejoin {
    /// Joined, refused for good, or nothing left to do.
    Settled,
    /// Failed in a way that may pass (the daemon restarting, an IPC timeout, the previous server's binding not let go
    /// yet): tried again later.
    Retry,
}

/// The waits between rejoin attempts that failed in a way that may pass: about half a minute in all, then it gives up.
const REJOIN_RETRIES: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
];

/// What a refused rejoin means: the conversation was closed or left (its record goes), it cannot connect at all (its
/// agent's settings hold messages back: no retry, the record stays for when they change), or anything else, which may
/// pass.
fn rejoin_refusal(error: &str) -> (Rejoin, bool) {
    if let Some(rest) = error.strip_prefix("CLOSED_BY_CLIENT:") {
        // Held back by the daemon (nobody closed it): the record stays for when it is lifted.
        let reason = rest.split(':').next().unwrap_or_default();
        (Rejoin::Settled, crate::rejoin::closed_for_good(reason))
    } else if error.starts_with("This conversation cannot connect:") {
        (Rejoin::Settled, false)
    } else {
        (Rejoin::Retry, false)
    }
}

#[derive(Clone)]
struct Joined {
    binding_id: String,
    initial_reply_context: Value,
    title: String,
    conversation: Conversation,
    /// Whether messages get in, as the connector last said.
    inbound: Value,
}

/// What `voice_diagnose` knows from this process rather than from the connector.
struct Facts<'a> {
    connector_version: &'a str,
    logs: Value,
    several_chats: bool,
}

/// Only the named fields of an object, so nothing a newer peer adds reaches a diagnosis unread.
fn only(value: Option<&Value>, keys: &[&str]) -> Value {
    match value {
        Some(Value::Object(object)) => keys
            .iter()
            .filter_map(|key| {
                object
                    .get(*key)
                    .map(|field| ((*key).to_owned(), field.clone()))
            })
            .collect::<serde_json::Map<_, _>>()
            .into(),
        _ => Value::Null,
    }
}

/// The `voice_diagnose` answer: versions, the core and its link, and this conversation's route and recent
/// deliveries. Built from named fields only: never message text, a token, a credential or a log line.
fn diagnosis(
    facts: &Facts,
    status: &Value,
    node: &Value,
    binding: Option<(&str, &Joined)>,
    listed: Option<&Value>,
) -> Value {
    let conversation = binding.map(|(name, joined)| {
        json!({"conversation":name,"binding_id":joined.binding_id,"harness":joined.conversation.harness,
            "inbound":only(Some(listed.and_then(|item| item.get("inbound")).unwrap_or(&joined.inbound)), &["ok","limit","reason","remedy"]),
            "known_to_connector":listed.is_some(),
            "working":listed.and_then(|item| item.get("working")),
            "engine":only(listed.and_then(|item| item.get("engine")), &["model","effort","thinking"]),
            "deliveries":listed.and_then(|item| item.get("deliveries")).and_then(Value::as_array)
                .map(|items| items.iter().map(|item| only(Some(item), &["message_id","channel","at","result","read"])).collect::<Vec<_>>()),
            "awaiting_read":listed.and_then(|item| item.get("awaiting_read"))})
    });
    let mut report = json!({
        "versions":{"connector":facts.connector_version,"connector_daemon":status.get("version"),
            "core":node.pointer("/core/version"),"core_api":node.pointer("/core/api"),
            "core_protocol":status.pointer("/core/protocol")},
        "connector":{"reachable":status.get("error").is_none(),"error":status.get("error"),
            "conversations":status.get("bindings").and_then(Value::as_array).map(Vec::len)},
        "core":{"state":node.get("state"),"service":node.get("service"),"job":node.get("job"),"linked":status.get("connected"),
            "failure":only(node.get("failure"), &["key","step","at","message"])},
        "resume":{"blocked":status.get("resume_blocked"),"reason":status.get("resume_block_reason")},
        "conversation":conversation,
        "logs":facts.logs,
    });
    if facts.several_chats {
        report["note"] = json!("Several chats of this client are joined: pass the conversation id voice_connect returned in this chat to see its route and deliveries.");
    }
    report
}

fn closed_note(reason: &str) -> &'static str {
    if reason == "conversation_history_limit" {
        "The connector reached its private conversation history limit and cannot safely restore this older conversation automatically. Its prior state may be unavailable. Call voice_connect again if the user wants to rejoin."
    } else if reason == "state_write_failed" {
        "The connector could not save conversation state and cannot safely restore this older conversation automatically. Call voice_connect again if the user wants to rejoin; confirm the connector can write to its private data folder."
    } else {
        "The user closed this conversation's voice channel. Continue in writing and do not publish speech; call voice_connect again only if the user asks for voice."
    }
}

impl Facade {
    fn several_chats(&self) -> bool {
        self.several_chats.load(Ordering::Relaxed)
    }

    fn new(profile: Profile) -> Self {
        let joined = Arc::new(Mutex::new(HashMap::new()));
        Self {
            ipc: Ipc::new(profile.clone(), joined.clone()),
            registry: Arc::new(Registry::standard(&profile)),
            profile,
            joined,
            several_chats: Arc::new(AtomicBool::new(false)),
            rejoin_settled: Arc::new(AtomicBool::new(false)),
            rejoin_lock: Arc::new(Mutex::new(())),
            rejoin_cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Joins this server's conversation again by itself when it joined before and was not closed or left since (see
    /// `rejoin`): the register call of a replay, which the daemon refuses for a conversation the person or the agent
    /// closed. Only the conversation this server's own call identifies; nothing is launched. `meta` is the current
    /// call's and `tool` its tool, empty and none at `initialize`. Settles once the conversation was identified (or a call
    /// could not name one).
    async fn rejoin_by_itself(
        &self,
        meta: &Value,
        client: &Value,
        client_caps: &Value,
        tool: Option<&str>,
    ) {
        if self.rejoin_settled.load(Ordering::Acquire) || self.several_chats() {
            return;
        }
        let env = |name: &str| std::env::var(name).ok();
        let context = CallContext {
            env: &env,
            meta,
            client,
            client_capabilities: client_caps,
            tool,
            arguments: &Value::Null,
        };
        let identified = self.registry.identify(&context).ok().flatten();
        if identified.is_some() || tool.is_some() {
            self.rejoin_settled.store(true, Ordering::Release);
        }
        let Some(conversation) = identified else {
            return;
        };
        let register = registration_params(&context, &conversation, "", false);
        if self.try_rejoin(&conversation, &register).await == Rejoin::Settled {
            return;
        }
        let facade = self.clone();
        tokio::spawn(async move {
            for wait in REJOIN_RETRIES {
                tokio::time::sleep(wait).await;
                if facade.try_rejoin(&conversation, &register).await == Rejoin::Settled {
                    return;
                }
            }
            tracing::warn!(
                stage = "rejoin",
                result = "gave_up",
                "the conversation could not rejoin voice by itself; voice_connect joins it"
            );
        });
    }

    /// One attempt at rejoining `conversation` from its record (see `rejoin_by_itself`), `register` being what joining
    /// it asks the daemon for. Not after a `voice_disconnect`, nor when it is joined already.
    async fn try_rejoin(&self, conversation: &Conversation, register: &Value) -> Rejoin {
        let _attempt = self.rejoin_lock.lock().await;
        if self.rejoin_cancelled.load(Ordering::Acquire) {
            return Rejoin::Settled;
        }
        let record = crate::rejoin::load(&self.profile, &conversation.harness, &conversation.id);
        let already = self.joined.lock().await.contains_key(&conversation.id);
        let Some(params) = crate::rejoin::rejoin_params(record, already, register.clone()) else {
            return Rejoin::Settled;
        };
        let result = match self.ipc.call("register", params.clone()).await {
            Ok(result) => result,
            Err(error) => {
                // Closed by the person (also while nobody listened: the core refuses the resume), left by the agent, or
                // blocked: the record goes. Anything that may pass is tried again.
                let (outcome, forget) = rejoin_refusal(&error.to_string());
                if forget {
                    crate::rejoin::forget(&self.profile, &conversation.harness, &conversation.id);
                }
                tracing::info!(
                    stage = "rejoin",
                    result = if forget {
                        "closed"
                    } else if outcome == Rejoin::Retry {
                        "retry"
                    } else {
                        "refused"
                    },
                    "the conversation did not rejoin voice by itself"
                );
                return outcome;
            }
        };
        let Some(binding_id) = result.get("binding_id").and_then(Value::as_str) else {
            return Rejoin::Settled;
        };
        let title = params["title"].as_str().unwrap_or_default().to_owned();
        // Renewed: a session that keeps coming back is not swept as one that never did. Until the core answers, the
        // binding it renews is the one recorded.
        let core_binding = Some(binding_id)
            .filter(|id| !id.starts_with("local-"))
            .or_else(|| params["binding_id"].as_str());
        crate::rejoin::save(
            &self.profile,
            &conversation.harness,
            &conversation.id,
            &title,
            core_binding,
        );
        self.joined.lock().await.insert(
            conversation.id.clone(),
            Joined {
                binding_id: binding_id.to_owned(),
                initial_reply_context: result
                    .get("initial_reply_context")
                    .cloned()
                    .unwrap_or(Value::Null),
                title,
                conversation: conversation.clone(),
                inbound: result.get("inbound").cloned().unwrap_or(Value::Null),
            },
        );
        tracing::info!(
            stage = "rejoin",
            result = "joined",
            "the conversation rejoined voice by itself"
        );
        Rejoin::Settled
    }

    async fn refresh_binding_ids(&self, status: &Value) {
        let detachable = self.several_chats();
        let Some(bindings) = status.pointer("/bindings").and_then(Value::as_array) else {
            return;
        };
        let mut joined = self.joined.lock().await;
        for item in bindings {
            let (Some(client_ref), Some(binding_id)) = (
                item.get("client_ref").and_then(Value::as_str),
                item.get("binding_id").and_then(Value::as_str),
            ) else {
                continue;
            };
            if let Some(binding) = joined.get_mut(client_ref) {
                // The binding is alive: its record is renewed (or recreated, if lost), so a conversation joined for
                // longer than the record's age is not swept as one that never came back.
                crate::rejoin::update_binding(
                    &self.profile,
                    &binding.conversation.harness,
                    client_ref,
                    (!detachable).then_some(binding.title.as_str()),
                    binding_id,
                );
                binding.binding_id = binding_id.to_owned();
                if let Some(context) = item.get("initial_reply_context") {
                    binding.initial_reply_context = context.clone();
                }
            }
        }
    }

    async fn has_active_binding(&self, status: &Value, named: Option<&str>) -> bool {
        let Some(bindings) = status.pointer("/bindings").and_then(Value::as_array) else {
            return false;
        };
        let joined = self.joined.lock().await;
        if let Some(name) = named {
            joined.contains_key(name)
                && bindings
                    .iter()
                    .any(|binding| binding.get("client_ref").and_then(Value::as_str) == Some(name))
        } else {
            joined.keys().any(|name| {
                bindings.iter().any(|binding| {
                    binding.get("client_ref").and_then(Value::as_str) == Some(name.as_str())
                })
            })
        }
    }

    async fn invoke(
        &self,
        name: &str,
        args: Value,
        meta: Value,
        client: Value,
        client_caps: Value,
    ) -> Result<Value> {
        // Several chats share this server and the call names none: the call itself may still tell which chat it is
        // (`Harness::identify` on this tool call). That chat is the call's, joined or not; a call that says it is a
        // chat but not which one fails with that error rather than falling to another chat.
        let mut args = args;
        if self.several_chats()
            && !matches!(name, "voice_connect" | "voice_pair_device")
            && args
                .get("conversation")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        {
            let env = |name: &str| std::env::var(name).ok();
            let call = CallContext {
                env: &env,
                meta: &meta,
                client: &client,
                client_capabilities: &client_caps,
                tool: Some(name),
                arguments: &args,
            };
            if let Some(conversation) = self.registry.identify(&call)? {
                args["conversation"] = json!(conversation.id);
            }
        }
        match name {
            "voice_connect" => {
                let env = |name: &str| std::env::var(name).ok();
                let call = CallContext {
                    env: &env,
                    meta: &meta,
                    client: &client,
                    client_capabilities: &client_caps,
                    tool: Some(name),
                    arguments: &args,
                };
                let conversation = self
                    .registry
                    .identify(&call)?
                    .ok_or_else(|| anyhow::anyhow!("{}", adapters::unidentified(Some(&client))))?;
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .context("voice_connect needs a title: pass a short label of what this conversation is about")?;
                let title = title.chars().take(200).collect::<String>();
                let several = self.several_chats();
                if !several {
                    let old: Vec<_> = self
                        .joined
                        .lock()
                        .await
                        .iter()
                        .filter(|(thread, _)| thread.as_str() != conversation.id)
                        .map(|(thread, joined)| (thread.clone(), joined.binding_id.clone()))
                        .collect();
                    for (thread, binding_id) in old {
                        let _ = self
                            .ipc
                            .call(
                                "unregister",
                                json!({"binding_id":binding_id,"client_ref":thread}),
                            )
                            .await;
                        self.joined.lock().await.remove(&thread);
                    }
                }
                let id = conversation.id.clone();
                let params = registration_params(&call, &conversation, &title, several);
                let result = self.ipc.call("register", params).await?;
                let binding_id = result
                    .get("binding_id")
                    .and_then(Value::as_str)
                    .context("connector omitted binding ID")?;
                let inbound = result.get("inbound").cloned().unwrap_or(Value::Null);
                self.joined.lock().await.insert(
                    id.clone(),
                    Joined {
                        binding_id: binding_id.to_owned(),
                        initial_reply_context: result
                            .get("initial_reply_context")
                            .cloned()
                            .unwrap_or(Value::Null),
                        title: title.clone(),
                        conversation: conversation.clone(),
                        inbound: inbound.clone(),
                    },
                );
                let pushed = result.get("delivery") != Some(&json!("get_messages"));
                let connector = self
                    .ipc
                    .call("status", json!({}))
                    .await
                    .unwrap_or_else(|_| json!({}));
                let mut response = json!({
                    "status":if result.get("pending") == Some(&json!(true)) {"joining"} else {"joined"},
                    "harness":conversation.harness,"conversation":id,"binding_id":binding_id,
                    "delivery":if pushed {"push"} else {"get_messages"},"reachable":result.get("connected"),
                    "epoch":result.get("epoch"),"initial_reply_context":result.get("initial_reply_context"),
                    "inbound":inbound,
                    "local_only":"This conversation is on this machine's core and can be reached by any device paired with this machine that can reach its address, including another computer on the same LAN. If the person asks for a device pairing code, call voice_pair_device and show it; the person enters it in their app.",
                    "version":self.profile.connector_version(),"connector_version":connector.get("version")
                });
                let reason = inbound.get("reason").and_then(Value::as_str);
                if !pushed {
                    response["voice_in"] = json!({"supported":true,"via":"get_messages",
                        "speak_with":result.get("initial_reply_context"),
                        "reason":format!("Voice cannot be put into this conversation by itself: {}", reason.unwrap_or("this harness offers no way to put a message into it.")),
                        "how":"Call get_messages to read what the person says, at the start of each turn and between steps, then acknowledge each message ID after processing it."});
                } else if let Some(reason) = reason {
                    response["voice_in"] = json!(format!("Voice reaches this conversation by itself, but not yet ({reason}): until then nothing is sent."));
                }
                if several {
                    response["speak_first"] = json!(format!("Other chats of this client can join too. Remember this chat's conversation id ({id}): voice_status, voice_disconnect and get_messages need it when several chats are joined. To speak before the person has said anything by voice, call voice_say with conversation \"{id}\" and no session_id. To answer a voice message, use its session_id and revision as usual."));
                }
                Ok(response)
            }
            "voice_status" => {
                let named = args
                    .get("conversation")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty());
                if let Some(name) = named {
                    self.adopt_by_id(name).await;
                }
                let status = self.ipc.call("status", json!({})).await?;
                self.refresh_binding_ids(&status).await;
                let closed_now = status
                    .get("closed_by_client")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let closed_titles = {
                    let joined = self.joined.lock().await;
                    closed_now
                        .iter()
                        .filter_map(|item| {
                            item.as_str().and_then(|name| {
                                joined
                                    .get(name)
                                    .map(|binding| (name.to_owned(), binding.title.clone()))
                            })
                        })
                        .collect::<HashMap<_, _>>()
                };
                let closed_reasons = status
                    .get("closed_reasons")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                for item in &closed_now {
                    if let Some(name) = item.as_str() {
                        self.ipc.forget_registration(name).await;
                        self.joined.lock().await.remove(name);
                    }
                }
                if let Some(name) =
                    named.filter(|name| closed_now.iter().any(|item| item.as_str() == Some(*name)))
                {
                    let reason = closed_reasons
                        .get(name)
                        .and_then(Value::as_str)
                        .unwrap_or("closed_from_client");
                    return Ok(
                        json!({"joined":false,"conversation":name,"reachable":status.get("connected"),
                        "connector":status,"closed_by_client":true,"note":closed_note(reason)}),
                    );
                }
                if status.get("resume_blocked") == Some(&json!(true))
                    && !self.has_active_binding(&status, named).await
                {
                    return Ok(json!({"joined":false,"conversation":named,
                        "reachable":status.get("connected"),"connector":status,
                        "note":closed_note(status.pointer("/resume_block_reason").and_then(Value::as_str).unwrap_or("conversation_history_limit"))}));
                }
                if named.is_none() && self.several_chats() && !self.joined.lock().await.is_empty() {
                    let conversations = self.joined.lock().await.values().map(|binding| json!({"title":binding.title,"harness":binding.conversation.harness})).collect::<Vec<_>>();
                    return Ok(
                        json!({"joined":Value::Null,"conversation":Value::Null,"reachable":status.get("connected"),"connector":status,
                        "conversations":conversations,"closed_by_client":closed_now.iter().filter_map(|item| item.as_str()).map(|name| json!({
                            "title":closed_titles.get(name),"note":closed_note(closed_reasons.get(name).and_then(Value::as_str).unwrap_or("closed_from_client"))
                        })).collect::<Vec<_>>(),
                        "note":"Chats of this client are joined, and this call does not say which chat is asking. If voice_connect returned a conversation id in this chat, pass it as conversation to ask about this one; if it never did, this chat is not joined."}),
                    );
                }
                let chosen = self.pick(named).await?;
                if let Some(name) = chosen {
                    let binding = self
                        .joined
                        .lock()
                        .await
                        .get(&name)
                        .cloned()
                        .context("conversation disappeared")?;
                    let daemon_binding = status
                        .pointer("/bindings")
                        .and_then(Value::as_array)
                        .and_then(|items| {
                            items.iter().find(|item| {
                                item.get("client_ref").and_then(Value::as_str)
                                    == Some(name.as_str())
                            })
                        });
                    let inbound = daemon_binding
                        .and_then(|item| item.get("inbound"))
                        .unwrap_or(&binding.inbound);
                    Ok(
                        json!({"joined":true,"conversation":name,"binding_id":binding.binding_id,"harness":binding.conversation.harness,
                        "reachable":status.get("connected"),"connector":status,"inbound":inbound}),
                    )
                } else {
                    Ok(
                        json!({"joined":false,"conversation":Value::Null,"reachable":status.get("connected"),"connector":status,
                            "closed_by_client":closed_now.iter().filter_map(|item| item.as_str()).map(|name| json!({
                                "title":closed_titles.get(name),"note":closed_note(closed_reasons.get(name).and_then(Value::as_str).unwrap_or("closed_from_client"))
                            })).collect::<Vec<_>>()}),
                    )
                }
            }
            "voice_diagnose" => {
                let named = args
                    .get("conversation")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty());
                if let Some(name) = named {
                    self.adopt_by_id(name).await;
                }
                // Read-only: a connector that does not answer is itself a finding, not a failure of this tool.
                let status = match self.ipc.call("status", json!({"deliveries":true})).await {
                    Ok(status) => {
                        self.refresh_binding_ids(&status).await;
                        status
                    }
                    Err(error) => json!({"error":error.to_string()}),
                };
                let node = crate::service::node_status(&self.profile).await;
                let chosen = match self.pick(named).await {
                    Ok(chosen) => chosen,
                    Err(_) if named.is_none() => None,
                    Err(error) => return Err(error),
                };
                let binding = match &chosen {
                    Some(name) => self.joined.lock().await.get(name).cloned(),
                    None => None,
                };
                let listed = chosen.as_deref().and_then(|name| {
                    status
                        .pointer("/bindings")
                        .and_then(Value::as_array)
                        .and_then(|items| {
                            items
                                .iter()
                                .find(|item| item["client_ref"].as_str() == Some(name))
                        })
                });
                let layout = crate::service::layout::Layout::from_profile(&self.profile);
                Ok(diagnosis(
                    &Facts {
                        connector_version: self.profile.connector_version(),
                        logs: json!({"connector":layout.connector_log(),"core":layout.core_log(),"core_output":layout.core_output()}),
                        several_chats: chosen.is_none() && self.several_chats(),
                    },
                    &status,
                    &node,
                    chosen.as_deref().zip(binding.as_ref()),
                    listed,
                ))
            }
            "get_messages" => {
                let named = args
                    .get("conversation")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if let Some(name) = named {
                    self.adopt_by_id(name).await;
                }
                let chosen = self.pick(named).await?.context("not connected")?;
                let joined = self
                    .joined
                    .lock()
                    .await
                    .get(&chosen)
                    .cloned()
                    .context("not connected")?;
                let mut request = json!({"binding_id":joined.binding_id,"client_ref":chosen,
                    "operation":args.get("operation").and_then(Value::as_str).unwrap_or("get")});
                if let Some(after) = args.get("after") {
                    request["after"] = after.clone();
                }
                if let Some(ids) = args.get("ack_ids") {
                    request["ack_ids"] = ids.clone();
                }
                self.ipc.call("get_messages", request).await
            }
            "voice_say" => {
                let named = args
                    .get("conversation")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty());
                if let Some(name) = named {
                    self.adopt_by_id(name).await;
                }
                let status = self.ipc.call("status", json!({})).await?;
                self.refresh_binding_ids(&status).await;
                let closed_now = status
                    .get("closed_by_client")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let closed_reasons = status
                    .get("closed_reasons")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let closed_name = named
                    .filter(|name| closed_now.iter().any(|item| item.as_str() == Some(*name)))
                    .map(str::to_owned)
                    .or_else(|| {
                        (named.is_none()
                            && status
                                .pointer("/bindings")
                                .and_then(Value::as_array)
                                .is_none_or(Vec::is_empty))
                        .then(|| closed_now.iter().find_map(Value::as_str).map(str::to_owned))
                        .flatten()
                    });
                if let Some(name) = closed_name {
                    self.ipc.forget_registration(&name).await;
                    self.joined.lock().await.remove(&name);
                    let reason = closed_reasons
                        .get(&name)
                        .and_then(Value::as_str)
                        .unwrap_or("closed_from_client");
                    bail!("{}", closed_note(reason));
                }
                if status.get("resume_blocked") == Some(&json!(true))
                    && !self.has_active_binding(&status, named).await
                {
                    bail!(
                        "{}",
                        closed_note(
                            status
                                .pointer("/resume_block_reason")
                                .and_then(Value::as_str)
                                .unwrap_or("conversation_history_limit")
                        )
                    );
                }
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .context("text required")?;
                let event_id = args.get("event_id").and_then(Value::as_str);
                let utterance_id = args.get("utterance_id").and_then(Value::as_str);
                if event_id.is_some() != utterance_id.is_some()
                    || event_id.is_some_and(str::is_empty)
                    || utterance_id.is_some_and(str::is_empty)
                {
                    bail!("voice_say retry requires nonempty event_id and utterance_id together");
                }
                let supplied_session = args.get("session_id").and_then(Value::as_str);
                let named_binding = if let Some(name) = named {
                    self.joined.lock().await.get(name).cloned()
                } else {
                    None
                };
                let initial = named_binding
                    .as_ref()
                    .map(|joined| &joined.initial_reply_context);
                let (session_id, revision, epoch) = if let (
                    Some(session),
                    Some(revision),
                    Some(epoch),
                ) = (
                    supplied_session,
                    args.get("revision").and_then(Value::as_i64),
                    args.get("epoch").and_then(Value::as_u64),
                ) {
                    (session.to_owned(), revision, epoch)
                } else if supplied_session.is_none()
                    && args.get("revision").is_none()
                    && args.get("epoch").is_none()
                {
                    let context = initial.context("voice_say needs the message's session_id, revision and epoch, or a conversation with initial_reply_context")?;
                    (
                        context["session_id"]
                            .as_str()
                            .context("initial session_id missing")?
                            .to_owned(),
                        context["revision"]
                            .as_i64()
                            .context("initial revision missing")?,
                        context["epoch"].as_u64().context("initial epoch missing")?,
                    )
                } else {
                    bail!("voice_say needs the message's session_id, revision and epoch together");
                };
                let turn_route = self.several_chats() && named.is_none();
                let mut publish = json!({"session_id":session_id,"revision":revision,"epoch":epoch,"text":text,
                    "event_id":args.get("event_id"),"utterance_id":args.get("utterance_id"),"language":args.get("language")});
                if turn_route {
                    publish["client_refs"] =
                        json!(self.joined.lock().await.keys().cloned().collect::<Vec<_>>());
                    publish["adopt_orphans"] = json!(true);
                } else {
                    let chosen = self.pick(named).await?.context("not connected")?;
                    let joined = self
                        .joined
                        .lock()
                        .await
                        .get(&chosen)
                        .cloned()
                        .context("not connected")?;
                    publish["binding_id"] = json!(joined.binding_id);
                    publish["client_ref"] = json!(chosen);
                }
                let result = match self.ipc.call("publish", publish).await {
                    Ok(result) => result,
                    Err(error) => {
                        let detail = error.to_string();
                        if let Some(rest) = detail.strip_prefix("CLOSED_BY_CLIENT:") {
                            let mut parts = rest.splitn(2, ':');
                            let reason = parts.next().unwrap_or("closed_from_client");
                            if let Some(name) = parts.next() {
                                self.ipc.drop_refused_registration(name, reason).await;
                                self.joined.lock().await.remove(name);
                            }
                            bail!("{}", closed_note(reason));
                        }
                        return Err(error);
                    }
                };
                let adopted = result
                    .pointer("/adopted/client_ref")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(adopted) = &adopted {
                    self.adopt_by_id(adopted).await;
                }
                if result.get("text_saved") == Some(&json!(true)) {
                    Ok(json!({"status":"published","text_saved":true,"audio":result.get("status")}))
                } else {
                    if adopted.is_some() {
                        let mut response = result;
                        if let Some(fields) = response.as_object_mut() {
                            fields.remove("adopted");
                        }
                        Ok(response)
                    } else {
                        Ok(result)
                    }
                }
            }
            "voice_disconnect" => {
                let named = args
                    .get("conversation")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty());
                if let Some(name) = named {
                    self.adopt_by_id(name).await;
                }
                if self.several_chats() && named.is_none() {
                    bail!("Several chats of this client may be joined; pass the conversation id voice_connect returned in this chat.");
                }
                // Leaving is for good, whatever the daemon answers: a rejoin in flight is waited for, none follows, and
                // the record goes before the daemon is asked, also when this conversation is not joined (yet).
                let _rejoin = self.rejoin_lock.lock().await;
                if !self.several_chats() {
                    self.rejoin_cancelled.store(true, Ordering::Release);
                }
                let chosen = self.pick(named).await?;
                let joined =
                    match &chosen {
                        Some(chosen) => self.joined.lock().await.get(chosen).map(|binding| {
                            (binding.binding_id.clone(), binding.conversation.clone())
                        }),
                        None => None,
                    };
                let leaving = match &joined {
                    Some((_, conversation)) => Some(conversation.clone()),
                    None if !self.several_chats() => {
                        let env = |name: &str| std::env::var(name).ok();
                        let call = CallContext {
                            env: &env,
                            meta: &meta,
                            client: &client,
                            client_capabilities: &client_caps,
                            tool: Some(name),
                            arguments: &args,
                        };
                        self.registry.identify(&call).ok().flatten()
                    }
                    None => None,
                };
                if let Some(conversation) = leaving {
                    crate::rejoin::forget(&self.profile, &conversation.harness, &conversation.id);
                }
                let (Some(chosen), Some((id, _))) = (chosen, joined) else {
                    bail!("not connected");
                };
                let result = self
                    .ipc
                    .call("unregister", json!({"binding_id":id,"client_ref":chosen}))
                    .await?;
                self.joined.lock().await.remove(&chosen);
                Ok(
                    json!({"status":"left","conversation":chosen,"reachable":result.get("connected")}),
                )
            }
            "voice_pair_device" => {
                let answer =
                    crate::pairing::device_answer(self.ipc.call("pair_device", json!({})).await?)?;
                Ok(Value::String(crate::pairing::device_text(&answer)?))
            }
            _ => bail!("unknown tool"),
        }
    }

    async fn pick(&self, named: Option<&str>) -> Result<Option<String>> {
        let joined = self.joined.lock().await;
        if let Some(name) = named {
            if joined.contains_key(name) {
                return Ok(Some(name.to_owned()));
            }
            bail!("unknown conversation");
        }
        if joined.len() == 1 {
            return Ok(joined.keys().next().cloned());
        }
        if joined.is_empty() {
            return Ok(None);
        }
        let titles = joined
            .values()
            .map(|binding| format!("\"{}\"", binding.title))
            .collect::<Vec<_>>()
            .join(", ");
        bail!("Several chats of this client are joined ({titles}); pass conversation: the id voice_connect returned in this chat.")
    }

    /// A conversation another façade of this client left, taken over by its id: only by a façade serving several chats,
    /// whose conversations outlive it.
    async fn adopt_by_id(&self, name: &str) {
        if !self.several_chats() {
            return;
        }
        if self.joined.lock().await.contains_key(name) {
            return;
        }
        let Ok(result) = self.ipc.call("adopt", json!({"client_ref":name})).await else {
            return;
        };
        let Some(binding_id) = result.get("binding_id").and_then(Value::as_str) else {
            return;
        };
        let Some(harness) = result.get("harness").and_then(Value::as_str) else {
            return;
        };
        let conversation = Conversation {
            harness: harness.to_owned(),
            id: name.to_owned(),
            agent: Agent::from_json(result.get("agent")),
        };
        let title = result
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let registration = json!({"client_ref":name,"harness":conversation.harness,"thread":name,
            "title":title,"detachable":true,"agent":conversation.agent.to_json()});
        self.ipc.remember_registration(registration).await;
        self.joined.lock().await.insert(
            name.to_owned(),
            Joined {
                binding_id: binding_id.to_owned(),
                initial_reply_context: result
                    .get("initial_reply_context")
                    .cloned()
                    .unwrap_or(Value::Null),
                title,
                conversation,
                inbound: result.get("inbound").cloned().unwrap_or(Value::Null),
            },
        );
    }
}

fn tools() -> Vec<Tool> {
    let spec = [
        ("voice_connect", "Connect this conversation to voice. Only on an explicit request to join or enable voice. What the person says is put into this conversation by itself whenever this harness allows it; when it does not, the reply's voice_in says to read it with get_messages. The reply includes the core's initial_reply_context for speaking first. If its inbound.ok is false, explain inbound's reason and remedy without changing settings unasked.", json!({"title":{"type":"string","minLength":1,"description":"Required, not blank: a short label of what this conversation is about"},"tag":{"type":"string","description":"Only when a voice_connect answer asks for it: the tag that answer gave"}}), vec!["title"]),
        ("voice_say", "Publish a spoken reply with the session_id, revision and epoch from the message tag. The spoken reply is self-contained: never defer content to the written reply; one reply per message, the whole answer; one topic at a time; follow the style= tag and the server instructions. To speak first, pass conversation and use the initial_reply_context from voice_connect. Replies in one epoch play in publication order: only checkpoints during long work come in between. For an idempotent retry, reuse both event_id and utterance_id unchanged. A reply published while the person is speaking is held: it plays if they say nothing, and their next message says if they did not hear it; held for more than about 30 seconds it is dropped and comes back as an unheard note. A saved reply is not proof it was heard.", json!({"text":{"type":"string"},"session_id":{"type":"string"},"revision":{"type":"integer","minimum":0},"epoch":{"type":"integer","minimum":0},"conversation":{"type":"string","description":"The conversation id voice_connect returned in this chat: to speak first"},"event_id":{"type":"string","description":"Supply with utterance_id and reuse both unchanged on retry"},"utterance_id":{"type":"string","description":"Supply with event_id and reuse both unchanged on retry"},"language":{"type":"string","description":"The language of the reply, as a code: es, en, fr, it, pt or hi are the ones known now; the room decides what it speaks"}}), vec!["text"]),
        ("get_messages", "Call it when voice_connect's voice_in says so, at the start of each turn and between steps, or whenever you expect a message you have not seen. Read, in order, this conversation's input that has not reached it by itself: everything when this harness cannot receive input, otherwise only what injection could not deliver. Messages include stable IDs, full notice evidence, an envelope (tag line) and a journal position. Pass ack_ids only after consuming them. Without an acknowledgement, a claimed message is returned again; after is a journal position, not an acknowledgement.", json!({"conversation":{"type":"string","description":"Conversation id when several chats are joined"},"operation":{"type":"string","description":"get (default) or check"},"after":{"type":"integer","minimum":0},"ack_ids":{"type":"array","items":{"type":"string"}}}), vec![]),
        ("voice_disconnect", "Leave voice. The conversation and its work continue in writing.", json!({"conversation":{"type":"string","description":"Only when several chats of this client are joined: the conversation id voice_connect returned in this chat"}}), vec![]),
        ("voice_pair_device", "Generate a one-time code to pair the person's device (the desktop app or a browser) with this machine. When the person asks for a code or asks to pair their device, call this tool and show its code, QR, validity and address as returned. Do not ask the person to generate the device code. Never call it on your own initiative.", json!({}), vec![]),
        ("voice_status", "Whether voice can currently reach this conversation.", json!({"conversation":{"type":"string","description":"Only when several chats of this client are joined: the conversation id voice_connect returned in this chat"}}), vec![]),
        ("voice_diagnose", "Read-only diagnostics for when something does not arrive or is not heard: versions, the core and its link, this conversation's harness and whether messages get into it (and why not), its last deliveries and whether each was read, and where the logs are. Never message text, keys or tokens. Changes nothing. When the person says Sidevoice is not working, you can also read this machine's Sidevoice logs at the locations it reports. If the problem seems to be in their app, ask them to copy the app's logs from its logs viewer in Settings and paste them here; you cannot fetch app logs or crash reports yourself.", json!({"conversation":{"type":"string","description":"Only when several chats of this client are joined: the conversation id voice_connect returned in this chat"}}), vec![]),
    ];
    // No `additionalProperties: false`: an argument this server does not know (an agent's own, or one a newer server
    // added) is ignored, never refused, by the server or by a client that checks calls against the schema.
    spec.into_iter()
        .map(|(name, description, properties, required)| {
            let schema = json!({"type":"object","properties":properties,"required":required});
            Tool::new(name, description, schema.as_object().unwrap().clone())
        })
        .collect()
}

fn prompt_text(args: Option<&serde_json::Map<String, Value>>) -> String {
    let title = args
        .and_then(|values| values.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let title = if title.is_empty() {
        "a short label of what this conversation is about".to_owned()
    } else {
        serde_json::to_string(title)
            .unwrap_or_else(|_| "a short label of what this conversation is about".into())
    };
    format!("Join voice with this conversation and keep it reachable.\n\n1. Call voice_status. If it reports joined and reachable (or local_only), say so in one line and stop.\n2. Call voice_connect with the title {title}. If it returns local_only, relay that note in one line and continue.\n3. Tell the user in one line whether voice can reach this conversation. If inbound.ok is false, relay inbound.reason and offer inbound.remedy in your own words, including what safeguard it removes; change nothing yourself.\n\nNothing else is registered: voice learns that a message was read and whether this conversation is working from what the harness itself records about it. How to behave once joined is in this server's instructions.")
}

impl ServerHandler for Facade {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(Default::default());
        capabilities.prompts = Some(Default::default());
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new(
                "sidevoice",
                self.profile.connector_version(),
            ))
            .with_instructions(INSTRUCTIONS)
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<InitializeResult, McpError> {
        let client = serde_json::to_value(&request.client_info).unwrap_or_else(|_| json!({}));
        let client_caps = serde_json::to_value(&request.capabilities).unwrap_or_else(|_| json!({}));
        let several = self.registry.hosts_several_chats(&client, &client_caps);
        self.several_chats.store(several, Ordering::Relaxed);
        context.peer.set_peer_info(request.clone());
        let facade = self.clone();
        let caps = client_caps.clone();
        tokio::spawn(async move {
            crate::rejoin::sweep(
                &facade.profile,
                std::time::SystemTime::now(),
                crate::rejoin::MAX_AGE,
            );
            facade
                .rejoin_by_itself(&json!({}), &client, &caps, None)
                .await;
        });
        self.negotiate_initialize(&request)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        tools().into_iter().find(|tool| tool.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, McpError> {
        let args = Value::Object(request.arguments.unwrap_or_default());
        let meta = call_meta(&context.meta, request.meta);
        let client = context
            .client_info()
            .and_then(|value| serde_json::to_value(value).ok())
            .unwrap_or_else(|| json!({}));
        let client_caps = context
            .client_capabilities()
            .and_then(|value| serde_json::to_value(value).ok())
            .unwrap_or_else(|| json!({}));
        self.rejoin_by_itself(&meta, &client, &client_caps, Some(&request.name))
            .await;
        let result = self
            .invoke(&request.name, args, meta, client, client_caps)
            .await;
        let value = match result {
            Ok(Value::String(text)) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Ok(value) => CallToolResult::success(vec![ContentBlock::text(value.to_string())]),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error.to_string())]),
        };
        Ok(value.into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListPromptsResult, McpError> {
        let prompt: Prompt = serde_json::from_value(json!({"name":"voice-join","description":"Connect this conversation to the user's Sidevoice voice.","arguments":[{"name":"title","description":"Title for this conversation","required":true}]}))
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(ListPromptsResult::with_all_items(vec![prompt]))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetPromptResponse, McpError> {
        if request.name != "voice-join" {
            return Err(McpError::invalid_params("unknown prompt", None));
        }
        let message = prompt_text(request.arguments.as_ref());
        Ok(GetPromptResult::new(vec![PromptMessage::new_text(Role::User, message)]).into())
    }
}

/// Set by the agents' health check (`agents.rs`): the server is started only for the handshake and the tool list,
/// neither of which reaches the daemon, so it must not start one (or fail because a person stopped it).
pub const HEALTH_CHECK: &str = "SIDEVOICE_HEALTH_CHECK";

pub async fn run(profile: Profile) -> Result<()> {
    if std::env::var_os(HEALTH_CHECK).is_none() {
        crate::service::ensure_connector(&profile).await?;
    }
    // rmcp reads the client's identity into closed types (an icon's `theme` is `light` or `dark` only), and a value
    // it does not know fails the whole `initialize`, or drops a call's client info. Each message passes through
    // `tolerant_message` first, which keeps of the client info only what Sidevoice reads.
    let (to_rmcp, from_agent) = tokio::io::duplex(1 << 20);
    tokio::spawn(forward_tolerantly(tokio::io::stdin(), from_agent));
    let service = Facade::new(profile)
        .serve((to_rmcp, tokio::io::stdout()))
        .await?;
    service.waiting().await?;
    Ok(())
}

/// The agent's messages, one JSON-RPC message per line, each through `tolerant_message`, until the agent closes them.
async fn forward_tolerantly(
    agent: impl tokio::io::AsyncRead + Unpin,
    mut rmcp: impl tokio::io::AsyncWrite + Unpin,
) {
    use tokio::io::AsyncBufReadExt;
    let mut reader = BufReader::new(agent);
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(reader.read_until(b'\n', &mut line).await, Ok(1..)) {
            break;
        }
        if rmcp.write_all(&tolerant_message(&line)).await.is_err() {
            break;
        }
    }
}

/// One line from the agent as rmcp is to read it: a client info (`initialize`'s `clientInfo`, a call's
/// `_meta["io.modelcontextprotocol/clientInfo"]`) is kept to the text fields Sidevoice reads, its name and version
/// among them, so that nothing a newer client adds to it (an icon theme rmcp does not know) refuses the message.
/// Anything that is not a JSON object passes as it came.
fn tolerant_message(line: &[u8]) -> Vec<u8> {
    let Ok(mut message) = serde_json::from_slice::<Value>(line) else {
        return line.to_vec();
    };
    let Some(params) = message.get_mut("params") else {
        return line.to_vec();
    };
    let mut changed = false;
    for pointer in ["/clientInfo", "/_meta/io.modelcontextprotocol~1clientInfo"] {
        if let Some(info) = params.pointer_mut(pointer) {
            let kept = client_info(info);
            if *info != kept {
                *info = kept;
                changed = true;
            }
        }
    }
    if !changed {
        return line.to_vec();
    }
    let mut out = message.to_string().into_bytes();
    out.push(b'\n');
    out
}

/// A client's identity, as the protocol defines it (`Implementation`), kept to its text fields; one without a name
/// or a version is left for rmcp to judge.
fn client_info(raw: &Value) -> Value {
    if !["name", "version"]
        .iter()
        .all(|key| raw.get(key).is_some_and(Value::is_string))
    {
        return raw.clone();
    }
    let kept = ["name", "title", "version", "description", "websiteUrl"]
        .iter()
        .filter_map(|key| {
            raw.get(key)
                .filter(|value| value.is_string())
                .map(|value| (key.to_string(), value.clone()))
        })
        .collect();
    Value::Object(kept)
}

/// A tool call's `_meta`, as the agent sent it. rmcp moves the request's `_meta` into its context before the handler
/// runs (`context.meta`), so that is where an agent's per-call identity is (a harness may name the conversation in it
/// on every call). What the params still carry is merged over it.
/// What the daemon is asked to register for `conversation`: joining by voice_connect and rejoining by itself ask the
/// same.
fn registration_params(
    call: &CallContext,
    conversation: &Conversation,
    title: &str,
    several: bool,
) -> Value {
    let id = &conversation.id;
    json!({
        "client_ref":id,"harness":conversation.harness,"thread":id,"title":title,
        "endpoint":adapters::endpoint(call),"detachable":several,
        "agent":conversation.agent.to_json()
    })
}

fn call_meta(context: &impl serde::Serialize, params: Option<impl serde::Serialize>) -> Value {
    let mut meta = serde_json::to_value(context)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    if let (Some(meta), Some(Value::Object(params))) = (
        meta.as_object_mut(),
        params.and_then(|params| serde_json::to_value(params).ok()),
    ) {
        meta.extend(params);
    }
    meta
}

#[cfg(test)]
mod tests {
    use super::{
        closed_note, diagnosis, ipc_limit, rejoin_refusal, tools, Agent, Conversation, Facts,
        Joined, Rejoin, INSTRUCTIONS,
    };
    use rmcp::model::InitializeRequestParams;
    use serde_json::{json, Value};
    use std::time::Duration;

    #[test]
    fn a_rejoin_refused_as_closed_forgets_its_record_and_only_a_failure_that_may_pass_is_retried() {
        assert_eq!(
            rejoin_refusal("CLOSED_BY_CLIENT:binding_closed:s1"),
            (Rejoin::Settled, true)
        );
        assert_eq!(
            rejoin_refusal("CLOSED_BY_CLIENT:left_by_agent:s1"),
            (Rejoin::Settled, true)
        );
        for held in [
            "CLOSED_BY_CLIENT:conversation_history_limit:s1",
            "CLOSED_BY_CLIENT:state_write_failed:s1",
        ] {
            assert_eq!(rejoin_refusal(held), (Rejoin::Settled, false), "{held}");
        }
        assert_eq!(
            rejoin_refusal("This conversation cannot connect: held back. Allow it."),
            (Rejoin::Settled, false)
        );
        for passing in [
            "connector request timed out",
            "connector went away",
            "binding belongs to another façade",
        ] {
            assert_eq!(rejoin_refusal(passing), (Rejoin::Retry, false), "{passing}");
        }
    }

    #[test]
    fn voice_connect_requires_a_non_blank_title() {
        let connect = tools()
            .into_iter()
            .find(|tool| tool.name == "voice_connect")
            .unwrap();
        assert_eq!(connect.input_schema["required"], json!(["title"]));
        assert_eq!(connect.input_schema["properties"]["title"]["minLength"], 1);
        assert!(!schema_lets_through(&connect.input_schema, &json!({})));
        assert!(schema_lets_through(
            &connect.input_schema,
            &json!({"title": "x"})
        ));
    }

    #[test]
    fn device_code_instructions_say_when_to_call_it() {
        assert!(INSTRUCTIONS.contains("call voice_pair_device"));
        assert!(INSTRUCTIONS.contains("do not ask the person to generate a device code"));
        let device = tools()
            .into_iter()
            .find(|tool| tool.name.as_ref() == "voice_pair_device")
            .unwrap();
        assert!(device
            .description
            .as_deref()
            .unwrap_or("")
            .contains("Generate"));
    }

    /// Whether a client that checks a call against `schema` (the keywords these schemas use: `required`, each
    /// property's `type` and `enum`, `additionalProperties: false`) lets `arguments` through.
    fn schema_lets_through(schema: &serde_json::Map<String, Value>, arguments: &Value) -> bool {
        let arguments = arguments.as_object().unwrap();
        let properties = schema["properties"].as_object().unwrap();
        let required = schema["required"].as_array().unwrap();
        required
            .iter()
            .all(|name| arguments.contains_key(name.as_str().unwrap()))
            && arguments
                .iter()
                .all(|(name, value)| match properties.get(name) {
                    None => schema.get("additionalProperties") != Some(&json!(false)),
                    Some(property) => {
                        let typed = match property["type"].as_str() {
                            Some("string") => value.is_string(),
                            Some("integer") => value.is_i64(),
                            _ => true,
                        };
                        typed
                            && property["enum"]
                                .as_array()
                                .is_none_or(|values| values.contains(value))
                    }
                })
    }

    /// No tool refuses an argument it does not know, or a value a closed list would not name, in the server or in a
    /// client that checks calls against the schema: a reply in a language the core learns later goes through.
    #[test]
    fn no_tool_schema_refuses_an_argument_or_a_value_it_does_not_know() {
        for tool in tools() {
            assert_eq!(
                tool.input_schema.get("additionalProperties"),
                None,
                "{}",
                tool.name
            );
            for (name, property) in tool.input_schema["properties"].as_object().unwrap() {
                assert_eq!(property.get("enum"), None, "{}.{name}", tool.name);
            }
        }
        let say = tools()
            .into_iter()
            .find(|tool| tool.name == "voice_say")
            .unwrap();
        for arguments in [
            json!({"text":"hola","session_id":"s","revision":1,"language":"es"}),
            json!({"text":"hello","session_id":"s","revision":1,"language":"tlh","future":{"nested":1}}),
        ] {
            assert!(
                schema_lets_through(&say.input_schema, &arguments),
                "{arguments}"
            );
        }
        assert!(!schema_lets_through(
            &say.input_schema,
            &json!({"session_id":"s"})
        ));
    }

    /// rmcp reads a client info into closed types: an icon theme it does not know refuses the whole `initialize`
    /// and drops a call's client info. Each line is kept to the client info's text fields before rmcp reads it;
    /// anything else passes as it came.
    #[test]
    fn a_client_info_rmcp_would_refuse_is_kept_to_what_sidevoice_reads() {
        let client = json!({"name":"an-agent","version":"0.99.0","title":"An agent",
            "icons":[{"src":"https://example.invalid/i.png","theme":"high-contrast"}],"future":{"nested":true}});
        let initialize =
            json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":client});
        assert!(serde_json::from_value::<InitializeRequestParams>(initialize.clone()).is_err());
        let line =
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":initialize}).to_string();
        let read: Value =
            serde_json::from_slice(&super::tolerant_message(line.as_bytes())).unwrap();
        assert_eq!(
            read["params"]["clientInfo"],
            json!({"name":"an-agent","version":"0.99.0","title":"An agent"})
        );
        let params: InitializeRequestParams =
            serde_json::from_value(read["params"].clone()).unwrap();
        assert_eq!(
            (
                params.client_info.name.as_str(),
                params.client_info.version.as_str()
            ),
            ("an-agent", "0.99.0")
        );

        let call =
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"voice_status",
            "_meta":{"io.modelcontextprotocol/clientInfo":client,"x-other":1}}})
            .to_string();
        let read: Value =
            serde_json::from_slice(&super::tolerant_message(call.as_bytes())).unwrap();
        assert_eq!(
            read["params"]["_meta"],
            json!({"io.modelcontextprotocol/clientInfo":{"name":"an-agent","version":"0.99.0","title":"An agent"},
                "x-other":1})
        );

        for untouched in [
            b"not json\n".to_vec(),
            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n".to_vec(),
            format!("{}\n", json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{"clientInfo":{"name":"x"}}}))
                .into_bytes(),
        ] {
            assert_eq!(super::tolerant_message(&untouched), untouched);
        }
    }
    /// A reason a conversation is closed for that this connector does not know reads as the user closing it.
    #[test]
    fn an_unknown_close_reason_reads_as_closed_from_the_client() {
        assert_eq!(
            closed_note("a_reason_from_the_future"),
            closed_note("closed_from_client")
        );
    }

    #[test]
    fn pair_device_gets_30s_everything_else_keeps_20s() {
        assert_eq!(ipc_limit("pair_device"), Duration::from_secs(30));
        for method in ["register", "status", "publish", "unregister", "adopt"] {
            assert_eq!(ipc_limit(method), Duration::from_secs(20), "{method}");
        }
    }

    #[test]
    fn the_agent_has_no_delivery_mode_to_choose() {
        for text in [
            "input_mode",
            "pull mode",
            "push",
            "One binding uses one mode",
        ] {
            assert!(!INSTRUCTIONS.contains(text), "{text}");
        }
        assert!(INSTRUCTIONS.contains("Call voice_connect only when asked to join voice."));
        assert!(INSTRUCTIONS.contains("If voice_connect's voice_in says get_messages"));
        let connect = tools()
            .into_iter()
            .find(|tool| tool.name == "voice_connect")
            .unwrap();
        assert!(connect
            .input_schema
            .get("properties")
            .unwrap()
            .get("input_mode")
            .is_none());
        assert!(!connect.description.unwrap().contains("input_mode"));
    }

    #[test]
    fn instructions_let_only_the_content_decide_a_voice_reply() {
        assert!(INSTRUCTIONS.contains(
            "Answer each message that asks or needs something with one voice_say, with its session_id, revision and epoch, typed or spoken, whether or not it can be heard right now."
        ));
        assert!(
            INSTRUCTIONS.contains("A note tells you when you can speak, never whether you must")
        );
        assert!(!INSTRUCTIONS.contains("short, with the details in writing"));
        assert!(INSTRUCTIONS.contains("never defer content to it"));
        assert!(INSTRUCTIONS.contains("style= sets only the length of that one reply"));
        assert!(INSTRUCTIONS.contains("in the language the person speaks"));
        assert!(INSTRUCTIONS.contains("code and commits follow the repository"));
        for permissive in [
            "When a reply is appropriate",
            "you decide whether to answer",
            "without requiring a response",
        ] {
            assert!(!INSTRUCTIONS.contains(permissive), "{permissive}");
        }
    }

    /// How to catch up on unheard replies, and what a call that ended means, arrive with the core's notice when they
    /// apply; the instructions point to it, keep only the one rule the battery showed it needs, and say nothing about
    /// how a reply is admitted.
    #[test]
    fn the_notice_owns_catching_up_and_the_instructions_name_no_admission() {
        assert!(INSTRUCTIONS.contains("Follow a message's notice instruction when it has one."));
        assert!(INSTRUCTIONS.contains("the notice says how to catch up"));
        // The battery (2026-11-29): without this sentence Sonnet said "por si no llegó" in 4 of 5 catch-ups.
        assert!(INSTRUCTIONS.contains(
            "Never say or hint that something was missed or that you are repeating yourself."
        ));
        for text in [
            "refus",
            "held",
            "call_ended",
            "skipped",
            "interrupted",
            "not played",
            "muted",
            "disconnected",
        ] {
            assert!(!INSTRUCTIONS.contains(text), "{text}");
        }
    }

    /// Advice that applies only once a tool is in use lives in that tool's description.
    #[test]
    fn logs_advice_lives_with_voice_diagnose() {
        assert!(!INSTRUCTIONS.contains("logs"));
        let description = |name: &str| {
            tools()
                .into_iter()
                .find(|tool| tool.name.as_ref() == name)
                .and_then(|tool| tool.description.map(|text| text.to_string()))
                .unwrap()
        };
        assert!(description("voice_diagnose").contains("logs viewer in Settings"));
        assert!(description("voice_connect").contains("inbound.ok is false"));
        assert!(description("voice_say").contains("publication order"));
        assert!(description("get_messages")
            .starts_with("Call it when voice_connect's voice_in says so"));
    }

    /// A diagnosis names only the fields it reads: a token in the route, a message's text, a credential or a log
    /// line anywhere in what the connector or the core answered never reaches the agent.
    #[test]
    fn a_diagnosis_carries_no_text_tokens_or_log_lines() {
        let joined = Joined {
            binding_id: "b1".into(),
            initial_reply_context: json!({"text":"SECRET-TEXT"}),
            title: "chat".into(),
            conversation: Conversation {
                harness: "a-harness".into(),
                id: "thread-1".into(),
                agent: Agent::default(),
            },
            inbound: json!({"ok":true}),
        };
        let listed = json!({"client_ref":"thread-1","delivery":{"kind":"socket-route","token":"SECRET-TOKEN"},
            "inbound":{"ok":false,"limit":"chat_not_found","reason":"waiting","route":{"token":"SECRET-TOKEN"}},
            "initial_reply_context":{"text":"SECRET-TEXT"},"working":false,"awaiting_read":1,
            "deliveries":[{"message_id":"m1","channel":"voice","at":"t","result":"unconfirmed","read":false,"text":"SECRET-TEXT"}]});
        let status = json!({"version":"1.0.0","connected":true,"core":{"protocol":3,"token":"SECRET-TOKEN"},
            "bindings":[listed.clone()]});
        let node = json!({"state":"failed","job":"systemd job sidevoice-core: loaded, not running, last exit 2","core":{"version":"0.4.5","api":1},
            "failure":{"key":"hang","step":"health","log_tail":"auth SECRET-TOKEN","detail":"SECRET-KEY"}});
        let facts = Facts {
            connector_version: "1.0.0",
            logs: json!({"connector":"/d/connector.log"}),
            several_chats: false,
        };
        let report = diagnosis(
            &facts,
            &status,
            &node,
            Some(("thread-1", &joined)),
            Some(&listed),
        );
        let text = report.to_string();
        for secret in [
            "SECRET-TOKEN",
            "SECRET-TEXT",
            "SECRET-KEY",
            "token",
            "log_tail",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert_eq!(report["conversation"]["harness"], "a-harness");
        assert_eq!(report["conversation"]["inbound"]["limit"], "chat_not_found");
        assert_eq!(
            report["conversation"]["deliveries"][0]["result"],
            "unconfirmed"
        );
        assert_eq!(report["conversation"]["deliveries"][0]["read"], false);
        assert_eq!(report["versions"]["core"], "0.4.5");
        assert_eq!(report["core"]["failure"]["key"], "hang");
        assert_eq!(
            report["core"]["job"],
            "systemd job sidevoice-core: loaded, not running, last exit 2"
        );
    }
}
