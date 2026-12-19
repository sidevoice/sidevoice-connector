//! The protocol evolves like a production API (sidevoice/sidevoice-core#112): a core, a façade or a daemon of another
//! version may send fields and enum values this one does not know. Each is read for what it knows: unknown fields are
//! ignored, an unknown value gets its defined default, and nothing is refused for them.

use super::Daemon;
use crate::adapters::{prepare_pull_page, PULL_POSITION_FIELD};
use crate::adapters::{
    CallContext, Conversation, Harness, Inbound, Model, Registry, Sent, State, Status,
};
use crate::link::Link;
use crate::profile::Profile;
use anyhow::Result;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio_tungstenite::tungstenite::Message;

/// A harness that takes every message and keeps the frames it was handed.
struct Recorder {
    frames: Arc<Mutex<Vec<Value>>>,
}

impl Harness for Recorder {
    fn id(&self) -> &'static str {
        "recorder"
    }
    fn registration(&self) -> &dyn crate::adapters::registration::Registration {
        &crate::adapters::Unregistered
    }

    fn identify(&self, _: &CallContext) -> Result<Option<Conversation>> {
        Ok(None)
    }

    fn send<'a>(&'a self, _: &'a Conversation, frame: &'a Value) -> BoxFuture<'a, Sent> {
        Box::pin(async move {
            self.frames.lock().unwrap().push(frame.clone());
            Sent::Accepted
        })
    }

    fn state<'a>(&'a self, _: &'a Conversation) -> BoxFuture<'a, State> {
        Box::pin(async {
            State {
                status: Status::Idle,
                model: Some(Model {
                    name: "m-1".into(),
                    effort: Some("high".into()),
                    thinking: None,
                }),
                inbound: Inbound::Open,
            }
        })
    }

    fn received<'a>(&'a self, _: &'a Conversation, _: &'a [String]) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async { Vec::new() })
    }
}

fn daemon(scratch: &tempfile::TempDir, link: Arc<Link>) -> (Arc<Daemon>, Arc<Mutex<Vec<Value>>>) {
    let profile = Profile::for_test(scratch.path(), &Registry::homes());
    let frames = Arc::new(Mutex::new(Vec::new()));
    let registry = Registry::new(vec![Arc::new(Recorder {
        frames: frames.clone(),
    })]);
    let (replay_tx, _replay_rx) = tokio::sync::mpsc::channel(1);
    let (shutdown, _) = tokio::sync::watch::channel(false);
    let daemon = Daemon::new(profile, link, replay_tx, registry, false, shutdown).unwrap();
    (daemon, frames)
}

/// A registration as a newer façade sends it: fields this daemon does not know at the top and inside its objects.
fn registration(client_ref: &str) -> Value {
    json!({"client_ref":client_ref,"thread":client_ref,"title":"Future","harness":"recorder",
        "delivery":{"kind":"recorder","thread":client_ref,"future_route_hint":{"socket":"/nowhere"}},
        "engine":{"model":"m-1","effort":"high","thinking":null,"future_engine_field":[1, 2]},
        "detachable":true,"future_field":"ignored","future_object":{"nested":{"deeper":true}}})
}

/// Plays the core's side of the link: every request is answered as a newer core would, with fields this connector
/// does not know and, for speech, a status it has never heard of.
pub(super) fn play_core(link: Arc<Link>, mut frames: tokio::sync::mpsc::Receiver<Message>) {
    tokio::spawn(async move {
        while let Some(Message::Text(text)) = frames.recv().await {
            let frame: Value = serde_json::from_str(text.as_str()).unwrap();
            let Some(id) = frame.get("id").cloned() else {
                continue;
            };
            let params = &frame["params"];
            let result = match frame["method"].as_str() {
                Some("binding.register") => {
                    json!({"binding_id":format!("core-{}", params["client_ref"].as_str().unwrap()),
                    "error":null,"epoch":0,"initial_reply_context":{"thread_id":params["thread"],"session_id":format!("binding:core-{}", params["client_ref"].as_str().unwrap()),"revision":0,"epoch":0},"status":"registered_somewhere_new","future":{"nested":{"x":1}}})
                }
                Some("speech.publish") => {
                    if params["text"] == "unknown context" {
                        json!({"event_id":params["event_id"],"utterance_id":params["utterance_id"],
                            "status":"rejected","terminal":true,"error":"room.speech_context_invalid","reason_code":"application_refusal",
                            "future":{"nested":true}})
                    } else {
                        json!({"event_id":params["event_id"],"utterance_id":params["utterance_id"],
                        "text_saved":true,"status":"a_status_from_the_future","reason":"new_reason",
                        "future":{"nested":[1, 2]}})
                    }
                }
                Some("input.pull") => {
                    let after = params["after"].as_u64().unwrap_or(0);
                    let next = after + 1;
                    let messages = if params["operation"] == "get" && next <= 620 {
                        let mut message = json!({"message_id":format!("pull-{next}"),"session_id":"s",
                            "revision":next,"epoch":next,"channel":"voice","text":"words",
                            "arrival_time":1792000000});
                        message[PULL_POSITION_FIELD] = json!(next);
                        vec![message]
                    } else {
                        Vec::new()
                    };
                    let count = messages.len();
                    let mut page = json!({"messages":messages,"count":count,"more":false,
                        "acknowledged":params["ack_ids"].as_array().map_or(0,Vec::len)});
                    page[PULL_POSITION_FIELD] = json!(if count == 0 { after } else { next });
                    page
                }
                _ => json!({}),
            };
            link.answer(
                json!({"jsonrpc":"2.0","id":id,"result":result,"future_envelope":{"trace":"t"}}),
            )
            .await
            .unwrap();
        }
    });
}

