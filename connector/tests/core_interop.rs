//! The connector against the real core (the sidevoice-core release pinned by the sidevoice-platform tag), end to end, in a private profile:
//! the connector links to a core it did not start, over the core's own socket; a conversation joins through the
//! MCP server; what the person says in a call reaches the conversation; the conversation's reply reaches the core;
//! and when the core restarts the connector links to the new one by itself.

#![allow(clippy::disallowed_macros)] // test output is not logging
mod support;

use serde_json::json;
use serde_json::Value;
use sidevoice_connector::platform::fs::{Files, Fs};
use std::time::Duration;
use support::*;

/// The pinned core refused a reply published during an open turn until sidevoice-core#270, which holds it instead.
/// While the pin predates that, the tests of the new behaviour stop at their first such publication; they run for real
/// at the pin bump, which also deletes this helper and its call sites.
fn pin_predates_held_replies(published: &Value) -> bool {
    let old = published["status"] == "rejected" && published["reason"] == "user_speaking";
    // The release that carries sidevoice-core#270 is the next core minor after the pin at the time of writing (v0.19.0):
    // v0.20.0. From that pin on the skip must not survive: fail loudly so the bump deletes this helper.
    let pinned = pinned_core_version();
    assert!(
        pinned < semver::Version::new(0, 20, 0),
        "the core pin is v{pinned}, which includes sidevoice-core#270 (v0.20.0): delete pin_predates_held_replies and its call sites"
    );
    if old {
        eprintln!(
            "skipped: the pinned core predates sidevoice-core#270 (held replies); remove at the pin bump"
        );
    }
    old
}

/// The core release in the workspace `sidevoice-platform` tag.
fn pinned_core_version() -> semver::Version {
    let manifest: toml::Table =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.toml"))
            .expect("workspace manifest")
            .parse()
            .expect("workspace manifest is toml");
    let tag = manifest["workspace"]["dependencies"]["sidevoice-platform"]["tag"]
        .as_str()
        .expect("sidevoice-platform is pinned by tag");
    semver::Version::parse(tag.trim_start_matches('v')).expect("the core tag is a version")
}

fn assistant_history_id(
    profile: &Profile,
    call: &Presentation,
    thread: &str,
    utterance_id: &str,
) -> String {
    let suffix = format!(":voice:{utterance_id}");
    until("assistant history row", 15, || {
        let history = core_json(
            &profile.core_endpoint(),
            "GET",
            &format!("/api/presentation/history?thread_id={thread}"),
            None,
            Some(&call.token),
        );
        history["messages"]
            .as_array()?
            .iter()
            .find_map(|row| row["id"].as_str().filter(|id| id.ends_with(&suffix)))
            .map(str::to_owned)
    })
}

fn confirm_hearing(
    profile: &Profile,
    call: &Presentation,
    thread: &str,
    utterance_id: &str,
    outcome: &str,
    heard_chars: Option<u64>,
) {
    let history_id = assistant_history_id(profile, call, thread, utterance_id);
    call.report_hearing(&history_id, utterance_id, outcome, heard_chars);
}

/// A tag value as the connector writes it: bare when plain, JSON-quoted otherwise.
fn tag_value(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_:.@/+".contains(c));
    if plain {
        value.to_owned()
    } else {
        serde_json::to_string(value)
            .unwrap()
            .replace('[', "\\u005b")
    }
}

fn assert_unheard_envelope(message: &Value) {
    let envelope = message["envelope"].as_str().unwrap();
    let unheard = &message["unheard"];
    assert!(unheard["count"].as_u64().unwrap() > 0, "{message}");
    assert!(
        unheard.get("replies").is_none(),
        "no reply texts: {message}"
    );
    assert!(envelope.contains(" unheard="), "{message}");
    assert!(
        envelope.contains(&tag_value(unheard["from"].as_str().unwrap())),
        "{message}"
    );
    if let Some(heard) = unheard.get("heard_up_to") {
        assert!(
            envelope.contains(&tag_value(heard.as_str().unwrap())),
            "{message}"
        );
    }
    assert!(!envelope.contains("Reply starting"), "{message}");
    assert!(!envelope.contains("\"unheard\":"), "{message}");
}

#[test]
fn a_conversation_talks_to_the_real_core_through_the_connector() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("interop");
    let mut first_core = profile.start_core(&core, "interop-1");
    let _connector = profile.start_connector();
    let linked = profile.wait_linked("interop-1");
    assert_eq!(linked["protocol"], 3, "{linked}");
    assert_eq!(linked["pid"], first_core.pid(), "{linked}");

    let call = Presentation::open(&profile.core_endpoint());

    // The machine as a client will list it (asked as the device the call paired): what this machine actually is,
    // not a placeholder.
    let listed = core_json(
        &profile.core_endpoint(),
        "GET",
        "/api/connectors",
        None,
        Some(&call.token),
    );
    let machine = listed["connectors"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["connected"] == true))
        .unwrap_or_else(|| panic!("no connected connector: {listed}"))
        .clone();
    let host = machine["host"].as_str().unwrap_or("");
    assert!(!host.is_empty() && host != "rust-proof", "{machine}");
    let platform = machine["platform"].as_str().unwrap_or("");
    assert!(
        platform.starts_with("macOS ")
            || platform.starts_with("Linux ")
            || platform.starts_with("Windows "),
        "{machine}"
    );
    assert!(
        machine["version"].as_str().is_some_and(|v| !v.is_empty()),
        "{machine}"
    );
    // The harnesses are the agents the last look found installed (their registration state): none in this profile, which
    // keeps their homes but installs no agent.
    assert_eq!(machine["harnesses"], json!([]), "{machine}");
    let receiver = http_receiver();
    let thread = "connector-interop-thread";
    let mut command = profile.connector(&["mcp"]);
    command
        .env("SIDEVOICE_THREAD", thread)
        .env("SIDEVOICE_DELIVERY_URL", &receiver.url);
    let mut mcp = Mcp::start(command);

    let initialized = mcp.initialize("connector-interop");
    assert!(
        initialized["instructions"]
            .as_str()
            .is_some_and(|text| text.contains("Sidevoice connects")),
        "{initialized}"
    );
    let listed = mcp.request("tools/list", json!({}));
    let mut tools: Vec<&str> = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    tools.sort();
    assert_eq!(
        tools,
        [
            "get_messages",
            "voice_connect",
            "voice_diagnose",
            "voice_disconnect",
            "voice_pair_device",
            "voice_say",
            "voice_status"
        ]
    );

    let joined = mcp.tool("voice_connect", json!({"title": "Connector interop"}));
    assert_eq!(joined["conversation"], thread, "{joined}");
    assert!(
        joined["status"] == "joined" || joined["status"] == "joining",
        "{joined}"
    );
    let binding = joined["binding_id"].as_str().unwrap_or("");
    assert!(
        !binding.is_empty() && !binding.starts_with("local-"),
        "{joined}"
    );

    // The person speaks in the call (as text): the core hands it to the connector, which delivers it.
    let socket = profile.core_endpoint();
    let selected = core_json(
        &socket,
        "POST",
        "/api/presentation/select",
        Some(&json!({"session_id": call.session, "thread_id": thread})),
        Some(&call.token),
    );
    let message_id = uuid::Uuid::new_v4().to_string();
    let accepted = core_json(
        &socket,
        "POST",
        "/api/presentation/text",
        Some(
            &json!({"text": "Hello from the call", "session_id": call.session, "thread_id": thread,
                     "binding_id": selected["binding"]["binding_id"], "message_id": message_id}),
        ),
        Some(&call.token),
    );
    assert_eq!(accepted["accepted"], true, "{accepted}");
    let delivered = receiver
        .bodies
        .recv_timeout(Duration::from_secs(30))
        .expect("the conversation received nothing");
    assert_eq!(delivered["thread_id"], thread, "{delivered}");
    assert_eq!(delivered["message_id"], message_id, "{delivered}");
    assert!(
        delivered["text"]
            .as_str()
            .is_some_and(|text| text.contains("Hello from the call")),
        "{delivered}"
    );

    // The conversation answers: the reply is saved in the core.
    let status = mcp.tool("voice_status", json!({}));
    assert_eq!(status["joined"], true, "{status}");
    assert_eq!(status["binding_id"], binding, "{status}");
    let said = mcp.tool(
        "voice_say",
        json!({"session_id": delivered["session_id"], "revision": delivered["revision"], "epoch": delivered["epoch"],
               "text": "A reply from the conversation"}),
    );
    assert_eq!(said["text_saved"], true, "{said}");

    // The core restarts: the connector links to the new one without anybody asking.
    first_core.stop();
    drop(call);
    let _second_core = profile.start_core(&core, "interop-2");
    profile.wait_linked("interop-2");
    until("the conversation sees the core again", 30, || {
        let status = mcp.tool("voice_status", json!({}));
        (status["connector"]["connected"] == true).then_some(())
    });
    mcp.stop();
}

