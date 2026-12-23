//! Codex: a thread hosted by the shared local app-server daemon (`codex app-server daemon start`), the process every
//! plain `codex` session runs on since 0.157 and the one the connector steers and queues into. The thread is made and
//! given its first turn over the daemon's control socket, as any outside client of Codex's documented app-server
//! protocol would (the small client below, not the connector's own); no terminal is needed.
//! The model API is the mock's Responses endpoint, set as Codex's only provider in its private home.
//!
//! Busy delivery: steer. The connector steers a message into the running turn over the daemon (`turn/steer`) and
//! queues it with `codex queue` only when it cannot; asserted by [`driver::run`].
//!
//! Unix only: Codex documents no daemon endpoint on Windows, so there the connector can only `codex queue` into a
//! thread, and a thread cannot be made without a terminal; Windows is not covered by this route.
//!
//! `SIDEVOICE_TEST_CODEX`: the `codex` program (default: `target/codex` as `cargo xtask codex` leaves it, else `PATH`).
#![cfg(unix)]

use super::driver::{self, World, MODEL};
use super::support::{alive, kill, read_json};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sidevoice_connector::platform::foreign::{Foreign, Foreigners};
use std::any::Any;
use std::path::{Path, PathBuf};
use tokio_tungstenite::tungstenite::Message;

pub fn join(world: &World) -> (String, Box<dyn Any>) {
    let program = program();
    let home = world.profile.agent_home("CODEX_HOME");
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

    let socket = home.join("app-server-control/app-server-control.sock");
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
            ws.send(Message::text(json!({"method":"initialized"}).to_string()))
                .await
                .unwrap();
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

/// One JSON-RPC request of the app-server protocol and its result; the server's own notifications are skipped.
async fn request<S>(ws: &mut S, id: u64, method: &str, params: Value) -> Result<Value, String>
where
    S: SinkExt<Message>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let call = json!({"id":id,"method":method,"params":params}).to_string();
    ws.send(Message::text(call))
        .await
        .map_err(|_| format!("{method}: send"))?;
    while let Some(message) = ws.next().await {
        let Message::Text(text) = message.map_err(|error| error.to_string())? else {
            continue;
        };
        let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        if frame.get("id") != Some(&json!(id)) || frame.get("method").is_some() {
            continue;
        }
        return match frame.get("error") {
            Some(error) => Err(format!("{method}: {error}")),
            None => Ok(frame["result"].clone()),
        };
    }
    Err(format!("{method}: the daemon closed the connection"))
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
        let recorded: Vec<_> = files.iter().filter_map(|file| read_json(file)).collect();
        if !self.run("stop").status.success() {
            eprintln!("codex app-server daemon stop failed");
        }
        for record in recorded.iter().filter(|record| is_still_it(record)) {
            kill(record["pid"].as_u64().unwrap());
        }
    }
}

/// Whether the process a pid file records is still the one that wrote it, not a later one with the same pid: the file's
/// `processIdentity` (the boot and the process's start, in clock ticks) is what `/proc` says of the pid now. Linux
/// only: without `/proc` nothing is stopped by pid (`daemon stop` has already asked).
fn is_still_it(record: &serde_json::Value) -> bool {
    let (Some(pid), Some(boot), Some(start)) = (
        record["pid"].as_u64(),
        record["processIdentity"]["bootId"].as_str(),
        record["processIdentity"]["startTicks"].as_u64(),
    ) else {
        return false;
    };
    let now_boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id");
    // `/proc/<pid>/stat`: "pid (comm) state ...", whose comm may hold spaces and parentheses; the start is field 22.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let now_start = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(19))
        .and_then(|ticks| ticks.parse::<u64>().ok());
    now_boot.is_ok_and(|now| now.trim() == boot) && now_start == Some(start) && alive(pid)
}

#[test]
#[ignore = "needs the pinned core and a Codex CLI: see the header of main.rs"]
fn codex() {
    driver::run("codex", join);
}