#[test]
fn t16_complete_pull_pages_fit_ipc_and_keep_the_next_position() {
    let source: Vec<Value> = (1..=32)
        .map(|n| {
            let mut message = json!({"message_id":format!("m-{n}"),"session_id":"s","revision":n,
                "epoch":0,"channel":"voice","text":"\"".repeat(12_000),
                "arrival_time":1792000000});
            message[PULL_POSITION_FIELD] = json!(n);
            message
        })
        .collect();
    let raw = json!({"messages":source.clone(),"count":32,"more":false});
    assert!(serde_json::to_vec(&raw).unwrap().len() < 1 << 20);
    let mut delivered = Vec::new();
    let mut position = 0;
    while delivered.len() < 32 {
        let mut page = json!({"messages":source.iter().filter(|m| m[PULL_POSITION_FIELD].as_u64().unwrap() > position).cloned().collect::<Vec<_>>(),
            "count":32-delivered.len(),"more":false});
        prepare_pull_page(&mut page, position).unwrap();
        let messages = page["messages"].as_array().unwrap();
        assert!(!messages.is_empty());
        assert!(
            serde_json::to_vec(&json!({"id":u64::MAX,"ok":true,"result":page.clone()}))
                .unwrap()
                .len()
                < crate::frame::MESSAGE_LIMIT
        );
        for message in messages {
            assert!(message["envelope"]
                .as_str()
                .unwrap()
                .contains(&"\"".repeat(12_000)));
            delivered.push(message["message_id"].as_str().unwrap().to_owned());
        }
        position = page[PULL_POSITION_FIELD].as_u64().unwrap();
        assert_eq!(page["more"], delivered.len() < 32);
    }
    assert_eq!(
        delivered,
        (1..=32).map(|n| format!("m-{n}")).collect::<Vec<_>>()
    );
}

/// The core link: the frames a newer core sends this daemon (`connector.welcome`, `input.deliver`,
/// `binding.close`, a method it has never heard of) and its answers to the daemon's own requests
/// (`binding.register`, `speech.publish`), all with extra fields, nested too, and enum values it does not know.
#[tokio::test]
async fn core_link_frames_with_unknown_fields_and_values_are_read_for_what_they_know() {
    let scratch = crate::test_support::temp_dir("contract-link");
    let link = Link::new();
    let core = link.attached().await;
    play_core(link.clone(), core);
    let (daemon, frames) = daemon(&scratch, link);

    // binding.register answered with `"error": null` and fields of its own: the binding is the core's.
    let joined = daemon
        .command(1, "register", registration("t-1"))
        .await
        .unwrap();
    assert_eq!(joined["binding_id"], "core-t-1", "{joined}");
    assert_eq!(joined["connected"], true, "{joined}");

    let welcome = daemon
        .handle_incoming(
            "connector.welcome",
            &json!({"core":{"version":"9.9.9"},"future":[1]}),
        )
        .await;
    assert_eq!(welcome, json!({}));

    // input.deliver with extra keys, nested ones in `unheard`, and a channel this connector does not know: delivered,
    // and the agent reads it as voice, the default.
    let frame = json!({"binding_id":"core-t-1","message_id":"m-1","session_id":"s","revision":3,"epoch":1,
        "text":"hello","channel":"a_channel_from_the_future","future_field":{"nested":true},
        "unheard":{"count":1,"from":"earlier…","heard_up_to":"ear","replies":[{"text":"earlier"}],"future":{"nested":"x"}}});
    let delivered = daemon.handle_incoming("input.deliver", &frame).await;
    assert_eq!(delivered["status"], "accepted", "{delivered}");
    assert_eq!(
        frames.lock().unwrap().as_slice(),
        std::slice::from_ref(&frame)
    );
    let envelope = crate::adapters::envelope(&frame).unwrap();
    assert_eq!(
        envelope.lines().next().unwrap(),
        "[sidevoice channel=voice session_id=s revision=3 epoch=1 message_id=m-1 style=normal unheard=1 unheard_from=\"earlier…\" heard_up_to=ear]"
    );
    assert!(envelope.contains("\n\nhello"));
    assert!(
        !envelope.contains("Reply starting"),
        "fields it does not know are not rendered"
    );

    // input.received with extra keys and an id that is not text: answered for the ids it can read, from the record.
    let asked = daemon
        .handle_incoming(
            "input.received",
            &json!({"binding_id":"core-t-1","message_ids":["m-1",{"future":1},"m-never"],
                "future_field":{"nested":true}}),
        )
        .await;
    assert_eq!(asked["received"], json!([]), "{asked}");
    assert_eq!(asked["unknown"], json!(["m-never"]), "{asked}");

    // speech.publish answered with a status and fields this connector does not know: saved is saved.
    let said = daemon
        .command(
            1,
            "publish",
            json!({"client_ref":"t-1","session_id":"s","revision":3,"epoch":1,"text":"reply",
                "future_publish_field":{"nested":1}}),
        )
        .await
        .unwrap();
    assert_eq!(said["text_saved"], true, "{said}");
    assert_eq!(said["status"], "a_status_from_the_future", "{said}");
    assert!(
        daemon.outbox.lock().await.is_empty(),
        "the saved speech left the outbox"
    );
    let refused = daemon
        .command(
            1,
            "publish",
            json!({"client_ref":"t-1","session_id":"s",
        "revision":3,"epoch":1,"text":"unknown context"}),
        )
        .await
        .unwrap();
    assert_eq!(refused["status"], "rejected", "{refused}");
    assert_eq!(refused["error"], "room.speech_context_invalid", "{refused}");
    assert!(
        daemon.outbox.lock().await.is_empty(),
        "a terminal refusal cannot retry as speech"
    );

    let status = daemon.command(1, "status", json!({})).await.unwrap();
    assert_eq!(status["bindings"][0]["binding_id"], "core-t-1", "{status}");

    // A method this connector has never heard of, asked with an ID: a defined answer, and the link stays.
    let unknown = daemon
        .handle_incoming("a.method.from.the.future", &json!({"x":1}))
        .await;
    assert_eq!(unknown, json!({"error":{"key":"connector.unknown-method"}}));

    // binding.close with fields of its own and a reason this connector does not know: closed, with that reason.
    let closed = daemon
        .handle_incoming(
            "binding.close",
            &json!({"binding_id":"core-t-1","reason":"a_reason_from_the_future","future":{"by":"client"}}),
        )
        .await;
    assert_eq!(closed, json!({}));
    let status = daemon.command(1, "status", json!({})).await.unwrap();
    assert_eq!(status["bindings"], json!([]), "{status}");
    assert_eq!(
        status["closed_reasons"]["t-1"], "a_reason_from_the_future",
        "{status}"
    );
}

