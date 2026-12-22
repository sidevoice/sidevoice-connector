//! Grok Build 2.0: its interactive TUI, which runs the conversation in an agent-host daemon of its own (the daemon the
//! connector sends into). The TUI runs in a tmux session, where the test types into it as a person does. The model
//! API is the mock's chat completions, set as Grok's only model in its private home; the connector registers its
//! server with `grok mcp add` (`config.toml` in that home).
//!
//! Unix only: Grok's daemon listens at a named pipe on Windows, which this test does not drive.
//!
//! `SIDEVOICE_TEST_GROK`: the `grok` program (default: `~/.grok/bin/grok`, else `PATH`). `SIDEVOICE_TEST_TMUX`: `tmux`.
#![cfg(unix)]

use super::driver::{self, World, MODEL};
use super::mock::Hooks;
use super::support::{private_dir, until};
use serde_json::{json, Value};
use std::any::Any;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub fn join(world: &World) -> (String, Box<dyn Any>) {
    // Grok 2.0 shows the model no MCP tool of its own: one `CallMcpTool` takes the server, the tool and its arguments.
    world.mock.hooks(Hooks {
        wrap: |name, args| {
            let call = json!({"server": "sidevoice", "toolName": name, "description": "voice", "arguments": args});
            ("CallMcpTool".into(), call)
        },
        ..Hooks::default()
    });
    let program = program();
    // Grok's home: the profile's `GROK_HOME`, which the connector is given too.
    let home = world.profile.agent_home("GROK_HOME");
    private_dir(&home);
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[cli]\nauto_update = false\n\n[models]\ndefault = \"{MODEL}\"\n\n[model.{MODEL}]\nmodel = \"{MODEL}\"\nbase_url = \"{url}/v1\"\napi_key = \"dummy\"\nname = \"Mock\"\ncontext_window = 100000\n\n[permission]\nallow = [\"MCPTool(sidevoice__*)\"]\n",
            url = world.mock.url
        ),
    )
    .unwrap();
    world.register("grok", program.parent().unwrap());
    let tmux = Tmux(format!("sv-grok-{}", std::process::id()));
    // `--trust`: the folder is trusted, as a person answers the first time Grok opens it.
    let mut start = vec![
        "new".to_owned(),
        "-d".into(),
        "-x".into(),
        "160".into(),
        "-y".into(),
        "50".into(),
        "-c".into(),
        world.profile.root.to_string_lossy().into_owned(),
        "env".into(),
        "-i".into(),
    ];
    start.extend(
        world
            .profile
            .env()
            .iter()
            .map(|(key, value)| format!("{key}={value}")),
    );
    start.extend([program.to_string_lossy().into_owned(), "--trust".into()]);
    tmux.run(&start);
    until("Grok's prompt", 90, || {
        tmux.screen()
            .contains("Signed in with API key")
            .then_some(())
    });
    // The person's first prompt, as typed into the TUI.
    tmux.run(&["send-keys".into(), "-l".into(), "JOIN voice".into()]);
    std::thread::sleep(Duration::from_millis(300));
    tmux.run(&["send-keys".into(), "Enter".into()]);
    // The session the TUI lists in `active_sessions.json` for its folder.
    let thread = until("the TUI's session", 60, || {
        session(&home.join("active_sessions.json"), &world.profile.root)
    });
    (thread, Box::new(tmux))
}

fn program() -> PathBuf {
    if let Some(program) = std::env::var_os("SIDEVOICE_TEST_GROK") {
        return program.into();
    }
    let installed =
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".grok/bin/grok");
    if installed.is_file() {
        return installed;
    }
    which::which("grok").expect("no `grok`: install Grok Build 2.0 or set SIDEVOICE_TEST_GROK")
}

/// A private tmux server, named by its socket, with one session.
struct Tmux(String);

impl Tmux {
    fn command(&self, args: &[String]) -> Command {
        let program = std::env::var_os("SIDEVOICE_TEST_TMUX")
            .map(PathBuf::from)
            .or_else(|| which::which("tmux").ok())
            .expect("no `tmux`: set SIDEVOICE_TEST_TMUX");
        let mut command = Command::new(program);
        command.args(["-L", &self.0]).args(args);
        command
    }

    fn run(&self, args: &[String]) -> String {
        let output = self.command(args).output().unwrap();
        assert!(
            output.status.success(),
            "tmux {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn screen(&self) -> String {
        self.run(&["capture-pane".into(), "-p".into()])
    }
}

impl Drop for Tmux {
    /// Ends the TUI, and with it its daemon (which stops when its window's stdin closes).
    fn drop(&mut self) {
        let _ = self.command(&["kill-server".into()]).output();
    }
}

fn session(file: &Path, cwd: &Path) -> Option<String> {
    let sessions: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    sessions
        .as_array()?
        .iter()
        .find(|entry| entry["cwd"].as_str().map(Path::new) == Some(cwd))?["session_id"]
        .as_str()
        .map(str::to_owned)
}

#[test]
#[ignore = "needs the pinned core and Grok Build 2.0: see the header of main.rs"]
fn grok() {
    driver::run_queued("grok", join);
}
