//! `tracing` setup shared by the CLI binary and the Tauri desktop app.
//!
//! Logs go to the console and, when `[log].file` is enabled, to daily-rolling
//! files under `[log].dir`. Old files are pruned at startup so the directory
//! does not grow without bound.

use std::path::Path;

use anyhow::Context;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use crate::config::LogConfig;

/// Initialise tracing from `[log]`: an `EnvFilter` (`RUST_LOG` overrides
/// `log.level`) feeding a console layer and, when enabled, a file layer.
///
/// Keep the returned guard alive for the whole run: dropping it flushes and
/// stops the file writer.
#[must_use = "dropping the guard stops the log writer"]
pub fn init(log: &LogConfig) -> anyhow::Result<LogGuard> {
    let filter = match std::env::var("RUST_LOG") {
        Ok(_) => EnvFilter::try_from_default_env().context("invalid RUST_LOG")?,
        Err(_) => EnvFilter::try_new(&log.level)
            .with_context(|| format!("invalid log filter `{}`", log.level))?,
    };

    let console = fmt::layer().with_target(false);

    let guard = if log.file {
        std::fs::create_dir_all(&log.dir)
            .with_context(|| format!("create log dir {}", log.dir.display()))?;
        match prune(&log.dir, &log.file_prefix, log.max_files) {
            Ok(0) => {}
            Ok(removed) => {
                eprintln!(
                    "pruned {removed} old log file(s) from {}",
                    log.dir.display()
                )
            }
            Err(err) => eprintln!("could not prune old logs: {err}"),
        }
        let appender = tracing_appender::rolling::daily(&log.dir, &log.file_prefix);
        let (writer, worker_guard) = tracing_appender::non_blocking(appender);
        tracing_subscriber::registry()
            .with(filter)
            .with(console)
            .with(
                fmt::layer()
                    .with_target(false)
                    .with_ansi(false)
                    .with_writer(writer),
            )
            .init();
        Some(worker_guard)
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(console)
            .init();
        None
    };
    Ok(LogGuard(guard))
}

/// Keeps the non-blocking file writer alive for as long as the app runs.
#[derive(Debug, Default)]
pub struct LogGuard(Option<WorkerGuard>);

impl LogGuard {
    /// No file layer was configured.
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }
}

/// Delete the oldest `<prefix>` / `<prefix>.*` files beyond `max_files`.
///
/// Daily-rolling files carry a sortable date suffix, so the newest
/// `max_files` names are kept; `max_files == 0` keeps everything. Returns the
/// number of files removed.
pub fn prune(dir: &Path, prefix: &str, max_files: usize) -> std::io::Result<usize> {
    if max_files == 0 {
        return Ok(0);
    }
    let mut files: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == prefix || name.starts_with(&format!("{prefix}.")))
        })
        .collect();
    if files.len() <= max_files {
        return Ok(0);
    }
    // Newest first: the date suffix sorts lexicographically.
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    let mut removed = 0;
    for path in files.into_iter().skip(max_files) {
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(err) => eprintln!("could not remove {}: {err}", path.display()),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "bicycle-logs-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn prune_keeps_the_newest_files() {
        let dir = temp_dir("prune");
        for day in ["2026-12-01", "2026-12-02", "2026-12-03", "2026-12-04"] {
            std::fs::write(dir.join(format!("router.{day}")), day).unwrap();
        }
        // Unrelated files are never touched.
        std::fs::write(dir.join("notes.txt"), "keep").unwrap();

        assert_eq!(prune(&dir, "router", 2).unwrap(), 2);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["notes.txt", "router.2026-12-03", "router.2026-12-04"]
        );

        // Nothing to do when the count fits, and 0 keeps everything.
        assert_eq!(prune(&dir, "router", 2).unwrap(), 0);
        assert_eq!(prune(&dir, "router", 0).unwrap(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
