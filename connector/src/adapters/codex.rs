mod binary;
mod cache;
mod harness;
mod registration;
#[cfg(test)]
pub(crate) use registration::PROGRAMS;
mod rollout;
pub(crate) mod steer;

pub use harness::Threads;

/// Codex, as Sidevoice is installed in it (its [`Registration`](super::registration::Registration)).
pub struct Codex;

/// Codex's home (`config.toml`, sessions).
pub const HOME: crate::profile::AgentHome = crate::profile::AgentHome {
    var: "CODEX_HOME",
    default: crate::profile::HomeDefault::Home(".codex"),
    always_passed: true,
    config: true,
    check_parent: false,
};

/// Codex, the CLI and the desktop app, as the adapters' module root lists it.
pub const ADAPTER: super::Adapter = super::Adapter {
    id: "codex",
    display_name: "Codex",
    // OpenAI publishes no Codex icon for third parties, so Codex wears the OpenAI Blossom: https://openai.com/brand/
    // (`OAI_OpenAI-Blossom_Black.svg`), path data unchanged, in `currentColor` (black or white only, as the rules ask).
    // Its viewBox is cut to the mark: the kit keeps its clear space inside the drawing, which the app gives around it.
    // Rules: use as provided, only where it relates to OpenAI, never more prominent than Sidevoice's own branding, no
    // implied endorsement. Trademark: OpenAI. Used to identify the integration; not an endorsement.
    logo: Some(include_str!("codex/logo.svg")),
    is_client: |client| super::client_name(client).contains("codex"),
    homes: &[HOME],
    programs: &registration::PROGRAMS,
    private_id_prefixes: &[],
    build: |profile| std::sync::Arc::new(Threads::new(profile.clone())),
};

use super::envelope;
use super::harness::{Limit, Sent};
use crate::log_safe::IdHash;
use crate::platform::process::{ChildProcess, Processes};
use crate::profile::Profile;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// Codex's model catalogue in its home: the models the account can use, each with its default reasoning level.
const MODEL_CATALOGUE: &str = "models_cache.json";

/// The engine a rollout's turn context or session header records: its model and reasoning effort. A turn context
/// records the effort chosen for the session (`model_reasoning_effort`, a profile, `-c`, the app's picker), and none
/// when nothing chose one: Codex then runs the model at its default level, [`default_effort`].
pub fn rollout_engine(item: &Value) -> Option<Value> {
    if !matches!(
        item.get("type").and_then(Value::as_str),
        Some("turn_context" | "session_meta")
    ) {
        return None;
    }
    let text = |pointer| {
        item.pointer(pointer)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let model = text("/payload/model")?;
    Some(json!({"model":model,"effort":text("/payload/effort"),"thinking":Value::Null}))
}

/// The reasoning effort Codex runs `model` at when nothing chose one: the model's `default_reasoning_level` in
/// Codex's own model catalogue, in its `home`. Codex sends that level with every request whose turn names no effort.
/// None when the catalogue is missing or unreadable, or does not give the model a level.
pub fn default_effort(home: &Path, model: &str) -> Option<String> {
    let catalogue = fs::read(home.join(MODEL_CATALOGUE)).ok()?;
    catalogue_default_effort(&serde_json::from_slice(&catalogue).ok()?, model)
}

fn catalogue_default_effort(catalogue: &Value, model: &str) -> Option<String> {
    catalogue
        .get("models")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("slug").and_then(Value::as_str) == Some(model))?
        .get("default_reasoning_level")?
        .as_str()
        .filter(|level| !level.is_empty())
        .map(str::to_owned)
}

/// Delivers `event` to the thread: into the running turn when the installed Codex can be steered from outside
/// (`steer`), else — and on any steer error — queued behind it with `codex queue`. Both carry the same envelope, so a
/// message that arrives twice is the same message (same `message_id`).
pub async fn send(thread: &str, event: &Value, profile: &Profile) -> Sent {
    match deliver_with_cache(thread, event, profile, &cache::CACHE).await {
        Ok(()) => Sent::Accepted,
        Err(error) => Sent::Refused(Limit::Failed(error.to_string())),
    }
}