/// The trust boundary is the OS user: the profile's directories, the connector's socket and the core's are this
/// user's alone (another user can neither enter the directories nor connect to the sockets).
#[test]
fn the_connector_and_core_sockets_are_this_users_alone() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("modes");
    let _core = profile.start_core(&core, "modes-1");
    let _connector = profile.start_connector();
    profile.wait_linked("modes-1");
    for path in [
        profile.data(),
        profile.core_data(),
        profile.data().join("connector.lock"),
    ] {
        let file = Files::open_read(&path).unwrap();
        Files::check_private(&file).unwrap_or_else(|error| panic!("{}: {error:#}", path.display()));
    }
    // A socket is private by its mode, a Unix mechanism; a pipe's access is set when it is made, and the channel's
    // own tests check it.
    #[cfg(unix)]
    for endpoint in [profile.connector_endpoint(), profile.core_endpoint()] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(endpoint.to_string())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "{endpoint} is open to others: {mode:o}");
    }
}

/// A device code, from the real core through the connector: `pair-device --json` gives the fields the desktop app
/// reads, the text gives the code, its QR and where it works, and the MCP tool says the same text.
#[test]
fn pair_device_gives_the_cores_code_with_its_qr() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("pairdev");
    let _core = profile.start_core(&core, "pairdev-1");
    let _connector = profile.start_connector();
    profile.wait_linked("pairdev-1");

    let output = profile
        .connector(&["pair-device", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["ok"], true, "{answer}");
    let code = answer["code"].as_str().unwrap_or("");
    assert!(code.starts_with("SV1."), "{answer}");
    assert!(
        answer["expires_in"].as_u64().is_some_and(|s| s > 0),
        "{answer}"
    );
    // The test's core has only its loopback address.
    assert_eq!(answer["reach"], "local-only", "{answer}");
    assert!(answer["payload"]["urls"].is_array(), "{answer}");

    let output = profile.connector(&["pair-device"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.starts_with("One-time code to pair a device with this machine"),
        "{text}"
    );
    let printed = text.lines().nth(2).unwrap_or("");
    assert!(
        printed.starts_with("SV1.") && printed != code,
        "a fresh code: {text}"
    );
    assert!(text.contains('█') && text.contains('▀'), "{text}");
    assert!(text.contains("no address for another device"), "{text}");
    assert!(text.contains("IP address and port"), "{text}");

    let mut mcp = Mcp::start(profile.connector(&["mcp"]));
    mcp.initialize("connector-pair-device");
    let result = mcp.request(
        "tools/call",
        json!({"name": "voice_pair_device", "arguments": {}}),
    );
    assert_ne!(result["isError"], true, "{result}");
    let said = result["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        said.starts_with("One-time code to pair a device with this machine")
            && said.contains("\n\nSV1.")
            && said.contains('█'),
        "{result}"
    );
    mcp.stop();
}

#[test]
fn t16_fetch_claim_ack_and_redelivery_use_the_real_core() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("turns-pull");
    let _core = profile.start_core(&core, "turns-pull-core");
    let _connector = profile.start_connector();
    profile.wait_linked("turns-pull-core");
    let call = Presentation::open(&profile.core_endpoint());
    let thread = "turns-pull-thread";
    let mut command = profile.connector(&["mcp"]);
    command.env("SIDEVOICE_THREAD", thread);
    let mut mcp = Mcp::start(command);
    mcp.initialize("turns-pull-client");
    let joined = mcp.tool("voice_connect", json!({}));
    assert_eq!(joined["delivery"], "get_messages", "{joined}");
    assert_eq!(joined["initial_reply_context"]["epoch"], 0, "{joined}");
    let selected = core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/select",
        Some(&json!({"session_id":call.session,"thread_id":thread})),
        Some(&call.token),
    );
    let id = uuid::Uuid::new_v4().to_string();
    let posted = core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/text",
        Some(
            &json!({"text":"Pull words","session_id":call.session,"thread_id":thread,
            "binding_id":selected["binding"]["binding_id"],"message_id":id}),
        ),
        Some(&call.token),
    );
    assert_eq!(posted["accepted"], true, "{posted}");
    let check = mcp.tool("get_messages", json!({"operation":"check"}));
    assert_eq!(check["count"], 1, "{check}");
    let first = mcp.tool("get_messages", json!({}));
    assert_eq!(first["messages"][0]["message_id"], id, "{first}");
    assert_eq!(first["messages"][0]["epoch"], 0, "{first}");
    assert!(first["messages"][0]["envelope"]
        .as_str()
        .unwrap()
        .contains("Pull words"));
    let again = mcp.tool("get_messages", json!({}));
    assert_eq!(again["messages"][0]["message_id"], id, "{again}");
    mcp.stop();
    let mut reconnected_command = profile.connector(&["mcp"]);
    reconnected_command.env("SIDEVOICE_THREAD", thread);
    let mut mcp = Mcp::start(reconnected_command);
    mcp.initialize("turns-pull-reconnected");
    let rejoined = mcp.tool("voice_connect", json!({}));
    assert_eq!(rejoined["delivery"], "get_messages", "{rejoined}");
    let recovered = mcp.tool("get_messages", json!({}));
    assert_eq!(recovered["messages"][0]["message_id"], id, "{recovered}");
    assert_eq!(
        recovered["messages"][0]["envelope"],
        first["messages"][0]["envelope"]
    );
    // Let core settle the acknowledgement while its MCP answer is never consumed by the caller.
    mcp.request_without_response(
        "tools/call",
        json!({"name":"get_messages",
        "arguments":{"ack_ids":[id]}}),
    );
    until("lost-answer acknowledgement settled", 15, || {
        let check = mcp.tool("get_messages", json!({"operation":"check"}));
        (check["count"] == 0).then_some(())
    });
    mcp.stop();
    let mut resumed_command = profile.connector(&["mcp"]);
    resumed_command.env("SIDEVOICE_THREAD", thread);
    let mut mcp = Mcp::start(resumed_command);
    mcp.initialize("turns-pull-after-lost-ack");
    mcp.tool("voice_connect", json!({}));
    let duplicate = mcp.tool("get_messages", json!({"ack_ids":[id]}));
    assert_eq!(duplicate["acknowledged"], 0, "{duplicate}");
    assert_eq!(duplicate["count"], 0, "{duplicate}");
    mcp.stop();
}

