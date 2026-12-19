//! Sidevoice's entry in Claude Code: written with `claude mcp`, user scope; read back from its user configuration
//! (`adapters::claude::user_config`).

use super::Claude;
use crate::adapters::markers::{Marker, Root};
use crate::adapters::registration::{
    cli_step, installed, run_required, strings, AgentError, AgentHost, Entry, Launch, Level,
    Manual, Programs, Registered, Registration, RegistrationState, Warning,
};
use crate::agents::npm::NativePackage;
use crate::profile::Profile;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

const REMOVE: [&str; 5] = ["mcp", "remove", "--scope", "user", "sidevoice"];

/// Where Claude Code's CLI is.
pub(crate) const PROGRAMS: Programs = Programs {
    names: &["claude"],
    fallbacks: super::binary::fallbacks,
    npm: Some(NativePackage {
        package: "@anthropic-ai/claude-code",
        platform_prefix: "@anthropic-ai/claude-code-",
        program: "claude{exe}",
    }),
};

/// Files only an installed Claude Code leaves, beside its CLI.
const MARKERS: &[Marker] = &[
    Marker {
        os: "macos",
        kind: "install_file",
        root: Root::Home,
        path: ".local/bin/claude",
    },
    Marker {
        os: "macos",
        kind: "install_file",
        root: Root::Absolute,
        path: "/opt/homebrew/bin/claude",
    },
    Marker {
        os: "macos",
        kind: "install_file",
        root: Root::Absolute,
        path: "/usr/local/bin/claude",
    },
    // The desktop app, whose Code tab is Claude Code: it downloads its own copy (`binary::fallbacks`) the first time
    // the tab is opened.
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Absolute,
        path: "/Applications/Claude.app",
    },
    Marker {
        os: "macos",
        kind: "app_bundle",
        root: Root::Home,
        path: "Applications/Claude.app",
    },
    Marker {
        os: "linux",
        kind: "install_file",
        root: Root::Home,
        path: ".local/bin/claude",
    },
    Marker {
        os: "windows",
        kind: "install_file",
        root: Root::Home,
        path: ".local/bin/claude.exe",
    },
];

/// Where Claude Code's CLI runs: its home.
fn home(host: &dyn AgentHost) -> &Path {
    host.profile().agent_home(super::HOME.var)
}

