//! The default conversation of a client that names its chat in every call.

use super::{Agent, Conversation, Facade, Joined, Profile, Registry};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;

/// OpenCode names the calling chat in each call: with A joined, B (not joined) asking for its messages is B's
/// call, never A's.
#[tokio::test]
async fn a_chat_that_is_not_joined_does_not_read_the_joined_one() {
    let scratch = crate::test_support::temp_dir("mcp-several");
    let profile = Profile::for_test(scratch.path(), &Registry::homes());
    let facade = Facade::new(profile);
    facade.several_chats.store(true, Ordering::Relaxed);
    facade.joined.lock().await.insert(
        "ses_a".into(),
        Joined {
            binding_id: "b".into(),
            initial_reply_context: Value::Null,
            title: "a".into(),
            conversation: Conversation {
                harness: "opencode".into(),
                id: "ses_a".into(),
                agent: Agent::default(),
            },
            inbound: Value::Null,
        },
    );
    let client = json!({"name":"opencode","version":"2.6.1"});
    let meta = json!({"ai.opencode/sessionID":"ses_b"});
    let error = facade
        .invoke("get_messages", json!({}), meta, client, json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "unknown conversation");
}
