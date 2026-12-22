//! Unit tests extracted from `src/` module `agent::workspace`.
//! Source module: `agent::workspace`

use bicycle_router::agent::workspace::*;
use std::{io, path::PathBuf};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bicycle-workspace-{name}-{}-{}",
        std::process::id(),
        bicycle_protocol::session::new_request_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn reads_inside_and_rejects_escapes() {
    let root = temp_dir("read");
    std::fs::write(root.join("notes.txt"), "年假 10 天").unwrap();
    let outside = root
        .parent()
        .unwrap()
        .join(format!("outside-{}.txt", std::process::id()));
    std::fs::write(&outside, "secret").unwrap();

    assert_eq!(read_text(&root, "notes.txt").unwrap().content, "年假 10 天");
    assert!(resolve_file(&root, "../outside.txt").is_err());
    assert!(resolve_file(&root, "/etc/hosts").is_err());
    assert!(resolve_file(&root, "missing.txt").is_err());

    std::fs::remove_dir_all(root).ok();
    std::fs::remove_file(outside).ok();
}

#[test]
fn lists_files_recursively_without_hidden_entries() {
    let root = temp_dir("list");
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(root.join("a.txt"), "a").unwrap();
    std::fs::write(root.join("docs").join("b.md"), "bb").unwrap();
    std::fs::write(root.join(".hidden"), "h").unwrap();

    let files = list(&root, 10).unwrap();
    assert_eq!(
        files
            .iter()
            .map(|file| (file.path.as_str(), file.size))
            .collect::<Vec<_>>(),
        vec![("a.txt", 1), ("docs/b.md", 2)]
    );
    assert_eq!(list(&root, 1).unwrap().len(), 1);

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn resolves_and_lists_subdirectories() {
    let root = temp_dir("dirs");
    std::fs::create_dir_all(root.join("docs").join("legal")).unwrap();
    std::fs::write(root.join("docs").join("a.md"), "a").unwrap();
    std::fs::create_dir_all(root.join(".hidden")).unwrap();

    let docs = resolve_dir(&root, "docs").unwrap();
    assert!(docs.ends_with("docs"));
    assert!(docs.is_dir());
    // Missing directories are created on demand.
    let fresh = resolve_dir(&root, "project/src").unwrap();
    assert!(fresh.is_dir());

    let dirs = list_dirs(&root, 100).unwrap();
    assert_eq!(
        dirs,
        vec!["", "docs", "docs/legal", "project", "project/src"]
    );
    assert!(resolve_dir(&root, "../outside").is_err());
    assert!(list_dirs(&root, 1).unwrap().len() <= 1);

    std::fs::remove_dir_all(root).ok();
}

#[test]
fn workspace_selectors_stay_within_allowed_roots() {
    let root = temp_dir("select");
    let project = temp_dir("project");
    let outside = temp_dir("outside");
    let extra = vec![project.clone()];

    assert_eq!(
        resolve_workspace(&root, &extra, "").unwrap(),
        root.canonicalize().unwrap()
    );
    assert!(
        resolve_workspace(&root, &extra, "docs")
            .unwrap()
            .ends_with("docs")
    );
    assert_eq!(
        resolve_workspace(&root, &extra, project.to_str().unwrap()).unwrap(),
        project.canonicalize().unwrap()
    );
    // A directory outside every allowed root is rejected.
    assert!(resolve_workspace(&root, &extra, outside.to_str().unwrap()).is_err());
    // The default root is implicitly allowed as an absolute path.
    assert_eq!(
        resolve_workspace(&root, &extra, root.to_str().unwrap()).unwrap(),
        root.canonicalize().unwrap()
    );

    for dir in [root, project, outside] {
        std::fs::remove_dir_all(dir).ok();
    }
}

#[test]
fn workspace_errors_keep_io_error_sources() {
    let dir = temp_dir("sources");
    let missing = read_text(&dir, "missing.txt").unwrap_err();
    let source = std::error::Error::source(&missing).expect("io error is a source");
    assert_eq!(
        source.downcast_ref::<io::Error>().map(|err| err.kind()),
        Some(io::ErrorKind::NotFound)
    );

    // A file where the workspace directory should be fails `create_dir_all`.
    let blocker = dir.join("not-a-dir");
    std::fs::write(&blocker, b"file").unwrap();
    let root_err = resolve_file(&blocker, "notes.txt").unwrap_err();
    assert!(matches!(root_err, WorkspaceError::CreateRoot { .. }));
    assert!(std::error::Error::source(&root_err).is_some());

    std::fs::remove_dir_all(dir).ok();
}