async fn deliver_with_cache(
    thread: &str,
    event: &Value,
    profile: &Profile,
    cache: &cache::Cache,
) -> Result<()> {
    let envelope = envelope(event)?;
    let codex = crate::agents::agent_command(profile, &registration::PROGRAMS);
    let program = codex
        .program
        .context("Codex not on the captured login PATH")?;
    let key = cache::Key::read(Path::new(&program), profile);
    let command = || {
        let mut command = tokio::process::Command::new(&program);
        if let Some(path) = &codex.path {
            command.env("PATH", path);
        }
        command.env(HOME.var, profile.agent_home(HOME.var));
        command
    };
    let message_id = event
        .get("message_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match try_steer(
        command(),
        cache,
        &key,
        profile,
        thread,
        message_id,
        &envelope,
    )
    .await
    {
        Ok(_) => {
            tracing::info!(route = "steered", conversation = %IdHash(thread), "the message was steered into the running Codex turn");
            return Ok(());
        }
        Err(error) => {
            cache.steer_failed(&key, &error);
            log_steer_fallback(thread, &error);
        }
    }
    let mut queue = command();
    queue
        .args(["queue", "--thread", thread, "--message"])
        .arg(envelope);
    match queue_call(queue).await {
        Ok(()) => {
            tracing::info!(route = "queued", conversation = %IdHash(thread), "the message was queued for the next Codex turn");
            Ok(())
        }
        Err(failure) => {
            // The version says which Codex refused (an old one on PATH, the app's own); cached when already known.
            let installed = cache.version(&key, command()).await.ok();
            log_queue_failure(thread, &failure, installed);
            cache.invalidate(&key);
            Err(failure.into())
        }
    }
}

/// Why `codex queue` did not queue the message, as fixed words. Its stderr is free text from a child process (and may
/// echo the message), so it is never kept: it is only matched against the refusals Codex's own source prints.
#[derive(Debug)]
pub(crate) enum QueueFailure {
    /// The program could not be started.
    Start(std::io::Error),
    /// It did not finish within its limit.
    Timeout,
    /// It ended unsuccessfully: its exit code (none when a signal ended it) and what it said, recognised.
    Exited {
        code: Option<i32>,
        refusal: QueueRefusal,
    },
}

/// A refusal `codex queue` printed, recognised by the words openai/codex's source uses for it
/// (`codex-rs/tui/src/session_queue_commands.rs`, `codex-rs/app-server/src/request_processors/thread_queue_processor.rs`,
/// and clap's own words for a command or flag this Codex does not have).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueRefusal {
    /// This Codex has no `queue` command: it is older than the command (openai/codex#39092).
    CliWithoutQueue,
    /// The thread is not among this Codex home's sessions.
    ThreadNotFound,
    ThreadArchived,
    ThreadEphemeral,
    /// A spawned sub-agent's thread, which takes no direct input.
    SubAgentThread,
    /// A running daemon refused an embedded server, or the server reached has no `thread/queue/add`.
    ServerConflict,
    /// The server has no queue store.
    QueueUnavailable,
    /// Codex could not read its configuration.
    Config,
    /// Codex is not signed in.
    NotLoggedIn,
    /// None of the above: something this connector does not know.
    Unrecognised,
}

impl QueueRefusal {
    fn classify(stderr: &str) -> Self {
        let said = stderr.to_ascii_lowercase();
        let has = |words: &str| said.contains(words);
        if has("unrecognized subcommand 'queue'")
            || has("unexpected argument '--thread'")
            || has("unexpected argument '--message'")
        {
            Self::CliWithoutQueue
        } else if has("thread not found") {
            Self::ThreadNotFound
        } else if has("is archived") {
            Self::ThreadArchived
        } else if has("ephemeral thread") {
            Self::ThreadEphemeral
        } else if has("sub-agent") {
            Self::SubAgentThread
        } else if has("app-server daemon is running") || has("does not support thread/queue/add") {
            Self::ServerConflict
        } else if has("user message queue is unavailable") {
            Self::QueueUnavailable
        } else if has("config.toml") || has("-c overrides") {
            Self::Config
        } else if has("not logged in") || has("codex login") {
            Self::NotLoggedIn
        } else {
            Self::Unrecognised
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::CliWithoutQueue => "cli-without-queue",
            Self::ThreadNotFound => "thread-not-found",
            Self::ThreadArchived => "thread-archived",
            Self::ThreadEphemeral => "thread-ephemeral",
            Self::SubAgentThread => "sub-agent-thread",
            Self::ServerConflict => "server-conflict",
            Self::QueueUnavailable => "queue-unavailable",
            Self::Config => "config-unreadable",
            Self::NotLoggedIn => "not-logged-in",
            Self::Unrecognised => "unrecognised",
        }
    }
}

