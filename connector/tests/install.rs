//! `install` and `uninstall` from a package laid out as the release archive lays it out (this build and the real
//! pinned core), in a private profile with no service manager (`SIDEVOICE_SERVICE_MANAGER=none`): the release is
//! staged and selected, the connector started from it starts its core and both answer, the agents found are listed
//! and none is connected; one connected with `agents connect` runs the installation's command; installing again
//! recovers the same release and keeps that registration; uninstalling stops both, removes the registration, the
//! releases and the data, and leaves the locks and the stop.
//!
//! Where the core runs only as a job of its manager (Windows), installing with no manager is refused instead.
//!
//! Upgrades, rollback and pruning are the unit tests' (`src/install.rs`): this binary is one version.

#![allow(clippy::disallowed_macros)] // test output is not logging
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::{json, Value};
use sidevoice_connector::platform::service::{Service, Services};
use support::package::{package, pinned_core};
use support::service::{releases, wait_gone};
use support::*;

/// What every command of this test runs with: no service manager, any free port for the core, no STUN.
fn settings() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("SIDEVOICE_SERVICE_MANAGER".to_owned(), "none".to_owned()),
        ("SIDEVOICE_CORE_PORT".to_owned(), "0".to_owned()),
        ("SIDEVOICE_STUN_URLS".to_owned(), String::new()),
    ])
}

/// Where a test installs Codex (`codex_installed`): its CLI on the fake login PATH.
fn codex_program(profile: &Profile) -> PathBuf {
    profile.root.join("codex-bin/codex")
}

/// Codex installed in the profile: a stand-in of its CLI, which has no `sidevoice` server.
fn codex_installed(profile: &Profile) {
    let program = codex_program(profile);
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    fs::write(
        &program,
        "#!/bin/sh\necho 'No MCP server named sidevoice found.' >&2\nexit 1\n",
    )
    .unwrap();
    Files::make_executable(&program);
    let shell = profile.root.join("login-shell");
    fs::write(
        &shell,
        "#!/bin/sh\nprintf '\\036SIDEVOICE_PATH_BEGIN\\036%s\\036SIDEVOICE_PATH_END\\036' \"$SIDEVOICE_TEST_LOGIN_PATH\"\n",
    )
    .unwrap();
    Files::make_executable(&shell);
}

/// `program args… --json` in the profile: its one JSON line and whether it succeeded.
fn run(profile: &Profile, program: &Path, args: &[&str]) -> (bool, Value) {
    let output = profile
        .command(program)
        .envs(settings())
        .env("SHELL", profile.root.join("login-shell"))
        .env(
            "SIDEVOICE_TEST_LOGIN_PATH",
            format!(
                "{}:/usr/bin:/bin",
                codex_program(profile).parent().unwrap().display()
            ),
        )
        .args(args)
        .arg("--json")
        .stdin(Stdio::null())
        .output()
        .expect("run the command");
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        text.lines().count(),
        1,
        "{args:?} must print one JSON line and nothing else: {text:?} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(output.status.success(), answer["ok"] == true, "{answer}");
    (output.status.success(), answer)
}

