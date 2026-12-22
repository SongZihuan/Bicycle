//! Unit tests extracted from `src/` module `api::control::logs`.
//! Source module: `api::control::logs`

use bicycle_router::api::control::logs::newest_log_file;
use bicycle_router::api::control::logs::read_log_tail;
use std::path::PathBuf;

fn log_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-desktop-logs-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn newest_log_file_picks_the_latest_rolling_file() {
    let dir = log_dir("newest");
    for name in [
        "router.2026-12-18",
        "router.2026-12-20",
        "router.2026-12-19",
        "notes.txt",
    ] {
        std::fs::write(dir.join(name), "x").unwrap();
    }
    let newest = newest_log_file(&dir, "router").unwrap();
    assert_eq!(newest.file_name().unwrap(), "router.2026-12-20");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn log_tail_parses_filters_and_limits() {
    let dir = log_dir("tail");
    let file = dir.join("router.2026-12-20");
    std::fs::write(
        &file,
        "2026-12-20T04:50:32.000000Z  INFO router started\n\
             2026-12-20T04:50:33.000000Z DEBUG hidden detail\n\
             2026-12-20T04:50:34.000000Z  WARN disk almost full\n\
             2026-12-20T04:50:35.000000Z ERROR worker failed\n",
    )
    .unwrap();

    let (lines, truncated) = read_log_tail(&file, 10, None).unwrap();
    assert_eq!(lines.len(), 4);
    assert!(!truncated);
    assert_eq!(lines[0].level, "INFO");
    assert_eq!(lines[0].message, "router started");

    // Minimum level: warn keeps warn and error.
    let (warn, _) = read_log_tail(&file, 10, Some("warn")).unwrap();
    assert_eq!(
        warn.iter()
            .map(|line| line.level.as_str())
            .collect::<Vec<_>>(),
        ["WARN", "ERROR"]
    );

    // Limits keep the newest lines and report the truncation.
    let (newest, truncated) = read_log_tail(&file, 2, None).unwrap();
    assert!(truncated);
    assert_eq!(newest.len(), 2);
    assert_eq!(newest[1].level, "ERROR");
    std::fs::remove_dir_all(dir).unwrap();
}