#[test]
fn t02c_t02d_reply_during_an_open_turn_is_held_and_an_empty_turn_sends_no_note() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("turns-refusal");
    let _core = profile.start_core(&core, "turns-refusal-core");
    let _connector = profile.start_connector();
    profile.wait_linked("turns-refusal-core");
    let call = Presentation::open(&profile.core_endpoint());
    let thread = "turns-refusal-thread";
    let mut command = profile.connector(&["mcp"]);
    command.env("SIDEVOICE_THREAD", thread);
    let mut mcp = Mcp::start(command);
    mcp.initialize("turns-refusal-client");
    let joined = mcp.tool("voice_connect", json!({}));
    assert_eq!(joined["delivery"], "get_messages", "{joined}");
    core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/select",
        Some(&json!({"session_id":call.session,"thread_id":thread})),
        Some(&call.token),
    );
    call.report_turn("started", "open", None);
    let started = call.turn_started("open");
    assert_eq!(started["epoch"], 1, "{started}");
    let args = json!({"text":"Reply during the turn","session_id":call.session,
        "revision":started["revision"],"epoch":started["epoch"],
        "event_id":"refused-event","utterance_id":"refused-utterance"});
    let held = mcp.tool("voice_say", args.clone());
    if pin_predates_held_replies(&held) {
        mcp.stop();
        return;
    }
    assert_eq!(held["status"], "published", "{held}");
    assert!(held.get("reason").is_none(), "{held}");
    let outbox: serde_json::Value =
        serde_json::from_slice(&std::fs::read(profile.data().join("outbox.json")).unwrap())
            .unwrap();
    assert_eq!(outbox, json!([]), "the held reply is published: {outbox}");
    call.report_turn("finished", "open", Some(""));
    // The reply plays on and nothing was withdrawn: the agent is told nothing.
    std::thread::sleep(Duration::from_secs(3));
    let page = mcp.tool("get_messages", json!({}));
    assert_eq!(page["messages"], json!([]), "{page}");
    let again = mcp.tool("voice_say", args);
    assert_eq!(again["status"], "published", "{again}");
    let history = core_json(
        &profile.core_endpoint(),
        "GET",
        &format!("/api/presentation/history?thread_id={thread}"),
        None,
        Some(&call.token),
    );
    let replies = history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["role"] == "assistant")
        .count();
    assert_eq!(replies, 1, "one reply bubble, not duplicated: {history}");
    mcp.stop();
}

#[test]
fn t04_t05_non_editor_can_speak_first_in_push_and_pull() {
    let Some(core) = core_dir() else { return };
    for mode in ["push", "pull"] {
        let profile = Profile::new(&format!("speak-first-{mode}"));
        let _core = profile.start_core(&core, &format!("speak-first-core-{mode}"));
        let _connector = profile.start_connector();
        profile.wait_linked(&format!("speak-first-core-{mode}"));
        let thread = format!("speak-first-thread-{mode}");
        let receiver = http_receiver();
        let mut command = profile.connector(&["mcp"]);
        command.env("SIDEVOICE_THREAD", &thread).env(
            "SIDEVOICE_DELIVERY_URL",
            if mode == "push" {
                receiver.url.as_str()
            } else {
                ""
            },
        );
        let mut mcp = Mcp::start(command);
        mcp.initialize("speak-first-client");
        let joined = mcp.tool("voice_connect", json!({}));
        let context = &joined["initial_reply_context"];
        assert_eq!(context["revision"], 0, "{joined}");
        assert_eq!(context["epoch"], 0, "{joined}");
        let said = mcp.tool(
            "voice_say",
            json!({"conversation":joined["conversation"],"text":format!("Hello in {mode}")}),
        );
        assert_eq!(said["text_saved"], true, "{mode}: {said}");
        mcp.stop();
    }
}

#[test]
fn t07_retry_identifiers_are_a_pair_and_one_pair_creates_one_reply() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("retry-ids");
    let _core = profile.start_core(&core, "retry-ids-core");
    let _connector = profile.start_connector();
    profile.wait_linked("retry-ids-core");
    let call = Presentation::open(&profile.core_endpoint());
    let thread = "retry-ids-thread";
    let receiver = http_receiver();
    let mut command = profile.connector(&["mcp"]);
    command
        .env("SIDEVOICE_THREAD", thread)
        .env("SIDEVOICE_DELIVERY_URL", &receiver.url);
    let mut mcp = Mcp::start(command);
    mcp.initialize("retry-ids-client");
    let joined = mcp.tool("voice_connect", json!({}));
    let conversation = joined["conversation"].clone();
    for single in [
        json!({"event_id":"event-only"}),
        json!({"utterance_id":"utterance-only"}),
    ] {
        let mut args = json!({"conversation":conversation,"text":"One reply"});
        args.as_object_mut()
            .unwrap()
            .extend(single.as_object().unwrap().clone());
        let refused = mcp.request("tools/call", json!({"name":"voice_say","arguments":args}));
        assert_eq!(refused["isError"], true, "{refused}");
        assert!(refused["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("event_id and utterance_id together"));
    }
    let paired = json!({"conversation":conversation,"text":"One reply",
        "event_id":"paired-event","utterance_id":"paired-utterance"});
    let first = mcp.tool("voice_say", paired.clone());
    let again = mcp.tool("voice_say", paired);
    assert_eq!(first["text_saved"], true, "{first}");
    assert_eq!(again["text_saved"], true, "{again}");
    let history = core_json(
        &profile.core_endpoint(),
        "GET",
        &format!("/api/presentation/history?thread_id={thread}"),
        None,
        Some(&call.token),
    );
    let rows = history["messages"].as_array().unwrap();
    assert_eq!(
        rows.iter().filter(|row| row["role"] == "assistant").count(),
        1,
        "{history}"
    );
    mcp.stop();
}

#[test]
fn t07_recovered_attempt_allows_a_new_context_to_play_with_real_core() {
    let Some(core) = core_dir() else { return };
    for admitted in [true, false] {
        let label = if admitted {
            "recover-saved"
        } else {
            "recover-missing"
        };
        let profile = Profile::new(label);
        let _core = profile.start_core(&core, label);
        let mut connector = profile.start_connector();
        profile.wait_linked(label);
        let call = Presentation::open(&profile.core_endpoint());
        let receiver = http_receiver();
        let thread = format!("{label}-thread");
        let mut command = profile.connector(&["mcp"]);
        command
            .env("SIDEVOICE_THREAD", &thread)
            .env("SIDEVOICE_DELIVERY_URL", &receiver.url);
        let mut mcp = Mcp::start(command);
        mcp.initialize("recover-first");
        let joined = mcp.tool("voice_connect", json!({}));
        core_json(
            &profile.core_endpoint(),
            "POST",
            "/api/presentation/select",
            Some(&json!({"session_id":call.session,"thread_id":thread})),
            Some(&call.token),
        );
        let context = joined["initial_reply_context"].clone();
        let original = json!({"event_id":"recover-a-event","utterance_id":"recover-a-utterance",
            "binding_id":joined["binding_id"],"client_ref":thread,
            "session_id":context["session_id"],"revision":context["revision"],
            "epoch":context["epoch"],"text":"First answer","language":null,
            "history_only":false,"attempted":true});
        if admitted {
            let saved = mcp.tool(
                "voice_say",
                json!({"conversation":thread,"text":"First answer",
                "event_id":"recover-a-event","utterance_id":"recover-a-utterance"}),
            );
            assert_eq!(saved["text_saved"], true, "{saved}");
        }
        mcp.stop();
        connector.stop();
        let outbox = profile.data().join("outbox.json");
        Files::write_private(&outbox, &serde_json::to_vec(&json!([original])).unwrap()).unwrap();
        let _connector = profile.start_connector();
        profile.wait_linked(label);
        let mut command = profile.connector(&["mcp"]);
        command
            .env("SIDEVOICE_THREAD", &thread)
            .env("SIDEVOICE_DELIVERY_URL", &receiver.url);
        let mut mcp = Mcp::start(command);
        mcp.initialize("recover-second");
        mcp.tool("voice_connect", json!({}));
        let recovered = mcp.tool(
            "voice_say",
            json!({"conversation":thread,"text":"First answer",
            "session_id":context["session_id"],"revision":context["revision"],
            "epoch":context["epoch"],"event_id":"recover-a-event",
            "utterance_id":"recover-a-utterance"}),
        );
        assert_eq!(recovered["text_saved"], true, "{recovered}");
        assert_eq!(recovered["status"], "published", "{recovered}");
        if admitted {
            assert_eq!(recovered["audio"], "queued", "{recovered}");
        } else {
            assert_eq!(recovered["audio"], "text_only", "{recovered}");
            assert!(recovered.get("reason").is_none(), "{recovered}");
        }
        let retained = read_json(&outbox).unwrap();
        assert_eq!(retained[0]["event_id"], "recover-a-event");
        assert_eq!(retained[0]["resolved"]["text_saved"], true);
        call.report_turn("started", "recover-next-turn", None);
        call.turn_started("recover-next-turn");
        call.report_turn("finished", "recover-next-turn", Some("A new question"));
        let words = until("new words after recovered admission", 15, || {
            receiver
                .bodies
                .recv_timeout(Duration::from_millis(100))
                .ok()
                .filter(|message| message["text"] == "A new question")
        });
        let next = mcp.tool(
            "voice_say",
            json!({"conversation":thread,"text":"Fresh answer",
            "session_id":words["session_id"],"revision":words["revision"],
            "epoch":words["epoch"],"event_id":"recover-b-event",
            "utterance_id":"recover-b-utterance"}),
        );
        assert_eq!(next["status"], "published", "{next}");
        assert_eq!(next["audio"], "queued", "{next}");
        mcp.stop();
    }
}

#[test]
fn t16_large_valid_pull_page_arrives_in_complete_cursor_order() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("pull-large-page");
    let _core = profile.start_core(&core, "pull-large-core");
    let _connector = profile.start_connector();
    profile.wait_linked("pull-large-core");
    let call = Presentation::open(&profile.core_endpoint());
    let thread = "pull-large-thread";
    let mut command = profile.connector(&["mcp"]);
    command.env("SIDEVOICE_THREAD", thread);
    let mut mcp = Mcp::start(command);
    mcp.initialize("pull-large-client");
    mcp.tool("voice_connect", json!({}));
    let selected = core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/select",
        Some(&json!({"session_id":call.session,"thread_id":thread})),
        Some(&call.token),
    );
    let words = "\"".repeat(12_000);
    let mut ids = Vec::new();
    for _ in 0..32 {
        let id = uuid::Uuid::new_v4().to_string();
        let posted = core_json(
            &profile.core_endpoint(),
            "POST",
            "/api/presentation/text",
            Some(
                &json!({"text":words,"session_id":call.session,"thread_id":thread,
                "binding_id":selected["binding"]["binding_id"],"message_id":id}),
            ),
            Some(&call.token),
        );
        assert_eq!(posted["accepted"], true, "{posted}");
        ids.push(id);
    }
    let check = mcp.tool("get_messages", json!({"operation":"check"}));
    assert_eq!(check["count"], 32, "{check}");
    let mut cursor = 0;
    let mut received = Vec::new();
    while received.len() < ids.len() {
        let page = mcp.tool("get_messages", json!({"after":cursor}));
        let messages = page["messages"].as_array().unwrap();
        assert!(!messages.is_empty(), "{page}");
        for message in messages {
            assert_eq!(message["text"], words);
            assert!(message["envelope"].as_str().unwrap().contains(&words));
            received.push(message["message_id"].as_str().unwrap().to_owned());
        }
        cursor = page["cursor"].as_u64().unwrap();
        assert_eq!(page["more"], received.len() < ids.len(), "{page}");
    }
    assert_eq!(received, ids);
    let ack = mcp.tool("get_messages", json!({"ack_ids":ids,"after":cursor}));
    assert_eq!(ack["acknowledged"], 32, "{ack}");
    assert_eq!(ack["count"], 0, "{ack}");
    mcp.stop();
}