impl QueueFailure {
    /// The fixed word the log gives this failure.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Start(_) => "start-failed",
            Self::Timeout => "timeout",
            Self::Exited { refusal, .. } => refusal.code(),
        }
    }
}

impl std::fmt::Display for QueueFailure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start(error) => write!(
                out,
                "Codex queue failed: could not start Codex command: {error}"
            ),
            Self::Timeout => out.write_str("Codex queue failed: reason=timeout"),
            Self::Exited { code, refusal } => {
                match code {
                    Some(code) => write!(out, "Codex queue failed (exit code {code})")?,
                    None => out.write_str("Codex queue failed (ended by a signal)")?,
                }
                write!(out, ": reason={}", refusal.code())
            }
        }
    }
}

impl std::error::Error for QueueFailure {}

/// Runs `codex queue`; never keeps its arguments (they hold the message) nor its output.
async fn queue_call(command: tokio::process::Command) -> Result<(), QueueFailure> {
    let ran = run(command, false, Duration::from_secs(30))
        .await
        .map_err(|error| match error.downcast::<std::io::Error>() {
            Ok(error) => QueueFailure::Start(error),
            Err(_) => QueueFailure::Timeout,
        })?;
    if !ran.status.success() {
        return Err(QueueFailure::Exited {
            code: ran.status.code(),
            refusal: QueueRefusal::classify(&String::from_utf8_lossy(&ran.stderr)),
        });
    }
    Ok(())
}

/// The failed queue's line: fixed words, the exit code, the OS error kind and number, and the Codex version only.
fn log_queue_failure(thread: &str, failure: &QueueFailure, installed: Option<(u64, u64, u64)>) {
    let (exit, kind, os_error) = match failure {
        QueueFailure::Exited { code, .. } => (*code, None, None),
        QueueFailure::Start(error) => (None, Some(error.kind()), error.raw_os_error()),
        QueueFailure::Timeout => (None, None, None),
    };
    tracing::warn!(
        route = "queue_failed",
        conversation = %IdHash(thread),
        reason = failure.code(),
        process.exit.code = exit,
        kind = kind.map(|kind| format!("{kind:?}")),
        os_error = os_error,
        codex.version = installed.map(|(major, minor, patch)| format!("{major}.{minor}.{patch}")),
        "the message could not be queued for Codex; the delivery fails"
    );
}

/// Only typed, allowlisted diagnostics reach the log; arbitrary error chains may contain voice input.
fn log_steer_fallback(thread: &str, error: &anyhow::Error) {
    let failure = error.downcast_ref::<steer::Failure>();
    tracing::info!(
        route = "queue_fallback",
        conversation = %IdHash(thread),
        reason = failure.map_or("steer-unavailable", steer::Failure::code),
        rpc.method = failure.and_then(steer::Failure::method),
        rpc.response.status_code = failure.and_then(steer::Failure::rpc_code).map(|code| code.to_string()),
        "steering the Codex turn was not possible; the message is queued for the next turn instead"
    );
}

