//! Registration with the real Codex CLI (`cargo xtask codex`, pinned), confined to a private profile: the connector
//! registers itself and reads its registration back through Codex's own commands; an entry somebody else wrote and a
//! configuration Codex cannot read are refused and left exactly as they were.

#![allow(clippy::disallowed_macros)] // test output is not logging
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use support::*;

fn codex_cli() -> Option<PathBuf> {
    let path = std::env::var_os("SIDEVOICE_TEST_CODEX")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let bin =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/codex/node_modules/.bin");
            // npm's shim, found the way the OS runs it: `codex.cmd` on Windows (the extensionless one beside it cannot
            // run there), `codex` elsewhere.
            which::which_in("codex", Some(&bin), &bin).unwrap_or_else(|_| bin.join("codex"))
        });
    if path.is_file() {
        // Keep npm's `.bin/codex` entry: canonicalizing it can turn the path into
        // `.../bin/codex.js`, whose directory has no executable named `codex`.
        return Some(path);
    }
    if std::env::var_os("CI").is_some() {
        panic!(
            "no Codex CLI at {}: run `cargo xtask codex` (or `cargo xtask fixtures`) before `cargo test`",
            path.display()
        );
    }
    eprintln!(
        "skipped: no Codex CLI at {} (run `cargo xtask codex`)",
        path.display()
    );
    None
}

struct Fixture {
    profile: Profile,
    codex: PathBuf,
}

impl Fixture {
    fn command(&self, program: &Path) -> Command {
        let mut command = self.profile.command(program);
        // Detection uses the login shell's PATH; the CLI is a Node script and also needs node.
        let login_path = format!(
            "{}:{}",
            self.codex.parent().unwrap().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        command
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("SHELL", self.profile.root.join("login-shell"))
            .env("SIDEVOICE_TEST_LOGIN_PATH", login_path);
        command
    }

    /// `agents [<action> codex] --json`: one line of output, its JSON answer.
    fn connector(&self, action: &str, succeed: bool) -> Value {
        let mut command = self.command(Path::new(CONNECTOR));
        command.arg("agents");
        if action != "list" {
            command.args([action, "codex"]);
        }
        let output = command.arg("--json").output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.success(),
            succeed,
            "agents {action}: {text} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(text.lines().count(), 1, "agents {action}: {text}");
        let answer: Value = serde_json::from_str(&text)
            .unwrap_or_else(|_| panic!("agents {action}: no JSON answer: {text}"));
        assert_eq!(answer["ok"], succeed, "{answer}");
        answer
    }

    fn codex(&self, args: &[&str]) -> String {
        let output = self.command(&self.codex).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "codex {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn registration(&self) -> Value {
        let answer = self.connector("list", true);
        answer["agents"]
            .as_array()
            .and_then(|agents| agents.iter().find(|agent| agent["id"] == "codex"))
            .map(|agent| agent["registration"].clone())
            .unwrap_or_else(|| panic!("no codex row: {answer}"))
    }
}

#[test]
#[cfg_attr(
    windows,
    ignore = "the login PATH is asked of a login shell (``) on Unix; Windows reads it from the registry, so a stand-in shell cannot put the CLI on it"
)]
fn the_connector_registers_with_the_real_codex_cli_and_leaves_foreign_entries_alone() {
    let Some(codex) = codex_cli() else { return };
    let profile = Profile::new("codex");
    let shell = profile.root.join("login-shell");
    fs::write(
        &shell,
        "#!/bin/sh\nprintf '\\036SIDEVOICE_PATH_BEGIN\\036%s\\036SIDEVOICE_PATH_END\\036' \"$SIDEVOICE_TEST_LOGIN_PATH\"\n",
    )
    .unwrap();
    Files::make_executable(&shell);
    let fixture = Fixture { profile, codex };
    let config = fixture.profile.agent_home("CODEX_HOME").join("config.toml");

    assert_eq!(fixture.registration(), "not-connected");
    fixture.connector("connect", true);
    let entry: Value =
        serde_json::from_str(&fixture.codex(&["mcp", "get", "sidevoice", "--json"])).unwrap();
    let transport = &entry["transport"];
    assert_eq!(transport["type"], "stdio", "{entry}");
    assert_eq!(
        fs::canonicalize(transport["command"].as_str().unwrap()).unwrap(),
        fs::canonicalize(CONNECTOR).unwrap(),
        "{entry}"
    );
    assert_eq!(transport["args"], serde_json::json!(["mcp"]), "{entry}");
    assert_eq!(fixture.registration(), "connected");
    fixture.codex(&["mcp", "remove", "sidevoice"]);

    // An entry named sidevoice that somebody else wrote: refused, untouched.
    fixture.codex(&[
        "mcp",
        "add",
        "sidevoice",
        "--",
        "/bin/echo",
        "keep-existing",
    ]);
    let foreign = fs::read(&config).unwrap();
    let refused = fixture.connector("connect", false);
    assert_eq!(refused["error"]["key"], "agents.foreign", "{refused}");
    assert_eq!(fs::read(&config).unwrap(), foreign);
    fixture.codex(&["mcp", "remove", "sidevoice"]);

    // A configuration Codex itself cannot parse: refused, untouched.
    let invalid = b"[mcp_servers.sidevoice\ncommand = [broken\n";
    fs::write(&config, invalid).unwrap();
    Files::shut_others_out(&config);
    let refused = fixture.connector("connect", false);
    assert_eq!(refused["error"]["key"], "agents.invalid", "{refused}");
    assert_eq!(fs::read(&config).unwrap(), invalid);

    assert!(!fixture.profile.data().join("install.json").exists());
}
