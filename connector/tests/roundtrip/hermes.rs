//! Hermes Agent: its gateway daemon (`hermes gateway run`), the process every form of Hermes is a client of. The
//! session is made and given its first turn over the gateway's API, with the connector's own client of it
//! (`adapters::hermes::Gateway`); no terminal is needed.
//! The model API is the mock's chat completions endpoint, set as Hermes's only provider in its private home.
//! Hermes's own Tool Search (its default) hides the MCP tools behind a `tool_call` bridge; the mock calls them there.
//!
//! Unix only: the gateway's Windows endpoint (a named pipe) is not covered.
//!
//! `SIDEVOICE_TEST_HERMES`: the `hermes` program (default: on `PATH`). Needs Hermes with its `mcp` extra.
#![cfg(unix)]

use super::driver::{self, World, MODEL};
use super::mock::Hooks;
use super::support::{private_dir, Process};
use serde_json::json;
use sidevoice_connector::adapters::hermes::Gateway;
use std::any::Any;
use std::process::Stdio;

/// The gateway's own listener; the suite's ports are 40200-40299.
const LISTEN: &str = "127.0.0.1:40210";

pub fn join(world: &World) -> (String, Box<dyn Any>) {
    // Tool Search hides the MCP tools behind `tool_call`; FLOOD is more streamed words than the gateway's replay buffer (512).
    world.mock.hooks(Hooks {
        wrap: |name, args| {
            let call =
                json!({"calls": [{"name": format!("mcp__sidevoice__{name}"), "arguments": args}]});
            ("tool_call".into(), call)
        },
        text: |words| {
            words.contains("FLOOD").then(|| {
                "word "
                    .repeat(700)
                    .split_inclusive(' ')
                    .map(Into::into)
                    .collect()
            })
        },
    });
    let program = std::env::var_os("SIDEVOICE_TEST_HERMES")
        .map(Into::into)
        .unwrap_or_else(|| {
            which::which("hermes").expect("no `hermes` on PATH: set SIDEVOICE_TEST_HERMES")
        });
    let home = world.profile.root.join("home/.hermes");
    private_dir(&world.profile.root.join("home"));
    private_dir(&home);
    std::fs::write(
        home.join("config.yaml"),
        format!(
            "model:\n  provider: custom\n  default: {MODEL}\n  base_url: {}/v1\n  api_key: mock\ntelemetry:\n  shared_metrics:\n    enabled: false\n    send: false\n    offer_version: 2\n",
            world.mock.url
        ),
    )
    .unwrap();
    world.register("hermes", program.parent().unwrap());
    let gateway = world
        .profile
        .command(&program)
        .env("NO_COLOR", "1")
        .env("HERMES_SKIP_UPDATE_CHECK", "1")
        .args([
            "gateway",
            "run",
            "--quiet",
            "--sessions-only",
            "--listen",
            LISTEN,
        ])
        .current_dir(&world.profile.root)
        .stdin(Stdio::null())
        .spawn()
        .map(Process)
        .expect("start hermes");

    let session = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            // The gateway takes a while to come up: it is attachable when it answers.
            let mut client = loop {
                match Gateway::connect(&home).await {
                    Ok(client) => break client,
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
                }
            };
            // Two live sessions, and the one that joins is the older, whose first turn streamed more frames than the
            // gateway's replay buffer holds.
            let session = open(&mut client, "FLOOD").await;
            while client
                .sessions()
                .await
                .unwrap()
                .iter()
                .any(|row| row["running"] == true)
            {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            open(&mut client, "FLOOD").await;
            submit(&mut client, &session, "JOIN voice").await;
            session
        });
    (session, Box::new(gateway))
}

async fn open(client: &mut Gateway, text: &str) -> String {
    let created = client
        .call(
            "session.create",
            json!({"source":"cli","client":{"name":"sidevoice-roundtrip","version":"0"},
                "request_id":uuid::Uuid::new_v4().to_string()}),
        )
        .await
        .unwrap();
    let session = created["session_id"]
        .as_str()
        .expect("the session's id")
        .to_owned();
    submit(client, &session, text).await;
    session
}

async fn submit(client: &mut Gateway, session: &str, text: &str) {
    client
        .call(
            "prompt.submit",
            json!({"session_id":session,"submission_id":uuid::Uuid::new_v4().to_string(),"text":text}),
        )
        .await
        .unwrap();
}

#[test]
#[ignore = "needs the pinned core and a Hermes Agent: see the header of main.rs"]
fn hermes() {
    driver::run("hermes", join);
}
