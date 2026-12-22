//! Unit tests extracted from `src/` module `private_file`.
//! Source module: `private_file`

use bicycle_router::private_file::*;

#[test]
fn writes_the_contents_and_replaces_an_existing_file() {
    let dir = std::env::temp_dir().join(format!("bicycle-private-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("nested/secret.json");

    write_private(&path, b"first").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"first");
    write_private(&path, b"second").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"second");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "only the owner may read it");
    }

    let _ = std::fs::remove_dir_all(dir);
}