#[tokio::test]
async fn unresolved_other_conversation_does_not_hide_live_refusal() {
    let scratch = crate::test_support::temp_dir("outbox-other-conversation");
    let link = Link::new();
    let core = link.attached().await;
    play_core(link.clone(), core);
    let (daemon, _) = daemon(&scratch, link);
    daemon
        .command(1, "register", registration("a"))
        .await
        .unwrap();
    daemon
        .command(2, "register", registration("b"))
        .await
        .unwrap();
    daemon
        .queue(
            json!({"client_ref":"a","binding_id":"core-a","event_id":"event-a",
        "utterance_id":"utterance-a","session_id":"s","revision":1,"epoch":0,
        "text":"unresolved","history_only":false,"attempted":true}),
        )
        .await
        .unwrap();
    let refused = daemon
        .command(
            2,
            "publish",
            json!({"client_ref":"b","session_id":"s",
        "revision":1,"epoch":0,"text":"unknown context"}),
        )
        .await
        .unwrap();
    assert_eq!(refused["status"], "rejected", "{refused}");
    assert_eq!(refused["error"], "room.speech_context_invalid", "{refused}");
    let outbox = daemon.outbox.lock().await;
    assert_eq!(outbox.len(), 1, "{outbox:?}");
    assert_eq!(outbox[0]["event_id"], "event-a");
}

#[tokio::test]
async fn uncertain_publication_keeps_its_fingerprint_and_unsent_work_is_suppressed() {
    let scratch = crate::test_support::temp_dir("outbox-immutable");
    let link = Link::new();
    let core = link.attached().await;
    play_core(link.clone(), core);
    let (daemon, _) = daemon(&scratch, link);
    daemon
        .command(1, "register", registration("a"))
        .await
        .unwrap();
    let base = json!({"client_ref":"a","binding_id":"core-a","session_id":"s",
        "revision":1,"epoch":0,"text":"reply","history_only":false});
    let mut attempted = base.clone();
    attempted["event_id"] = json!("event-a");
    attempted["utterance_id"] = json!("utterance-a");
    attempted["attempted"] = json!(true);
    daemon.queue(attempted).await.unwrap();
    let mut unsent = base;
    unsent["event_id"] = json!("event-b");
    unsent["utterance_id"] = json!("utterance-b");
    daemon.queue(unsent).await.unwrap();
    daemon.retire_held_audio().await.unwrap();
    let outbox = daemon.outbox.lock().await.clone();
    assert_eq!(outbox[0]["history_only"], false);
    assert_eq!(outbox[0]["attempted"], true);
    assert_eq!(outbox[1]["history_only"], true);
    daemon.flush_outbox().await;
    let outbox = daemon.outbox.lock().await.clone();
    assert_eq!(outbox.len(), 1, "{outbox:?}");
    assert_eq!(outbox[0]["event_id"], "event-a");
}

