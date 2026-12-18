//! Codex: a thread hosted by the shared local app-server daemon (`codex app-server daemon start`), the process every
//! plain `codex` session runs on since 0.157 and the one the connector steers and queues into. The thread is made and
//! given its first turn over the daemon's control socket, as a client of it does; no terminal is needed.
//! The model API is the mock's Responses endpoint, set as Codex's only provider in its private home.
//!
//! Unix only: Codex documents no daemon endpoint on Windows, so there the connector can only `codex queue` into a
//! thread, and a thread cannot be made without a terminal; Windows is not covered by this route.
//!
//! `SIDEVOICE_TEST_CODEX`: the `codex` program (default: `target/codex` as `cargo xtask codex` leaves it, else `PATH`).
#![cfg(unix)]
#![allow(clippy::disallowed_types)] // the daemon's Unix socket

use super::driver::{Agent, Route, World};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tokio_tungstenite::tungstenite::Message;

pub struct Codex;

impl Route for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }
    fn busy_injection(&self) -> bool {
        true
    }
    fn model(&self) -> &'static str {
        "mock-codex"
    }
    fn start(&self, world: &World) -> Box<dyn Agent> {
        let program = program();
        let home = world.profile.root.join("codex");
        std::fs::write(
            home.join("config.toml"),
            format!(
                "model = \"{}\"\nmodel_provider = \"mock\"\napproval_policy = \"never\"\n\n[model_providers.mock]\nname = \"mock\"\nbase_url = \"{}/v1\"\nwire_api = \"responses\"\n",
                self.model(),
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
        let codex = |args: &[&str]| {
            let output = world.profile.command(&program).args(args).output().unwrap();
            assert!(
                output.status.success(),
                "codex {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        codex(&["app-server", "daemon", "start"]);
        Box::new(Thread {
            program,
            socket: home.join("app-server-control/app-server-control.sock"),
            cwd: world.profile.root.clone(),
            model: self.model(),
            home: world.profile.env(),
            id: None,
        })
    }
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

struct Thread {
    program: PathBuf,
    socket: PathBuf,
    cwd: PathBuf,
    model: &'static str,
    home: std::collections::BTreeMap<String, String>,
    id: Option<String>,
}

impl Thread {
    /// One connection to the daemon's control socket: `calls` in order, their results.
    fn calls(&self, calls: Vec<(&'static str, Value)>) -> Vec<Value> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let stream = tokio::net::UnixStream::connect(&self.socket)
                    .await
                    .expect("the Codex daemon's socket");
                let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/", stream)
                    .await
                    .unwrap();
                let mut results = Vec::new();
                let initialize = (
                    "initialize",
                    json!({"clientInfo":{"name":"sidevoice-roundtrip","version":"0"}}),
                );
                for (id, (method, params)) in std::iter::once(initialize).chain(calls).enumerate() {
                    ws.send(Message::text(
                        json!({"id":id,"method":method,"params":params}).to_string(),
                    ))
                    .await
                    .unwrap();
                    let result = loop {
                        let Message::Text(text) =
                            ws.next().await.expect("the daemon closed").unwrap()
                        else {
                            continue;
                        };
                        let frame: Value = serde_json::from_str(text.as_str()).unwrap();
                        if frame["id"] == json!(id) && frame.get("method").is_none() {
                            assert!(frame.get("error").is_none(), "{method}: {frame}");
                            break frame["result"].clone();
                        }
                    };
                    if method == "initialize" {
                        ws.send(Message::text(json!({"method":"initialized"}).to_string()))
                            .await
                            .unwrap();
                    } else {
                        results.push(result);
                    }
                }
                results
            })
    }
}

impl Agent for Thread {
    fn prompt(&mut self, text: &str) {
        let input = json!([{"type":"text","text":text,"text_elements":[]}]);
        let id = match &self.id {
            Some(id) => id.clone(),
            None => {
                let started = self.calls(vec![(
                    "thread/start",
                    json!({"model":self.model,"cwd":self.cwd,"approvalPolicy":"never"}),
                )]);
                let id = started[0]["thread"]["id"]
                    .as_str()
                    .expect("the thread's id")
                    .to_owned();
                self.id = Some(id.clone());
                id
            }
        };
        self.calls(vec![("turn/start", json!({"threadId":id,"input":input}))]);
    }

    /// The thread's id: the driver waits for the connector to bind it and for its first turn to end.
    fn thread(&mut self) -> String {
        self.id.clone().expect("a prompt first")
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        let mut command = std::process::Command::new(&self.program);
        let _ = command
            .env_clear()
            .envs(&self.home)
            .args(["app-server", "daemon", "stop"])
            .output();
    }
}
