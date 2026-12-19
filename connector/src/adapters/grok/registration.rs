//! Sidevoice's entry in Grok Build 2.0, for the CLI and for the desktop app (which may be installed without it).
//!
//! The CLI: `grok mcp add|remove|list`, which edit `config.toml` in Grok's home. Grok merges
//! the servers it also imports from other agents' MCP files by name, and `config.toml` wins (measured on 2.0.25), so
//! this entry never loads twice next to an imported one, and connecting and disconnecting Grok leave those alone.
//! Disconnecting Grok while an imported file still names Sidevoice leaves Grok loading that entry, which this reads as
//! not connected.
//!
//! The desktop app (the Agents Window) has no CLI to ask: it reads its MCP servers only from `~/.cursor/mcp.json`
//! (never `CURSOR_CONFIG_DIR`), so Sidevoice edits that file directly and leaves its other entries alone.

use super::Grok;
use crate::adapters::markers::Root;
use crate::adapters::markers::{matching_kinds, Marker, Roots};
use crate::adapters::registration::{
    cli_step, installed, mcp_servers_json, read_profile_file, run_required, strings, AgentError,
    AgentHost, CliError, Entry, Launch,
    Manual, Programs, Registered, Registration, RegistrationState,
};
use crate::platform::fs::{Files, Fs};
use crate::platform::target;
use crate::profile::Profile;
use anyhow::{bail, Context};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Where Grok's CLI is: `grok`, never the `agent` alias, which another CLI also answers to; and where its
/// installer puts it.
pub(crate) const PROGRAMS: Programs = Programs {
    names: &["grok"],
    fallbacks,
    npm: None,
};

fn fallbacks(roots: &Roots) -> Vec<PathBuf> {
    vec![roots.home.join(".grok/bin").join(target::exe_name("grok"))]
}

/// Where only an installed Grok Build app is.
pub(crate) const MARKERS: &[Marker] = &[
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Absolute,
        path: "/Applications/Grok Build.app",
    },
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Home,
        path: "Applications/Grok Build.app",
    },
];

/// Where Grok's CLI runs: its home (the directory the profile validates for the agent).
fn cwd(host: &dyn AgentHost) -> &Path {
    host.profile().agent_home(super::HOME.var)
}

/// What `grok mcp list --json` says of Sidevoice's entry in `config.toml` (an entry it imports from another agent's
/// file carries a `source` and is not Grok's own).
async fn entry(host: &dyn AgentHost, binary: Option<&str>) -> Result<Entry, AgentError> {
    let Some(binary) = binary else {
        return Ok(Entry::bare("unknown"));
    };
    let output = match host
        .run(cwd(host), binary, strings(&["mcp", "list", "--json"]))
        .await
    {
        Ok(output) if output.status.success() => output,
        Err(CliError::Cancelled) => return Err(AgentError::Cancelled),
        _ => return Ok(Entry::bare("unknown")),
    };
    let Ok(Value::Array(servers)) = serde_json::from_str::<Value>(output.stdout.trim()) else {
        return Ok(Entry::bare("invalid"));
    };
    let Some(ours) = servers
        .iter()
        .find(|server| server["name"] == "sidevoice" && server.get("source").is_none())
    else {
        return Ok(Entry::bare("not-connected"));
    };
    let command = ours["command"].as_str().unwrap_or_default();
    let args: Vec<String> = ours["args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|arg| arg.as_str().map(str::to_owned))
        .collect();
    let env: BTreeMap<String, String> = ours["env"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_owned()))
        .collect();
    let state = if !host.owns(command, &args) {
        "foreign"
    } else if ours["enabled"] != false
        && command == host.command()
        && args == host.args()
        && env == server_env(host)
    {
        "connected"
    } else {
        "outdated"
    };
    Ok(Entry::with(
        state,
        Launch {
            command: command.to_owned(),
            args,
            env,
            cwd: None,
        },
    ))
}

const REMOVE: [&str; 3] = ["mcp", "remove", "sidevoice"];

/// The environment of the server Grok starts, which is minimal: this installation's, and Grok's home, which the server
/// reads `active_sessions.json` from.
fn server_env(host: &dyn AgentHost) -> BTreeMap<String, String> {
    let mut env = host.mcp_env();
    env.insert(
        super::HOME.var.to_owned(),
        cwd(host).to_string_lossy().into_owned(),
    );
    env
}

