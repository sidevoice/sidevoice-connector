//! The mock model every harness of the suite runs against: one loopback HTTP server that speaks the three model APIs
//! the agents use (Anthropic Messages, OpenAI Responses, OpenAI chat completions) and answers from a fixed script, so
//! a test needs no account and no network, and its assertions depend on the token, never on a model's wording.
//!
//! The script reads what the agent was told since it last spoke, only the words after each message's tag line (the tag
//! itself carries `unheard_from="RT-..."`), in each request that carries a `voice_say` tool:
//! - `RT-<token>` (not answered yet): call `voice_say` with the token, and the `session_id`, `revision` and `epoch` of
//!   the message's `[sidevoice ...]` tag line;
//! - `SLOW`: wait [`SLOW`], then call `voice_say` with `SLOW-step`: a turn that stays busy while a message is injected;
//! - `JOIN`: call `voice_connect`, with the title it requires;
//! - `HOLD`: wait [`HOLD`], then answer `mock reply`: a turn that keeps running while another chat does something;
//! - a `voice_connect` refused with a tag to call again with (several chats run where the call comes from): call it
//!   again with that tag (chat completions);
//! - anything else, and every request without those tools (title generation, quota probes): the text `mock reply`.
//!
//! The mock also records how each `RT-<token>` first reached the model: [`Route::Steered`] when the request that
//! carries it continues the turn that was running (what came right before it is the turn's own tool call or result,
//! or the person's prompt: the message was added to the running turn), [`Route::Queued`] when it opens a new turn
//! (what came right before it is the agent's final answer). That is the proof of steer against queue, for any harness
//! and independent of what the harness logs.
//!
//! A new harness whose agent speaks one of the three APIs needs nothing here: what is particular to its agent (how it
//! names a tool call, a scripted reply of its own) is its own file's [`Hooks`], set with [`Mock::hooks`]. A fourth API
//! is one `parse_*` and one `render_*` function and a line in [`route`].

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a `SLOW` turn stays busy.
pub const SLOW: Duration = Duration::from_secs(8);

/// How long a `HOLD` turn keeps running.
pub const HOLD: Duration = Duration::from_secs(30);

/// How long any answer takes: a turn must last longer than the test's polling to be seen working.
const THINK: Duration = Duration::from_millis(1500);

/// What a harness may change in the script, from its own file (`world.mock.hooks(..)`, before it starts its CLI). The
/// default is the plain script.
#[derive(Clone, Copy)]
pub struct Hooks {
    /// The tool call the model makes for the script's `name` and `args`: the agent's name for it and its arguments, for
    /// an agent that reaches MCP tools through a tool of its own. Default: the same name and arguments.
    pub wrap: fn(&str, Value) -> (String, Value),
    /// The text the model streams instead of the script's for the person's `words`, in chunks, when they hold none of
    /// the script's own. Default: none.
    pub text: fn(&str) -> Option<Vec<String>>,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            wrap: |name, args| (name.to_owned(), args),
            text: |_| None,
        }
    }
}

/// How a message reached the model: added to the turn that was running, or held for a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Steered,
    Queued,
}

pub struct Mock {
    /// `http://127.0.0.1:<port>`: the APIs' root, without `/v1`.
    pub url: String,
    stop: Arc<AtomicBool>,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    hooks: Arc<Mutex<Hooks>>,
    tags: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    /// Starts on `SIDEVOICE_TEST_MOCK_PORT` (one test at a time: `--test-threads=1`), else any free port. Stops listening
    /// when dropped.
    pub fn start() -> Self {
        let port = std::env::var("SIDEVOICE_TEST_MOCK_PORT").unwrap_or_else(|_| "0".into());
        let listener = TcpListener::bind(format!("127.0.0.1:{port}")).expect("bind the mock model");
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let done = Arc::new(Mutex::new(HashSet::new()));
        let routes = Arc::new(Mutex::new(HashMap::new()));
        let hooks = Arc::new(Mutex::new(Hooks::default()));
        let hooks_in = hooks.clone();
        let routes_in = routes.clone();
        let tags = Arc::new(Mutex::new(Vec::new()));
        let tags_in = tags.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (done, routes, hooks, tags) = (
                            done.clone(),
                            routes_in.clone(),
                            hooks_in.clone(),
                            tags_in.clone(),
                        );
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = serve(stream, &done, &routes, &hooks, &tags);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self {
            url,
            stop,
            routes,
            hooks,
            tags,
        }
    }

    #[allow(dead_code)] // called by the harnesses whose agent needs it
    /// The harness's own hooks, for the requests from now on.
    pub fn hooks(&self, hooks: Hooks) {
        *self.hooks.lock().unwrap() = hooks;
    }

