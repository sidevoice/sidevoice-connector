//! Claude Code: headless (`claude -p --input-format stream-json`), which keeps the messaging socket the connector
//! injects through for the life of the process and takes an injected message even while a turn runs.
//! The model API is the mock's Anthropic Messages endpoint (`ANTHROPIC_BASE_URL`); the key is a dummy.
//!
//! Busy delivery: steer. Claude Code holds a message that arrives during a turn as a queued command and adds it to
//! that turn before its next model call; asserted by [`driver::run`].
//!
//! `SIDEVOICE_TEST_CLAUDE_BIN`: the `claude` program (default: on `PATH`, where npm's `.cmd` shim counts on Windows).

use super::driver::{self, World, MODEL};
use super::support::Process;
use serde_json::{json, Value};
use std::any::Any;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::mpsc::channel;
use std::time::Duration;

pub fn join(world: &World) -> (String, Box<dyn Any>) {
    let program = std::env::var_os("SIDEVOICE_TEST_CLAUDE_BIN")
        .map(Into::into)
        .unwrap_or_else(|| {
            which::which("claude").expect("no `claude` on PATH: set SIDEVOICE_TEST_CLAUDE_BIN")
        });
    std::fs::write(
        world
            .profile
            .agent_home("CLAUDE_CONFIG_DIR")
            .join(".claude.json"),
        r#"{"hasCompletedOnboarding":true,"theme":"dark"}"#,
    )
    .unwrap();
    world.register("claude", program.parent().unwrap());
    let mut process = world
        .profile
        .command(&program)
        .env("ANTHROPIC_BASE_URL", &world.mock.url)
        .env("ANTHROPIC_API_KEY", "mock-key")
        .env("DISABLE_AUTOUPDATER", "1")
        // The MCP tools are in the request, not behind ToolSearch: the mock calls them by name.
        .env("ENABLE_TOOL_SEARCH", "false")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
        ])
        .args(["--allowedTools", "mcp__sidevoice", "--model", MODEL])
        .current_dir(&world.profile.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map(Process)
        .expect("start claude");
    let mut stdin = process.0.stdin.take().unwrap();
    let stdout = process.0.stdout.take().unwrap();
    let (tx, lines) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            eprintln!("claude: {line}");
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                let _ = tx.send(value);
            }
        }
    });
    let message = json!({"type": "user", "message": {"role": "user", "content": "JOIN voice"}});
    writeln!(stdin, "{message}").unwrap();

    // The session id of the `init` line; then the first turn is read to its end, so the session is idle.
    let mut id = None;
    loop {
        let value: Value = lines
            .recv_timeout(Duration::from_secs(120))
            .expect("claude's first turn did not end");
        if value["type"] == "system" && value["subtype"] == "init" {
            id = value["session_id"].as_str().map(str::to_owned);
        }
        if value["type"] == "result" {
            assert_ne!(value["is_error"], true, "claude failed: {value}");
            let thread = id.expect("claude's session id");
            return (thread, Box::new((stdin, process)));
        }
    }
}

#[test]
#[ignore = "needs the pinned core and a Claude Code CLI: see the header of main.rs"]
fn claude_code() {
    driver::run("claude", join);
}