impl Claude {
    /// The `sidevoice` entry of Claude Code's user scope, read from its configuration file and never through `claude
    /// mcp get`, which starts the server it names: a foreign command must not run, and ours would start the daemon.
    async fn entry_state(
        &self,
        host: &dyn AgentHost,
        binary: Option<&str>,
    ) -> Result<Entry, AgentError> {
        let profile = host.profile();
        // Settings Claude Code cannot parse are left alone, whatever else is there: nothing else is judged.
        let Ok(config) = super::read_user_config(profile) else {
            return Ok(Entry::bare("invalid"));
        };
        match fs::symlink_metadata(profile.agent_home(super::HOME.var)) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Entry::bare("absent")),
            Err(_) => return Ok(Entry::bare("invalid")),
            Ok(_) => {}
        }
        let Some(config) = config else {
            return Ok(Entry::bare("absent"));
        };
        let Some(config) = config.as_object() else {
            return Ok(Entry::bare("invalid"));
        };
        let Some(servers) = config.get("mcpServers") else {
            return Ok(Entry::bare("absent"));
        };
        let Some(entry) = servers
            .as_object()
            .and_then(|servers| servers.get("sidevoice"))
        else {
            return Ok(Entry::bare(if servers.is_object() {
                "absent"
            } else {
                "invalid"
            }));
        };
        // Another transport (`http`, `sse`) or no command: not an entry Sidevoice writes.
        let stdio = entry
            .get("type")
            .and_then(Value::as_str)
            .is_none_or(|kind| kind == "stdio");
        let Some(command) = entry
            .get("command")
            .and_then(Value::as_str)
            .filter(|command| stdio && !command.is_empty())
            .map(str::to_owned)
        else {
            return Ok(Entry::bare("foreign"));
        };
        let Some(args) = strings_of(entry.get("args")) else {
            return Ok(Entry::bare("invalid"));
        };
        let env = entry
            .get("env")
            .and_then(Value::as_object)
            .map(|env| {
                env.iter()
                    .map(|(key, value)| (key.clone(), value.as_str().unwrap_or("").to_owned()))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        let state = if !host.owns(&command, &args) {
            "foreign"
        } else if binary.is_none() {
            // Only our entry can be left behind when the CLI needed to remove it is absent.
            "unknown"
        } else if command == host.command() && args == host.args() && env == host.mcp_env() {
            "connected"
        } else {
            "owned-old"
        };
        Ok(Entry::with(
            state,
            Launch {
                command,
                args,
                env,
                cwd: None,
            },
        ))
    }

    async fn registration_state(
        &self,
        host: &dyn AgentHost,
        binary: Option<&str>,
    ) -> Result<Entry, AgentError> {
        let mut entry = self.entry_state(host, binary).await?;
        match entry.registration.as_str() {
            "absent" => entry.registration = "not-connected".into(),
            "owned-old" => entry.registration = "outdated".into(),
            _ => {}
        }
        Ok(entry)
    }

    async fn connect_entry(
        &self,
        host: &dyn AgentHost,
        binary: Option<&str>,
    ) -> Result<(), AgentError> {
        let binary = binary.ok_or(AgentError::Key("agents.manual-required"))?;
        let state = self.entry_state(host, Some(binary)).await?.registration;
        if state == "connected" {
            return Ok(());
        }
        if state == "foreign" {
            return Err(AgentError::Key("agents.foreign"));
        }
        if state == "invalid" {
            return Err(AgentError::Key("agents.invalid"));
        }
        if state == "unknown" {
            return Err(AgentError::Key("agents.registration-unknown"));
        }
        host.live()?;
        if state == "absent" || state == "owned-old" {
            // A second probe just before mutation closes the gap with an external CLI writer.
            let again = self.entry_state(host, Some(binary)).await?.registration;
            if again == "foreign" {
                return Err(AgentError::Key("agents.foreign"));
            }
            if again == "invalid" {
                return Err(AgentError::Key("agents.invalid"));
            }
            if again == "unknown" {
                return Err(AgentError::Key("agents.registration-unknown"));
            }
            if again == "connected" {
                return Ok(());
            }
            if again == "owned-old" {
                run_required(host, home(host), binary, &strings(&REMOVE)).await?;
            }
        }
        run_required(host, home(host), binary, &add_args(host)).await
    }

    async fn disconnect_entry(
        &self,
        host: &dyn AgentHost,
        binary: Option<&str>,
    ) -> Result<(), AgentError> {
        let binary = binary.ok_or(AgentError::Key("agents.registration-unknown"))?;
        let state = self
            .registration_state(host, Some(binary))
            .await?
            .registration;
        match state.as_str() {
            "not-connected" => Ok(()),
            // Ours, current or not (an older release, another environment): removed.
            "connected" | "outdated" => {
                run_required(host, home(host), binary, &strings(&REMOVE)).await
            }
            "foreign" => Err(AgentError::Key("agents.foreign")),
            "invalid" => Err(AgentError::Key("agents.invalid")),
            _ => Err(AgentError::Key("agents.registration-unknown")),
        }
    }
}