    #[allow(dead_code)] // called by the harnesses that can run several chats in one folder
    /// The tag of the last `voice_connect` the model called again with one, after the connector asked for it.
    pub fn tagged(&self) -> Option<String> {
        self.tags.lock().unwrap().last().cloned()
    }

    /// How `token` first reached the model, once a request has carried it.
    pub fn route(&self, token: &str) -> Option<Route> {
        self.routes.lock().unwrap().get(token).copied()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// One request of a model API, as the script reads it.
struct Request {
    model: String,
    user_text: String,
    tools: Vec<String>,
    /// The whole history, in order.
    items: Vec<Item>,
    /// The tool result the history ends with, when it ends with one (chat completions; empty otherwise).
    result: String,
}

/// One message of a request's history: its text, and whether it is the agent's answer with no tool call (a turn's end).
struct Item {
    text: String,
    answer: bool,
}

/// Records the route of each token the first time it shows in a request's history.
fn record_routes(items: &[Item], routes: &Mutex<HashMap<String, Route>>) {
    let mut routes = routes.lock().unwrap();
    for (at, item) in items.iter().enumerate() {
        let mut rest = item.text.as_str();
        while let Some(found) = token(rest) {
            let route = if at > 0 && items[at - 1].answer {
                Route::Queued
            } else {
                Route::Steered
            };
            routes.entry(found.clone()).or_insert(route);
            rest = &rest[rest.find(&found).unwrap() + found.len()..];
        }
    }
}

/// A reply as the API's wire writes it: its content type and body.
type Render = fn(&str, &Reply) -> (&'static str, String);

enum Reply {
    Text(Vec<String>),
    Call { tool: String, args: Value },
}

fn serve(
    mut stream: TcpStream,
    done: &Mutex<HashSet<String>>,
    routes: &Mutex<HashMap<String, Route>>,
    hooks: &Mutex<Hooks>,
    tags: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
    let mut length = 0;
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        let header = line.trim_end().to_ascii_lowercase();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let path = path.split('?').next().unwrap_or("");

    let (request, render): (Request, Render) = match path.trim_end_matches('/') {
        p if p.ends_with("/v1/messages") => (parse_anthropic(&body), render_anthropic),
        p if p.ends_with("/responses") => (parse_responses(&body), render_responses),
        p if p.ends_with("/chat/completions") => (parse_chat(&body), render_chat),
        p if p.ends_with("/models") => {
            let models = json!({"object":"list","data":[{"id":"mock","object":"model"}]});
            return respond(&mut stream, "application/json", &models.to_string());
        }
        _ => return respond(&mut stream, "application/json", "{}"),
    };
    eprintln!(
        "mock: {path} model={} tools={} text={:?} result={:?}",
        request.model,
        request.tools.len(),
        request.user_text.chars().take(160).collect::<String>(),
        request.result.chars().take(300).collect::<String>()
    );
    record_routes(&request.items, routes);
    let hooks = *hooks.lock().unwrap();
    let (reply, wait) = script(&request, &mut done.lock().unwrap(), hooks);
    if let Reply::Call { args, .. } = &reply {
        // The arguments as the script made them, or inside the agent's own tool call (`Hooks::wrap`).
        let tag = args
            .get("tag")
            .or_else(|| args.pointer("/arguments/tag"))
            .and_then(Value::as_str);
        if let Some(tag) = tag {
            tags.lock().unwrap().push(tag.to_owned());
        }
    }
    std::thread::sleep(wait); // the lock is not held: a slow turn must not hold up the agent's other requests
    let (content_type, text) = render(&request.model, &reply);
    respond(&mut stream, content_type, &text)
}

fn respond(stream: &mut TcpStream, content_type: &str, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// What the mock answers. The last user message may hold several of the person's messages (an agent attaches what
/// arrived during a turn to the one it is in), each starting with its `[sidevoice ...]` tag line, and every request
/// repeats the history: `done` holds the messages already answered (by `message_id`), so each is answered once.
/// Returns the reply and how long to wait before sending it.
fn script(request: &Request, done: &mut HashSet<String>, hooks: Hooks) -> (Reply, Duration) {
    let tool = |suffix: &str| {
        request
            .tools
            .iter()
            .find(|name| name.ends_with(suffix))
            .cloned()
    };
    // A join refused with a tag to call again with: the same title, and the tag.
    if let Some(tag) = asked_tag(&request.result) {
        let (name, args) =
            (hooks.wrap)("voice_connect", json!({"title": "round trip", "tag": tag}));
        if let Some(tool) = tool(&name).filter(|_| done.insert(format!("tag {tag}"))) {
            return (Reply::Call { tool, args }, Duration::ZERO);
        }
    }
    let text = &request.user_text;
    let mut starts: Vec<usize> = text
        .match_indices("[sidevoice ")
        .map(|(at, _)| at)
        .collect();
    if starts.is_empty() {
        starts.push(0);
    }
    starts.push(text.len());
    for bounds in starts.windows(2) {
        let message = &text[bounds[0]..bounds[1]];
        // The tag line: `[sidevoice channel=voice session_id=S revision=R epoch=E message_id=M ...]`.
        let field = |name: &str| {
            message
                .split_whitespace()
                .find_map(|word| word.strip_prefix(&format!("{name}=")))
                .map(|value| value.trim_matches(['"', ']']).to_owned())
        };
        let key = field("message_id").unwrap_or_else(|| message.to_owned());
        if done.contains(&key) {
            continue;
        }
        let number = |name: &str| field(name).and_then(|value| value.parse::<u64>().ok());
        let say = |said: &str| json!({"text": said, "session_id": field("session_id"), "revision": number("revision"), "epoch": number("epoch")});
        let words = message.split_once(']').map_or(message, |(_, words)| words); // the person's words, not the tag line
        if token(words).is_none()
            && words.contains("HOLD")
            && tool(&(hooks.wrap)("voice_say", json!({})).0).is_some()
        {
            done.insert(key);
            return (Reply::Text(vec!["mock reply".into()]), HOLD);
        }
        if token(words).is_none() {
            if let Some(chunks) = (hooks.text)(words) {
                done.insert(key);
                return (Reply::Text(chunks), Duration::ZERO);
            }
        }
        let (name, args, wait) = match (token(words), words) {
            (Some(token), _) => ("voice_say", say(&token), THINK),
            (None, words) if words.contains("SLOW") => ("voice_say", say("SLOW-step"), SLOW),
            (None, words) if words.contains("JOIN") => (
                "voice_connect",
                json!({"title": "round trip"}),
                Duration::ZERO,
            ),
            _ => continue,
        };
        let (name, args) = (hooks.wrap)(name, args);
        if let Some(tool) = tool(&name) {
            done.insert(key);
            return (Reply::Call { tool, args }, wait);
        }
    }
    (Reply::Text(vec!["mock reply".into()]), Duration::ZERO)
}

/// The tag a refused `voice_connect` asks to be called again with: the id after `tag "` in `result`.
fn asked_tag(result: &str) -> Option<String> {
    result.match_indices("tag ").find_map(|(at, word)| {
        let tag: String = result[at + word.len()..]
            .trim_start_matches(['\\', '"'])
            .chars()
            .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
            .collect();
        (tag.len() == 36).then_some(tag)
    })
}

/// The first `RT-<token>` of `text`.
fn token(text: &str) -> Option<String> {
    let start = text.find("RT-")?;
    let token: String = text[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    (token.len() > 3).then_some(token)
}

/// The text of a message's content: a string, or blocks with a `text` (tool results are not the person's words).
fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn last_user(items: &Value, is_user: impl Fn(&Value) -> bool) -> String {
    let text = |item: &Value| text_of(&item["content"]);
    items
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|item| is_user(item) && !text(item).is_empty())
        .map(text)
        .unwrap_or_default()
}

fn items(history: &Value, answer: impl Fn(&Value) -> bool) -> Vec<Item> {
    history
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| Item {
            text: text_of(&item["content"]),
            answer: answer(item),
        })
        .collect()
}

fn names(tools: &Value, pointer: &str) -> Vec<String> {
    tools
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            tool.pointer(pointer)
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

fn model_of(body: &Value) -> String {
    body["model"].as_str().unwrap_or("mock").to_owned()
}

// ---- Anthropic Messages (Claude Code): `ANTHROPIC_BASE_URL` ----

/// What the agent was told since it last spoke. A message that arrives during a turn is not a `user` message: Claude Code
/// attaches it as a `system` one ("sent a message while you were working"): so a `system` message counts when a tag line starts one of its lines (the environment note quotes the tag mid-line).
fn parse_anthropic(body: &Value) -> Request {
    let messages = body["messages"].as_array().into_iter().flatten();
    let mut told: Vec<String> = messages
        .rev()
        .take_while(|m| m["role"] != "assistant")
        .map(|m| (m["role"] == "user", text_of(&m["content"])))
        .filter(|(user, text)| *user || text.contains("\n[sidevoice "))
        .map(|(_, text)| text)
        .collect();
    told.reverse();
    Request {
        model: model_of(body),
        user_text: told.join("\n"),
        tools: names(&body["tools"], "/name"),
        items: items(&body["messages"], |m| {
            m["role"] == "assistant"
                && !m["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_use"))
        }),
        result: String::new(),
    }
}

fn render_anthropic(model: &str, reply: &Reply) -> (&'static str, String) {
    let event = |name: &str, data: Value| format!("event: {name}\ndata: {data}\n\n");
    let mut out = event(
        "message_start",
        json!({"type":"message_start","message":{"id":"msg_mock","type":"message","role":"assistant","model":model,"content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
    );
    let (block, delta, stop) = match reply {
        Reply::Text(text) => (
            json!({"type":"text","text":""}),
            json!({"type":"text_delta","text":text.concat()}),
            "end_turn",
        ),
        Reply::Call { tool, args } => (
            json!({"type":"tool_use","id":"toolu_mock","name":tool,"input":{}}),
            json!({"type":"input_json_delta","partial_json":args.to_string()}),
            "tool_use",
        ),
    };
    out += &event(
        "content_block_start",
        json!({"type":"content_block_start","index":0,"content_block":block}),
    );
    out += &event(
        "content_block_delta",
        json!({"type":"content_block_delta","index":0,"delta":delta}),
    );
    out += &event(
        "content_block_stop",
        json!({"type":"content_block_stop","index":0}),
    );
    out += &event(
        "message_delta",
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":1}}),
    );
    out += &event("message_stop", json!({"type":"message_stop"}));
    ("text/event-stream", out)
}

// ---- OpenAI Responses (Codex) ----

fn parse_responses(body: &Value) -> Request {
    Request {
        model: model_of(body),
        user_text: last_user(&body["input"], |item| item["role"] == "user"),
        tools: responses_tools(&body["tools"]),
        items: items(&body["input"], |item| {
            item["type"] == "message" && item["role"] == "assistant"
        }),
        result: String::new(),
    }
}

/// The function tools of a Responses request. MCP servers come as a `namespace` holding their tools: those are named
/// `<namespace>__<tool>`, as Codex calls them.
fn responses_tools(tools: &Value) -> Vec<String> {
    let mut found = Vec::new();
    for tool in tools.as_array().into_iter().flatten() {
        let name = tool["name"].as_str().unwrap_or_default();
        match tool["tools"].as_array() {
            Some(inner) => found.extend(
                inner
                    .iter()
                    .filter_map(|t| t["name"].as_str())
                    .map(|t| format!("{name}__{t}")),
            ),
            None => found.push(name.to_owned()),
        }
    }
    found
}

fn render_responses(model: &str, reply: &Reply) -> (&'static str, String) {
    let event = |name: &str, data: Value| format!("event: {name}\ndata: {data}\n\n");
    let item = match reply {
        Reply::Text(text) => {
            json!({"type":"message","role":"assistant","id":"msg_mock","content":[{"type":"output_text","text":text.concat()}]})
        }
        Reply::Call { tool, args } => {
            let (namespace, name) = tool
                .rsplit_once("__")
                .map_or((None, tool.as_str()), |(namespace, name)| {
                    (Some(namespace), name)
                });
            json!({"type":"function_call","id":"fc_mock","call_id":"call_mock","namespace":namespace,"name":name,"arguments":args.to_string()})
        }
    };
    let response = json!({"id":"resp_mock","object":"response","model":model,"status":"completed","output":[item],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}});
    let mut out = event(
        "response.created",
        json!({"type":"response.created","response":{"id":"resp_mock","model":model,"status":"in_progress","output":[]}}),
    );
    out += &event(
        "response.output_item.done",
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
    );
    out += &event(
        "response.completed",
        json!({"type":"response.completed","response":response}),
    );
    ("text/event-stream", out)
}

// ---- OpenAI chat completions (OpenCode, Pi, Copilot, OpenClaw, ...) ----

fn parse_chat(body: &Value) -> Request {
    Request {
        model: model_of(body),
        user_text: last_user(&body["messages"], |m| m["role"] == "user"),
        tools: names(&body["tools"], "/function/name"),
        items: items(&body["messages"], |m| {
            m["role"] == "assistant" && m["tool_calls"].is_null()
        }),
        result: body["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .filter(|last| last["role"] == "tool")
            .map(|last| text_of(&last["content"]))
            .unwrap_or_default(),
    }
}

fn render_chat(model: &str, reply: &Reply) -> (&'static str, String) {
    let chunk = |delta: Value, finish: Option<&str>| {
        format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-mock","object":"chat.completion.chunk","created":1,"model":model,"choices":[{"index":0,"delta":delta,"finish_reason":finish}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
        )
    };
    let mut out = match reply {
        Reply::Text(text) => {
            text.iter()
                .map(|part| chunk(json!({"role":"assistant","content":part}), None))
                .collect::<String>()
                + &chunk(json!({}), Some("stop"))
        }
        Reply::Call { tool, args } => {
            chunk(
                json!({"role":"assistant","tool_calls":[{"index":0,"id":"call_mock","type":"function","function":{"name":tool,"arguments":args.to_string()}}]}),
                None,
            ) + &chunk(json!({}), Some("tool_calls"))
        }
    };
    out += "data: [DONE]\n\n";
    ("text/event-stream", out)
}
