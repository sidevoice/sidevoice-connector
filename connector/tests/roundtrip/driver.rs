//! The suite's driver: the same steps and assertions for every harness. A harness plugs in with one function (see
//! [`run`]) that starts its CLI against the mock model, and the driver does the rest, through the connector's real
//! path: a real core, the real connector daemon, the connector registering its MCP server with the agent by itself
//! (`agents connect`), and the person's words arriving as the app sends them (`/api/presentation/text`).

use super::mock::Mock;
use super::support::*;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use std::any::Any;
use std::path::Path;
use std::time::{Duration, Instant};

/// The model every CLI is told to run: the mock answers to any name, and the connector must report this one.
pub const MODEL: &str = "mock-model";

/// The core, the connector and a call, in a private profile; and the mock model. `profile` is last: it is removed
/// after the core and the connector have stopped.
pub struct World {
    pub mock: Mock,
    call: Presentation,
    _connector: Process,
    _core: Process,
    pub profile: Profile,
}

impl World {
    pub fn start(label: &str) -> Self {
        let core = core_dir().expect("the pinned core: run `cargo xtask core`");
        let profile = Profile::new(label);
        let launch = format!("{label}-rt");
        let _core = profile.start_core(&core, &launch);
        let _connector = profile.start_connector();
        profile.wait_linked(&launch);
        Self {
            mock: Mock::start(),
            call: Presentation::open(&profile.core_endpoint()),
            _connector,
            _core,
            profile,
        }
    }

