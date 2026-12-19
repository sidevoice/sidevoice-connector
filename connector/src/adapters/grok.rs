mod daemon;
mod harness;
mod registration;

pub(crate) use harness::served_by_daemon;
pub use harness::Sessions;

/// Grok Build 2.0, the CLI and the Agents Window, as Sidevoice is installed in it (its
/// [`Registration`](super::registration::Registration)).
pub struct Grok;

/// Grok's home (`active_sessions.json`, the CLI daemons' sockets).
pub const HOME: crate::profile::AgentHome = crate::profile::AgentHome {
    var: "GROK_HOME",
    default: crate::profile::HomeDefault::Home(".grok"),
    always_passed: false,
    config: false,
    check_parent: false,
};