/// What a finished Codex CLI call left: its exit status, its stdout when captured, and its stderr (only ever matched
/// against fixed words, never logged or passed on).
struct Ran {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs `command` (a Codex CLI call) to its end within `limit`, giving its exit status, its stderr and, when
/// `capture`, its output. Started through [`Processes::spawn_tree`], so that on Windows it has no console window of
/// its own (the daemon has none, and a console program started without one opens a visible window); the program is
/// stopped when this is dropped or `limit` passes. A start failure keeps its `io::Error` (for its kind).
async fn run(mut command: tokio::process::Command, capture: bool, limit: Duration) -> Result<Ran> {
    command
        .stdin(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped());
    let mut child = Processes::spawn_tree(command)
        .await
        .map_err(|error| anyhow::Error::new(error).context("could not start Codex command"))?;
    let mut stdout = child.stdout();
    let mut stderr = child.stderr();
    let finished = tokio::time::timeout(limit, async {
        let read_out = async {
            let mut output = Vec::new();
            if let Some(stdout) = stdout.as_mut() {
                stdout.read_to_end(&mut output).await?;
            }
            std::io::Result::Ok(output)
        };
        let read_err = async {
            let mut output = Vec::new();
            if let Some(stderr) = stderr.as_mut() {
                stderr.read_to_end(&mut output).await?;
            }
            std::io::Result::Ok(output)
        };
        let (status, stdout, stderr) = tokio::join!(child.wait(), read_out, read_err);
        Ok::<_, std::io::Error>(Ran {
            status: status?,
            stdout: stdout?,
            stderr: stderr?,
        })
    })
    .await;
    match finished {
        Ok(done) => Ok(done?),
        Err(_) => {
            child.kill_tree().await;
            bail!(steer::Failure::Timeout)
        }
    }
}

/// Steers the thread's running turn: only when the Codex daemon's socket is there and the installed Codex is at
/// least [`steer::MIN_VERSION`]. Any error means: queue instead.
async fn try_steer(
    version: tokio::process::Command,
    cache: &cache::Cache,
    key: &Option<cache::Key>,
    profile: &Profile,
    thread: &str,
    message_id: &str,
    text: &str,
) -> Result<String> {
    let socket = steer::socket_path(profile.agent_home(HOME.var));
    if !socket.exists() {
        bail!(steer::Failure::NoSocket(socket));
    }
    let installed = cache.version(key, version).await?;
    if !steer::supports_steer(Some(installed)) {
        bail!(steer::Failure::VersionTooOld);
    }
    steer::steer(&socket, thread, message_id, text).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_log_does_not_format_unclassified_error_chains() {
        let error = anyhow::anyhow!("private voice input echoed")
            .context("transport returned private voice input echoed");
        let log = crate::test_support::capture();
        log_steer_fallback("thread-codex-fallback", &error);
        let own = IdHash("thread-codex-fallback").to_string();
        let line = log
            .text()
            .lines()
            .filter(|line| line.contains(&own))
            .collect::<String>();
        assert!(line.contains("reason=\"steer-unavailable\""), "{line}");
        assert!(line.contains(&own), "{line}");
        assert!(!line.contains("private voice input echoed"), "{line}");
        assert!(!line.contains("thread-codex-fallback"), "{line}");
    }

    #[test]
    fn rollout_engine_reads_model_and_effort() {
        let item = json!({"type":"turn_context","payload":{"model":"gpt-6-luna","effort":"xhigh"}});
        assert_eq!(
            rollout_engine(&item),
            Some(json!({"model":"gpt-6-luna","effort":"xhigh","thinking":null}))
        );
    }

    #[test]
    fn rollout_engine_leaves_an_unknown_effort_null() {
        let item = json!({"type":"session_meta","payload":{"model":"gpt-6-luna"}});
        assert_eq!(
            rollout_engine(&item),
            Some(json!({"model":"gpt-6-luna","effort":null,"thinking":null}))
        );
    }

    #[test]
    fn rollout_engine_needs_a_model_and_a_context_item() {
        let effort_only = json!({"type":"turn_context","payload":{"effort":"high"}});
        assert_eq!(rollout_engine(&effort_only), None);
        let event = json!({"type":"event_msg","payload":{"model":"gpt-6-luna"}});
        assert_eq!(rollout_engine(&event), None);
    }

    /// A catalogue as Codex 0.157 caches it, trimmed to what is read, plus fields it does not know.
    fn catalogue() -> Value {
        json!({"client_version":"0.157.0","etag":"e","future":{"nested":1},"models":[
            {"slug":"gpt-6-astra","default_reasoning_level":"medium","supported_reasoning_levels":[{"effort":"low"}]},
            {"slug":"gpt-6-luna","default_reasoning_level":"high","priority":3,"future":true},
            {"slug":"gpt-plain","default_reasoning_level":null},
            {"slug":"gpt-blank","default_reasoning_level":""}]})
    }

    #[test]
    fn the_default_effort_is_the_models_level_in_the_catalogue() {
        assert_eq!(
            catalogue_default_effort(&catalogue(), "gpt-6-luna"),
            Some("high".to_owned())
        );
        assert_eq!(
            catalogue_default_effort(&catalogue(), "gpt-6-astra"),
            Some("medium".to_owned())
        );
    }

    #[test]
    fn a_model_the_catalogue_gives_no_level_has_no_default_effort() {
        for model in ["gpt-unknown", "gpt-plain", "gpt-blank"] {
            assert_eq!(
                catalogue_default_effort(&catalogue(), model),
                None,
                "{model}"
            );
        }
        assert_eq!(
            catalogue_default_effort(&json!({"models":{}}), "gpt-6-luna"),
            None
        );
        assert_eq!(catalogue_default_effort(&json!([]), "gpt-6-luna"), None);
    }

    #[test]
    fn the_default_effort_is_read_from_the_catalogue_in_codex_home() {
        let home =
            std::env::temp_dir().join(format!("sv-codex-catalogue-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        assert_eq!(default_effort(&home, "gpt-6-luna"), None, "no catalogue");
        fs::write(home.join(MODEL_CATALOGUE), "{not json").unwrap();
        assert_eq!(
            default_effort(&home, "gpt-6-luna"),
            None,
            "unreadable catalogue"
        );
        fs::write(home.join(MODEL_CATALOGUE), catalogue().to_string()).unwrap();
        assert_eq!(default_effort(&home, "gpt-6-luna"), Some("high".to_owned()));
        fs::remove_dir_all(&home).unwrap();
    }

    #[tokio::test]
    async fn a_codex_call_gives_its_status_and_output_and_is_stopped_at_its_limit() {
        use crate::platform::stand_in::{StandIn, StandIns as _};
        use crate::platform::target;
        let dir = crate::test_support::temp_dir("codex-run");
        let program = dir.path().join(target::exe_name("codex"));
        StandIn::make(
            &program,
            r#"{"play":"script","print":"codex-cli 0.157.0\n","exit":3}"#,
        );
        let ran = run(
            tokio::process::Command::new(&program),
            true,
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert_eq!(ran.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&ran.stdout), "codex-cli 0.157.0\n");
        let nothing = run(
            tokio::process::Command::new(&program),
            false,
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert!(nothing.stdout.is_empty());
        let late = run(tokio::process::Command::new(&program), true, Duration::ZERO).await;
        assert!(late.is_err(), "no time to answer");
    }
    #[tokio::test]
    async fn cancelling_a_codex_delivery_stops_its_child() {
        use crate::platform::target;
        use crate::test_support::stand_in::Script;
        let dir = crate::test_support::temp_dir("codex-cancel");
        let program = dir.path().join(target::exe_name("delivery"));
        let pid_file = dir.path().join("pid");
        let descendant = dir.path().join(target::exe_name("descendant"));
        let descendant_pid = dir.path().join("descendant-pid");
        Script {
            pid: Some(descendant_pid.clone()),
            sleep_ms: 60_000,
            ..Script::default()
        }
        .make(&descendant);
        Script {
            pid: Some(pid_file.clone()),
            spawn: Some(descendant),
            sleep_ms: 60_000,
            ..Script::default()
        }
        .make(&program);
        let task = tokio::spawn(async move {
            run(
                tokio::process::Command::new(program),
                true,
                Duration::from_secs(120),
            )
            .await
        });
        crate::test_support::assert_cancellation_stops_children(
            task,
            &[pid_file.as_path(), descendant_pid.as_path()],
        )
        .await;
    }

    #[tokio::test]
    async fn a_queue_setup_failure_keeps_the_operation_and_os_error() {
        let dir = crate::test_support::temp_dir("codex-missing");
        let program = dir.path().join("missing-codex");
        let os_error = std::process::Command::new(&program).spawn().unwrap_err();
        let error = queue_call(tokio::process::Command::new(&program))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Codex queue failed: could not start Codex command"),
            "{error}"
        );
        assert!(error.contains(&os_error.to_string()), "{error}");
    }
}