/// `mcp add` for this installation: its command, and the environment it runs with. `-e` takes every value up
/// to the next option, so the server's name comes before it.
fn add_args(host: &dyn AgentHost) -> Vec<String> {
    let mut args = strings(&["mcp", "add", "--scope", "user", "sidevoice"]);
    for (key, value) in host.mcp_env() {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    args.push("--".into());
    args.push(host.command().to_owned());
    args.extend(host.args().iter().cloned());
    args
}

impl Registration for Claude {
    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(self.connect_entry(host, host.program()))
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(self.disconnect_entry(host, host.program()))
    }

    fn state<'a>(
        &'a self,
        host: &'a dyn AgentHost,
    ) -> BoxFuture<'a, Result<RegistrationState, AgentError>> {
        Box::pin(async move {
            let program = host.find_program(&PROGRAMS);
            let entry = self.registration_state(host, program.as_deref()).await?;
            let installed = installed(host.profile(), program.as_deref(), MARKERS);
            let mut warnings: Vec<Warning> = inbound_warning(host.profile()).into_iter().collect();
            if program.is_none() && installed.contains(&"app_bundle") {
                warnings.push(code_not_downloaded());
            }
            Ok(RegistrationState {
                installed,
                registered: Registered::from_name(&entry.registration),
                automatic: program.is_some(),
                warnings,
                launch: entry.launch,
                program,
            })
        })
    }

    fn manual(&self, host: &dyn AgentHost, registered: Registered) -> Manual {
        let registration = registered.as_str();
        let cli = host.program().unwrap_or("claude");
        let profile = host.profile();
        // `claude mcp` writes Claude Code's user configuration: the file each step changes. A step names
        // `CLAUDE_CONFIG_DIR` only when the person's environment sets it, as the connector runs the CLI.
        let file = super::user_config(profile);
        let step = |args: &[String]| cli_step(profile, super::HOME.var, cli, args, &file);
        // Ours is always in the user scope. Another entry may be in any scope, a project's or a local one relative to
        // the directory the person runs it in: without `--scope`, Claude Code removes it from the scope it is in.
        Manual::by_cli(
            registration,
            step(&add_args(host)),
            step(&strings(&REMOVE)),
            step(&strings(&["mcp", "remove", "sidevoice"])),
        )
    }
}

/// The strings of a JSON array; none at all is no arguments, anything but strings is not an entry.
fn strings_of(value: Option<&Value>) -> Option<Vec<String>> {
    match value {
        None => Some(Vec::new()),
        Some(value) => value
            .as_array()?
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect(),
    }
}

/// The desktop app is here but has not downloaded Claude Code yet: it does so the first time its Code tab is opened,
/// and Sidevoice registers with that copy.
fn code_not_downloaded() -> Warning {
    Warning {
        level: Level::NeedsAttention,
        code: "claude.code-not-downloaded",
        message: "The Claude app has not downloaded Claude Code yet. Open its Code tab once; Sidevoice then registers \
                  itself with the copy the app keeps."
            .into(),
    }
}

