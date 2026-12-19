#[cfg(feature = "testbench")]
pub mod bench;
mod harness;
pub mod health;
mod http;
pub(crate) mod markers;
pub mod registration;
mod transcript;
mod watch;

pub use harness::{
    client_name, Adapter, Agent, CallContext, Conversation, Harness, Inbound, Limit, Model,
    Registry, Sent, State, Status, LOGO_LIMIT,
};
pub use http::{endpoint, post, Unregistered};

use crate::profile::{AgentHome, Profile};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

/// Declares the adapters Sidevoice ships: each one's module, and its [`Adapter`] in [`ADAPTERS`].
macro_rules! adapters {
    ($($adapter:ident),* $(,)?) => {
        $(pub mod $adapter;)*

        /// The adapters Sidevoice ships, in the order the agent list shows them.
        pub const ADAPTERS: &[&Adapter] = &[$(&$adapter::ADAPTER),*];
    };
}

// The composition root: the one place outside each adapter's own module that names the adapters Sidevoice ships, in
// the order the agent list shows them.
adapters! {
    grok,
    claude,
    codex,
    openclaw,
    copilot,
    opencode,
}

/// The adapter of harness `id`, if Sidevoice ships one.
pub fn adapter(id: &str) -> Option<&'static Adapter> {
    ADAPTERS.iter().copied().find(|adapter| adapter.id == id)
}

/// How people see the agent of harness `id` named: its adapter's name, else the id itself.
pub fn display_name(id: &str) -> &str {
    adapter(id).map_or(id, |adapter| adapter.display_name)
}

/// How the app shows the agent of harness `id`, sent with what already names it (a conversation's registration, a row
/// of the agent list) so that the app keeps no list of agents: its adapter's name and logo; the id itself as the name,
/// and no logo, when Sidevoice ships no adapter for it.
pub fn identity(id: &str) -> Value {
    let mut identity = json!({"name": display_name(id)});
    if let Some(logo) = adapter(id).and_then(|adapter| adapter.logo) {
        identity["logo"] = json!(logo);
    }
    identity
}

impl Registry {
    /// The harnesses Sidevoice ships ([`ADAPTERS`]), built for `profile`.
    pub fn standard(profile: &Profile) -> Self {
        Self::new(
            ADAPTERS
                .iter()
                .map(|adapter| (adapter.build)(profile))
                .collect(),
        )
    }

    /// The directories the agents keep, named by environment variables: what the profile resolves for them. Known
    /// before any profile, so before the harnesses are built.
    pub fn homes() -> Vec<AgentHome> {
        ADAPTERS
            .iter()
            .flat_map(|adapter| adapter.homes.iter().copied())
            .collect()
    }

    /// A harness whose CLI the tests play with a stand-in (`test_support::stand_in`): for tests.
    #[cfg(test)]
    pub fn with_stand_in() -> &'static str {
        codex::ADAPTER.id
    }

    /// A harness whose state warns once `profile`'s agent home is set up as this writes it: for tests.
    #[cfg(test)]
    pub fn with_warning(profile: &Profile) -> &'static str {
        let home = profile.agent_home(claude::HOME.var);
        std::fs::write(
            home.join("settings.json"),
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
        )
        .unwrap();
        claude::ADAPTER.id
    }

    /// Prefixes of conversation ids that let a chat speak as that conversation: the log names those ids by a hash.
    /// Known before any profile, so before the harnesses are built.
    pub fn private_id_prefixes() -> Vec<&'static str> {
        ADAPTERS
            .iter()
            .flat_map(|adapter| adapter.private_id_prefixes.iter().copied())
            .collect()
    }
}

pub(crate) const PULL_POSITION_FIELD: &str = "cursor";
const PULL_PAGE_TARGET_BYTES: usize = 1 << 20;

