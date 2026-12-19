//! Pi (`@earendil-works/pi-coding-agent`), in its RPC mode (`pi --mode rpc`): a terminal session whose stdin and stdout the
//! test owns, so no terminal is needed. The connector's extension loads in every mode and takes an injected message as
//! a user message of the running session, steered when a turn is running.
//! The model API is the mock's chat completions endpoint, set as Pi's only provider in its private home.
//!
//! `SIDEVOICE_TEST_PI`: the `pi` program (default: on `PATH`, where npm's shim counts on Windows).

use super::driver::{self, World, MODEL};
use super::support::{private_dir, Process};
use serde_json::{json, Value};
use std::any::Any;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::mpsc::channel;
use std::time::Duration;

pub fn join(world: &World) -> (String, Box<dyn Any>) {
    let program = std::env::var_os("SIDEVOICE_TEST_PI")
        .map(Into::into)
        .unwrap_or_else(|| which::which("pi").expect("no `pi` on PATH: set SIDEVOICE_TEST_PI"));
    let home = world.profile.root.join("home/.pi/agent");
    for dir in ["home/.pi", "home/.pi/agent"] {
        private_dir(&world.profile.root.join(dir));
    }
    let model = json!({"id":MODEL,"name":MODEL,"input":["text"],"contextWindow":32000,"maxTokens":4096,
        "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}});
    let provider = json!({"baseUrl":format!("{}/v1", world.mock.url),"apiKey":"mock","api":"openai-completions","models":[model]});
    std::fs::write(
        home.join("models.json"),
        json!({"providers":{"mock":provider}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join("settings.json"),
        json!({"defaultProvider":"mock","defaultModel":MODEL,"quietStartup":true}).to_string(),
    )
    .unwrap();
    world.register("pi", program.parent().unwrap());
    let mut process = world
        .profile
        .command(&program)
        .env("PI_OFFLINE", "1")
        .env("PI_SKIP_VERSION_CHECK", "1")
        .args(["--mode", "rpc"])
        .current_dir(&world.profile.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map(Process)
        .expect("start pi");
    let mut stdin = process.0.stdin.take().unwrap();
    let stdout = process.0.stdout.take().unwrap();
    let (tx, lines) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            eprintln!("pi: {line}");
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                let _ = tx.send(value);
            }
        }
    });
    writeln!(stdin, r#"{{"id":"state","type":"get_state"}}"#).unwrap();
    writeln!(
        stdin,
        r#"{{"id":"join","type":"prompt","message":"JOIN voice"}}"#
    )
    .unwrap();

    // The session's id from its state; then the first turn is read to its end, so the session is idle.
    let mut id = None;
    loop {
        let value: Value = lines
            .recv_timeout(Duration::from_secs(120))
            .expect("pi's first turn did not end");
        if value["id"] == "state" {
            id = value["data"]["sessionId"].as_str().map(str::to_owned);
        }
        if value["type"] == "agent_settled" {
            return (id.expect("pi's session id"), Box::new((stdin, process)));
        }
    }
}

#[test]
#[ignore = "needs the pinned core and a Pi CLI: see the header of main.rs"]
fn pi() {
    driver::run("pi", join);
}
