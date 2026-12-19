//! Hermes Agent: its gateway daemon (`hermes gateway run`), the process every form of Hermes is a client of. The
//! session is made and given its first turn over the gateway's API, with the connector's own client of it
//! (`adapters::hermes::Gateway`); no terminal is needed.
//! The model API is the mock's chat completions endpoint, set as Hermes's only provider in its private home.
//! Hermes shows MCP tools to the model only through its tool search unless that is turned off, as it is here.
//!
//! Unix only: the gateway's Windows endpoint (a named pipe) is not covered.
//!
//! `SIDEVOICE_TEST_HERMES`: the `hermes` program (default: on `PATH`). Needs Hermes with its `mcp` extra.
#![cfg(unix)]

use super::driver::{World, MODEL};
use super::support::{private_dir, Process};
use serde_json::json;
use sidevoice_connector::adapters::hermes::Gateway;
use std::any::Any;
use std::process::Stdio;

/// The gateway's own listener; the suite's ports are 40200-40299.
const LISTEN: &str = "127.0.0.1:40210";

pub fn join(world: &World) -> (String, Box<dyn Any>) {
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
            "model:\n  provider: custom\n  default: {MODEL}\n  base_url: {}/v1\n  api_key: mock\ntools:\n  tool_search:\n    enabled: false\ntelemetry:\n  shared_metrics:\n    enabled: false\n    send: false\n    offer_version: 2\n",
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
            let created = client
                .call(
                    "session.create",
                    json!({"source":"cli","client":{"name":"sidevoice-roundtrip","version":"0"},
                        "request_id":uuid::Uuid::new_v4().to_string()}),
                )
                .await
                .unwrap();
            let session = created["session_id"].as_str().expect("the session's id").to_owned();
            client
                .call(
                    "prompt.submit",
                    json!({"session_id":session,"submission_id":uuid::Uuid::new_v4().to_string(),"text":"JOIN voice"}),
                )
                .await
                .unwrap();
            session
        });
    (session, Box::new(gateway))
}
