//! OpenCode 2: a session of the shared background service (`opencode service start`), which every plain `opencode`
//! runs on and the connector prompts through. The session is made and given its first turn over the service's HTTP API,
//! as the TUI does; no terminal is needed. The model API is the mock's chat completions endpoint, the only provider in
//! the private config.
//!
//! Busy delivery: steer. The connector prompts with `delivery: steer`, which OpenCode adds to the running turn before
//! its next model call; asserted by `driver::run` and, on a turn that is surely running, by `opencode_busy_steer`.
//!
//! `SIDEVOICE_TEST_OPENCODE`: the `opencode` program (default: `target/opencode` as `npm i --prefix target/opencode
//! @opencode/cli` leaves it, else `PATH`). On Windows the connector finds it only on the login PATH, which it reads from
//! the registry: there it must be installed where a person's is (`npm i -g`), not in `target/opencode`.
//! `SIDEVOICE_TEST_OPENCODE_PORT`: the service's port (default: its own).

use super::driver::{World, MODEL};
use super::support::until;
use base64::Engine as _;
use serde_json::{json, Value};
use std::any::Any;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn join(world: &World) -> (String, Box<dyn Any>) {
    let mut session = session(world);
    session.prompt("JOIN voice");
    (session.thread(), Box::new(session))
}

fn session(world: &World) -> Session {
    let program = program();
    let root = &world.profile.root;
    let config = root.join("xdg/config/opencode");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("opencode.json"),
        json!({"autoupdate":false,"share":"disabled","model":format!("mock/{MODEL}"),
            "provider":{"mock":{"npm":"@ai-sdk/openai-compatible","name":"Mock",
                "options":{"baseURL":format!("{}/v1", world.mock.url),"apiKey":"x"},
                "models":{MODEL:{"name":"Mock","tool_call":true,"limit":{"context":100000,"output":4000}}}}}})
        .to_string(),
    )
    .unwrap();
    // The connector adds its entry to this file (and must keep the provider).
    world.register("opencode", program.parent().unwrap());
    let state = world.profile.agent_home("XDG_STATE_HOME");
    let opencode = |args: &[&str]| {
        let output = world
            .profile
            .command(&program)
            .env("XDG_DATA_HOME", root.join("home/.local/share"))
            .env("XDG_STATE_HOME", &state)
            .env("XDG_CACHE_HOME", root.join("home/.cache"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "opencode {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    if let Ok(port) = std::env::var("SIDEVOICE_TEST_OPENCODE_PORT") {
        opencode(&["service", "set", "port", &port]);
    }
    opencode(&["service", "start"]);
    let record: Value = serde_json::from_slice(
        &std::fs::read(state.join("opencode/service.json")).expect("the service's record"),
    )
    .unwrap();
    Session {
        program,
        env: world.profile.env(),
        xdg: [
            ("XDG_DATA_HOME", root.join("home/.local/share")),
            ("XDG_STATE_HOME", state),
            ("XDG_CACHE_HOME", root.join("home/.cache")),
        ],
        url: record["url"].as_str().unwrap().to_owned(),
        auth: format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("opencode:{}", record["password"].as_str().unwrap()))
        ),
        cwd: root.clone(),
        id: None,
    }
}

fn program() -> PathBuf {
    if let Some(program) = std::env::var_os("SIDEVOICE_TEST_OPENCODE") {
        return program.into();
    }
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/opencode/node_modules/.bin");
    which::which_in("opencode", Some(&bin), &bin)
        .or_else(|_| which::which("opencode"))
        .expect("no `opencode` 2: set SIDEVOICE_TEST_OPENCODE")
}

