//! OpenClaw (`openclaw`), through its Gateway: onboarded with the mock as its only model (chat completions), a Gateway
//! of its own on a test port, and a session made and given its first turn over the Gateway's WebSocket, as the TUI and
//! the Control UI do. No terminal is needed. OpenClaw run without a Gateway is not covered by the connector.
//!
//! Busy delivery: steer. The connector sends over the Gateway with `chat.send` and `queueMode: "steer"`, which joins
//! the running turn; asserted by `driver::run`.
//!
//! `SIDEVOICE_TEST_OPENCLAW`: the `openclaw` program (default: on `PATH`; it needs Node 24.16 or later on `PATH` too).
//! `SIDEVOICE_TEST_OPENCLAW_PORT`: the Gateway's port (default 40180).

use super::driver::{World, MODEL};
use super::support::{until, LocalStream, Process};
use serde_json::json;
use sidevoice_connector::adapters::openclaw::request;
use sidevoice_connector::platform::ipc::Endpoint;
use std::any::Any;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;

/// A client of the connector at `endpoint`, held open: a connector with a client does not stop for being idle. Any
/// request but a status makes it one; this one asks for the messages of no conversation.
fn hold(endpoint: &Endpoint) -> LocalStream {
    let mut stream = LocalStream::connect(endpoint).expect("the connector");
    writeln!(
        stream,
        "{}",
        json!({"id": 1, "method": "get_messages", "params": {}})
    )
    .unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let mut answer = String::new();
    BufReader::new(&mut stream).read_line(&mut answer).unwrap();
    stream
}

fn join(world: &World) -> (String, Box<dyn Any>) {
    let program = std::env::var_os("SIDEVOICE_TEST_OPENCLAW")
        .map(Into::into)
        .unwrap_or_else(|| {
            which::which("openclaw").expect("no `openclaw` on PATH: set SIDEVOICE_TEST_OPENCLAW")
        });
    let port: u16 = std::env::var("SIDEVOICE_TEST_OPENCLAW_PORT")
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(40180);
    let token = "sidevoice-test-token";
    // The program's directory and Node's, then the system's: the shim starts `node`.
    let path = std::env::join_paths(
        [
            program.parent().unwrap().to_owned(),
            which::which("node")
                .expect("node")
                .parent()
                .unwrap()
                .to_owned(),
        ]
        .into_iter()
        .chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )),
    )
    .unwrap();
    // OpenClaw is given the profile's directories as plain paths: the suite's are canonical, on Windows verbatim
    // (`\\?\C:\...`), and OpenClaw (Node) cuts such a path down to a bare drive and fails on it ("EISDIR: illegal
    // operation on a directory, realpath 'C:'"). A person's are plain.
    let openclaw = |args: &[&str]| {
        let mut command = world.profile.command(&program);
        for (name, value) in world.profile.env() {
            command.env(name, dunce::simplified(Path::new(&value)));
        }
        command.env("PATH", &path).args(args);
        command
    };
    // The connector stops after 15 s with no client and no binding, and the Gateway can take longer to start. Held,
    // this client keeps the profile's connector up, so the agent's MCP server finds it and does not start one of its
    // own inside OpenClaw's tree: on Linux OpenClaw ends its MCP server's descendants with it, that connector too.
    let held = hold(&world.profile.connector_endpoint());
    let onboarded = openclaw(&[])
        .args([
            "onboard",
            "--non-interactive",
            "--accept-risk",
            "--skip-health",
            "--skip-daemon",
            "--skip-bootstrap",
            "--auth-choice",
            "custom-api-key",
            "--custom-no-auth",
            "--custom-model-id",
            MODEL,
            "--gateway-auth",
            "token",
            "--gateway-token",
            token,
        ])
        .args([
            "--custom-base-url",
            &format!("{}/v1", world.mock.url),
            "--gateway-port",
            &port.to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        onboarded.status.success(),
        "onboard: {}{}",
        String::from_utf8_lossy(&onboarded.stdout),
        String::from_utf8_lossy(&onboarded.stderr)
    );
    world.register("openclaw", program.parent().unwrap());
    // The MCP tools are in the request, not behind OpenClaw's Tool Search: the mock calls them by name.
    let file = world
        .profile
        .agent_home("OPENCLAW_STATE_DIR")
        .join("openclaw.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    config["tools"]["toolSearch"] = json!(false);
    std::fs::write(&file, config.to_string()).unwrap();

    let log = world.profile.root.join("gateway.log");
    let out = std::fs::File::create(&log).unwrap();
    let gateway = openclaw(&["gateway", "run", "--port", &port.to_string()])
        .current_dir(dunce::simplified(&world.profile.root))
        .stdin(Stdio::null())
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .map(Process)
        .expect("start the gateway");
    until("the gateway is ready", 180, || {
        std::fs::read_to_string(&log)
            .ok()?
            .contains("[gateway] ready")
            .then_some(())
    });

    let key = request(port, token, "sessions.create", json!({"agentId":"main"})).unwrap()["key"]
        .as_str()
        .expect("the session's key")
        .to_owned();
    request(
        port,
        token,
        "chat.send",
        json!({"sessionKey":key,"message":"JOIN voice","idempotencyKey":"join"}),
    )
    .unwrap();
    // The first turn is over when the model has answered the tool's result and the session runs nothing.
    until("the first turn ends", 120, || {
        let session = request(port, token, "sessions.describe", json!({"key":key})).ok()?;
        let history = request(
            port,
            token,
            "chat.history",
            json!({"sessionKey":key,"limit":10}),
        )
        .ok()?;
        (session["session"]["hasActiveRun"] == false
            && history["messages"]
                .as_array()
                .is_some_and(|messages| messages.len() >= 4))
        .then_some(())
    });
    (key, Box::new((gateway, held)))
}

#[test]
#[ignore = "needs the pinned core and an OpenClaw CLI (with Node 24): see the header of main.rs"]
fn openclaw() {
    super::driver::run("openclaw", join);
}