fn actual_notice(
    core: &std::path::Path,
    mode: &str,
    label: &str,
    kind: &str,
    produce: impl FnOnce(&Profile, &Presentation, &mut Mcp, &Value),
) -> Value {
    let profile = Profile::new(&format!("notice-{label}-{mode}"));
    let launch = format!("notice-core-{label}-{mode}");
    let _core = profile.start_core(core, &launch);
    let _connector = profile.start_connector();
    profile.wait_linked(&launch);
    let call = Presentation::open(&profile.core_endpoint());
    let receiver = http_receiver();
    let thread = format!("notice-thread-{label}-{mode}");
    let mut command = profile.connector(&["mcp"]);
    command.env("SIDEVOICE_THREAD", &thread).env(
        "SIDEVOICE_DELIVERY_URL",
        if mode == "push" {
            receiver.url.as_str()
        } else {
            ""
        },
    );
    let mut mcp = Mcp::start(command);
    mcp.initialize("notice-client");
    let joined = mcp.tool("voice_connect", json!({}));
    core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/select",
        Some(&json!({"session_id":call.session,"thread_id":thread})),
        Some(&call.token),
    );
    produce(&profile, &call, &mut mcp, &joined);
    let message = if mode == "push" {
        until(&format!("{kind} injected"), 20, || {
            receiver
                .bodies
                .recv_timeout(Duration::from_millis(150))
                .ok()
                .filter(|body| body["notice"]["kind"] == kind)
        })
    } else {
        until(&format!("{kind} pulled"), 20, || {
            let page = mcp.tool("get_messages", json!({}));
            page["messages"].as_array().and_then(|messages| {
                messages
                    .iter()
                    .find(|message| message["notice"]["kind"] == kind)
                    .cloned()
            })
        })
    };
    assert_eq!(message["notice"]["kind"], kind, "{message}");
    let envelope = message["envelope"].as_str().unwrap();
    assert!(
        envelope.contains(&message["notice"].to_string()),
        "{message}"
    );
    assert!(
        envelope.contains(message["notice"]["instruction"].as_str().unwrap()),
        "{message}"
    );
    if message["unheard"]["count"].is_u64() {
        assert_unheard_envelope(&message);
    }
    mcp.stop();
    message
}

#[test]
fn t01_t02a_t02b_real_notices_reach_push_and_pull_with_complete_evidence() {
    let Some(core) = core_dir() else { return };
    for mode in ["push", "pull"] {
        for (label, playback, words, kind) in [
            (
                "interrupted",
                "interrupted",
                Some("Wait"),
                "reply_not_heard",
            ),
            (
                "unstarted-words",
                "unplayed",
                Some("Actually"),
                "reply_not_heard",
            ),
        ] {
            let message = actual_notice(&core, mode, label, kind, |profile, call, mcp, joined| {
                let said = mcp.tool(
                    "voice_say",
                    json!({"conversation":joined["conversation"],
                    "text":"é🐙 original","event_id":"event-1","utterance_id":"utterance-1"}),
                );
                assert_eq!(said["text_saved"], true, "{said}");
                if playback == "interrupted" {
                    call.report_playback("utterance-1", "playing", None, None);
                    call.report_playback(
                        "utterance-1",
                        "interrupted",
                        Some("user_interrupted"),
                        Some(2),
                    );
                }
                confirm_hearing(
                    profile,
                    call,
                    joined["conversation"].as_str().unwrap(),
                    "utterance-1",
                    if playback == "interrupted" {
                        "partial"
                    } else {
                        "not_heard"
                    },
                    (playback == "interrupted").then_some(2),
                );
                call.report_turn("started", "turn-1", None);
                call.turn_started("turn-1");
                if playback == "unplayed" {
                    call.report_playback("utterance-1", "unplayed", Some("newer_turn"), None);
                }
                call.report_turn("finished", "turn-1", words);
            });
            assert_eq!(message["unheard"]["count"], 1, "{message}");
            assert_eq!(message["unheard"]["from"], "é🐙…", "{message}");
            if playback == "interrupted" {
                assert_eq!(message["unheard"]["heard_up_to"], "é🐙", "{message}");
            } else {
                assert!(message["unheard"].get("heard_up_to").is_none(), "{message}");
            }
            if let Some(words) = words {
                assert_eq!(message["text"], words, "{message}");
            } else {
                assert_eq!(message["channel"], "note", "{message}");
                assert_eq!(message["text"], "", "{message}");
            }
        }
    }
}

#[test]
fn t12_local_stop_exposes_only_semantic_partial_hearing_in_push_and_pull() {
    let Some(core) = core_dir() else { return };
    for mode in ["push", "pull"] {
        let note = actual_notice(
            &core,
            mode,
            "local-stop",
            "reply_not_heard",
            |profile, call, mcp, joined| {
                let said = mcp.tool(
                    "voice_say",
                    json!({"conversation":joined["conversation"],
                "text":"Partially delivered","event_id":"stop-event","utterance_id":"stop-utterance"}),
                );
                assert_eq!(said["text_saved"], true, "{said}");
                call.report_playback("stop-utterance", "interrupted", None, Some(2));
                confirm_hearing(
                    profile,
                    call,
                    joined["conversation"].as_str().unwrap(),
                    "stop-utterance",
                    "partial",
                    Some(2),
                );
                call.report_turn("started", "after-stop", None);
                call.turn_started("after-stop");
                call.report_turn("finished", "after-stop", Some("Continue"));
            },
        );
        assert_eq!(note["unheard"]["from"], "Partially…", "{note}");
        assert_eq!(note["unheard"]["heard_up_to"], "Pa", "{note}");
        assert!(note["notice"].get("skipped").is_none());
        assert!(!note["envelope"].as_str().unwrap().contains("skip"));
    }
}