fn scratch(label: &str) -> PathBuf {
    let path = support::short_temp_dir().join(format!("install-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

/// Whatever the test left running is stopped (an uninstall), even when it fails half-way.
struct Teardown<'a>(&'a Profile, PathBuf);

impl Drop for Teardown<'_> {
    fn drop(&mut self) {
        // The uninstall below removes the logs the failure needs.
        if std::thread::panicking() {
            eprintln!("{}", self.0.log_tail());
        }
        let _ = self
            .0
            .command(&self.1)
            .envs(settings())
            .args(["uninstall", "--json"])
            .stdin(Stdio::null())
            .output();
    }
}

#[test]
fn install_runs_the_pair_connects_no_agent_and_uninstall_leaves_only_the_locks() {
    let Some((archive, record)) = pinned_core() else {
        return;
    };
    let at = scratch("pair");
    let root = package(&at, &archive, &record, record["sha256"].as_str().unwrap());
    let program = root.join(connector_program());
    let profile = Profile::new("install");
    codex_installed(&profile);
    let _teardown = Teardown(&profile, program.clone());

    let (ok, installed) = run(&profile, &program, &["install"]);
    if !Services::DETACHED_OUTLIVES_CALLER {
        // With no manager there is no core job, and here the core runs only as one (on Windows a detached core would
        // end with its caller's Job Object): the release is staged, and nothing starts its core.
        assert!(!ok, "{installed}");
        assert_eq!(
            installed["error"]["key"], "install.verify-failed",
            "{installed}"
        );
        assert_eq!(
            installed["error"]["params"]["failure"]["key"], "service.core-needs-service",
            "{installed}"
        );
        drop(_teardown);
        let _ = fs::remove_dir_all(&at);
        return;
    }
    assert!(ok, "{installed}");
    let version = installed["version"].as_str().unwrap().to_owned();
    assert_eq!(installed["action"], "installed", "{installed}");
    assert_eq!(installed["service"], "none", "{installed}");
    let releases = releases(&profile);
    let release = releases.join("releases").join(&version);
    let stable = release.join(connector_program());
    assert_eq!(installed["command"][0], stable.to_string_lossy().as_ref());
    assert_eq!(
        read_json(&releases.join("current.json")).unwrap(),
        json!({"release": version})
    );
    assert!(release.join(format!("core/{}", core_program())).is_file());
    let record_file = read_json(&profile.data().join("install.json")).unwrap();
    assert_eq!(
        record_file["command"], installed["command"],
        "{record_file}"
    );

    // The core answers; a conversation running the registered command gets the release's own connector.
    let status = until("the installed core answers", 60, || {
        let (_, status) = run(&profile, &stable, &["service", "status"]);
        (status["reachable"] == true).then_some(status)
    });
    let mut conversation = profile.command(&stable);
    conversation.envs(settings()).arg("mcp");
    let mut mcp = Mcp::start(conversation);
    mcp.initialize("install");
    let binary = release.join(connector_program()).canonicalize().unwrap();
    until("the release's connector answers", 30, || {
        connector_ipc(&profile.connector_endpoint(), "identity").filter(|identity| {
            identity["executable"].as_str().map(Path::new) == Some(binary.as_path())
        })
    });
    mcp.stop();

    // Codex (its CLI is installed) is found and left without Sidevoice, with the command that connects it. Windows
    // reads the login PATH from the registry, so a stand-in shell cannot put Codex's CLI on it: nothing of Codex is
    // checked there.
    if cfg!(unix) {
        assert_eq!(
            installed["agents"]["codex"]["outcome"], "not-connected",
            "{installed}"
        );
        assert_eq!(
            installed["agents"]["codex"]["command"], "npx sidevoice agents connect codex",
            "{installed}"
        );
    }

    // Again: the same release, restarted and verified (a new core).
    let (ok, again) = run(&profile, &program, &["install"]);
    assert!(ok, "{again}");
    assert_eq!(again["action"], "reinstalled", "{again}");
    let first_core = status["core"]["pid"].as_u64().unwrap();
    wait_gone(first_core, "the core before the reinstall exited");
    let restarted = until("the pair answers again", 60, || {
        let (_, status) = run(&profile, &stable, &["service", "status"]);
        (status["reachable"] == true).then_some(status)
    });

    // Uninstall: both stopped, the registration, the releases and the data gone, the directory too. Windows
    // cannot delete a running program, so `uninstall` refuses to run from inside what it removes: the package's
    // copy, outside the Sidevoice folders, runs it there.
    let uninstaller = if cfg!(windows) { &program } else { &stable };
    let (ok, removed) = run(&profile, uninstaller, &["uninstall"]);
    assert!(ok, "{removed}");
    assert_eq!(removed["state"], "absent", "{removed}");
    wait_gone(
        restarted["core"]["pid"].as_u64().unwrap(),
        "the core exited at uninstall",
    );
    assert!(!releases.exists(), "{} is left", releases.display());
    assert!(!endpoint_exists(&profile.connector_endpoint()));
    assert!(profile.data().join("node-stopped.json").exists());
    assert_eq!(
        removed["data_dir"]["kept"],
        json!(["node-stopped.json"]),
        "{removed}"
    );
    fs::remove_dir_all(&at).unwrap();
}
