//! Writing small secret files: owner-only permissions and atomic replace.

use std::path::Path;

/// Write `contents` to `path` atomically, readable only by the owner.
///
/// On Unix the temp file is created with mode `0600` and the final file
/// inherits it through the rename; on Windows the file inherits the user
/// profile ACL. Tokens and private keys must never be world-readable.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    write_with_mode(&tmp, contents)?;
    // Windows rename does not replace an existing file; POSIX rename is
    // atomic, so a crash can never lose the previous file.
    #[cfg(windows)]
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    std::fs::rename(&tmp, path)
}

fn write_with_mode(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::{
            io::Write as _,
            os::unix::fs::OpenOptionsExt,
        };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(contents)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