    /// The connector registers its MCP server with the agent (`sidevoice-connector agents connect <id>`), found where
    /// `cli_dir` is: the login PATH the connector asks of the person's shell is this directory and the system's.
    pub fn register(&self, id: &str, cli_dir: &Path) {
        let mut command = self.profile.command(CONNECTOR);
        let path = std::env::join_paths(std::iter::once(cli_dir.to_owned()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        #[cfg(unix)]
        {
            let shell = self.profile.root.join("login-shell");
            std::fs::write(&shell, "#!/bin/sh\nprintf '\\036SIDEVOICE_PATH_BEGIN\\036%s\\036SIDEVOICE_PATH_END\\036' \"$SIDEVOICE_TEST_LOGIN_PATH\"\n").unwrap();
            Files::make_executable(&shell);
            command
                .env("SHELL", &shell)
                .env("SIDEVOICE_TEST_LOGIN_PATH", &path);
        }
        // Windows reads the login PATH from the registry: the CLI must be on the machine's PATH already.
        command.env("PATH", &path);
        let output = command
            .args(["agents", "connect", id, "--json"])
            .output()
            .unwrap();
        let answer = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "agents connect {id}: {answer} {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The connector's binding for the conversation, from its status, with its recent deliveries.
    pub fn binding(&self, thread: &str) -> Option<Value> {
        let status = connector_answer_with(
            &self.profile.connector_endpoint(),
            "status",
            json!({"deliveries": true}),
        )?;
        status["result"]["bindings"]
            .as_array()?
            .iter()
            .find(|binding| binding["thread"] == thread)
            .cloned()
    }

    /// The conversation's rows as the core keeps them.
    pub fn history(&self, thread: &str) -> Vec<Value> {
        let page = core_json(
            &self.profile.core_endpoint(),
            "GET",
            &format!(
                "/api/presentation/history?thread_id={}",
                utf8_percent_encode(thread, NON_ALPHANUMERIC)
            ),
            None,
            Some(&self.call.token),
        );
        page["messages"].as_array().cloned().unwrap_or_default()
    }

    /// The person speaks in the call to the conversation. Returns the message's id.
    pub fn speak(&self, thread: &str, text: &str) -> String {
        let endpoint = self.profile.core_endpoint();
        let id = uuid::Uuid::new_v4().to_string();
        let selected = core_json(
            &endpoint,
            "POST",
            "/api/presentation/select",
            Some(&json!({"session_id": self.call.session, "thread_id": thread})),
            Some(&self.call.token),
        );
        let accepted = core_json(
            &endpoint,
            "POST",
            "/api/presentation/text",
            Some(
                &json!({"text": text, "session_id": self.call.session, "thread_id": thread,
                "binding_id": selected["binding"]["binding_id"], "message_id": id}),
            ),
            Some(&self.call.token),
        );
        assert_eq!(accepted["accepted"], true, "{accepted}");
        id
    }

    fn row(&self, thread: &str, role: &str, token: &str) -> Option<Value> {
        self.history(thread).into_iter().find(|row| {
            row["role"] == role
                && row["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(token))
        })
    }

    fn working(&self, thread: &str) -> Option<bool> {
        self.binding(thread)?["working"].as_bool()
    }

    /// Injects "Reply with <token> via voice_say" and waits for the token to come back as the agent's `voice_say`,
    /// for the conversation to have gone working and idle, and for the core to have the message marked read.
    /// Returns whether the connector accepted the delivery while a turn was running that had not said `SLOW-step` yet,
    /// and the token came back in that turn: the conversation never went idle in between.
    fn round_trip(&self, thread: &str, token: &str) -> bool {
        let id = self.speak(thread, &format!("Reply with {token} via voice_say"));
        let mut working = Vec::new();
        let mut mid_turn = None;
        // Where `working` stood when the delivery was accepted, and when the token first came back.
        let (mut accepted_at, mut said_at) = (0, None);
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(now) = self
                .working(thread)
                .filter(|now| working.last() != Some(now))
            {
                working.push(now);
            }
            if mid_turn.is_none() {
                let accepted = self.binding(thread).is_some_and(|binding| {
                    binding["deliveries"].as_array().is_some_and(|deliveries| {
                        deliveries.iter().any(|delivery| {
                            delivery["message_id"] == id && delivery["result"] == "accepted"
                        })
                    })
                });
                if accepted {
                    accepted_at = working.len().saturating_sub(1);
                    mid_turn = Some(
                        working.last() == Some(&true)
                            && self.row(thread, "assistant", "SLOW-step").is_none(),
                    );
                }
            }
            if said_at.is_none() && self.row(thread, "assistant", token).is_some() {
                said_at = Some(working.len());
            }
            if said_at.is_some() && working.ends_with(&[true, false]) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the token {token} never came back; working: {working:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        // Confirmed once the agent shows it took the message in: for one handed to a running turn, when that turn settles.
        let delivered = until("the delivered message is confirmed read", 30, || {
            self.row(thread, "user", token)
                .filter(|row| row["status"] == "read")
        });
        assert_eq!(delivered["status"], "read", "{delivered}");
        // Taken into the running turn, not queued behind it: the connector says which route a message took (Codex: steer,
        // or queue for the next turn), and the conversation never went idle between acceptance and the token (a gap
        // shorter than the polling, a few tens of ms, would not be seen).
        let said_at = said_at.expect("the token came back");
        let log =
            std::fs::read_to_string(self.profile.data().join("connector.log")).unwrap_or_default();
        let queued = log
            .lines()
            .any(|line| line.contains(&id) && line.contains("route=\"queue"));
        mid_turn.expect("the connector accepted the delivery")
            && !queued
            && working[accepted_at..said_at].iter().all(|working| *working)
    }
}

fn token() -> String {
    format!("RT-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]).to_uppercase()
}

/// The suite for the harness the connector names `id` (`claude`, `codex`, ...: what `identify` must answer). `join`
/// is the harness's whole part: it starts the CLI against `world.mock` (told to run [`MODEL`]) with the connector
/// registered through `world.register`, has the agent join voice by itself, as it does when the person asks (a first
/// prompt `JOIN voice`), waits for that turn to end, and returns the conversation's id as the agent names it, and a
/// guard that stops the CLI when dropped.
pub fn run(id: &str, join: fn(&World) -> (String, Box<dyn Any>)) {
    let world = World::start(id);
    let (thread, _agent) = join(&world);

    // Identify: the connector bound the conversation the agent names, to this harness, and can reach it.
    // The agent's own record of the session (Claude Code's) can land a moment after the binding: reachable is waited for.
    let joined = until(
        "the connector binds the conversation and reaches it",
        60,
        || {
            world
                .binding(&thread)
                .filter(|binding| binding["inbound"]["ok"] == true)
        },
    );
    assert_eq!(joined["harness"], id, "{joined}");
    until("the connector reports it idle", 90, || {
        (!world.working(&thread)?).then_some(())
    });

    // Injection while idle: the token comes back, and the conversation went working, then idle.
    world.round_trip(&thread, &token());

    // Injection while busy: a long turn is running when the second message arrives, and the connector accepts it
    // into that turn, before the turn's step. The step itself is not awaited: Codex drops the in-flight answer a
    // steered message overtakes.
    world.speak(&thread, "SLOW work");
    until("the connector reports it working", 60, || {
        world.working(&thread)?.then_some(())
    });
    assert!(
        world.round_trip(&thread, &token()),
        "the delivery was not accepted into the running turn"
    );

    // Model: the connector reports the one the CLI was told to run.
    let engine = until("the connector reports the model", 30, || {
        let engine = world.binding(&thread)?["engine"].clone();
        engine["model"].is_string().then_some(engine)
    });
    assert_eq!(engine["model"], MODEL, "{engine}");
}