#[tokio::test]
async fn paired_retry_ids_share_one_pending_publication_and_reject_conflicting_reuse() {
    let scratch = crate::test_support::temp_dir("pending-retry-ids");
    let (daemon, _) = daemon(&scratch, Link::new());
    daemon
        .command(1, "register", registration("a"))
        .await
        .unwrap();
    let args = json!({"client_ref":"a","session_id":"s","revision":1,"epoch":0,
        "text":"same reply","event_id":"same-event","utterance_id":"same-utterance"});
    let first = daemon.command(1, "publish", args.clone()).await.unwrap();
    let second = daemon.command(1, "publish", args.clone()).await.unwrap();
    assert_eq!(first["status"], "queued", "{first}");
    assert_eq!(second["status"], "queued", "{second}");
    assert_eq!(daemon.outbox.lock().await.len(), 1);
    let mut changed = args;
    changed["text"] = json!("different reply");
    assert!(daemon
        .command(1, "publish", changed)
        .await
        .unwrap_err()
        .to_string()
        .contains("conflict"));
    assert_eq!(daemon.outbox.lock().await.len(), 1);
}

#[tokio::test]
async fn lost_admission_recovers_original_and_does_not_bar_new_audio() {
    for outcome in ["saved", "refused", "missing"] {
        let scratch = crate::test_support::temp_dir(&format!("lost-admission-{outcome}"));
        let link = Link::new();
        let mut frames = link.attached().await;
        let (published_tx, mut published_rx) = tokio::sync::mpsc::unbounded_channel();
        let answering_link = link.clone();
        tokio::spawn(async move {
            while let Some(Message::Text(text)) = frames.recv().await {
                let frame: Value = serde_json::from_str(text.as_str()).unwrap();
                if frame["method"] == "binding.register" {
                    answering_link.answer(json!({"jsonrpc":"2.0","id":frame["id"],
                        "result":{"binding_id":"core-a","initial_reply_context":{"session_id":"s","revision":1,"epoch":0}}})).await.unwrap();
                } else if frame["method"] == "speech.publish" {
                    published_tx.send(frame["params"].clone()).unwrap();
                    if frame["params"]["event_id"] == "next-event" {
                        answering_link
                            .answer(json!({"jsonrpc":"2.0","id":frame["id"],
                            "result":{"event_id":"next-event","utterance_id":"next-utterance",
                                "status":"published","text_saved":true}}))
                            .await
                            .unwrap();
                    }
                } else if frame["method"] == "speech.recover" {
                    let params = &frame["params"];
                    assert_eq!(params["recovery_binding_id"], "core-a");
                    assert_eq!(params["history_only"], false);
                    assert!(params.get("attempted").is_none());
                    let result = if outcome == "refused" {
                        json!({"event_id":params["event_id"],"utterance_id":params["utterance_id"],
                            "status":"rejected","terminal":true,"error":"room.speech_context_invalid","reason_code":"application_refusal"})
                    } else {
                        json!({"event_id":params["event_id"],"utterance_id":params["utterance_id"],
                            "status":if outcome == "missing" { "text_only" } else { "published" },
                            "reason":if outcome == "missing" { "connector_disconnected" } else { "" },
                            "text_saved":true})
                    };
                    answering_link
                        .answer(json!({"jsonrpc":"2.0","id":frame["id"],
                        "result":result}))
                        .await
                        .unwrap();
                }
            }
        });
        let (daemon, _) = daemon(&scratch, link);
        daemon
            .command(1, "register", registration("a"))
            .await
            .unwrap();
        let args = json!({"client_ref":"a","session_id":"s",
            "revision":1,"epoch":0,"text":format!("{outcome} reply"),
            "event_id":format!("{outcome}-event"),"utterance_id":format!("{outcome}-utterance")});
        let answer = daemon.command(1, "publish", args.clone()).await.unwrap();
        assert_eq!(answer["status"], "admission_unknown", "{answer}");
        let sent = published_rx.try_recv().unwrap();
        assert_eq!(sent["history_only"], false, "{sent}");
        assert!(
            sent.get("attempted").is_none(),
            "local state leaked to core: {sent}"
        );
        daemon.retire_held_audio().await.unwrap();
        let recovered = daemon.command(1, "publish", args).await.unwrap();
        assert_eq!(
            recovered["status"],
            if outcome == "refused" {
                "rejected"
            } else if outcome == "missing" {
                "text_only"
            } else {
                "published"
            },
            "{recovered}"
        );
        let retained = daemon.outbox.lock().await.clone();
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0]["resolved"], recovered);
        let next = daemon
            .command(
                1,
                "publish",
                json!({"client_ref":"a","session_id":"s",
            "revision":1,"epoch":1,"text":"fresh answer","event_id":"next-event",
            "utterance_id":"next-utterance"}),
            )
            .await
            .unwrap();
        assert_eq!(next["status"], "published", "{next}");
        let sent_next = published_rx.try_recv().unwrap();
        assert_eq!(sent_next["event_id"], "next-event");
        assert_eq!(sent_next["history_only"], false);
        assert!(
            published_rx.try_recv().is_err(),
            "uncertain first admission was replayed"
        );
    }
}

