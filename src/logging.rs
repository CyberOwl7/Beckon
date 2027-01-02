//! Rolling file logs in `%LOCALAPPDATA%\Beckon\logs`.

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::LevelFilter;

/// Starts logging to `<prefix>.<date>.log`. Keep the returned guard alive
/// for the life of the process so buffered lines are flushed on exit.
pub fn init(prefix: &str) -> Option<WorkerGuard> {
    let dir = crate::paths::log_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(prefix)
        .filename_suffix("log")
        .max_log_files(7)
        .build(&dir)
        .ok()?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    // A level: "debug", for example.
    let level = std::env::var("BECKON_LOG")
        .ok()
        .and_then(|l| l.parse().ok())
        .unwrap_or(LevelFilter::INFO);
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(writer)
        .with_target(false)
        .init();
    tracing::info!(
        version = crate::report::BUILD,
        pid = std::process::id(),
        "{prefix} started"
    );
    Some(guard)
}
