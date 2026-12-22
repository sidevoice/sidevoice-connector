//! GitHub Copilot CLI: its interactive session in a pseudo-terminal (`script`), which is where a person runs it and the
//! only place Copilot loads user extensions, the connector's way into the session. The connector registers itself, and
//! installs its extension, through `agents connect`; what a person answers on first use (folder trust, the MCP tools)
//! is seeded. The model API is the mock's chat completions endpoint (Copilot's bring-your-own-model mode, no login).
//!
//! Unix only (`script`); Windows is not covered by this test.
//!
//! `SIDEVOICE_TEST_COPILOT`: the `copilot` program (default: on `PATH`).
#![cfg(unix)]

use super::driver::{self, World, MODEL};
use super::support::{until, Process};
use serde_json::{json, Value};
use std::any::Any;
use std::process::Stdio;

pub fn join(world: &World) -> (String, Box<dyn Any>) {
    let program = std::env::var_os("SIDEVOICE_TEST_COPILOT")
        .map(Into::into)
        .unwrap_or_else(|| which::which("copilot").expect("no `copilot` on PATH"));
    let home = world.profile.agent_home("COPILOT_HOME");
    let cwd = world.profile.root.clone();
    // Copilot's launcher is a Node script: the directory of the CLI the connector finds holds node beside it.
    let bin = world.profile.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let node = which::which("node").expect("no `node` on PATH");
    for (name, target) in [("copilot", &program), ("node", &node)] {
        std::os::unix::fs::symlink(target, bin.join(name)).unwrap();
    }
    // The first run of a Copilot launcher unpacks its runtime into the home's cache: not within the connector's deadline.
    let version = world
        .profile
        .command(bin.join("copilot"))
        .env("PATH", &bin)
        .arg("--version")
        .output()
        .unwrap();
    assert!(version.status.success(), "copilot --version");
    world.register("copilot", &bin);
    // The person's answers: this folder is trusted, and the connector's tools may run.
    std::fs::write(
        home.join("config.json"),
        json!({"trustedFolders": [cwd]}).to_string(),
    )
    .unwrap();
    let file = home.join("permissions-config.json");
    let mut permissions: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let tools = ["voice_connect", "voice_say", "get_messages", "voice_status"]
        .map(|tool| json!({"kind": "mcp", "serverName": "sidevoice", "toolName": tool}));
    permissions["locations"] = json!({cwd.to_string_lossy(): {"tool_approvals": tools}});
    std::fs::write(&file, permissions.to_string()).unwrap();

    let start = format!("'{}' -i 'JOIN voice'", bin.join("copilot").display());
    let mut command = world
        .profile
        .command(which::which("script").expect("no `script`"));
    if cfg!(target_os = "macos") {
        command.args(["-q", "/dev/null", "sh", "-c", &start]);
    } else {
        command.args(["-qfc", &start, "/dev/null"]);
    }
    let mut process = command
        .env("PATH", &bin)
        .env("TERM", "xterm-256color")
        .env("COPILOT_OFFLINE", "true")
        .env("COPILOT_AUTO_UPDATE", "false")
        .env(
            "COPILOT_PROVIDER_BASE_URL",
            format!("{}/v1", world.mock.url),
        )
        .env("COPILOT_PROVIDER_API_KEY", "x")
        .env("COPILOT_MODEL", MODEL)
        .current_dir(&cwd)
        // The terminal stays open: its input is held, never ended.
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map(Process)
        .expect("start copilot");
    let input = process.0.stdin.take();
    // The session Copilot made for the first prompt, named by its own record.
    let id = until("Copilot's session", 60, || {
        std::fs::read_dir(home.join("session-state"))
            .ok()?
            .flatten()
            .find(|dir| {
                std::fs::read_to_string(dir.path().join("events.jsonl"))
                    .is_ok_and(|events| events.contains("JOIN voice"))
            })
            .map(|dir| dir.file_name().to_string_lossy().into_owned())
    });
    (id, Box::new((input, process)))
}

#[test]
#[ignore = "needs the pinned core and a Copilot CLI: see the header of main.rs"]
fn copilot() {
    driver::run_queued("copilot", join);
}
