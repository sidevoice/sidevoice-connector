//! Grok Build 2.0: its interactive TUI, which runs the conversation in an agent-host daemon of its own (the daemon the
//! connector sends into). The TUI runs in a tmux session, where the test types into it as a person does. The model
//! API is the mock's chat completions, set as Grok's only model in its private home; the connector registers its
//! server with `grok mcp add` (`config.toml` in that home).
//!
//! Unix only: Grok's daemon listens at a named pipe on Windows, which this test does not drive.
//!
//! `SIDEVOICE_TEST_GROK`: the `grok` program (default: `~/.grok/bin/grok`, else `PATH`). `SIDEVOICE_TEST_TMUX`: `tmux`.
#![cfg(unix)]

use super::driver::{Agent, Route, World};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub struct Grok;

impl Route for Grok {
    fn id(&self) -> &'static str {
        "grok"
    }
    fn busy_injection(&self) -> bool {
        true
    }
    fn model(&self) -> &'static str {
        "mock-grok"
    }
    fn start(&self, world: &World) -> Box<dyn Agent> {
        let program = program();
        let home = world.profile.root.join("grok");
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[cli]\nauto_update = false\n\n[models]\ndefault = \"{model}\"\n\n[model.{model}]\nmodel = \"{model}\"\nbase_url = \"{url}/v1\"\napi_key = \"dummy\"\nname = \"Mock\"\ncontext_window = 100000\n\n[permission]\nallow = [\"MCPTool(sidevoice__*)\"]\n",
                model = self.model(),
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
        super::support::until("Grok's prompt", 90, || {
            tmux.screen()
                .contains("Signed in with API key")
                .then_some(())
        });
        Box::new(Tui {
            tmux,
            sessions: home.join("active_sessions.json"),
            cwd: world.profile.root.clone(),
        })
    }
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

struct Tui {
    tmux: Tmux,
    sessions: PathBuf,
    cwd: PathBuf,
}

impl Agent for Tui {
    fn prompt(&mut self, text: &str) {
        self.tmux
            .run(&["send-keys".into(), "-l".into(), text.into()]);
        std::thread::sleep(Duration::from_millis(300));
        self.tmux.run(&["send-keys".into(), "Enter".into()]);
    }

    /// The session the TUI lists in `active_sessions.json` for its folder.
    fn thread(&mut self) -> String {
        super::support::until("the TUI's session", 60, || {
            session(&self.sessions, &self.cwd)
        })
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

/// Busy injection, proved on its own (the suite's SLOW step does not make a turn long enough to be sure of): a message
/// is spoken while the conversation is seen working on another, and both come back, the second after the first.
pub fn busy() {
    let Some(world) = World::start("grok-busy") else {
        return;
    };
    let mut agent = Grok.start(&world);
    agent.prompt("JOIN voice");
    let thread = agent.thread();
    let working = |world: &World| {
        world
            .binding(&thread)
            .and_then(|binding| binding["working"].as_bool())
    };
    super::support::until("the connector reports it idle", 90, || {
        (working(&world) == Some(false)).then_some(())
    });
    let said = |token: &str| {
        world.history(&thread).iter().any(|row| {
            row["role"] == "assistant"
                && row["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(token))
        })
    };
    // The first turn is the mock's `SLOW` one (8 s): long enough to be seen working and still working when the second
    // message is spoken.
    let (first, second) = ("SLOW-step", "RT-BUSYTWO");
    world.speak(&thread, "SLOW");
    super::support::until("the first turn is working", 30, || {
        (working(&world) == Some(true)).then_some(())
    });
    world.speak(&thread, &format!("Reply with {second} via voice_say"));
    let history = |token: &str| {
        world.history(&thread).into_iter().find(|row| {
            row["role"] == "user"
                && row["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(token))
        })
    };
    super::support::until("the second message is in the history", 30, || {
        history(second)
    });
    // Delivered into the busy conversation (not held back until it is idle, which would stay "pending"), and not yet
    // read by the agent, which is still on the first turn.
    super::support::until("the second message is delivered", 30, || {
        (history(second)?["status"] == "delivered").then_some(())
    });
    assert!(
        !said(first),
        "the second message was spoken after the first turn ended: the test proves nothing"
    );
    super::support::until(
        "the second message, delivered into the busy conversation, comes back",
        120,
        || said(second).then_some(()),
    );
    assert!(said(first));
}
