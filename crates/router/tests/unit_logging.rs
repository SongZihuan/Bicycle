
use bicycle_router::logging::*;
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