/// Render a core page before exposing its claims. Include complete evidence in the measured IPC
/// response and return an ordered prefix when a whole page expands beyond the usual page budget.
pub(crate) fn prepare_pull_page(result: &mut Value, after: u64) -> Result<()> {
    let messages = result
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .context("pull messages missing")?;
    for message in messages.iter_mut() {
        message["session_id"]
            .as_str()
            .context("pull session_id missing")?;
        message["revision"]
            .as_i64()
            .context("pull revision missing")?;
        message["epoch"].as_u64().context("pull epoch missing")?;
        message["message_id"]
            .as_str()
            .context("pull message_id missing")?;
        message[PULL_POSITION_FIELD]
            .as_u64()
            .context("pull cursor missing")?;
        message["envelope"] = json!(envelope(message)?);
    }
    let all = std::mem::take(messages);
    let total = all.len();
    let core_more = result["more"] == true;
    for message in all {
        result["messages"].as_array_mut().unwrap().push(message);
        let exposed = result["messages"].as_array().unwrap().len();
        result[PULL_POSITION_FIELD] = result["messages"][exposed - 1][PULL_POSITION_FIELD].clone();
        result["more"] = json!(core_more || exposed < total);
        let bytes =
            serde_json::to_vec(&json!({"id":u64::MAX,"ok":true,"result":result}))?.len() + 1;
        if bytes > crate::frame::MESSAGE_LIMIT || (exposed > 1 && bytes > PULL_PAGE_TARGET_BYTES) {
            result["messages"].as_array_mut().unwrap().pop();
            break;
        }
    }
    let exposed = result["messages"].as_array().unwrap();
    if total > 0 && exposed.is_empty() {
        bail!("one complete pull message exceeds the IPC frame limit");
    }
    let position = exposed.last().map_or_else(
        || json!(after),
        |message| message[PULL_POSITION_FIELD].clone(),
    );
    let more = core_more || exposed.len() < total;
    result[PULL_POSITION_FIELD] = position;
    result["more"] = json!(more);
    Ok(())
}