#[tokio::test]
async fn recovery_re_registers_an_unknown_binding_without_changing_original_fields() {
    let scratch = crate::test_support::temp_dir("recover-unknown-binding");
    let link = Link::new();
    let mut frames = link.attached().await;
    let answering_link = link.clone();
    tokio::spawn(async move {
        let mut registrations = 0;
        let mut recoveries = 0;
        while let Some(Message::Text(text)) = frames.recv().await {
            let frame: Value = serde_json::from_str(text.as_str()).unwrap();
            if frame["method"] == "binding.register" {
                registrations += 1;
                let id = if registrations == 1 {
                    "core-a"
                } else {
                    "core-a-new"
                };
                answering_link
                    .answer(json!({"jsonrpc":"2.0","id":frame["id"],
                    "result":{"binding_id":id,"initial_reply_context":{}}}))
                    .await
                    .unwrap();
            } else if frame["method"] == "speech.recover" {
                recoveries += 1;
                let params = &frame["params"];
                assert_eq!(params["binding_id"], "core-a");
                assert_eq!(params["history_only"], false);
                assert_eq!(
                    params["recovery_binding_id"],
                    if recoveries == 1 {
                        "core-a"
                    } else {
                        "core-a-new"
                    }
                );
                let result = if recoveries == 1 {
                    json!({"status":"unknown_binding","event_id":params["event_id"],
                        "utterance_id":params["utterance_id"]})
                } else {
                    json!({"status":"text_only","reason":"connector_disconnected","text_saved":true,
                        "event_id":params["event_id"],"utterance_id":params["utterance_id"]})
                };
                answering_link
                    .answer(json!({"jsonrpc":"2.0","id":frame["id"],"result":result}))
                    .await
                    .unwrap();
            } else if frame["method"] == "speech.publish" {
                panic!("uncertain first admission was blindly retried");
            }
        }
    });
    let (daemon, _) = daemon(&scratch, link);
    daemon
        .command(1, "register", registration("a"))
        .await
        .unwrap();
    daemon
        .queue(
            json!({"client_ref":"a","binding_id":"core-a","event_id":"event-a",
        "utterance_id":"utterance-a","session_id":"s","revision":1,"epoch":0,
        "text":"reply","language":null,"history_only":false,"attempted":true}),
        )
        .await
        .unwrap();
    let result = daemon
        .command(
            1,
            "publish",
            json!({"client_ref":"a","session_id":"s",
        "revision":1,"epoch":0,"text":"reply","event_id":"event-a",
        "utterance_id":"utterance-a"}),
        )
        .await
        .unwrap();
    assert_eq!(result["status"], "text_only", "{result}");
    assert_eq!(result["reason"], "connector_disconnected", "{result}");
    let retained = daemon.outbox.lock().await.clone();
    assert_eq!(retained[0]["binding_id"], "core-a");
    assert_eq!(retained[0]["resolved"], result);
}

