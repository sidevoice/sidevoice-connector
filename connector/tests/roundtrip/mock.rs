//! The mock model every harness of the suite runs against: one loopback HTTP server that speaks the three model APIs
//! the agents use (Anthropic Messages, OpenAI Responses, OpenAI chat completions) and answers from a fixed script, so
//! a test needs no account and no network, and its assertions depend on the token, never on a model's wording.
//!
//! The script reads the last user message of each request that carries a `voice_say` tool:
//! - `RT-<token>` (not answered yet): call `voice_say` with the token, and the `session_id`, `revision` and `epoch` of
//!   the message's `[sidevoice ...]` tag line;
//! - `SLOW`: wait [`SLOW`], then call `voice_say` with `SLOW-step`: a turn that stays busy while a message is injected;
//! - `JOIN`: call `voice_connect`;
//! - anything else, and every request without those tools (title generation, quota probes): the text `mock reply`.
//!
//! A new harness whose agent speaks one of the three APIs needs nothing here. A fourth API is one `parse_*` and one
//! `render_*` function and a line in [`route`].

use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a `SLOW` turn stays busy.
pub const SLOW: Duration = Duration::from_secs(8);

/// How long any answer takes: a turn must last longer than the test's polling to be seen working.
const THINK: Duration = Duration::from_millis(1500);

pub struct Mock {
    /// `http://127.0.0.1:<port>`: the APIs' root, without `/v1`.
    pub url: String,
    /// Every model name a request asked for, in order.
    pub seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Mock {
    /// Starts on `SIDEVOICE_TEST_MOCK_PORT` (one test at a time: `--test-threads=1`), else any free port. Stops listening
    /// when dropped.
    pub fn start() -> Self {
        let port = std::env::var("SIDEVOICE_TEST_MOCK_PORT").unwrap_or_else(|_| "0".into());
        let listener = TcpListener::bind(format!("127.0.0.1:{port}")).expect("bind the mock model");
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(Mutex::new(HashSet::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (log, stopped) = (seen.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (log, done) = (log.clone(), done.clone());
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = serve(stream, &log, &done);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self { url, seen, stop }
    }

    /// The models the agent asked for.
    pub fn models(&self) -> Vec<String> {
        let mut models = self.seen.lock().unwrap().clone();
        models.dedup();
        models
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
}

/// A reply as the API's wire writes it: its content type and body.
type Render = fn(&str, &Reply) -> (&'static str, String);

enum Reply {
    Text(&'static str),
    Call { tool: String, args: Value },
}

fn serve(
    mut stream: TcpStream,
    seen: &Mutex<Vec<String>>,
    done: &Mutex<HashSet<String>>,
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
    seen.lock().unwrap().push(request.model.clone());
    eprintln!(
        "mock: {path} model={} text={:?}",
        request.model,
        request.user_text.chars().take(160).collect::<String>()
    );
    let reply = script(&request, &mut done.lock().unwrap(), std::thread::sleep);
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
fn script(request: &Request, done: &mut HashSet<String>, sleep: impl Fn(Duration)) -> Reply {
    let tool = |suffix: &str| {
        request
            .tools
            .iter()
            .find(|name| name.ends_with(suffix))
            .cloned()
    };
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
        let (name, args, wait) = match (token(message), message) {
            (Some(token), _) => ("voice_say", say(&token), THINK),
            (None, message) if message.contains("SLOW") => ("voice_say", say("SLOW-step"), SLOW),
            (None, message) if message.contains("JOIN") => {
                ("voice_connect", json!({}), Duration::ZERO)
            }
            _ => continue,
        };
        // Grok 2.0 shows the model no MCP tool of its own: one `CallMcpTool` takes the server, the tool and its arguments.
        let call = match (tool(name), tool("CallMcpTool")) {
            (Some(tool), _) => Some((tool, args)),
            (None, Some(tool)) => Some((
                tool,
                json!({"server":"sidevoice","toolName":name,"description":"voice","arguments":args}),
            )),
            _ => None,
        };
        if let Some((tool, args)) = call {
            done.insert(key);
            sleep(wait);
            return Reply::Call { tool, args };
        }
    }
    Reply::Text("mock reply")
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

fn parse_anthropic(body: &Value) -> Request {
    Request {
        model: model_of(body),
        user_text: last_user(&body["messages"], |m| m["role"] == "user"),
        tools: names(&body["tools"], "/name"),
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
            json!({"type":"text_delta","text":text}),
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
            json!({"type":"message","role":"assistant","id":"msg_mock","content":[{"type":"output_text","text":text}]})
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
            chunk(json!({"role":"assistant","content":text}), None)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn request(text: &str) -> Request {
        Request {
            model: "m".into(),
            user_text: text.into(),
            tools: vec!["mcp__sidevoice__voice_say".into()],
        }
    }

    #[test]
    fn a_token_is_said_once_with_the_tag_lines_fields() {
        let mut done = HashSet::new();
        let text = "[sidevoice channel=voice session_id=s1 revision=4 epoch=2 message_id=m]\nReply with RT-AB12 via voice_say";
        let Reply::Call { args, .. } = script(&request(text), &mut done, |_| {}) else {
            panic!("no call")
        };
        assert_eq!(
            args,
            json!({"text":"RT-AB12","session_id":"s1","revision":4,"epoch":2})
        );
        assert!(matches!(
            script(&request(text), &mut done, |_| {}),
            Reply::Text(_)
        ));
    }

    #[test]
    fn a_request_without_the_tool_is_plain_text() {
        let mut done = HashSet::new();
        let mut plain = request("Reply with RT-AB12");
        plain.tools.clear();
        assert!(matches!(script(&plain, &mut done, |_| {}), Reply::Text(_)));
        assert!(done.is_empty());
    }
}