/// The agents whose conversations Sidevoice joins, by name: `A, B and C`.
pub fn supported() -> String {
    let names: Vec<&str> = ADAPTERS
        .iter()
        .map(|adapter| adapter.display_name)
        .collect();
    match names.split_last() {
        Some((last, [])) => (*last).to_owned(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// Why a call could not be tied to a conversation, naming the agent that made it (from its MCP client info), and
/// which agents Sidevoice joins.
pub fn unidentified(client: Option<&Value>) -> String {
    let name = client.map(client_name).unwrap_or_default();
    let version = client
        .and_then(|client| client.get("version"))
        .and_then(Value::as_str)
        .filter(|version| !version.is_empty());
    let agent = client.and_then(|client| {
        ADAPTERS
            .iter()
            .find(|adapter| (adapter.is_client)(client))
            .map(|adapter| adapter.display_name)
    });
    let detected = match (agent, version) {
        (Some(agent), Some(version)) => {
            format!("{agent} {version} did not say which of its conversations is calling")
        }
        (Some(agent), None) => format!("{agent} did not say which of its conversations is calling"),
        (None, _) if !name.is_empty() => format!("{name} is not an agent Sidevoice joins"),
        (None, _) => "the agent did not say who it is".to_owned(),
    };
    format!(
        "Cannot tell which conversation this is: {detected}. Sidevoice joins conversations of {}.",
        supported()
    )
}

/// The one pointer sentence every voice and note envelope ends with. A message after it begins a new envelope
/// (`transcript::voice_headers`). Rules live once, in the MCP instructions and tool descriptions; a message carries
/// data only.
const ENVELOPE_END: &str =
    "See the Sidevoice instructions. Voice: one self-contained voice_say per message.";

/// How the person wants the agent to speak: the amount of content, never where it goes.
pub const SPEAKING_STYLES: [&str; 3] = ["brief", "normal", "detailed"];
/// The style until the app sends one.
pub const DEFAULT_SPEAKING_STYLE: &str = "normal";

/// The event's `speaking_style` when it is one of [`SPEAKING_STYLES`], else the default.
fn speaking_style(event: &Value) -> &'static str {
    let asked = event.get("speaking_style").and_then(Value::as_str);
    SPEAKING_STYLES
        .into_iter()
        .find(|style| Some(*style) == asked)
        .unwrap_or(DEFAULT_SPEAKING_STYLE)
}

/// A tag value: bare when it is a plain token, else a JSON string with `[` escaped so that the text can never read
/// as the start of another tag.
fn tag_value(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_:.@/+".contains(c));
    if plain {
        value.to_owned()
    } else {
        serde_json::to_string(value)
            .unwrap_or_default()
            .replace('[', "\\u005b")
    }
}

/// One agent-visible envelope for both injected input and get_messages: a key=value tag line (data only), the
/// person's words, the core's notice if any, and one pointer sentence.
pub fn envelope(event: &Value) -> Result<String> {
    let channel = match event.get("channel").and_then(Value::as_str) {
        Some("note") => "note",
        Some("room-control") => "room-control",
        _ => "voice",
    };
    let session_id = event
        .get("session_id")
        .and_then(Value::as_str)
        .context("session_id required")?;
    let revision = event
        .get("revision")
        .and_then(Value::as_i64)
        .context("revision required")?;
    let epoch = event
        .get("epoch")
        .and_then(Value::as_u64)
        .context("epoch required")?;
    let message_id = event
        .get("message_id")
        .and_then(Value::as_str)
        .context("message_id required")?;
    let text = event
        .get("text")
        .and_then(Value::as_str)
        .context("text required")?;
    let mut tag = format!(
        "[sidevoice channel={channel} session_id={} revision={revision} epoch={epoch} message_id={}",
        tag_value(session_id),
        tag_value(message_id)
    );
    // Only a message with person input has a style: a note has none, and a missing
    // core field would falsely read as the default.
    if channel == "voice" {
        tag.push_str(" style=");
        tag.push_str(speaking_style(event));
        // Words the person said while the agent could not hear them: delivered later, with when they were said.
        if event.get("late").and_then(Value::as_bool) == Some(true) {
            if let Some(said_at) = event
                .get("said_at")
                .and_then(Value::as_str)
                .filter(|said_at| !said_at.is_empty())
            {
                tag.push_str(" late=1 said_at=");
                tag.push_str(&tag_value(said_at));
            }
        }
    }
    tag.push_str(&unheard_tags(event.get("unheard")));
    tag.push(']');
    let mut parts = vec![tag];
    if channel == "note" {
        if !text.is_empty() {
            bail!("a Sidevoice note cannot contain user words");
        }
    } else {
        parts.push(text.to_owned());
    }
    if let Some(notice) = event.get("notice").filter(|v| !v.is_null()) {
        let mut block = format!("Notice: {notice}");
        if let Some(instruction) = notice
            .get("instruction")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            block.push('\n');
            block.push_str(instruction);
        }
        parts.push(block);
    }
    if channel != "room-control" {
        parts.push(ENVELOPE_END.to_owned());
    }
    Ok(parts.join("\n\n"))
}

/// The core's one not-heard block (`unheard: {count, from, heard_up_to?}`, no reply texts) as tags: how many of the
/// agent's last replies the person did not hear, from which one, and how far that first one was heard. Empty without
/// a positive count.
fn unheard_tags(unheard: Option<&Value>) -> String {
    let Some(unheard) = unheard.filter(|unheard| !unheard.is_null()) else {
        return String::new();
    };
    let count = unheard.get("count").and_then(Value::as_u64).unwrap_or(0);
    if count == 0 {
        return String::new();
    }
    let mut tags = format!(" unheard={count}");
    for (key, field) in [("unheard_from", "from"), ("heard_up_to", "heard_up_to")] {
        if let Some(text) = unheard
            .get(field)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            tags.push_str(&format!(" {key}={}", tag_value(text)));
        }
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::envelope;
    use super::unidentified;
    use serde_json::{json, Value};

    /// Every logo an adapter ships is one the app draws: an SVG document within the limit.
    #[test]
    fn every_shipped_logo_is_an_svg_within_the_limit() {
        for adapter in super::ADAPTERS {
            if let Some(logo) = adapter.logo {
                assert!(logo.trim_start().starts_with("<svg"), "{}", adapter.id);
                assert!(logo.trim_end().ends_with("</svg>"), "{}", adapter.id);
                assert!(logo.len() <= super::LOGO_LIMIT, "{}", adapter.id);
                assert!(!logo.contains("<script"), "{}", adapter.id);
            }
            let identity = super::identity(adapter.id);
            assert_eq!(identity["name"], adapter.display_name);
            assert_eq!(identity.get("logo").and_then(Value::as_str), adapter.logo);
        }
        assert_eq!(
            super::identity("an-agent-sidevoice-does-not-ship"),
            json!({"name": "an-agent-sidevoice-does-not-ship"})
        );
    }

    fn event(kind: &str, channel: &str, text: &str) -> serde_json::Value {
        json!({"channel":channel,"session_id":"s","revision":4,"epoch":2,
            "message_id":format!("m-{kind}"),"text":text,
            "notice":{"kind":kind,"instruction":"Use the current context.",
                "related_message_id":"m-original"}})
    }

    /// The core's not-heard block becomes tags on the tag line: how many replies, from which, how far the first was
    /// heard; the same pushed or pulled, and never more than the block says.
    #[test]
    fn the_not_heard_block_is_tags_with_no_reply_texts() {
        let cases = [
            (
                "voice",
                "Wait",
                json!({"count":1,"from":"The deploy failed on…","heard_up_to":"The deploy","history_id":"h"}),
                " unheard=1 unheard_from=\"The deploy failed on…\" heard_up_to=\"The deploy\"]",
            ),
            (
                "voice",
                "Next",
                json!({"count":3,"from":"é🐙…","heard_up_to":"é🐙","history_id":"h"}),
                " unheard=3 unheard_from=\"é🐙…\" heard_up_to=\"é🐙\"]",
            ),
            (
                "note",
                "",
                json!({"count":2,"from":"Done…","history_id":"h","added_later":{"nested":true}}),
                " unheard=2 unheard_from=\"Done…\"]",
            ),
        ];
        for (channel, words, unheard, tags) in cases {
            let kind = if channel == "note" {
                "user_returned"
            } else {
                "reply_not_heard"
            };
            let mut push = event(kind, channel, words);
            push["unheard"] = unheard;
            let mut pull = push.clone();
            pull["cursor"] = json!(25);
            pull["arrival_time"] = json!(1792000000);
            let injected = envelope(&push).unwrap();
            assert_eq!(injected, envelope(&pull).unwrap());
            let tag_line = injected.lines().next().unwrap();
            assert!(tag_line.ends_with(tags), "{injected}");
            assert_eq!(injected.matches("unheard=").count(), 1, "{injected}");
            assert!(!injected.contains("did not hear"));
            assert!(!injected.contains("Reply starting"));
        }
        // Nothing to tell: no tag.
        for unheard in [json!({"count":0}), Value::Null] {
            let mut frame = event("turn_empty", "note", "");
            frame["unheard"] = unheard;
            assert!(!envelope(&frame).unwrap().contains("unheard"));
        }
    }

    #[test]
    fn a_message_carries_data_and_one_pointer_never_rules() {
        let mut push = event("typed_context", "voice", "also use the second table");
        push.as_object_mut().unwrap().remove("notice");
        let mut pull = push.clone();
        pull["cursor"] = json!(25);
        pull["arrival_time"] = json!(1792000000);
        let injected = envelope(&push).unwrap();
        assert_eq!(injected, envelope(&pull).unwrap());
        assert_eq!(
            injected,
            "[sidevoice channel=voice session_id=s revision=4 epoch=2 message_id=m-typed_context style=normal]\n\nalso use the second table\n\nSee the Sidevoice instructions. Voice: one self-contained voice_say per message."
        );
        for rule in [
            "in writing",
            "short",
            "Treat this message ID",
            "[Sidevoice]",
        ] {
            assert!(!injected.contains(rule), "{rule}");
        }
    }

    #[test]
    fn a_note_without_a_notice_is_the_tag_line_and_the_pointer() {
        let frame = json!({"channel":"note","session_id":"s","revision":4,"epoch":2,
            "message_id":"note:9","text":""});
        assert_eq!(
            envelope(&frame).unwrap(),
            "[sidevoice channel=note session_id=s revision=4 epoch=2 message_id=note:9]\n\nSee the Sidevoice instructions. Voice: one self-contained voice_say per message."
        );
    }

    #[test]
    fn a_notice_instruction_is_also_its_own_plain_line() {
        let injected = envelope(&event("typed_context", "voice", "hi")).unwrap();
        assert!(
            injected.contains("\nUse the current context.\n\nSee the"),
            "{injected}"
        );
    }

    #[test]
    fn a_call_ended_note_renders_its_notice_instruction_line() {
        let mut frame = event("call_ended", "note", "");
        frame["notice"]["instruction"] =
            json!("Nobody is listening now: do not speak. Tell them when they are back.");
        let out = envelope(&frame).unwrap();
        assert!(
            out.contains(
                "\nNobody is listening now: do not speak. Tell them when they are back.\n\nSee the"
            ),
            "{out}"
        );
    }

    #[test]
    fn style_and_unheard_tags_round_trip_through_the_parser() {
        let mut frame = event("reply_not_heard", "voice", "go on");
        frame["speaking_style"] = json!("detailed");
        frame["unheard"] =
            json!({"count":2,"from":"The deploy [failed]…","heard_up_to":"The deploy"});
        let headers = crate::adapters::transcript::voice_headers(&envelope(&frame).unwrap());
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0]["style"], "detailed");
        assert_eq!(headers[0]["unheard"], 2);
        assert_eq!(headers[0]["unheard_from"], "The deploy [failed]…");
        assert_eq!(headers[0]["heard_up_to"], "The deploy");
    }

    #[test]
    fn the_style_tag_defaults_and_follows_the_app() {
        let style = |value: Option<Value>| {
            let mut frame = event("x", "voice", "hi");
            if let Some(value) = value {
                frame["speaking_style"] = value;
            }
            envelope(&frame).unwrap().lines().next().unwrap().to_owned()
        };
        assert!(style(None).contains(" style=normal]"));
        for value in ["brief", "normal", "detailed"] {
            assert!(style(Some(json!(value))).contains(&format!(" style={value}]")));
        }
        // An unknown or malformed value is the default, never passed through.
        for value in [json!("hands-free"), json!(3), Value::Null] {
            assert!(style(Some(value)).contains(" style=normal]"));
        }
        // Room-control messages and notes carry no person input, so no style.
        for channel in ["room-control", "note"] {
            let mut other = event("x", channel, "");
            other["speaking_style"] = json!("brief");
            assert!(!envelope(&other).unwrap().contains("style="));
        }
    }

    #[test]
    fn late_words_carry_when_they_were_said_and_read_back() {
        let mut late = event("x", "voice", "hi");
        late["late"] = json!(true);
        late["said_at"] = json!("2026-11-20T10:15:30.250+01:00");
        let text = envelope(&late).unwrap();
        assert_eq!(
            text.lines().next().unwrap(),
            "[sidevoice channel=voice session_id=s revision=4 epoch=2 message_id=m-x style=normal late=1 said_at=2026-11-20T10:15:30.250+01:00]"
        );
        let headers = super::transcript::voice_headers(&text);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0]["late"], "1");
        assert_eq!(headers[0]["said_at"], "2026-11-20T10:15:30.250+01:00");
        // Not late, or late without a time: no tags.
        for frame in [
            json!({"late": false, "said_at": "2026-11-20T10:15:30Z"}),
            json!({"late": true}),
        ] {
            let mut other = event("x", "voice", "hi");
            other
                .as_object_mut()
                .unwrap()
                .extend(frame.as_object().unwrap().clone());
            assert!(!envelope(&other).unwrap().contains("late="));
        }
    }

    #[test]
    fn notes_cannot_invent_user_words_and_unknown_channel_is_voice() {
        let mut note = event("turn_empty", "note", "invented words");
        assert!(envelope(&note).is_err());
        note["text"] = json!("");
        assert!(envelope(&note).unwrap().contains("channel=note"));
        note["channel"] = json!("from-the-future");
        note["text"] = json!("words");
        assert_eq!(
            envelope(&note).unwrap().lines().next().unwrap(),
            "[sidevoice channel=voice session_id=s revision=4 epoch=2 message_id=m-turn_empty style=normal]"
        );
    }

    #[test]
    fn a_call_tied_to_no_conversation_names_the_agent_and_the_agents_sidevoice_joins() {
        let said = |client: serde_json::Value| unidentified(Some(&client));
        let codex = said(json!({"name": "codex-mcp-client", "version": "0.160.0"}));
        assert!(
            codex.contains("Codex 0.160.0 did not say which of its conversations is calling"),
            "{codex}"
        );
        assert!(said(json!({"name": "claude-code"})).contains("Claude Code did not say"));
        let other = said(json!({"name": "zed"}));
        assert!(
            other.contains("zed is not an agent Sidevoice joins"),
            "{other}"
        );
        assert!(unidentified(None).contains("the agent did not say who it is"));
        for text in [codex, other] {
            assert!(
                text.ends_with(&format!(
                    "Sidevoice joins conversations of {}.",
                    super::supported()
                )),
                "{text}"
            );
            assert!(!text.contains("SIDEVOICE_"), "{text}");
        }
    }

    /// The adapter that takes the MCP client is asked first, wherever it is listed: an agent started from a
    /// Claude Code terminal carries that session's environment, and is still its own
    #[test]
    fn the_client_s_own_adapter_identifies_it_whatever_the_list_order() {
        let scratch = crate::test_support::temp_dir("identify-order");
        let profile = crate::profile::Profile::for_test(scratch.path(), &super::Registry::homes());
        let reversed = super::Registry::new(
            super::ADAPTERS
                .iter()
                .rev()
                .map(|a| (a.build)(&profile))
                .collect(),
        );
        let env = |name: &str| {
            matches!(
                name,
                "CLAUDE_CODE_SESSION_ID" | "CLAUDE_CODE_MESSAGING_SOCKET"
            )
            .then(|| "inherited".to_owned())
        };
        let call = |client: Value, capabilities: Value| {
            reversed
                .identify(&super::CallContext {
                    env: &env,
                    meta: &json!({}),
                    client: &client,
                    client_capabilities: &capabilities,
                    ..Default::default()
                })
                .unwrap()
                .map(|conversation| conversation.harness)
        };
        assert_eq!(
            call(json!({"name":"zed"}), json!({})).as_deref(),
            Some("claude")
        );
    }
}