#[test]
fn text_only_written_hearing_is_confirmed_without_an_audio_target_in_both_modes() {
    let Some(core) = core_dir() else { return };
    for mode in ["push", "pull"] {
        let label = format!("written-hearing-{mode}");
        let profile = Profile::new(&label);
        let _core = profile.start_core(&core, &label);
        let _connector = profile.start_connector();
        profile.wait_linked(&label);
        let call = Presentation::open(&profile.core_endpoint());
        let receiver = http_receiver();
        let thread = format!("thread-{label}");
        let mut command = profile.connector(&["mcp"]);
        command.env("SIDEVOICE_THREAD", &thread).env(
            "SIDEVOICE_DELIVERY_URL",
            if mode == "push" {
                receiver.url.as_str()
            } else {
                ""
            },
        );
        let mut mcp = Mcp::start(command);
        mcp.initialize("written-hearing-client");
        let joined = mcp.tool("voice_connect", json!({}));
        core_json(
            &profile.core_endpoint(),
            "POST",
            "/api/presentation/select",
            Some(&json!({"session_id":call.session,"thread_id":thread})),
            Some(&call.token),
        );
        call.report_speech(false, Some("voice_off"));
        let said = mcp.tool(
            "voice_say",
            json!({"conversation":joined["conversation"],
            "text":"Read in text","event_id":"written-event","utterance_id":"written-utterance"}),
        );
        assert_eq!(said["audio"], "text_only", "{said}");
        assert!(said.get("reason").is_none(), "{said}");
        confirm_hearing(&profile, &call, &thread, "written-utterance", "heard", None);
        let history_id = assistant_history_id(&profile, &call, &thread, "written-utterance");
        let history = core_json(
            &profile.core_endpoint(),
            "GET",
            &format!("/api/presentation/history?thread_id={thread}"),
            None,
            Some(&call.token),
        );
        let row = history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == history_id)
            .unwrap();
        assert_eq!(row["hearing"], "heard", "{row}");
        assert_eq!(row["hearing_unconfirmed"], false, "{row}");
        call.report_speech(true, None);
        call.report_turn("started", "after-reading", None);
        call.turn_started("after-reading");
        call.report_turn("finished", "after-reading", Some("Next topic"));
        let message = if mode == "push" {
            receiver
                .bodies
                .recv_timeout(Duration::from_secs(15))
                .unwrap()
        } else {
            until("written receipt next words pulled", 15, || {
                let page = mcp.tool("get_messages", json!({}));
                page["messages"]
                    .as_array()?
                    .iter()
                    .find(|message| message["text"] == "Next topic")
                    .cloned()
            })
        };
        assert_eq!(message["text"], "Next topic", "{message}");
        assert!(message["unheard"].is_null(), "{message}");
        mcp.stop();
    }
}

#[test]
fn t05_checkpoint_interruption_keeps_only_unheard_stage_in_both_modes() {
    let Some(core) = core_dir() else { return };
    for mode in ["push", "pull"] {
        let message = actual_notice(
            &core,
            mode,
            "checkpoint",
            "reply_not_heard",
            |profile, call, mcp, joined| {
                for (event, stage) in [
                    ("ack-event", "ack"),
                    ("checkpoint-event", "checkpoint"),
                    ("result-event", "result"),
                ] {
                    let said = mcp.tool(
                        "voice_say",
                        json!({"conversation":joined["conversation"],
                    "text":stage,"event_id":event,"utterance_id":stage}),
                    );
                    assert_eq!(said["text_saved"], true, "{said}");
                }
                call.report_playback("ack", "heard", None, None);
                confirm_hearing(
                    profile,
                    call,
                    joined["conversation"].as_str().unwrap(),
                    "ack",
                    "heard",
                    None,
                );
                call.report_playback("checkpoint", "playing", None, None);
                call.report_playback(
                    "checkpoint",
                    "interrupted",
                    Some("user_interrupted"),
                    Some(4),
                );
                confirm_hearing(
                    profile,
                    call,
                    joined["conversation"].as_str().unwrap(),
                    "checkpoint",
                    "partial",
                    Some(4),
                );
                call.report_turn("started", "next-turn", None);
                call.turn_started("next-turn");
                call.report_turn("finished", "next-turn", Some("Stop there"));
            },
        );
        // From the cut checkpoint on: it and the result after it.
        assert_eq!(message["unheard"]["count"], 2, "{message}");
        assert_eq!(message["unheard"]["from"], "checkpoin…", "{message}");
        assert_eq!(message["unheard"]["heard_up_to"], "chec", "{message}");
        assert_eq!(message["text"], "Stop there", "{message}");
    }
}

#[test]
fn t06d_real_return_notice_is_delivered_once_in_push_and_pull() {
    let Some(core) = core_dir() else { return };
    for mode in ["push", "pull"] {
        let notice = actual_notice(
            &core,
            mode,
            "return",
            "user_returned",
            |profile, call, mcp, joined| {
                call.report_speech(false, Some("voice_off"));
                let said = mcp.tool("voice_say", json!({"conversation":joined["conversation"],
                "text":"Missed update","event_id":"return-event","utterance_id":"return-utterance"}));
                assert_eq!(said["text_saved"], true, "{said}");
                confirm_hearing(
                    profile,
                    call,
                    joined["conversation"].as_str().unwrap(),
                    "return-utterance",
                    "not_heard",
                    None,
                );
                call.report_speech(true, None);
            },
        );
        assert_eq!(notice["channel"], "note", "{notice}");
        assert_eq!(notice["unheard"]["from"], "Missed…", "{notice}");
    }
}