struct Session {
    program: PathBuf,
    env: std::collections::BTreeMap<String, String>,
    xdg: [(&'static str, PathBuf); 3],
    url: String,
    auth: String,
    cwd: PathBuf,
    id: Option<String>,
}

impl Session {
    fn call(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into();
        let url = format!("{}{path}", self.url);
        let mut answer = match body {
            Some(body) => agent
                .post(&url)
                .header("Authorization", &self.auth)
                .header("Content-Type", "application/json")
                .send(body.to_string().as_bytes()),
            None => agent.get(&url).header("Authorization", &self.auth).call(),
        }
        .unwrap_or_else(|error| panic!("{method} {path}: {error}"));
        serde_json::from_str(&answer.body_mut().read_to_string().unwrap()).unwrap()
    }

    fn prompt(&mut self, text: &str) {
        let id = match &self.id {
            Some(id) => id.clone(),
            None => {
                let made = self.call(
                    "POST",
                    "/api/session",
                    Some(json!({"model":{"providerID":"mock","id":MODEL},"location":{"directory":self.cwd}})),
                );
                let id = made["data"]["id"]
                    .as_str()
                    .expect("the session's id")
                    .to_owned();
                self.id = Some(id.clone());
                id
            }
        };
        self.call(
            "POST",
            &format!("/api/session/{id}/prompt"),
            Some(json!({"text":text})),
        );
    }

    /// The session's id: the driver waits for the connector to bind it; its first turn is read to its end here.
    fn thread(&mut self) -> String {
        let id = self.id.clone().expect("a prompt first");
        let path = format!("/api/session/{id}");
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while self.call("GET", &path, None)["data"]["outcome"] != "succeeded" {
            assert!(
                std::time::Instant::now() < deadline,
                "OpenCode's first turn did not end"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        id
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut command = std::process::Command::new(&self.program);
        let _ = command
            .env_clear()
            .envs(&self.env)
            .envs(self.xdg.iter().map(|(key, value)| (*key, value)))
            .args(["service", "stop"])
            .output();
    }
}

/// Busy injection, proved apart from the driver's busy step (which the mock's `SLOW` does not reliably make a busy
/// turn): a turn that is running (`SLOW`, 8 s) gets the person's message, and OpenCode delivers it into that turn before
/// its next model call (`delivery: steer`), not after the turn has ended on its own.
fn busy_steer() {
    let world = World::start("opencode-busy");
    let mut session = session(&world);
    session.prompt("JOIN voice");
    let thread = session.thread();
    until("the connector binds the conversation", 60, || {
        world.binding(&thread)
    });
    let running = |session: &Session| {
        session.call("GET", "/api/session/active", None)["data"]
            .get(&thread)
            .is_some()
    };
    until("the first turn is over", 60, || {
        (!running(&session)).then_some(())
    });

    // A long turn, started as the person's own prompt would.
    session.call(
        "POST",
        &format!("/api/session/{thread}/prompt"),
        Some(json!({"id":"msg_slow","text":"SLOW work"})),
    );
    until("the long turn is running", 30, || {
        running(&session).then_some(())
    });
    let token = format!(
        "RT-STEER{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    )
    .to_uppercase();
    world.speak(&thread, &format!("Reply with {token} via voice_say"));
    assert!(
        running(&session),
        "the long turn ended before the message was sent"
    );
    until("the token comes back", 120, || {
        world.history(&thread).into_iter().find(|row| {
            row["role"] == "assistant" && row["text"].as_str().is_some_and(|t| t.contains(&token))
        })
    });
    until("the session is idle", 60, || {
        (!running(&session)).then_some(())
    });
    // Chronologically (the list is newest first), the message sits right after the long turn's tool step: no wrap-up
    // reply, no idle between them. Queued, the agent would first have finished its own turn.
    let list = session.call("GET", &format!("/api/session/{thread}/message"), None);
    let items: Vec<&Value> = list["data"].as_array().unwrap().iter().rev().collect();
    let at = items
        .iter()
        .position(|item| {
            item["type"] == "user" && item["text"].as_str().is_some_and(|t| t.contains(&token))
        })
        .expect("the message is in the session");
    let step = items[at - 1]["content"][0]["state"]["input"]["text"].as_str();
    assert_eq!(
        step,
        Some("SLOW-step"),
        "the message was not delivered into the running turn: it came after {:?}",
        items[at - 1]
    );
}

#[test]
#[ignore = "needs the pinned core and an OpenCode 2 CLI (`@opencode/cli`): see the header of main.rs"]
fn opencode() {
    super::driver::run("opencode", join);
}

#[test]
#[ignore = "needs the pinned core and an OpenCode 2 CLI (`@opencode/cli`): see the header of main.rs"]
fn opencode_busy_steer() {
    busy_steer();
}