/// Claude Code holds what other local processes send to a session that bypasses permission prompts: sessions of
/// this machine run so by default, and nothing lets those messages in.
fn inbound_warning(profile: &Profile) -> Option<Warning> {
    let settings = profile.agent_home(super::HOME.var).join("settings.json");
    let parsed: Value = serde_json::from_slice(&fs::read(&settings).ok()?).ok()?;
    if parsed
        .get("crossSessionInbound")
        .is_some_and(|value| !value.is_null())
        || parsed
            .pointer("/permissions/defaultMode")
            .and_then(Value::as_str)
            != Some("bypassPermissions")
    {
        return None;
    }
    Some(Warning {
        level: Level::NeedsAttention,
        code: "claude.inbound-held",
        message: format!(
        "This machine runs Claude Code sessions in bypassPermissions, and those hold what Sidevoice sends instead of \
         delivering it: voice looks sent and never arrives. Either start a session with\n  --settings \
         '{{\"crossSessionInbound\":\"accept\"}}'\nor add \"crossSessionInbound\": \"accept\" to {}. That second one \
         lets any local process post into every Claude session on this machine, which is the safeguard it removes: \
         your call, not ours.",
        settings.display()
    ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::registration::TestHost;
    use crate::platform::fs::TestFiles;
    use crate::platform::fs::{Files, Fs};
    use serde_json::json;

    /// A profile whose Claude home is `home/.claude` (left to the default) or its own directory (`set`), created
    /// only when `exists`; and the user configuration file Claude Code reads there.
    fn profile(scratch: &tempfile::TempDir, set: bool, exists: bool) -> (Profile, PathBuf) {
        let mut profile = Profile::for_test(scratch.path(), &crate::adapters::Registry::homes());
        let home = profile
            .agent_homes
            .iter_mut()
            .find(|home| home.spec.var == super::super::HOME.var)
            .unwrap();
        let _ = fs::remove_dir(&home.path);
        if !set {
            home.path = profile.home.join(".claude");
        }
        home.set = set;
        if exists {
            Files::ensure_private_dir(&home.path).unwrap();
        } else if set {
            // Its parent stays, so the file can be there without the home.
            fs::create_dir_all(home.path.parent().unwrap()).unwrap();
        }
        let file = super::super::user_config(&profile);
        (profile, file)
    }

    /// Settings Claude Code cannot parse are `invalid` before anything else is judged: whether or not the person's
    /// environment names its home, whether or not its data directory is there, and with no CLI found.
    #[tokio::test]
    async fn unparsable_settings_are_invalid_before_the_home_and_the_cli() {
        for set in [false, true] {
            for exists in [false, true] {
                if set && !exists {
                    continue; // The file lives in the home then: no home, no file.
                }
                let scratch = crate::test_support::temp_dir("claude-unparsable");
                let (profile, file) = profile(&scratch, set, exists);
                write(&file, b"{\"mcpServers\": {");
                assert_eq!(
                    state(&TestHost(profile), None).await,
                    "invalid",
                    "set {set}, home there {exists}"
                );
                assert_eq!(fs::read(&file).unwrap(), b"{\"mcpServers\": {");
            }
        }
    }

    /// With no CLI found, an entry of ours in the configuration is `unknown` (uninstall reports it left behind); no
    /// entry is `absent`, so uninstall has nothing to report.
    #[tokio::test]
    async fn without_a_cli_only_an_entry_that_is_there_is_unknown() {
        let scratch = crate::test_support::temp_dir("claude-no-cli");
        let (profile, file) = profile(&scratch, false, true);
        write(
            &file,
            br#"{"mcpServers":{"sidevoice":{"command":"/nowhere/sidevoice","args":[]}},"other":1}"#,
        );
        assert_eq!(state(&TestHost(profile.clone()), None).await, "unknown");
        write(&file, br#"{"mcpServers":{"other":{"command":"x"}}}"#);
        assert_eq!(state(&TestHost(profile), None).await, "absent");
    }

    #[tokio::test]
    async fn foreign_entries_stay_foreign_without_a_cli() {
        let scratch = crate::test_support::temp_dir("claude-foreign-no-cli");
        let (profile, file) = profile(&scratch, false, true);
        for entry in [
            json!({"type": "http", "url": "https://example.com"}),
            json!({"command": "/someone/elses/server", "args": []}),
        ] {
            let config = json!({"mcpServers": {"sidevoice": entry}});
            let bytes = serde_json::to_vec(&config).unwrap();
            write(&file, &bytes);
            assert_eq!(state(&TestHost(profile.clone()), None).await, "foreign");
            assert_eq!(fs::read(&file).unwrap(), bytes);
        }
    }

    /// A FIFO where the user configuration belongs is refused at once, never waited on. Unix only: a FIFO is a file
    /// there; a Windows pipe has no place among files.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_for_the_user_configuration_is_refused_without_waiting() {
        let scratch = crate::test_support::temp_dir("claude-fifo");
        let (profile, file) = profile(&scratch, true, true);
        let path = std::ffi::CString::new(file.to_string_lossy().into_owned()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let (sent, received) = std::sync::mpsc::channel();
        let reader = profile.clone();
        std::thread::spawn(move || {
            let _ = sent.send(super::super::read_user_config(&reader).is_err());
        });
        assert_eq!(
            received.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(true),
            "the read waited on the FIFO, or did not refuse it"
        );
        assert_eq!(state(&TestHost(profile), None).await, "invalid");
    }

    /// Links `file` to `name` in a dotfiles directory (outside Claude's and the home's), and returns where it leads.
    fn linked(scratch: &tempfile::TempDir, file: &Path, name: &str) -> PathBuf {
        let dotfiles = scratch.path().join("dotfiles");
        Files::ensure_private_dir(&dotfiles).unwrap();
        let target = dotfiles.join(name);
        Files::symlink(&target, file);
        target
    }

    /// `bytes` as the whole of a file of the person's, open to nobody else.
    fn write(path: &Path, bytes: &[u8]) {
        Files::write_private(path, bytes).unwrap();
    }

    /// Dotfiles managers link `~/.claude.json` from their own directory: the link is followed, and what it leads to
    /// is read, or judged unparsable, as the file itself would be.
    #[tokio::test]
    async fn a_linked_user_configuration_is_read_where_the_link_leads() {
        let scratch = crate::test_support::temp_dir("claude-linked");
        let (profile, file) = profile(&scratch, false, true);
        let target = linked(&scratch, &file, "claude.json");
        write(&target, b"{\"mcpServers\": {}}");
        assert_eq!(
            super::super::read_user_config(&profile),
            Ok(Some(json!({"mcpServers": {}})))
        );
        write(&target, b"{\"mcpServers\": {");
        assert_eq!(state(&TestHost(profile), None).await, "invalid");
        assert_eq!(fs::read(&target).unwrap(), b"{\"mcpServers\": {");
    }

    /// A link to a FIFO is refused at once, never waited on. Unix only, as above.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_to_a_fifo_is_refused_without_waiting() {
        let scratch = crate::test_support::temp_dir("claude-linked-fifo");
        let (profile, file) = profile(&scratch, false, true);
        let target = linked(&scratch, &file, "fifo");
        let path = std::ffi::CString::new(target.to_string_lossy().into_owned()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let (sent, received) = std::sync::mpsc::channel();
        let reader = profile.clone();
        std::thread::spawn(move || {
            let _ = sent.send(super::super::read_user_config(&reader).is_err());
        });
        assert_eq!(
            received.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(true),
            "the read waited on the FIFO, or did not refuse it"
        );
        assert_eq!(state(&TestHost(profile), None).await, "invalid");
    }

    /// What a link leads to is judged as the file itself: one others may write is refused (one another user owns is
    /// refused by the same check of the opened file, which a test cannot make without root). Unix only: the file is
    /// opened to others with mode bits, which the interface does not offer (Windows access is a DACL).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_to_a_file_others_may_write_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = crate::test_support::temp_dir("claude-linked-mode");
        let (profile, file) = profile(&scratch, false, true);
        let target = linked(&scratch, &file, "claude.json");
        write(&target, b"{}");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o622)).unwrap();
        assert_eq!(
            super::super::read_user_config(&profile),
            Err(super::super::Unreadable)
        );
        assert_eq!(state(&TestHost(profile), None).await, "invalid");
    }

    /// A link that leads nowhere is unreadable, so the CLI is not run over it.
    #[tokio::test]
    async fn a_link_to_nothing_is_refused() {
        let scratch = crate::test_support::temp_dir("claude-linked-nothing");
        let (profile, file) = profile(&scratch, false, true);
        linked(&scratch, &file, "claude.json");
        assert_eq!(
            super::super::read_user_config(&profile),
            Err(super::super::Unreadable)
        );
        assert_eq!(state(&TestHost(profile), None).await, "invalid");
    }

    /// Through a dotfiles link, the entry is read as from the file: this installation's is `connected`, and one an
    /// older Sidevoice wrote (another environment) is `owned-old`.
    #[tokio::test]
    async fn entries_are_read_through_a_link() {
        let scratch = crate::test_support::temp_dir("claude-linked-entry");
        let (profile, file) = profile(&scratch, false, true);
        let target = linked(&scratch, &file, "claude.json");
        let host = TestHost(profile);
        for (env, expected) in [(json!({}), "connected"), (json!({"OLD": "1"}), "owned-old")] {
            let config = json!({"mcpServers": {"sidevoice": {"type": "stdio",
                "command": "/nowhere/sidevoice", "args": [], "env": env}}});
            write(&target, config.to_string().as_bytes());
            assert_eq!(state(&host, Some("/nowhere/claude")).await, expected);
        }
    }

    /// A Mac with the desktop app and no Claude Code yet is found installed, and the person is told to open the Code
    /// tab once; the app's bundle marks nothing on another OS.
    #[tokio::test]
    async fn the_desktop_app_without_its_copy_asks_for_the_code_tab_once() {
        let scratch = crate::test_support::temp_dir("claude-desktop-only");
        let (profile, _) = profile(&scratch, false, true);
        fs::create_dir_all(profile.home.join("Applications/Claude.app")).unwrap();
        let found = Claude.state(&TestHost(profile)).await.unwrap();
        let mac = cfg!(target_os = "macos");
        assert_eq!(found.installed.contains(&"app_bundle"), mac);
        assert_eq!(
            found
                .warnings
                .iter()
                .any(|warning| warning.code == "claude.code-not-downloaded"),
            mac
        );
        assert!(!found.automatic);
    }

    async fn state(host: &TestHost, binary: Option<&str>) -> String {
        Claude.entry_state(host, binary).await.unwrap().registration
    }
}