#[test]
fn t02c_t02d_held_reply_meets_words_or_empty_input_in_both_modes() {
    let Some(core) = core_dir() else { return };
    for mode in ["push", "pull"] {
        for (suffix, words) in [("words", Some("Person's words")), ("empty", None)] {
            let label = format!("refusal-{mode}-{suffix}");
            let profile = Profile::new(&label);
            let _core = profile.start_core(&core, &label);
            let _connector = profile.start_connector();
            profile.wait_linked(&label);
            let call = Presentation::open(&profile.core_endpoint());
            let receiver = http_receiver();
            let thread = format!("thread-{label}");
            let mut command = profile.connector(&["mcp"]);
            command.env("SIDEVOICE_THREAD", &thread).env(
                "SIDEVOICE_DELIVERY_URL",
                if mode == "push" {
                    receiver.url.as_str()
                } else {
                    ""
                },
            );
            let mut mcp = Mcp::start(command);
            mcp.initialize("refusal-client");
            mcp.tool("voice_connect", json!({}));
            core_json(
                &profile.core_endpoint(),
                "POST",
                "/api/presentation/select",
                Some(&json!({"session_id":call.session,"thread_id":thread})),
                Some(&call.token),
            );
            call.report_turn("started", "open", None);
            let started = call.turn_started("open");
            let held = mcp.tool(
                "voice_say",
                json!({"text":"During open turn",
                "session_id":call.session,"revision":started["revision"],"epoch":started["epoch"],
                "event_id":"held-event","utterance_id":"held-utterance"}),
            );
            if pin_predates_held_replies(&held) {
                mcp.stop();
                continue;
            }
            assert_eq!(held["status"], "published", "{held}");
            call.report_turn("finished", "open", words);
            if let Some(words) = words {
                let message = if mode == "push" {
                    receiver
                        .bodies
                        .recv_timeout(Duration::from_secs(15))
                        .unwrap()
                } else {
                    until("the person's words pulled", 15, || {
                        let page = mcp.tool("get_messages", json!({}));
                        page["messages"]
                            .as_array()
                            .and_then(|items| items.first().cloned())
                    })
                };
                assert_eq!(message["text"], words, "{message}");
                assert_eq!(message["channel"], "voice", "{message}");
                assert_eq!(
                    message["unheard"]["count"], 1,
                    "the held reply was withdrawn by the words: {message}"
                );
            } else if mode == "push" {
                assert!(
                    receiver
                        .bodies
                        .recv_timeout(Duration::from_secs(3))
                        .is_err(),
                    "a held reply that plays on sends the agent nothing"
                );
            } else {
                std::thread::sleep(Duration::from_secs(3));
                let page = mcp.tool("get_messages", json!({}));
                assert_eq!(page["messages"], json!([]), "{page}");
            }
            let history = core_json(
                &profile.core_endpoint(),
                "GET",
                &format!("/api/presentation/history?thread_id={thread}"),
                None,
                Some(&call.token),
            );
            let replies = history["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["role"] == "assistant")
                .count();
            assert_eq!(replies, 1, "{history}");
            mcp.stop();
        }
    }
}

#[test]
fn t04a_multiple_publications_keep_core_playback_fifo_in_both_modes() {
    let Some(core) = core_dir() else { return };
    for mode in ["push", "pull"] {
        let profile = Profile::new(&format!("fifo-{mode}"));
        let launch = format!("fifo-core-{mode}");
        let _core = profile.start_core(&core, &launch);
        let _connector = profile.start_connector();
        profile.wait_linked(&launch);
        let call = Presentation::open(&profile.core_endpoint());
        let receiver = http_receiver();
        let thread = format!("fifo-thread-{mode}");
        let mut command = profile.connector(&["mcp"]);
        command.env("SIDEVOICE_THREAD", &thread).env(
            "SIDEVOICE_DELIVERY_URL",
            if mode == "push" {
                receiver.url.as_str()
            } else {
                ""
            },
        );
        let mut mcp = Mcp::start(command);
        mcp.initialize("fifo-client");
        let joined = mcp.tool("voice_connect", json!({}));
        core_json(
            &profile.core_endpoint(),
            "POST",
            "/api/presentation/select",
            Some(&json!({"session_id":call.session,"thread_id":thread})),
            Some(&call.token),
        );
        for (n, stage) in ["first", "second", "third"].iter().enumerate() {
            let said = mcp.tool(
                "voice_say",
                json!({"conversation":joined["conversation"],
                "text":stage,"event_id":format!("fifo-event-{n}"),"utterance_id":stage}),
            );
            assert_eq!(said["text_saved"], true, "{said}");
        }
        let played: Vec<_> = (0..3)
            .map(|_| {
                call.next_frame("voice-reply", 15)["data"]["utterance_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(played, ["first", "second", "third"]);
        for id in played {
            call.report_playback(&id, "heard", None, None);
            confirm_hearing(&profile, &call, &thread, &id, "heard", None);
        }
        mcp.stop();
    }
}

#[test]
fn t06e_no_return_notice_without_a_miss_or_after_another_device_heard() {
    let Some(core) = core_dir() else { return };
    for mode in ["push", "pull"] {
        let profile = Profile::new(&format!("no-return-{mode}"));
        let launch = format!("no-return-core-{mode}");
        let _core = profile.start_core(&core, &launch);
        let _connector = profile.start_connector();
        profile.wait_linked(&launch);
        let call = Presentation::open(&profile.core_endpoint());
        let receiver = http_receiver();
        let thread = format!("no-return-thread-{mode}");
        let mut command = profile.connector(&["mcp"]);
        command.env("SIDEVOICE_THREAD", &thread).env(
            "SIDEVOICE_DELIVERY_URL",
            if mode == "push" {
                receiver.url.as_str()
            } else {
                ""
            },
        );
        let mut mcp = Mcp::start(command);
        mcp.initialize("no-return-client");
        let joined = mcp.tool("voice_connect", json!({}));
        core_json(
            &profile.core_endpoint(),
            "POST",
            "/api/presentation/select",
            Some(&json!({"session_id":call.session,"thread_id":thread})),
            Some(&call.token),
        );
        call.report_speech(false, Some("voice_off"));
        call.report_speech(true, None);
        std::thread::sleep(Duration::from_secs(6));
        if mode == "pull" {
            assert_eq!(
                mcp.tool("get_messages", json!({"operation":"check"}))["count"],
                0
            );
        } else {
            assert!(receiver
                .bodies
                .recv_timeout(Duration::from_millis(100))
                .is_err());
        }
        let other = Presentation::open_second(&profile);
        core_json(
            &profile.core_endpoint(),
            "POST",
            "/api/presentation/select",
            Some(&json!({"session_id":other.session,"thread_id":thread})),
            Some(&other.token),
        );
        let said = mcp.tool(
            "voice_say",
            json!({"conversation":joined["conversation"],
            "text":"Heard elsewhere","event_id":"heard-event","utterance_id":"heard-utterance"}),
        );
        assert_eq!(said["text_saved"], true, "{said}");
        other.report_playback("heard-utterance", "heard", None, None);
        confirm_hearing(&profile, &other, &thread, "heard-utterance", "heard", None);
        std::thread::sleep(Duration::from_millis(150));
        call.report_speech(false, Some("voice_off"));
        call.report_speech(true, None);
        std::thread::sleep(Duration::from_secs(6));
        if mode == "pull" {
            assert_eq!(
                mcp.tool("get_messages", json!({"operation":"check"}))["count"],
                0
            );
        } else {
            assert!(receiver
                .bodies
                .recv_timeout(Duration::from_millis(100))
                .is_err());
        }
        mcp.stop();
    }
}

#[test]
fn t16_failed_injection_and_pull_expose_identical_real_notice_fields() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("notice-parity");
    let _core = profile.start_core(&core, "notice-parity-core");
    let _connector = profile.start_connector();
    profile.wait_linked("notice-parity-core");
    let call = Presentation::open(&profile.core_endpoint());
    let other = Presentation::open_second(&profile);
    let receiver = http_receiver_with_status(503);
    let thread = "notice-parity-thread";
    let mut command = profile.connector(&["mcp"]);
    command
        .env("SIDEVOICE_THREAD", thread)
        .env("SIDEVOICE_DELIVERY_URL", &receiver.url);
    let mut mcp = Mcp::start(command);
    mcp.initialize("notice-parity-client");
    let joined = mcp.tool("voice_connect", json!({}));
    core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/select",
        Some(&json!({"session_id":call.session,"thread_id":thread})),
        Some(&call.token),
    );
    core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/select",
        Some(&json!({"session_id":other.session,"thread_id":thread})),
        Some(&other.token),
    );
    let said = mcp.tool(
        "voice_say",
        json!({"conversation":joined["conversation"],
        "text":"Full parity reply","event_id":"parity-event","utterance_id":"parity-utterance"}),
    );
    assert_eq!(said["text_saved"], true, "{said}");
    call.report_playback("parity-utterance", "playing", None, None);
    call.report_playback(
        "parity-utterance",
        "interrupted",
        Some("user_interrupted"),
        Some(4),
    );
    other.report_playback(
        "parity-utterance",
        "interrupted",
        Some("user_interrupted"),
        Some(1),
    );
    let history_id = assistant_history_id(&profile, &call, thread, "parity-utterance");
    call.report_hearing(&history_id, "parity-utterance", "partial", Some(4));
    other.report_hearing(&history_id, "parity-utterance", "partial", Some(1));
    call.report_turn("started", "parity-turn", None);
    call.turn_started("parity-turn");
    call.report_turn("finished", "parity-turn", Some("New words"));
    let injected = until("failed injected notice", 15, || {
        receiver
            .bodies
            .recv_timeout(Duration::from_millis(100))
            .ok()
            .filter(|message| message["notice"]["kind"] == "reply_not_heard")
    });
    let switched = mcp.tool("voice_connect", json!({}));
    assert_eq!(switched["delivery"], "push", "{switched}");
    let pulled = until("same notice in pull", 15, || {
        let page = mcp.tool("get_messages", json!({}));
        page["messages"].as_array().and_then(|items| {
            items
                .iter()
                .find(|item| item["message_id"] == injected["message_id"])
                .cloned()
        })
    });
    // Push adds thread_id and pull adds cursor/arrival_time. Every shared agent fact must
    // exist on both routes and match exactly, including the issued epoch and hearing evidence.
    assert_eq!(injected["thread_id"], thread, "{injected}");
    for field in [
        "message_id",
        "session_id",
        "revision",
        "epoch",
        "channel",
        "text",
        "notice",
        "unheard",
        "envelope",
    ] {
        assert!(injected.get(field).is_some(), "push {field}: {injected}");
        assert!(pulled.get(field).is_some(), "pull {field}: {pulled}");
        assert_eq!(
            injected[field], pulled[field],
            "{field}: injected={injected}, pulled={pulled}"
        );
    }
    assert_eq!(injected["epoch"], 1, "{injected}");
    assert_eq!(pulled["unheard"]["from"], "Full parity…");
    assert_eq!(pulled["unheard"]["heard_up_to"], "Full");
    assert!(pulled["notice"].get("skipped").is_none());
    mcp.stop();
    let mut command = profile.connector(&["mcp"]);
    command
        .env("SIDEVOICE_THREAD", thread)
        .env("SIDEVOICE_DELIVERY_URL", &receiver.url);
    let mut mcp = Mcp::start(command);
    mcp.initialize("notice-parity-after-claim-release");
    mcp.tool("voice_connect", json!({}));
    other.report_playback(
        "parity-utterance",
        "interrupted",
        Some("user_interrupted"),
        Some(6),
    );
    other.report_hearing(&history_id, "parity-utterance", "partial", Some(6));
    // A late, stronger receipt changes nothing already queued and sends nothing on its own.
    let page = until("frozen notice after a late receipt", 15, || {
        let page = mcp.tool("get_messages", json!({}));
        page["messages"]
            .as_array()?
            .iter()
            .any(|item| item["message_id"] == pulled["message_id"])
            .then_some(page)
    });
    let messages = page["messages"].as_array().unwrap();
    let original = messages
        .iter()
        .find(|item| item["message_id"] == pulled["message_id"])
        .unwrap();
    assert_eq!(original["envelope"], pulled["envelope"]);
    assert_eq!(original["notice"], pulled["notice"]);
    assert_eq!(messages.len(), 1, "no correction note: {page}");
    let acknowledged = mcp.tool("get_messages", json!({"ack_ids":[pulled["message_id"]]}));
    assert_eq!(acknowledged["acknowledged"], 1, "{acknowledged}");
    mcp.stop();
}

#[test]
fn t02c_t02d_backlogged_other_conversation_does_not_disturb_a_held_reply() {
    let Some(core) = core_dir() else { return };
    for (suffix, words) in [("words", Some("New request")), ("empty", None)] {
        let label = format!("backlog-{suffix}");
        let profile = Profile::new(&label);
        let _core = profile.start_core(&core, &label);
        let held = json!([{"client_ref":"older-conversation","binding_id":"old-binding",
            "event_id":"old-event","utterance_id":"old-utterance","session_id":"old-session",
            "revision":0,"epoch":0,"text":"uncertain earlier work","history_only":false,"attempted":true}]);
        let outbox_path = profile.data().join("outbox.json");
        Files::write_private(&outbox_path, held.to_string().as_bytes()).unwrap();
        let _connector = profile.start_connector();
        profile.wait_linked(&label);
        let call = Presentation::open(&profile.core_endpoint());
        let thread = format!("thread-{label}");
        let mut command = profile.connector(&["mcp"]);
        command.env("SIDEVOICE_THREAD", &thread);
        let mut mcp = Mcp::start(command);
        mcp.initialize("backlog-client");
        mcp.tool("voice_connect", json!({}));
        core_json(
            &profile.core_endpoint(),
            "POST",
            "/api/presentation/select",
            Some(&json!({"session_id":call.session,"thread_id":thread})),
            Some(&call.token),
        );
        call.report_turn("started", "open", None);
        let started = call.turn_started("open");
        let held = mcp.tool(
            "voice_say",
            json!({"text":"Held now",
            "session_id":call.session,"revision":started["revision"],"epoch":started["epoch"],
            "event_id":"new-event","utterance_id":"new-utterance"}),
        );
        if pin_predates_held_replies(&held) {
            mcp.stop();
            continue;
        }
        assert_eq!(held["status"], "published", "{held}");
        call.report_turn("finished", "open", words);
        if let Some(words) = words {
            let message = until("backlogged words outcome", 15, || {
                let page = mcp.tool("get_messages", json!({}));
                page["messages"]
                    .as_array()
                    .and_then(|items| items.first().cloned())
            });
            assert_eq!(message["text"], words, "{message}");
        } else {
            std::thread::sleep(Duration::from_secs(3));
            let page = mcp.tool("get_messages", json!({}));
            assert_eq!(page["messages"], json!([]), "{page}");
        }
        let retained: Value =
            serde_json::from_slice(&std::fs::read(&outbox_path).unwrap()).unwrap();
        assert_eq!(retained.as_array().unwrap().len(), 1, "{retained}");
        assert_eq!(retained[0]["event_id"], "old-event", "{retained}");
        mcp.stop();
    }
}

// A façade of another version speaks the wire raw, so this test opens the Unix socket itself.
#[allow(clippy::disallowed_types)]
#[test]
fn t07_t16_detachable_pull_claim_reaches_the_next_real_ipc_owner() {
    use sidevoice_connector::platform::ipc::Endpoint;
    use std::io::{BufRead, BufReader, Write};

    struct Ipc {
        reader: BufReader<LocalStream>,
        serial: u64,
    }
    impl Ipc {
        fn open(endpoint: &Endpoint) -> Self {
            let mut stream = LocalStream::connect(endpoint).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(15)));
            Self {
                reader: BufReader::new(stream),
                serial: 0,
            }
        }
        fn call(&mut self, method: &str, params: Value) -> Value {
            let answer = self.try_call(method, params);
            assert_eq!(answer["ok"], true, "{answer}");
            answer["result"].clone()
        }
        fn try_call(&mut self, method: &str, params: Value) -> Value {
            self.serial += 1;
            writeln!(
                self.reader.get_mut(),
                "{}",
                json!({"id":self.serial,"method":method,"params":params})
            )
            .unwrap();
            self.reader.get_mut().flush().unwrap();
            let mut line = String::new();
            self.reader.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        }
    }

    let Some(core) = core_dir() else { return };
    let profile = Profile::new("detachable-claim");
    let _core = profile.start_core(&core, "detachable-core");
    let _connector = profile.start_connector();
    profile.wait_linked("detachable-core");
    let call = Presentation::open(&profile.core_endpoint());
    let thread = "detachable-thread";
    let registration = json!({"client_ref":"detachable-ref","thread":thread,
        "title":"Detached fetch","harness":"http","delivery":{"kind":"none"},
        "capabilities":{"deliver":"unsupported"},
        "detachable":true});
    let mut first = Ipc::open(&profile.connector_endpoint());
    let joined = first.call("register", registration.clone());
    assert!(joined["binding_id"].is_string(), "{joined}");
    let selected = core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/select",
        Some(&json!({"session_id":call.session,"thread_id":thread})),
        Some(&call.token),
    );
    let binding_id = selected["binding"]["binding_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = uuid::Uuid::new_v4().to_string();
    let posted = core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/text",
        Some(
            &json!({"text":"Claim survives owner exit","session_id":call.session,
            "thread_id":thread,"binding_id":binding_id,"message_id":id}),
        ),
        Some(&call.token),
    );
    assert_eq!(posted["accepted"], true, "{posted}");
    let first_page = first.call("get_messages", json!({"client_ref":"detachable-ref"}));
    assert_eq!(first_page["messages"][0]["message_id"], id, "{first_page}");
    drop(first);
    let mut next = Ipc::open(&profile.connector_endpoint());
    let reclaimed = until("detached owner released", 5, || {
        let answer = next.try_call("register", registration.clone());
        (answer["ok"] == true).then(|| answer["result"].clone())
    });
    assert!(reclaimed["binding_id"].is_string(), "{reclaimed}");
    let again = next.call("get_messages", json!({"client_ref":"detachable-ref"}));
    assert_eq!(again["messages"][0]["message_id"], id, "{again}");
    assert_eq!(
        again["messages"][0]["envelope"],
        first_page["messages"][0]["envelope"]
    );
    let acknowledged = next.call(
        "get_messages",
        json!({"client_ref":"detachable-ref","ack_ids":[id]}),
    );
    assert_eq!(acknowledged["acknowledged"], 1, "{acknowledged}");
    assert_eq!(acknowledged["count"], 0, "{acknowledged}");
}