/// `mcp add` for this installation: its command, and the environment it runs with (an entry of ours is replaced).
fn add_args(host: &dyn AgentHost) -> Vec<String> {
    let mut args = strings(&["mcp", "add", "sidevoice"]);
    for (key, value) in server_env(host) {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    args.push("--".into());
    args.push(host.command().to_owned());
    args.extend(host.args().iter().cloned());
    args
}

/// The state of the entry as an error when it forbids acting on it, else the state's name.
async fn actionable(host: &dyn AgentHost) -> Result<String, AgentError> {
    let state = entry(host, host.program()).await?.registration;
    match state.as_str() {
        "foreign" => Err(AgentError::Key("agents.foreign")),
        "invalid" => Err(AgentError::Key("agents.invalid")),
        "unknown" => Err(AgentError::Key("agents.registration-unknown")),
        _ => Ok(state),
    }
}

/// The file the desktop app reads its MCP servers from.
fn app_file(profile: &Profile) -> PathBuf {
    profile.home.join(".cursor").join("mcp.json")
}

/// Whether the desktop app is installed on `os`.
fn app_present(profile: &Profile, os: &str) -> bool {
    !matching_kinds(MARKERS, os, &Roots::process(&profile.home)).is_empty()
}

/// The app's configuration, `None` when there is no file; an error when it cannot be read as a JSON object (the app
/// also accepts comments, which this does not edit).
fn read_app_config(profile: &Profile) -> anyhow::Result<Option<Value>> {
    profile.validate_existing_private()?;
    let file = app_file(profile);
    match std::fs::symlink_metadata(&file) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let dir = file.parent().context("config directory")?;
    Files::check_user_directory(dir)?;
    if !file.canonicalize()?.starts_with(dir.canonicalize()?) {
        bail!("the app's configuration leads out of its directory");
    }
    let config: Value = serde_json::from_str(&read_profile_file(&file, 1 << 20)?)?;
    if !config.is_object() {
        bail!("the app's configuration is not an object");
    }
    Ok(Some(config))
}

fn write_app_config(profile: &Profile, config: &Value) -> anyhow::Result<()> {
    let file = app_file(profile);
    let dir = file.parent().context("config directory")?;
    std::fs::create_dir_all(dir)?;
    Files::check_user_directory(dir)?;
    let target = file.canonicalize().unwrap_or(file);
    let mut bytes = serde_json::to_vec_pretty(config)?;
    bytes.push(b'\n');
    Files::replace(&target, &bytes)?;
    Ok(())
}

/// What the app's `mcp.json` says of Sidevoice's entry, with the whole configuration it was read from.
fn app_entry(host: &dyn AgentHost) -> anyhow::Result<(Entry, Value)> {
    let config = read_app_config(host.profile())?.unwrap_or_else(|| json!({}));
    let Some(ours) = config.pointer("/mcpServers/sidevoice") else {
        return Ok((Entry::bare("not-connected"), config));
    };
    let command = ours["command"].as_str().unwrap_or_default();
    let args: Vec<String> = ours["args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|arg| arg.as_str().map(str::to_owned))
        .collect();
    let env: BTreeMap<String, String> = ours["env"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_owned()))
        .collect();
    let state = if !host.owns(command, &args) {
        "foreign"
    } else if ours["disabled"] != true
        && command == host.command()
        && args == host.args()
        && env == host.mcp_env()
    {
        "connected"
    } else {
        "outdated"
    };
    let launch = Launch {
        command: command.to_owned(),
        args,
        env,
        cwd: None,
    };
    Ok((Entry::with(state, launch), config))
}

fn connect_app(host: &dyn AgentHost) -> Result<(), AgentError> {
    let invalid = |_| AgentError::Key("agents.invalid");
    let (state, mut config) = app_entry(host).map_err(invalid)?;
    match state.registration.as_str() {
        "connected" => return Ok(()),
        "foreign" => return Err(AgentError::Key("agents.foreign")),
        _ => {}
    }
    if config["mcpServers"].is_null() {
        config["mcpServers"] = json!({});
    }
    let Some(servers) = config["mcpServers"].as_object_mut() else {
        return Err(AgentError::Key("agents.invalid"));
    };
    // What the person added to the entry stays; what made it outdated (a switch turning it off) goes.
    let mut merged = servers
        .get("sidevoice")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    merged.remove("disabled");
    merged.insert("command".into(), json!(host.command()));
    merged.insert("args".into(), json!(host.args()));
    merged.insert("env".into(), json!(host.mcp_env()));
    servers.insert("sidevoice".into(), Value::Object(merged));
    write_app_config(host.profile(), &config).map_err(invalid)
}

fn disconnect_app(host: &dyn AgentHost) -> Result<(), AgentError> {
    let invalid = |_| AgentError::Key("agents.invalid");
    let (state, mut config) = app_entry(host).map_err(invalid)?;
    match state.registration.as_str() {
        "not-connected" => return Ok(()),
        "foreign" => return Err(AgentError::Key("agents.foreign")),
        _ => {}
    }
    if let Some(servers) = config["mcpServers"].as_object_mut() {
        servers.remove("sidevoice");
    }
    write_app_config(host.profile(), &config).map_err(invalid)
}

/// The state of Sidevoice in every place the installed Grok is configured from (the CLI's `config.toml`, the app's
/// `mcp.json`): the one that most needs the person's attention, with the first launch that could be read.
fn merged(entries: Vec<Entry>) -> Entry {
    const ORDER: [&str; 6] = [
        "invalid",
        "unknown",
        "foreign",
        "outdated",
        "not-connected",
        "connected",
    ];
    let rank = |entry: &Entry| {
        ORDER
            .iter()
            .position(|name| *name == entry.registration)
            .unwrap_or(0)
    };
    let launch = entries.iter().find_map(|entry| entry.launch.clone());
    let worst = entries
        .into_iter()
        .min_by_key(rank)
        .unwrap_or_else(|| Entry::bare("unknown"));
    Entry {
        launch: worst.launch.or(launch),
        ..worst
    }
}

async fn state_of(
    host: &dyn AgentHost,
    program: Option<String>,
    app: bool,
) -> Result<RegistrationState, AgentError> {
    let mut entries = Vec::new();
    if program.is_some() {
        entries.push(entry(host, program.as_deref()).await?);
    }
    if app {
        entries.push(
            app_entry(host)
                .map(|(entry, _)| entry)
                .unwrap_or_else(|_| Entry::bare("invalid")),
        );
    }
    let entry = merged(entries);
    Ok(RegistrationState {
        installed: installed(host.profile(), program.as_deref(), MARKERS),
        registered: Registered::from_name(&entry.registration),
        automatic: program.is_some() || app,
        warnings: Vec::new(),
        launch: entry.launch,
        program,
    })
}

async fn connect_to(host: &dyn AgentHost, app: bool) -> Result<(), AgentError> {
    if host.program().is_none() && !app {
        return Err(AgentError::Key("agents.manual-required"));
    }
    if let Some(binary) = host.program() {
        if actionable(host).await? != "connected" {
            run_required(host, cwd(host), binary, &add_args(host)).await?;
        }
    }
    if app {
        connect_app(host)?;
    }
    Ok(())
}

async fn disconnect_from(host: &dyn AgentHost, app: bool) -> Result<(), AgentError> {
    if host.program().is_none() && !app {
        return Err(AgentError::Key("agents.registration-unknown"));
    }
    if let Some(binary) = host.program() {
        if actionable(host).await? != "not-connected" {
            run_required(host, cwd(host), binary, &strings(&REMOVE)).await?;
        }
    }
    if app {
        disconnect_app(host)?;
    }
    Ok(())
}

impl Registration for Grok {
    fn state<'a>(
        &'a self,
        host: &'a dyn AgentHost,
    ) -> BoxFuture<'a, Result<RegistrationState, AgentError>> {
        Box::pin(async move {
            let app = app_present(host.profile(), std::env::consts::OS);
            state_of(host, host.find_program(&PROGRAMS), app).await
        })
    }

    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            connect_to(host, app_present(host.profile(), std::env::consts::OS)).await
        })
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            disconnect_from(host, app_present(host.profile(), std::env::consts::OS)).await
        })
    }

    fn manual(&self, host: &dyn AgentHost, registered: Registered) -> Manual {
        let profile = host.profile();
        let app = app_present(profile, std::env::consts::OS);
        let file = Manual::by_file(
            &app_file(profile).to_string_lossy(),
            mcp_servers_json(host.command(), host.args(), host.mcp_env()).unwrap_or_default(),
            "mcpServers",
        );
        if host.program().is_none() && app {
            return file;
        }
        let cli = host.program().unwrap_or("grok");
        let config = profile.agent_home(super::HOME.var).join("config.toml");
        let step = |args: &[String]| cli_step(profile, super::HOME.var, cli, args, &config);
        let remove = step(&strings(&REMOVE));
        let mut manual = Manual::by_cli(
            registered.as_str(),
            step(&add_args(host)),
            remove.clone(),
            remove,
        );
        if app {
            manual.connect.extend(file.connect);
            manual.update.extend(file.update);
            manual.disconnect.extend(file.disconnect);
            manual.replace.extend(file.replace);
        }
        manual
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A host whose CLI (when it has one) is scripted: it lists `listing` and records what else it is asked.
    struct Host {
        profile: Profile,
        program: Option<String>,
        listing: String,
        asked: Mutex<Vec<Vec<String>>>,
    }

    impl Host {
        fn new(profile: Profile, cli: Option<&str>) -> Self {
            Self {
                profile,
                program: cli.map(str::to_owned),
                listing: "[]".into(),
                asked: Mutex::default(),
            }
        }
        fn asked(&self) -> Vec<Vec<String>> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl AgentHost for Host {
        fn profile(&self) -> &Profile {
            &self.profile
        }
        fn command(&self) -> &str {
            "/new/sidevoice-connector"
        }
        fn args(&self) -> &[String] {
            static ARGS: [String; 0] = [];
            &ARGS
        }
        fn owns(&self, command: &str, _: &[String]) -> bool {
            command.contains("sidevoice-connector")
        }
        fn mcp_env(&self) -> BTreeMap<String, String> {
            BTreeMap::from([("SIDEVOICE_DATA_DIR".to_owned(), "/d".to_owned())])
        }
        fn find_program(&self, _: &Programs) -> Option<String> {
            self.program.clone()
        }
        fn program(&self) -> Option<&str> {
            self.program.as_deref()
        }
        fn run<'a>(
            &'a self,
            _: &'a Path,
            _: &'a str,
            args: Vec<String>,
        ) -> BoxFuture<'a, Result<crate::adapters::registration::CliOutput, CliError>> {
            Box::pin(async move {
                let stdout = if args.get(1).map(String::as_str) == Some("list") {
                    self.listing.clone()
                } else {
                    self.asked.lock().unwrap().push(args);
                    String::new()
                };
                Ok(crate::adapters::registration::CliOutput {
                    status: success(),
                    stdout,
                    stderr: String::new(),
                })
            })
        }
        fn live(&self) -> Result<(), AgentError> {
            Ok(())
        }
    }

    #[cfg(unix)]
    fn success() -> std::process::ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(0)
    }
    #[cfg(windows)]
    fn success() -> std::process::ExitStatus {
        std::os::windows::process::ExitStatusExt::from_raw(0)
    }

    fn profile(dir: &Path) -> Profile {
        Profile::for_test(dir, &crate::adapters::Registry::homes())
    }

    fn file(profile: &Profile) -> PathBuf {
        app_file(profile)
    }

    fn read(profile: &Profile) -> Value {
        serde_json::from_str(&std::fs::read_to_string(file(profile)).unwrap()).unwrap()
    }

    fn put(profile: &Profile, text: &str) {
        std::fs::create_dir_all(file(profile).parent().unwrap()).unwrap();
        std::fs::write(file(profile), text).unwrap();
    }

    #[test]
    fn the_app_is_where_only_its_bundle_is() {
        let dir = crate::test_support::temp_dir("grok-app");
        let profile = profile(dir.path());
        assert!(!app_present(&profile, "macos"));
        std::fs::create_dir_all(profile.home.join("Applications/Grok Build.app")).unwrap();
        assert!(app_present(&profile, "macos"));
        assert!(!app_present(&profile, "linux"));
    }

    #[tokio::test]
    async fn the_app_alone_is_registered_in_its_file_beside_the_other_servers() {
        let dir = crate::test_support::temp_dir("grok-app-only");
        let host = Host::new(profile(dir.path()), None);
        put(
            &host.profile,
            r#"{"mcpServers":{"other":{"command":"x","args":["y"]}},"keep":1}"#,
        );
        let before = state_of(&host, None, true).await.unwrap();
        assert_eq!(before.registered, Registered::Absent);
        assert!(before.automatic);
        connect_to(&host, true).await.unwrap();
        assert!(host.asked().is_empty());
        let config = read(&host.profile);
        assert_eq!(config["keep"], 1);
        assert_eq!(config["mcpServers"]["other"]["command"], "x");
        assert_eq!(
            config["mcpServers"]["sidevoice"],
            json!({"command":"/new/sidevoice-connector","args":[],"env":{"SIDEVOICE_DATA_DIR":"/d"}})
        );
        let after = state_of(&host, None, true).await.unwrap();
        assert_eq!(after.registered, Registered::Registered);
        disconnect_from(&host, true).await.unwrap();
        let config = read(&host.profile);
        assert_eq!(config["mcpServers"], json!({"other":{"command":"x","args":["y"]}}));
    }

    #[tokio::test]
    async fn a_missing_file_and_folder_are_created() {
        let dir = crate::test_support::temp_dir("grok-app-new");
        let host = Host::new(profile(dir.path()), None);
        connect_to(&host, true).await.unwrap();
        assert_eq!(read(&host.profile)["mcpServers"]["sidevoice"]["args"], json!([]));
    }

    #[tokio::test]
    async fn an_entry_of_an_old_release_is_pointed_at_the_current_binary() {
        let dir = crate::test_support::temp_dir("grok-app-stale");
        let host = Host::new(profile(dir.path()), None);
        put(
            &host.profile,
            r#"{"mcpServers":{"sidevoice":{"command":"/old/sidevoice-connector","args":[],"env":{"SIDEVOICE_DATA_DIR":"/d"},"note":"mine"}}}"#,
        );
        let state = state_of(&host, None, true).await.unwrap();
        assert_eq!(state.registered, Registered::Outdated);
        assert_eq!(state.launch.unwrap().command, "/old/sidevoice-connector");
        connect_to(&host, true).await.unwrap();
        let entry = &read(&host.profile)["mcpServers"]["sidevoice"];
        assert_eq!(entry["command"], "/new/sidevoice-connector");
        assert_eq!(entry["note"], "mine");
        assert_eq!(
            state_of(&host, None, true).await.unwrap().registered,
            Registered::Registered
        );
    }

    #[tokio::test]
    async fn another_servers_sidevoice_entry_and_a_commented_file_are_left_alone() {
        let dir = crate::test_support::temp_dir("grok-app-foreign");
        let host = Host::new(profile(dir.path()), None);
        let foreign = r#"{"mcpServers":{"sidevoice":{"command":"/usr/bin/other","args":[]}}}"#;
        put(&host.profile, foreign);
        assert!(matches!(
            connect_to(&host, true).await,
            Err(AgentError::Key("agents.foreign"))
        ));
        assert!(matches!(
            disconnect_from(&host, true).await,
            Err(AgentError::Key("agents.foreign"))
        ));
        let jsonc = "{\n// mine\n\"mcpServers\":{}}";
        put(&host.profile, jsonc);
        assert!(matches!(
            connect_to(&host, true).await,
            Err(AgentError::Key("agents.invalid"))
        ));
        assert_eq!(
            state_of(&host, None, true).await.unwrap().registered,
            Registered::Invalid
        );
        assert_eq!(std::fs::read_to_string(file(&host.profile)).unwrap(), jsonc);
    }

    #[tokio::test]
    async fn neither_the_cli_nor_the_app_is_registered_by_hand() {
        let dir = crate::test_support::temp_dir("grok-neither");
        let host = Host::new(profile(dir.path()), None);
        assert!(matches!(
            connect_to(&host, false).await,
            Err(AgentError::Key("agents.manual-required"))
        ));
        assert!(matches!(
            disconnect_from(&host, false).await,
            Err(AgentError::Key("agents.registration-unknown"))
        ));
        let state = state_of(&host, None, false).await.unwrap();
        assert!(!state.automatic);
        assert_eq!(state.registered, Registered::Unknown);
        assert!(!file(&host.profile).exists());
    }

    #[tokio::test]
    async fn the_cli_alone_never_touches_the_apps_file() {
        let dir = crate::test_support::temp_dir("grok-cli-only");
        let host = Host::new(profile(dir.path()), Some("/bin/grok"));
        connect_to(&host, false).await.unwrap();
        assert_eq!(host.asked()[0][..3], ["mcp", "add", "sidevoice"]);
        disconnect_from(&host, false).await.unwrap();
        assert!(!file(&host.profile).exists());
    }

    #[tokio::test]
    async fn the_cli_and_the_app_are_both_registered_and_the_worse_state_is_reported() {
        let dir = crate::test_support::temp_dir("grok-both");
        let host = Host::new(profile(dir.path()), Some("/bin/grok"));
        let cli_connected = json!([{"name":"sidevoice","command":"/new/sidevoice-connector","args":[],
            "env":{"SIDEVOICE_DATA_DIR":"/d","GROK_HOME":host.profile.agent_home(super::super::HOME.var)}}]);
        let host = Host {
            listing: cli_connected.to_string(),
            ..host
        };
        // The CLI is connected, the app's file has nothing: not connected, so connecting writes the file only.
        let state = state_of(&host, host.program.clone(), true).await.unwrap();
        assert_eq!(state.registered, Registered::Absent);
        connect_to(&host, true).await.unwrap();
        assert!(host.asked().is_empty());
        assert_eq!(
            state_of(&host, host.program.clone(), true).await.unwrap().registered,
            Registered::Registered
        );
        // Disconnecting removes both.
        disconnect_from(&host, true).await.unwrap();
        assert_eq!(host.asked()[0][..3], ["mcp", "remove", "sidevoice"]);
        assert!(read(&host.profile)["mcpServers"].as_object().unwrap().is_empty());
    }
}
