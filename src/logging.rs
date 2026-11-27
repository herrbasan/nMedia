//! Logging — a thin wrapper over the shared `nlogger` crate.
//!
//! The ecosystem convention (`documentation/The Project/infra_nlogger.md`) is
//! implemented once, in `nlogger`: `logs/main-0.log` JSONL rolling at 10 MB into
//! `main-1..9`, `logs/<prefix>-<id>.log` human lines for this process run, every
//! line carrying `ts`/`level`/`type`/`msg`/`meta`/`session`, and a stdout echo so
//! nPM's log capture sees the same lines. This module owns only two things:
//!
//! - the process-global handle (`OnceLock`), so a call site never threads a
//!   logger through a processor signature;
//! - the call-site vocabulary (`info`, `warn`, `error`, `debug` plus `_meta`
//!   variants), so the *subsystem* — what nPM shows as `type` — is named at the
//!   call site instead of being derived from a module path.
//!
//! Metadata is passed explicitly rather than interpolated into the message: the
//! JSONL line keeps structured `meta` that a log viewer can filter on, which is
//! the whole point of the convention.

use std::path::Path;
use std::sync::OnceLock;

pub use nlogger::{Level, Meta};

static LOGGER: OnceLock<nlogger::Logger> = OnceLock::new();

/// Install the process logger. Called once, before anything else logs.
///
/// `with_env_overrides()` is applied last so `LOG_LEVEL` / `LOG_RETENTION_DAYS`
/// in the environment win over `config.json`, which is how the rest of the stack
/// behaves. A malformed value is a boundary condition, not an invariant: it is
/// reported and the config-file value stands.
pub fn init(prefix: &str, dir: &Path, level: Level, retention_days: u64) -> anyhow::Result<()> {
    let build = || {
        nlogger::Config::new(prefix, dir)
            .with_level(level)
            .with_retention_days(retention_days)
            .with_stdout_echo(true)
    };
    let config = match build().with_env_overrides() {
        Ok(config) => config,
        Err(error) => {
            // Nothing is initialised yet, so stderr is the only channel.
            eprintln!("nmedia: ignoring environment log override: {error}");
            build()
        }
    };
    let logger = nlogger::Logger::new(config)?;
    let session = logger.session_id().to_string();
    let dir = logger.logs_dir().display().to_string();
    LOGGER
        .set(logger)
        .map_err(|_| anyhow::anyhow!("logging was initialised twice"))?;
    info_meta(
        "nmedia",
        "logging started",
        Meta::new().field("session", session).field("dir", dir),
    );
    Ok(())
}

/// The global logger. A log call before `init` is a startup-order bug, and a
/// panic is the only outcome that cannot be missed.
pub fn logger() -> &'static nlogger::Logger {
    LOGGER
        .get()
        .expect("logging::init must run before the first log call")
}

/// Every level `nlogger` has, so a call site never improvises: the bare forms
/// for a plain message, the `_meta` forms when the line carries structured
/// fields. Levels without a caller today are kept deliberately — a logging
/// façade that only exposes the levels currently in use invites the next call
/// site to interpolate metadata into the message instead.
#[allow(dead_code)]
pub fn debug(subsystem: &str, msg: &str) {
    logger().debug(subsystem, msg);
}

#[allow(dead_code)]
pub fn info(subsystem: &str, msg: &str) {
    logger().info(subsystem, msg);
}

pub fn warn(subsystem: &str, msg: &str) {
    logger().warn(subsystem, msg);
}

#[allow(dead_code)]
pub fn error(subsystem: &str, msg: &str) {
    logger().error(subsystem, msg);
}

pub fn debug_meta(subsystem: &str, msg: &str, meta: Meta) {
    logger().debug_meta(subsystem, msg, meta);
}

pub fn info_meta(subsystem: &str, msg: &str, meta: Meta) {
    logger().info_meta(subsystem, msg, meta);
}

pub fn warn_meta(subsystem: &str, msg: &str, meta: Meta) {
    logger().warn_meta(subsystem, msg, meta);
}

pub fn error_meta(subsystem: &str, msg: &str, meta: Meta) {
    logger().error_meta(subsystem, msg, meta);
}