#[test]
fn a_conversation_rejoins_by_itself_when_its_mcp_server_starts_again_until_it_leaves() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("rejoin");
    let _core = profile.start_core(&core, "rejoin-core");
    let _connector = profile.start_connector();
    profile.wait_linked("rejoin-core");
    let thread = "rejoin-thread";
    let start = |label: &str| {
        let mut command = profile.connector(&["mcp"]);
        command.env("SIDEVOICE_THREAD", thread);
        let mut mcp = Mcp::start(command);
        mcp.initialize(label);
        mcp
    };
    let records =
        || std::fs::read_dir(profile.data().join("rejoin")).map_or(0, |entries| entries.count());

    let mut mcp = start("rejoin-first");
    mcp.tool("voice_connect", json!({}));
    assert_eq!(records(), 1);
    mcp.stop();

    // A new server for the same conversation joins without voice_connect.
    let mut mcp = start("rejoin-second");
    let status = until("the conversation rejoined by itself", 15, || {
        let status = mcp.tool("voice_status", json!({}));
        (status["joined"] == true).then_some(status)
    });
    assert_eq!(status["conversation"], thread, "{status}");

    // Leaving removes the record: the next server does not rejoin.
    mcp.tool("voice_disconnect", json!({}));
    assert_eq!(records(), 0);
    mcp.stop();
    let mut mcp = start("rejoin-third");
    let status = mcp.tool("voice_status", json!({}));
    assert_ne!(status["joined"], true, "{status}");
    mcp.stop();
}