/// The façade↔daemon IPC: every command a newer `sidevoice mcp` sends, with fields this daemon does not know at the
/// top and nested, is answered for what it knows. A command it has never heard of gets a defined refusal.
#[tokio::test]
async fn ipc_commands_with_unknown_fields_are_read_for_what_they_know() {
    let scratch = crate::test_support::temp_dir("contract-ipc");
    let (daemon, _) = daemon(&scratch, Link::new());

    let joined = daemon
        .command(7, "register", registration("t-2"))
        .await
        .unwrap();
    assert_eq!(joined["thread"], "t-2", "{joined}");
    let binding_id = joined["binding_id"].as_str().unwrap().to_owned();

    let status = daemon
        .command(7, "status", json!({"future":{"verbose":true}}))
        .await
        .unwrap();
    let listed = &status["bindings"][0];
    assert_eq!(listed["client_ref"], "t-2", "{status}");
    assert_eq!(listed["engine"]["model"], "m-1", "{status}");
    assert_eq!(listed["inbound"]["ok"], true, "{status}");
    assert!(
        listed.get("deliveries").is_none(),
        "only when asked: {status}"
    );
    let diagnosed = daemon
        .command(7, "status", json!({"deliveries":true,"future":1}))
        .await
        .unwrap();
    assert_eq!(
        diagnosed["bindings"][0]["deliveries"],
        json!([]),
        "{diagnosed}"
    );
    assert_eq!(diagnosed["bindings"][0]["awaiting_read"], 0, "{diagnosed}");

    // No core: the speech is queued, whatever else the call carried.
    let said = daemon
        .command(
            7,
            "publish",
            json!({"client_ref":"t-2","session_id":"s","revision":1,"epoch":0,"text":"queued",
                "language":"a_language_from_the_future","future":{"nested":[1]}}),
        )
        .await
        .unwrap();
    assert_eq!(said["status"], "queued", "{said}");
    let second = daemon
        .command(
            7,
            "publish",
            json!({"client_ref":"t-2","session_id":"s","revision":1,"epoch":0,
                "text":"queued second"}),
        )
        .await
        .unwrap();
    assert_eq!(second["status"], "queued", "{second}");
    let outbox = daemon.outbox.lock().await.clone();
    assert_eq!(outbox.len(), 2);
    assert_eq!(outbox[0]["text"], "queued");
    assert_eq!(outbox[1]["text"], "queued second");
    assert!(outbox.iter().all(|item| item["history_only"] == true));
    let persisted: Value = serde_json::from_slice(
        &std::fs::read(scratch.path().join("sidevoice/outbox.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        persisted,
        json!(outbox),
        "publication order must survive restart"
    );

    // A detachable conversation another façade adopts, asked with fields of its own.
    let left = daemon
        .command(
            7,
            "unregister",
            json!({"binding_id":binding_id,"client_ref":"t-2","future":1}),
        )
        .await
        .unwrap();
    assert_eq!(left["left"], true, "{left}");
    daemon
        .command(7, "register", registration("t-3"))
        .await
        .unwrap();
    daemon.bindings.lock().await["t-3"]
        .owner
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let adopted = daemon
        .command(
            8,
            "adopt",
            json!({"client_ref":"t-3","future":{"nested":true}}),
        )
        .await
        .unwrap();
    assert_eq!(adopted["client_ref"], "t-3", "{adopted}");

    let identity = daemon
        .command(8, "identity", json!({"future":true}))
        .await
        .unwrap();
    assert_eq!(identity["pid"], std::process::id(), "{identity}");

    let unknown = daemon
        .command(8, "a_command_from_the_future", json!({"x":1}))
        .await
        .unwrap_err();
    assert_eq!(unknown.to_string(), "unknown IPC method");
}

#[tokio::test]
async fn a_detached_binding_reconnects_under_its_original_client_ref() {
    let scratch = crate::test_support::temp_dir("pull-reconnect");
    let link = Link::new();
    let core = link.attached().await;
    play_core(link.clone(), core);
    let (daemon, _) = daemon(&scratch, link);
    let params = registration("pull-thread");
    let first = daemon.command(7, "register", params.clone()).await.unwrap();
    let binding = daemon.bindings.lock().await["pull-thread"].clone();
    binding.owner.store(0, std::sync::atomic::Ordering::Relaxed);
    let second = daemon.command(8, "register", params).await.unwrap();
    assert_eq!(second["binding_id"], first["binding_id"]);
    assert_eq!(
        second["initial_reply_context"],
        first["initial_reply_context"]
    );
    assert_eq!(binding.owner.load(std::sync::atomic::Ordering::Relaxed), 8);
}

#[tokio::test]
async fn voluntary_agent_leave_is_saved_and_replayed_after_core_or_daemon_restart() {
    let scratch = crate::test_support::temp_dir("durable-agent-leave");
    let link = Link::new();
    let core = link.attached().await;
    play_core(link.clone(), core);
    let (initial_daemon, _) = daemon(&scratch, link);
    let first = initial_daemon
        .command(7, "register", registration("old-thread"))
        .await
        .unwrap();
    assert_eq!(first["binding_id"], "core-old-thread");
    let left = initial_daemon
        .command(7, "unregister", json!({"client_ref":"old-thread"}))
        .await
        .unwrap();
    assert_eq!(left["left"], true);
    let saved: Value = serde_json::from_slice(
        &std::fs::read(scratch.path().join("sidevoice/conversation-state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["left_by_agent"]["old-thread"]["thread"], "old-thread");
    assert_eq!(saved["left_by_agent"]["old-thread"]["leave"], true);
    drop(initial_daemon);

    let next_link = Link::new();
    let mut next_core = next_link.attached().await;
    let (restarted, _) = daemon(&scratch, next_link.clone());
    restarted.on_welcome().await;
    let frame: Value =
        serde_json::from_str(next_core.recv().await.unwrap().to_text().unwrap()).unwrap();
    assert_eq!(frame["method"], "binding.unregister");
    assert_eq!(frame["params"]["thread"], "old-thread");
    assert_eq!(frame["params"]["leave"], true);
    assert!(
        restarted
            .check_registration_allowed("old-thread", true)
            .await
            .is_err(),
        "automatic facade replay is not a new explicit join"
    );
    play_core(next_link, next_core);
    let fresh = restarted
        .command(8, "register", registration("old-thread"))
        .await
        .unwrap();
    assert_eq!(fresh["binding_id"], "core-old-thread");
    let saved: Value = serde_json::from_slice(
        &std::fs::read(scratch.path().join("sidevoice/conversation-state.json")).unwrap(),
    )
    .unwrap();
    assert!(
        saved["left_by_agent"].get("old-thread").is_none(),
        "new explicit join retires the pending leave"
    );
}

#[tokio::test]
async fn a_fresh_explicit_join_waits_for_a_pending_leave_to_be_confirmed() {
    let scratch = crate::test_support::temp_dir("leave-rejoin-order");
    let link = Link::new();
    let core = link.attached().await;
    play_core(link.clone(), core); // Older Core: no durable-leave acknowledgement.
    let (initial, _) = daemon(&scratch, link);
    initial
        .command(7, "register", registration("same-thread"))
        .await
        .unwrap();
    initial
        .command(7, "unregister", json!({"client_ref":"same-thread"}))
        .await
        .unwrap();
    assert!(initial
        .left_by_agent
        .lock()
        .await
        .contains_key("same-thread"));
    drop(initial);

    let next_link = Link::new();
    let mut next_core = next_link.attached().await;
    let (restarted, _) = daemon(&scratch, next_link.clone());
    let welcome = tokio::spawn({
        let daemon = restarted.clone();
        async move { daemon.on_welcome().await }
    });
    let leave: Value =
        serde_json::from_str(next_core.recv().await.unwrap().to_text().unwrap()).unwrap();
    assert_eq!(leave["method"], "binding.unregister");
    assert_eq!(leave["params"]["leave"], true);
    let rejoin = tokio::spawn({
        let daemon = restarted.clone();
        async move {
            daemon
                .command(8, "register", registration("same-thread"))
                .await
        }
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), next_core.recv())
            .await
            .is_err(),
        "a fresh binding must not overtake its pending leave"
    );
    next_link
        .answer(json!({"jsonrpc":"2.0","id":leave["id"],"result":{"left":true}}))
        .await
        .unwrap();
    welcome.await.unwrap();
    let register: Value =
        serde_json::from_str(next_core.recv().await.unwrap().to_text().unwrap()).unwrap();
    assert_eq!(register["method"], "binding.register");
    next_link.answer(json!({"jsonrpc":"2.0","id":register["id"],"result":{
        "binding_id":"new-binding","epoch":0,"initial_reply_context":{"session_id":"binding:new-binding","revision":0,"epoch":0,"thread_id":"same-thread"}
    }})).await.unwrap();
    assert_eq!(rejoin.await.unwrap().unwrap()["binding_id"], "new-binding");
    assert!(restarted.left_by_agent.lock().await.is_empty());
}

#[tokio::test]
async fn old_binding_rejected_as_closed_by_restarted_core_is_retired_locally() {
    let scratch = crate::test_support::temp_dir("core-close-replay");
    let link = Link::new();
    let core = link.attached().await;
    play_core(link.clone(), core);
    let (daemon, _) = daemon(&scratch, link.clone());
    daemon
        .command(7, "register", registration("old-thread"))
        .await
        .unwrap();
    let mut restarted_core = link.attached().await;
    let answering = link.clone();
    tokio::spawn(async move {
        let frame: Value =
            serde_json::from_str(restarted_core.recv().await.unwrap().to_text().unwrap()).unwrap();
        assert_eq!(frame["method"], "binding.register");
        answering
            .answer(
                json!({"jsonrpc":"2.0","id":frame["id"],"result":{"error":"room.binding_closed"}}),
            )
            .await
            .unwrap();
    });
    daemon.on_welcome().await;
    assert!(daemon.bindings.lock().await.is_empty());
    assert_eq!(
        daemon
            .closed_by_client
            .lock()
            .await
            .get("old-thread")
            .map(String::as_str),
        Some("binding_closed")
    );
    let saved: Value = serde_json::from_slice(
        &std::fs::read(scratch.path().join("sidevoice/conversation-state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["closed_by_client"]["old-thread"], "binding_closed");
}

#[tokio::test]
async fn acknowledged_pull_pages_keep_recent_routing_bounded_across_rejoin() {
    let scratch = crate::test_support::temp_dir("pull-context-bound");
    let link = Link::new();
    let core = link.attached().await;
    play_core(link.clone(), core);
    let (daemon, _) = daemon(&scratch, link);
    let params = registration("pull-bound");
    daemon.command(7, "register", params.clone()).await.unwrap();
    let binding = daemon.bindings.lock().await["pull-bound"].clone();
    for after in 0..620 {
        let ack_ids = if after == 0 {
            vec![]
        } else {
            vec![format!("pull-{after}")]
        };
        let page = daemon
            .command(
                7,
                "get_messages",
                json!({"client_ref":"pull-bound","after":after,"ack_ids":ack_ids}),
            )
            .await
            .unwrap();
        assert_eq!(
            page["messages"][0]["message_id"],
            format!("pull-{}", after + 1)
        );
    }
    daemon
        .command(
            7,
            "get_messages",
            json!({"client_ref":"pull-bound","after":620,
        "ack_ids":["pull-620"]}),
        )
        .await
        .unwrap();
    assert!(binding.input_context.lock().await.is_empty());
    assert_eq!(binding.recent_inputs.lock().await.len(), 512);
    assert_eq!(binding.turns.lock().await.len(), 512);
    assert!(!binding.turns.lock().await.contains_key("s:1"));
    binding.owner.store(0, std::sync::atomic::Ordering::Relaxed);
    daemon.command(8, "register", params).await.unwrap();
    assert!(binding.input_context.lock().await.is_empty());
    assert_eq!(binding.recent_inputs.lock().await.len(), 512);
}

/// The core's `logs.read` over the link: the connector's own log in pages, in the shapes the core maps to its statuses,
/// and a read adds nothing to the log it reads.
#[tokio::test]
async fn the_core_reads_the_connector_log_over_the_link_and_a_read_writes_nothing() {
    let scratch = crate::test_support::temp_dir("contract-logs");
    let link = Link::new();
    let core = link.attached().await;
    play_core(link.clone(), core);
    let (daemon, _frames) = daemon(&scratch, link);
    let log = daemon.profile.data.join("connector.log");
    crate::logfile::append_line(&log, "one");
    crate::logfile::append_line(&log, "two");
    let before = std::fs::read(&log).unwrap();

    let tail = daemon
        .handle_incoming("logs.read", &json!({"limit": 1}))
        .await;
    assert_eq!(tail["lines"][0]["text"], "two", "{tail}");
    assert_eq!(tail["more"], false, "{tail}");
    let cursor = tail["cursor"].as_str().unwrap().to_owned();
    crate::logfile::append_line(&log, "three");
    let next = daemon
        .handle_incoming(
            "logs.read",
            &json!({"after": cursor, "limit": 10, "future": 1}),
        )
        .await;
    assert_eq!(next["lines"][0]["text"], "three", "{next}");

    for (params, key) in [
        (json!({"limit": 0}), "logs.request_invalid"),
        (json!({"limit": 1001}), "logs.request_invalid"),
        (json!({"limit": "1"}), "logs.request_invalid"),
        (json!({"after": 5}), "logs.request_invalid"),
        (json!({"after": "garbage"}), "logs.request_invalid"),
        (
            json!({"after": format!("{:016x}.99999", 1)}),
            "logs.cursor_expired",
        ),
    ] {
        let refused = daemon.handle_incoming("logs.read", &params).await;
        assert_eq!(refused, json!({"error":{"key":key}}), "{params}");
    }
    let unreadable_dir = scratch.path().join("elsewhere");
    std::fs::create_dir(&unreadable_dir).unwrap();
    assert_eq!(
        crate::log_reader::answer(std::slice::from_ref(&unreadable_dir), &json!({})),
        json!({"error":{"key":"logs.unreadable"}}),
        "a directory where a log should be"
    );
    // The reads above wrote nothing to the log: its bytes are the lines written by the test, nothing else.
    let after = std::fs::read(&log).unwrap();
    assert_eq!(&after[..before.len()], &before[..]);
    assert_eq!(&after[before.len()..], b"three\n");
}

/// A registration tells the core how the app shows its agent: the adapter's name and logo for a harness Sidevoice
/// ships, the id itself and no logo for one it does not, so the app keeps no list of agents.
#[tokio::test]
async fn a_registration_carries_its_agent_s_name_and_logo() {
    let scratch = crate::test_support::temp_dir("register-identity");
    let link = Link::new();
    let mut core = link.attached().await;
    let (daemon, _) = daemon(&scratch, link.clone());
    let shipped = crate::adapters::ADAPTERS
        .iter()
        .find(|adapter| adapter.logo.is_some())
        .expect("an adapter with a logo");
    for (harness, name, logo) in [
        ("recorder", "recorder", None),
        (shipped.id, shipped.display_name, shipped.logo),
    ] {
        let mut params = registration(harness);
        params["harness"] = json!(harness);
        let registering = tokio::spawn({
            let daemon = daemon.clone();
            async move { daemon.command(7, "register", params).await }
        });
        // The registration, past the reports a binding also sends (working, its engine).
        let frame = loop {
            let frame: Value =
                serde_json::from_str(core.recv().await.unwrap().to_text().unwrap()).unwrap();
            if frame["method"] == "binding.register" {
                break frame;
            }
            if !frame["id"].is_null() {
                link.answer(json!({"jsonrpc":"2.0","id":frame["id"],"result":{}}))
                    .await
                    .unwrap();
            }
        };
        assert_eq!(frame["params"]["harness"], harness);
        assert_eq!(frame["params"]["agent"]["name"], name);
        assert_eq!(
            frame["params"]["agent"].get("logo").and_then(Value::as_str),
            logo
        );
        link.answer(json!({"jsonrpc":"2.0","id":frame["id"],"result":{
            "binding_id":format!("core-{harness}"),"epoch":0,
            "initial_reply_context":{"session_id":format!("binding:core-{harness}"),"revision":0,"epoch":0,"thread_id":harness}
        }})).await.unwrap();
        registering.await.unwrap().unwrap();
    }
}
