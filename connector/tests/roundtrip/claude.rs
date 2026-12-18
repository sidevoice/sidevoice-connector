//! Claude Code: headless (`claude -p --input-format stream-json`), which keeps the messaging socket the connector
//! injects through for the life of the process and takes an injected message as a new turn, even while one runs.
//! The model API is the mock's Anthropic Messages endpoint (`ANTHROPIC_BASE_URL`); the key is a dummy.
//!
//! `SIDEVOICE_TEST_CLAUDE_BIN`: the `claude` program (default: on `PATH`, else `~/.local/bin/claude`).

use super::driver::{Agent, Route, World};
use super::support::Process;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

pub struct Claude;

impl Route for Claude {
    fn id(&self) -> &'static str {
        "claude"
    }
    fn busy_injection(&self) -> bool {
        true
    }
    fn model(&self) -> &'static str {
        "mock-claude"
    }
    fn start(&self, world: &World) -> Box<dyn Agent> {
        let program = program();
        let config = world.profile.root.join("claude");
        std::fs::write(
            config.join(".claude.json"),
            r#"{"hasCompletedOnboarding":true,"theme":"dark"}"#,
        )
        .unwrap();
        world.register("claude", program.parent().unwrap());
        let mut child = world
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
            .args(["--allowedTools", "mcp__sidevoice", "--model", self.model()])
            .current_dir(&world.profile.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start claude");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                eprintln!("claude: {line}");
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(value);
                }
            }
        });
        Box::new(Session {
            lines,
            stdin,
            _process: Process(child),
        })
    }
}

fn program() -> PathBuf {
    if let Some(program) = std::env::var_os("SIDEVOICE_TEST_CLAUDE_BIN") {
        return program.into();
    }
    let name = format!("claude{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
        .expect("no `claude` on PATH: set SIDEVOICE_TEST_CLAUDE_BIN")
}

struct Session {
    lines: Receiver<Value>,
    stdin: std::process::ChildStdin,
    _process: Process,
}

impl Agent for Session {
    fn prompt(&mut self, text: &str) {
        let message = json!({"type": "user", "message": {"role": "user", "content": text}});
        writeln!(self.stdin, "{message}").unwrap();
    }

    /// The session id of the `init` line; then the first turn is read to its end, so the session is idle.
    fn thread(&mut self) -> String {
        let mut id = None;
        loop {
            let value = self
                .lines
                .recv_timeout(Duration::from_secs(120))
                .expect("claude's first turn did not end");
            if value["type"] == "system" && value["subtype"] == "init" {
                id = value["session_id"].as_str().map(str::to_owned);
            }
            if value["type"] == "result" {
                assert_ne!(value["is_error"], true, "claude failed: {value}");
                return id.expect("claude's session id");
            }
        }
    }
}
