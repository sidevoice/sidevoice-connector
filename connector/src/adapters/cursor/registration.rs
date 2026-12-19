//! Sidevoice's entry in Cursor (`mcp.json`, written directly: Cursor has no CLI for it).

use super::Cursor;
use crate::adapters::markers::{Marker, Root};
use crate::adapters::registration::{
    installed, mcp_servers_json, no_fallbacks, AgentError, AgentHost, Entry, Launch, Level, Manual,
    Programs, Registered, Registration, RegistrationState, Warning,
};
use crate::platform::fs::{Files, Fs};
use crate::profile::Profile;
use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The `command` and `args` of an `mcp.json` entry.
fn entry_command(entry: &Value) -> (&str, Vec<String>) {
    let command = entry.get("command").and_then(Value::as_str).unwrap_or("");
    let args = entry
        .get("args")
        .and_then(Value::as_array)
        .and_then(|values| {
            values
                .iter()
                .map(|value| value.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .unwrap_or_default();
    (command, args)
}

pub(crate) fn registration_state(host: &dyn AgentHost) -> Result<Entry> {
    let profile = host.profile();
    profile.validate_existing_private()?;
    // Cursor never ran here (say, only its CLI is installed): nothing is registered and nothing is broken.
    if !super::config_home(profile).exists() {
        return Ok(Entry::bare("not-connected"));
    }
    let file = super::config_home(profile).join("mcp.json");
    let root = profile.agent_root(super::config_home(profile))?;
    let Some((mut config, _target)) = read_cursor_config(&file, &root)? else {
        return Ok(Entry::bare("not-connected"));
    };
    let current = config
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.get("sidevoice"))
        .cloned();
    let Some(current) = current else {
        return Ok(Entry::bare("not-connected"));
    };
    let (command, args) = entry_command(&current);
    let env = cursor_env(&current);
    let state = if !host.owns(command, &args) {
        "foreign"
    } else if command == host.command() && args == host.args() && env == host.mcp_env() {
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
            // Cursor's stdio entries name no working directory.
            cwd: None,
        },
    ))
}

fn connect_entry(host: &dyn AgentHost) -> Result<(), AgentError> {
    let profile = host.profile();
    profile
        .validate_for_agent(super::config_home(profile))
        .map_err(|_| AgentError::Key("agents.invalid"))?;
    let file = super::config_home(profile).join("mcp.json");
    let root = profile
        .agent_root(super::config_home(profile))
        .map_err(|_| AgentError::Key("agents.invalid"))?;
    let mut config = match read_cursor_config(&file, &root) {
        Ok(Some((config, _))) => config,
        Ok(None) => json!({}),
        Err(_) => return Err(AgentError::Key("agents.invalid")),
    };
    if !config.is_object() {
        return Err(AgentError::Key("agents.invalid"));
    }
    let servers = config
        .get("mcpServers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(current) = servers.get("sidevoice") {
        let (command, args) = entry_command(current);
        if !host.owns(command, &args) {
            return Err(AgentError::Key("agents.foreign"));
        }
        if command == host.command() && args == host.args() && cursor_env(current) == host.mcp_env()
        {
            return Ok(());
        }
    }
    let mut servers = servers;
    let mut entry = servers
        .get("sidevoice")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    entry.insert("command".into(), json!(host.command()));
    entry.insert("args".into(), json!(host.args()));
    entry.insert("env".into(), json!(host.mcp_env()));
    servers.insert("sidevoice".into(), Value::Object(entry));
    config["mcpServers"] = Value::Object(servers);
    write_cursor_config(profile, &file, &config).map_err(|_| AgentError::Key("agents.invalid"))
}

fn disconnect_entry(host: &dyn AgentHost) -> Result<(), AgentError> {
    let profile = host.profile();
    profile
        .validate_for_agent(super::config_home(profile))
        .map_err(|_| AgentError::Key("agents.invalid"))?;
    let file = super::config_home(profile).join("mcp.json");
    let root = profile
        .agent_root(super::config_home(profile))
        .map_err(|_| AgentError::Key("agents.invalid"))?;
    let Some((mut config, _)) =
        read_cursor_config(&file, &root).map_err(|_| AgentError::Key("agents.invalid"))?
    else {
        return Ok(());
    };
    let Some(servers) = config.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let Some(current) = servers.get("sidevoice") else {
        return Ok(());
    };
    let (command, args) = entry_command(current);
    if !host.owns(command, &args) {
        return Err(AgentError::Key("agents.foreign"));
    }
    servers.remove("sidevoice");
    write_cursor_config(profile, &file, &config).map_err(|_| AgentError::Key("agents.invalid"))
}

