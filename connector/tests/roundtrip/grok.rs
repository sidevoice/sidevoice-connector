//! Grok Build 2.0: its interactive TUI, which runs the conversation in an agent-host daemon of its own (the daemon the
//! connector sends into). The TUI runs in a tmux session, where the test types into it as a person does. The model
//! API is the mock's chat completions, set as Grok's only model in its private home; the connector registers its
//! server with `grok mcp add` (`config.toml` in that home).
//!
//! Busy delivery: steer, in both shapes. The connector hands a message that arrives during a turn to that turn (the
//! daemon's `injectContextAction`, its own send-now steer); asserted by [`driver::run`].
//!
//! Unix only: Grok's daemon listens at a named pipe on Windows, which this test does not drive.
//!
//! `SIDEVOICE_TEST_GROK`: the `grok` program (default: `~/.grok/bin/grok`, else `PATH`). `SIDEVOICE_TEST_TMUX`: `tmux`.
#![cfg(unix)]

use super::driver::{self, World, MODEL};
use super::mock::Hooks;
use super::support::{private_dir, until, Process};
use serde_json::{json, Value};
use sidevoice_connector::adapters::grok;
use std::any::Any;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// What both shapes share: the mock's hooks, Grok's private home with the mock as its only model, and the connector
/// registered in it. Returns the `grok` program and Grok's home.
fn setup(world: &World) -> (PathBuf, PathBuf) {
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
    (program, home)
}

pub fn join(world: &World) -> (String, Box<dyn Any>) {
    let (program, home) = setup(world);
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

/// The desktop app's shape: one agent-host daemon with no CLI window (`grok agent-host run`, as the Agents Window
/// runs its own), driven over its API as the app drives it, with two chats running a turn at once in the same folder.
/// The daemon starts one MCP server for both, so the join cannot be told by its window or by the only running turn:
/// the connector answers it with a tag, the chat calls again with it, and the connector finds the tag in that chat's
/// stored turns (the tag flow).
pub fn join_desktop(world: &World) -> (String, Box<dyn Any>) {
    let (program, home) = setup(world);
    let log = std::fs::File::create(world.profile.root.join("grok-daemon.log")).unwrap();
    // Its stdin stays open while the test holds it: the daemon stops when it closes.
    let daemon = world
        .profile
        .command(&program)
        .args(["agent-host", "run"])
        .current_dir(&world.profile.root)
        .stdin(Stdio::piped())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .map(Process)
        .expect("start Grok's agent-host daemon");
    let route: OsString = home.join("agent-host/daemon.sock").into();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let call =
        |method: &str, request: Value| runtime.block_on(grok::call(&route, method, &request));
    let status = |id: &str| {
        let listed = call("ListSessions", json!({"allWorkspaces": true})).ok()?;
        listed["sessions"]
            .as_array()?
            .iter()
            .find(|session| session["sessionId"] == id)?["status"]
            .as_str()
            .map(str::to_owned)
    };
    until("Grok's daemon answers", 120, || {
        call("ListSessions", json!({"allWorkspaces": true})).ok()
    });
    let folder = world.profile.root.to_string_lossy().into_owned();
    let [other, chat] = [(); 2].map(|()| uuid::Uuid::new_v4().to_string());
    for id in [&other, &chat] {
        call(
            "CreateSession",
            json!({"sessionId": id, "clientInstanceId": APP, "sessionOptions": {"workspacePaths": [folder]}}),
        )
        .expect("CreateSession");
        // The app, which made the chat and owns it, pushes it the person's permission rules: the sidevoice tools are
        // allowed, as in the CLI's config.
        let pushed = call(
            "PushAgentHostSessionPermissions",
            json!({"sessionId": id, "clientInstanceId": APP, "permissions": {"approvalMode": "ALLOWLIST", "allow": ["Mcp(sidevoice:*)"]}}),
        )
        .expect("PushAgentHostSessionPermissions");
        assert_eq!(pushed["accepted"], true, "{pushed}");
    }
    // The person's message, as the app sends it: a user message in agent mode (the mode a chat's first turn runs in).
    let send = |id: &str, text: &str| {
        let message =
            json!({"text": text, "messageId": uuid::Uuid::new_v4().to_string(), "mode": "AGENT"});
        call(
            "SendAction",
            json!({"sessionId": id, "modelId": MODEL, "action": {"userMessageAction": {"userMessage": message}}}),
        )
        .expect("SendAction");
    };
    // The other chat runs a long turn; meanwhile the person asks this one to join voice.
    send(&other, "HOLD this turn");
    until("the other chat runs its turn", 60, || {
        (status(&other)? == RUNNING).then_some(())
    });
    send(&chat, "JOIN voice");
    let tag = until(
        "the chat calls voice_connect again with the tag it was given",
        90,
        || world.mock.tagged(),
    );
    eprintln!("grok desktop: the join was asked for tag {tag}");
    assert_eq!(
        status(&other).as_deref(),
        Some(RUNNING),
        "the other chat must still run its turn when the tagged join is made"
    );
    (chat, Box::new(daemon))
}

/// The client the test plays: the app that makes the chats.
const APP: &str = "sidevoice-roundtrip-app";

const RUNNING: &str = "AGENT_HOST_SESSION_STATUS_RUNNING";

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
    driver::run("grok", join);
}

#[test]
#[ignore = "needs the pinned core and Grok Build 2.0: see the header of main.rs"]
fn grok_desktop() {
    driver::run("grok", join_desktop);
}
