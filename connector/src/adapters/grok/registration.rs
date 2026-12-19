//! Sidevoice's entry in Grok Build 2.0.
//!
//! Grok 2.0 reads `~/.cursor/mcp.json` in both forms (the CLI, which also has its own `config.toml`, and the Agents
//! Window, which has no other file), so Sidevoice's entry is that file's, the one Cursor's registration writes: an
//! entry in `config.toml` as well would start the server twice in the CLI. The file is edited directly: no CLI is
//! needed to register.

use super::Grok;
use crate::adapters::cursor::{self, Cursor};
use crate::adapters::markers::Root;
use crate::adapters::markers::{Marker, Roots};
use crate::adapters::registration::{
    installed, AgentError, AgentHost, Entry, Manual, Programs, Registered, Registration,
    RegistrationState,
};
use crate::platform::target;
use futures_util::future::BoxFuture;
use std::path::PathBuf;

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

/// Where only an installed Grok Build app is (its Windows install directory is not measured yet).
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
    Marker {
        os: "linux",
        kind: "install_dir",
        root: Root::Absolute,
        path: "/usr/bin/grok-build",
    },
];

impl Registration for Grok {
    fn state<'a>(
        &'a self,
        host: &'a dyn AgentHost,
    ) -> BoxFuture<'a, Result<RegistrationState, AgentError>> {
        Box::pin(async move {
            let entry = cursor::registration_state(host).unwrap_or_else(|_| Entry::bare("invalid"));
            let program = host.find_program(&PROGRAMS);
            Ok(RegistrationState {
                installed: installed(host.profile(), program.as_deref(), MARKERS),
                registered: Registered::from_name(&entry.registration),
                automatic: true,
                warnings: Vec::new(),
                launch: entry.launch,
                program,
            })
        })
    }

    fn connect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Cursor.connect(host)
    }

    fn disconnect<'a>(&'a self, host: &'a dyn AgentHost) -> BoxFuture<'a, Result<(), AgentError>> {
        Cursor.disconnect(host)
    }

    fn manual(&self, host: &dyn AgentHost, registered: Registered) -> Manual {
        Cursor.manual(host, registered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grok_is_found_by_its_own_program_never_the_shared_agent_alias() {
        assert_eq!(PROGRAMS.names, ["grok"]);
        assert!(MARKERS.iter().all(|marker| marker.path.contains("rok")));
    }
}