/// The environment a Cursor entry gives its server.
fn cursor_env(entry: &Value) -> BTreeMap<String, String> {
    entry
        .get("env")
        .and_then(Value::as_object)
        .map(|env| {
            env.iter()
                .map(|(key, value)| (key.clone(), value.as_str().unwrap_or("").to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

/// The configuration and the file it is in (a link is followed, within `root`): this user's, nobody else able to
/// change it, at most 1 MiB.
fn read_cursor_config(file: &Path, root: &Path) -> Result<Option<(Value, PathBuf)>> {
    let link_metadata = match fs::symlink_metadata(file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let target = if link_metadata.file_type().is_symlink() {
        file.canonicalize()?
    } else {
        file.to_path_buf()
    };
    if !target.canonicalize()?.starts_with(root) {
        anyhow::bail!("unsafe Cursor profile file");
    }
    let bytes = Files::read_trusted(&target, 1 << 20)
        .context("unsafe Cursor profile file")?
        .context("Cursor profile file vanished")?;
    let config: Value = serde_json::from_slice(&bytes)?;
    if !config.is_object() {
        anyhow::bail!("Cursor configuration is not an object");
    }
    Ok(Some((config, target)))
}

/// Written whole; an existing file keeps its access, a new one is private.
fn write_cursor_config(profile: &Profile, file: &Path, config: &Value) -> Result<()> {
    profile.validate_for_agent(super::config_home(profile))?;
    let root = profile.agent_root(super::config_home(profile))?;
    let target = match read_cursor_config(file, &root)? {
        Some((_, target)) => target,
        None => file.to_path_buf(),
    };
    let parent = target.parent().context("Cursor config parent")?;
    Files::check_user_directory(parent)?;
    if !parent.canonicalize()?.starts_with(&root) {
        anyhow::bail!("Cursor config escaped its directory");
    }
    let mut bytes = serde_json::to_vec_pretty(config)?;
    bytes.push(b'\n');
    profile.validate_for_agent(super::config_home(profile))?;
    Files::replace(&target, &bytes)?;
    Ok(())
}

/// Where Cursor's CLIs are. Sidevoice registers by editing Cursor's file, so it needs none of them.
pub(crate) const PROGRAMS: Programs = Programs {
    names: &["cursor-agent", "cursor"],
    fallbacks: no_fallbacks,
    npm: None,
};

/// Where only an installed Cursor editor is.
pub(crate) const MARKERS: &[Marker] = &[
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Absolute,
        path: "/Applications/Cursor.app",
    },
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Home,
        path: "Applications/Cursor.app",
    },
    Marker {
        os: "windows",
        kind: "install_dir",
        root: Root::LocalAppData,
        path: "Programs/cursor",
    },
    Marker {
        os: "windows",
        kind: "install_dir",
        root: Root::ProgramFiles,
        path: "cursor",
    },
    Marker {
        os: "linux",
        kind: "install_dir",
        root: Root::Absolute,
        path: "/usr/share/cursor",
    },
    Marker {
        os: "linux",
        kind: "install_dir",
        root: Root::Home,
        path: ".local/share/cursor",
    },
];

/// What Cursor can and cannot do with voice, so that nobody expects more.
const ROUTES: &str = "Cursor: ask a chat to join voice; it speaks its replies there. The first time, \
Cursor asks to approve the new MCP server (cursor-agent: or run  cursor-agent mcp enable sidevoice ). What you say reaches Cursor only by experimental routes, because Cursor offers none of its own:\n  - Cursor CLI: only a \
chat started with  cursor-agent persist  (needs tmux); Sidevoice types into its terminal.\n  - Cursor editor: through \
Cursor's Desktop Bridge, once Cursor has recorded the chat's join call (up to ~30 s); until then nothing is sent. \
Several chats of a window can join.\nIf you type while Sidevoice sends, the two mix.";

impl Registration for Cursor {
    fn state<'a>(
        &'a self,
        host: &'a dyn AgentHost,
    ) -> BoxFuture<'a, Result<RegistrationState, AgentError>> {
        Box::pin(async move {
            let entry = registration_state(host).unwrap_or_else(|_| Entry::bare("invalid"));
            let program = host.find_program(&PROGRAMS);
            let mut warnings = vec![Warning {
                level: Level::Note,
                code: "cursor.routes",
                message: ROUTES.to_owned(),
            }];
            warnings.extend(super::bridge_setup::check(host.profile()).warning());
            Ok(RegistrationState {
                installed: installed(host.profile(), program.as_deref(), MARKERS),
                registered: Registered::from_name(&entry.registration),
                // Cursor's file is edited directly: no CLI needed.
                automatic: true,
                warnings,
                launch: entry.launch,
                program,
            })
        })
    }

    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            connect_entry(host)
        })
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            host.live()?;
            disconnect_entry(host)
        })
    }

    fn manual(&self, host: &dyn AgentHost, _: Registered) -> Manual {
        Manual::by_file(
            &super::config_home(host.profile())
                .join("mcp.json")
                .to_string_lossy(),
            mcp_servers_json(host.command(), host.args(), host.mcp_env()).unwrap_or_default(),
            "mcpServers",
        )
    }
}