/// A conversation the person closes while no MCP server of its agent runs (so the connector holds no binding the core
/// could tell) stays closed when the agent's session starts again: the rejoin is a resume the core refuses, and its
/// record goes.
#[test]
fn a_conversation_closed_while_its_agent_is_away_does_not_rejoin_by_itself() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("rejoinclosed");
    let _core = profile.start_core(&core, "rejoin-closed-core");
    let _connector = profile.start_connector();
    profile.wait_linked("rejoin-closed-core");
    let call = Presentation::open(&profile.core_endpoint());
    let thread = "rejoin-closed-thread";
    let start = |label: &str| {
        let mut command = profile.connector(&["mcp"]);
        command.env("SIDEVOICE_THREAD", thread);
        let mut mcp = Mcp::start(command);
        mcp.initialize(label);
        mcp
    };
    let records =
        || std::fs::read_dir(profile.data().join("rejoin")).map_or(0, |entries| entries.count());
    let participants = || {
        core_json(
            &profile.core_endpoint(),
            "GET",
            "/api/presentation/participants",
            None,
            Some(&call.token),
        )
    };

    let mut mcp = start("rejoin-closed-first");
    mcp.tool("voice_connect", json!({"title":"Closed while away"}));
    assert_eq!(records(), 1);
    mcp.stop();
    until("the connector let go of the binding", 15, || {
        (participants()["participants"].as_array()?.is_empty()).then_some(())
    });

    // The person closes it in the app while nothing of the agent runs.
    core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/close",
        Some(&json!({"thread_id": thread})),
        Some(&call.token),
    );

    let mut mcp = start("rejoin-closed-second");
    until("the refused rejoin removed the record", 15, || {
        (records() == 0).then_some(())
    });
    let status = mcp.tool("voice_status", json!({}));
    assert_ne!(status["joined"], true, "{status}");
    let view = participants();
    assert!(
        view["participants"].as_array().unwrap().is_empty(),
        "{view}"
    );
    assert!(
        view["closed_threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == thread),
        "{view}"
    );
    mcp.stop();

    // Nothing comes back on a later start either.
    let mut mcp = start("rejoin-closed-third");
    std::thread::sleep(Duration::from_secs(2));
    let status = mcp.tool("voice_status", json!({}));
    assert_ne!(status["joined"], true, "{status}");
    assert!(participants()["participants"]
        .as_array()
        .unwrap()
        .is_empty());
    mcp.stop();
}

/// A conversation one device removed while its agent was away rejoins for the devices that still show it, and stays
/// removed from that device: the rejoin is a resume, not the agent connecting anew (which would bring it back to all).
#[test]
fn a_rejoin_keeps_a_conversation_removed_from_a_device() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("rejoinremoved");
    let _core = profile.start_core(&core, "rejoin-removed-core");
    let _connector = profile.start_connector();
    profile.wait_linked("rejoin-removed-core");
    let removing = Presentation::open(&profile.core_endpoint());
    let keeping = Presentation::open_second(&profile);
    let thread = "rejoin-removed-thread";
    let start = |label: &str| {
        let mut command = profile.connector(&["mcp"]);
        command.env("SIDEVOICE_THREAD", thread);
        let mut mcp = Mcp::start(command);
        mcp.initialize(label);
        mcp
    };
    let shows = |device: &Presentation| {
        core_json(
            &profile.core_endpoint(),
            "GET",
            "/api/presentation/participants",
            None,
            Some(&device.token),
        )["participants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["thread_id"] == thread)
    };

    let mut mcp = start("rejoin-removed-first");
    mcp.tool("voice_connect", json!({"title":"Removed from one device"}));
    until("both devices show the conversation", 15, || {
        (shows(&removing) && shows(&keeping)).then_some(())
    });
    mcp.stop();
    until("the connector let go of the binding", 15, || {
        (!shows(&keeping)).then_some(())
    });

    let removed = core_json(
        &profile.core_endpoint(),
        "POST",
        "/api/presentation/remove",
        Some(&json!({"thread_id": thread})),
        Some(&removing.token),
    );
    assert_eq!(removed["closed"], false, "{removed}");

    let mut mcp = start("rejoin-removed-second");
    until("the conversation rejoined by itself", 15, || {
        let status = mcp.tool("voice_status", json!({}));
        (status["joined"] == true).then_some(())
    });
    until("the keeping device shows it again", 15, || {
        shows(&keeping).then_some(())
    });
    assert!(!shows(&removing), "the removing device shows it again");
    mcp.stop();
}

/// The pod restarts: the core comes back without what it knew (no binding of the old id, no conversation) and so does
/// the connector. The agent's MCP server starts again: the core does not know the recorded binding, so the rejoin is
/// the conversation joining anew, and its record carries the new binding id.
#[test]
fn a_conversation_rejoins_after_the_core_lost_its_state_and_records_the_new_binding() {
    let Some(core) = core_dir() else { return };
    let profile = Profile::new("rejoinlost");
    let mut core_process = profile.start_core(&core, "rejoin-lost-core-1");
    let mut connector = profile.start_connector();
    profile.wait_linked("rejoin-lost-core-1");
    let thread = "rejoin-lost-thread";
    let start = |label: &str| {
        let mut command = profile.connector(&["mcp"]);
        command.env("SIDEVOICE_THREAD", thread);
        let mut mcp = Mcp::start(command);
        mcp.initialize(label);
        mcp
    };
    let recorded = || {
        let dir = profile.data().join("rejoin");
        let entry = std::fs::read_dir(dir).ok()?.flatten().next()?;
        read_json(&entry.path())
    };

    let mut mcp = start("rejoin-lost-first");
    mcp.tool("voice_connect", json!({"title":"Across a restart"}));
    let old = recorded().expect("the join left a record")["binding_id"]
        .as_str()
        .expect("a core binding id")
        .to_owned();
    mcp.stop();
    connector.stop();
    core_process.stop();

    // The core's disk is gone (a new pod): everything it kept is removed, the connector's own state stays.
    for entry in std::fs::read_dir(profile.core_data()).unwrap().flatten() {
        let path = entry.path();
        let _ = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
    let _core_process = profile.start_core(&core, "rejoin-lost-core-2");
    let _connector = profile.start_connector();
    profile.wait_linked("rejoin-lost-core-2");

    let mut mcp = start("rejoin-lost-second");
    let status = until("the conversation rejoined by itself", 30, || {
        let status = mcp.tool("voice_status", json!({}));
        (status["joined"] == true).then_some(status)
    });
    assert_eq!(status["conversation"], thread, "{status}");
    let new = until("the record carries the new binding id", 30, || {
        let id = recorded()?["binding_id"].as_str()?.to_owned();
        (id != old).then_some(id)
    });
    assert!(!new.starts_with("local-"), "{new}");
    mcp.stop();
}
