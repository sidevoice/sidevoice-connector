//! Codex: a thread hosted by the shared local app-server daemon (`codex app-server daemon start`), the process every
//! plain `codex` session runs on since 0.157 and the one the connector steers and queues into. The thread is made and
//! given its first turn over the daemon's control socket, with the connector's own client of it
//! (`adapters::codex::steer`); no terminal is needed.
//! The model API is the mock's Responses endpoint, set as Codex's only provider in its private home.
//!
//! Unix only: Codex documents no daemon endpoint on Windows, so there the connector can only `codex queue` into a
//! thread, and a thread cannot be made without a terminal; Windows is not covered by this route.
//!
//! `SIDEVOICE_TEST_CODEX`: the `codex` program (default: `target/codex` as `cargo xtask codex` leaves it, else `PATH`).
#![cfg(unix)]

use super::driver::{World, MODEL};
use super::support::{alive, kill, read_json};
use serde_json::json;
use sidevoice_connector::adapters::codex::steer::{notify, request};
use sidevoice_connector::platform::foreign::{Foreign, Foreigners};
use std::any::Any;
use std::path::{Path, PathBuf};

pub fn join(world: &World) -> (String, Box<dyn Any>) {
    let program = program();
    let home = world.profile.root.join("codex");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "model = \"{MODEL}\"\nmodel_provider = \"mock\"\napproval_policy = \"never\"\n\n[model_providers.mock]\nname = \"mock\"\nbase_url = \"{}/v1\"\nwire_api = \"responses\"\n",
            world.mock.url
        ),
    )
    .unwrap();
    world.register("codex", program.parent().unwrap());
    // Codex asks before running an MCP tool, and with `approval_policy = "never"` refuses: the person's consent, given
    // here for the connector's own server.
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let header = "[mcp_servers.sidevoice]\n";
    assert!(config.contains(header), "{config}");
    std::fs::write(
        home.join("config.toml"),
        config.replace(
            header,
            &format!("{header}default_tools_approval_mode = \"approve\"\n"),
        ),
    )
    .unwrap();
    let daemon = Daemon {
        program,
        env: world.profile.env(),
        home: home.clone(),
    };
    let started = daemon.run("start");
    assert!(
        started.status.success(),
        "codex daemon start: {}",
        String::from_utf8_lossy(&started.stderr)
    );

    // A long path is a symlink to the real socket, which the connector's client does not follow: the real one is named.
    let socket = std::fs::canonicalize(home.join("app-server-control/app-server-control.sock"))
        .expect("the Codex daemon's socket");
    let cwd = world.profile.root.clone();
    let thread = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let stream = Foreigners::connect(&socket)
                .await
                .expect("the Codex daemon's socket");
            let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/", stream)
                .await
                .unwrap();
            let client = json!({"clientInfo":{"name":"sidevoice-roundtrip","version":"0"}});
            request(&mut ws, 1, "initialize", client).await.unwrap();
            notify(&mut ws, "initialized").await.unwrap();
            let started = request(
                &mut ws,
                2,
                "thread/start",
                json!({"model":MODEL,"cwd":cwd,"approvalPolicy":"never"}),
            )
            .await
            .unwrap();
            let thread = started["thread"]["id"]
                .as_str()
                .expect("the thread's id")
                .to_owned();
            let input = json!([{"type":"text","text":"JOIN voice","text_elements":[]}]);
            request(
                &mut ws,
                3,
                "turn/start",
                json!({"threadId":thread,"input":input}),
            )
            .await
            .unwrap();
            thread
        });
    // The driver waits for the connector to bind the thread and for its first turn to end.
    (thread, Box::new(daemon))
}

fn program() -> PathBuf {
    if let Some(program) = std::env::var_os("SIDEVOICE_TEST_CODEX") {
        return program.into();
    }
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/codex/node_modules/.bin");
    which::which_in("codex", Some(&bin), &bin)
        .or_else(|_| which::which("codex"))
        .expect("no `codex`: run `cargo xtask codex` or set SIDEVOICE_TEST_CODEX")
}

/// The daemon of the profile's private Codex home, stopped when dropped.
struct Daemon {
    program: PathBuf,
    env: std::collections::BTreeMap<String, String>,
    home: PathBuf,
}

impl Daemon {
    fn run(&self, verb: &str) -> std::process::Output {
        std::process::Command::new(&self.program)
            .env_clear()
            .envs(&self.env)
            .args(["app-server", "daemon", verb])
            .output()
            .unwrap()
    }
}

impl Drop for Daemon {
    /// `daemon stop` leaves its `pid-update-loop` (and, when it fails, the server) running: what the home's pid files
    /// name and is still alive is stopped, by pid.
    fn drop(&mut self) {
        let files = ["daemon.pid", "daemon-updater.pid"]
            .map(|name| self.home.join("app-server-daemon").join(name));
        let pids: Vec<u64> = files
            .iter()
            .filter_map(|file| read_json(file)?["pid"].as_u64())
            .collect();
        if !self.run("stop").status.success() {
            eprintln!("codex app-server daemon stop failed");
        }
        for pid in pids.into_iter().filter(|pid| alive(*pid)) {
            kill(pid);
        }
    }
}
