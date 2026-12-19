//! Sidevoice's entry in Grok Build 2.0: `grok mcp add|remove|list`, which edit `config.toml` in Grok's home. Grok merges
//! the servers it also imports from `~/.cursor/mcp.json` and `~/.claude.json` by name, and `config.toml` wins (measured
//! on 2.0.25), so this entry never loads twice next to Cursor's or Claude's, and connecting and disconnecting Grok
//! leave those alone. It works with no `~/.cursor` at all. Disconnecting Grok while Cursor's file still names Sidevoice
//! leaves Grok loading Cursor's entry, which this reads as not connected.

use super::Grok;
use crate::adapters::markers::Root;
use crate::adapters::markers::{Marker, Roots};
use crate::adapters::registration::{
    cli_step, installed, run_required, strings, AgentError, AgentHost, CliError, Entry, Launch,
    Manual, Programs, Registered, Registration, RegistrationState,
};
use crate::platform::target;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where Grok's CLI is: `grok`, never the `agent` alias, which Cursor's own CLI also answers to; and where its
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

impl Registration for Grok {
    fn state<'a>(
        &'a self,
        host: &'a dyn AgentHost,
    ) -> BoxFuture<'a, Result<RegistrationState, AgentError>> {
        Box::pin(async move {
            let program = host.find_program(&PROGRAMS);
            let entry = entry(host, program.as_deref()).await?;
            Ok(RegistrationState {
                installed: installed(host.profile(), program.as_deref(), MARKERS),
                registered: Registered::from_name(&entry.registration),
                automatic: program.is_some(),
                warnings: Vec::new(),
                launch: entry.launch,
                program,
            })
        })
    }

    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            let binary = host
                .program()
                .ok_or(AgentError::Key("agents.manual-required"))?;
            if actionable(host).await? == "connected" {
                return Ok(());
            }
            run_required(host, cwd(host), binary, &add_args(host)).await
        })
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            let binary = host
                .program()
                .ok_or(AgentError::Key("agents.registration-unknown"))?;
            if actionable(host).await? == "not-connected" {
                return Ok(());
            }
            run_required(host, cwd(host), binary, &strings(&REMOVE)).await
        })
    }

    fn manual(&self, host: &dyn AgentHost, registered: Registered) -> Manual {
        let profile = host.profile();
        let cli = host.program().unwrap_or("grok");
        let file = profile.agent_home(super::HOME.var).join("config.toml");
        let step = |args: &[String]| cli_step(profile, super::HOME.var, cli, args, &file);
        let remove = step(&strings(&REMOVE));
        Manual::by_cli(
            registered.as_str(),
            step(&add_args(host)),
            remove.clone(),
            remove,
        )
    }
}
