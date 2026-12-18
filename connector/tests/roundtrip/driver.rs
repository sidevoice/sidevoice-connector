//! The suite's driver: the same steps and assertions for every harness. A harness plugs in with a [`Route`] (how its
//! CLI is started against the mock model and which conversation it is) and the driver does the rest, through the
//! connector's real path: a real core, the real connector daemon, the connector registering its MCP server with the
//! agent by itself (`agents connect`), and the person's words arriving as the app sends them
//! (`/api/presentation/text`).

use super::mock::Mock;
use super::support::*;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

/// How a harness joins the suite.
pub trait Route {
    /// The id the connector names the harness by (`claude`, `codex`, ...): what `identify` must answer.
    fn id(&self) -> &'static str;
    /// Whether a message injected into a running turn is delivered (steered or queued) while it runs.
    fn busy_injection(&self) -> bool;
    /// The model the CLI is told to run, which the mock sees and the connector must report.
    fn model(&self) -> &'static str;
    /// Starts the CLI against `world.mock`, with the connector registered through `world.register`.
    fn start(&self, world: &World) -> Box<dyn Agent>;
}

/// A running CLI.
pub trait Agent {
    /// Types a prompt into the agent, as its user would (used once, to join voice).
    fn prompt(&mut self, text: &str);
    /// The conversation's id as the agent itself names it (its session or thread id), once it has one.
    fn thread(&mut self) -> String;
}

/// The core, the connector and a call, in a private profile; and the mock model.
pub struct World {
    pub profile: Profile,
    pub mock: Mock,
    call: Presentation,
    _core: Process,
    _connector: Process,
}

impl World {
    /// `None` (a skip) when the pinned core is missing and this is not CI.
    pub fn start(label: &str) -> Option<Self> {
        let core = core_dir()?;
        let profile = Profile::new(label);
        let launch = format!("{label}-rt");
        let _core = profile.start_core(&core, &launch);
        let _connector = profile.start_connector();
        profile.wait_linked(&launch);
        let call = Presentation::open(&profile.core_endpoint());
        Some(Self {
            profile,
            mock: Mock::start(),
            call,
            _core,
            _connector,
        })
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

    /// The connector's binding for the conversation, from its status.
    pub fn binding(&self, thread: &str) -> Option<Value> {
        let status = connector_ipc(&self.profile.connector_endpoint(), "status")?;
        status["bindings"]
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
            &format!("/api/presentation/history?thread_id={thread}"),
            None,
            Some(&self.call.token),
        );
        page["messages"].as_array().cloned().unwrap_or_default()
    }

    /// The person speaks in the call to the conversation.
    pub fn speak(&self, thread: &str, text: &str) {
        let endpoint = self.profile.core_endpoint();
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
                "binding_id": selected["binding"]["binding_id"], "message_id": uuid::Uuid::new_v4().to_string()}),
            ),
            Some(&self.call.token),
        );
        assert_eq!(accepted["accepted"], true, "{accepted}");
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
    /// and for the core to have it marked read. Returns what `working` did meanwhile.
    fn round_trip(&self, thread: &str, token: &str) -> Vec<bool> {
        let mut working = vec![false];
        self.speak(thread, &format!("Reply with {token} via voice_say"));
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(now) = self
                .working(thread)
                .filter(|now| working.last() != Some(now))
            {
                working.push(now);
            }
            if self.row(thread, "assistant", token).is_some() && working.ends_with(&[true, false]) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the token {token} never came back; working: {working:?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let delivered = self
            .row(thread, "user", token)
            .expect("the delivered message is in the core's history");
        assert_eq!(delivered["status"], "read", "{delivered}");
        working
    }
}

fn token() -> String {
    format!("RT-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]).to_uppercase()
}

/// The suite for one harness. A skip (no core) returns without asserting; CI never skips (`core_dir`).
pub fn run(route: &dyn Route) {
    let Some(world) = World::start(route.id()) else {
        return;
    };
    let mut agent = route.start(&world);

    // The agent joins voice by itself, as it does when the person asks.
    agent.prompt("JOIN voice");
    let thread = agent.thread();

    // Identify: the connector bound the conversation the agent names, to this harness, and can reach it.
    let joined = until("the connector binds the conversation", 60, || {
        world.binding(&thread)
    });
    assert_eq!(joined["harness"], route.id(), "{joined}");
    assert_eq!(joined["inbound"]["ok"], true, "{joined}");
    until("the connector reports it idle", 90, || {
        (!world.working(&thread)?).then_some(())
    });

    // Injection while idle: the token comes back, and the conversation went idle, working, idle.
    let working = world.round_trip(&thread, &token());
    assert!(
        working.starts_with(&[false, true]),
        "working was {working:?}: the injected turn should take it from idle to working"
    );

    // Injection while busy: a long turn is running when the second message arrives.
    if route.busy_injection() {
        world.speak(&thread, "SLOW work");
        until("the connector reports it working", 60, || {
            world.working(&thread)?.then_some(())
        });
        let second = token();
        world.speak(&thread, &format!("Reply with {second} via voice_say"));
        until(
            "the token injected into the running turn comes back",
            120,
            || world.row(&thread, "assistant", &second),
        );
        until("the connector reports it idle again", 120, || {
            (!world.working(&thread)?).then_some(())
        });
    }

    // Model: the connector reports the one the CLI was told to run, and the mock saw the CLI ask for it.
    let engine = until("the connector reports the model", 30, || {
        let engine = world.binding(&thread)?["engine"].clone();
        engine["model"].is_string().then_some(engine)
    });
    assert_eq!(engine["model"], route.model(), "{engine}");
    assert!(
        world
            .mock
            .models()
            .iter()
            .any(|model| model == route.model()),
        "the mock saw {:?}",
        world.mock.models()
    );
}
