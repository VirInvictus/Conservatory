//! Resolve a database-relative path beneath a library root.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Reject absolute paths, parent traversal, and symlinks that point outside
/// the library. The root itself may be a symlink or may not yet exist.
pub fn resolve(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a managed path under {}",
                relative.display(),
                root.display()
            ),
        )
    };
    let components = relative.components();
    if !components
        .clone()
        .any(|part| matches!(part, Component::Normal(_)))
        || components
            .clone()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(invalid());
    }

    let canonical_root = match fs::canonicalize(root) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A missing root can be created, but a dangling root symlink
            // cannot establish a boundary.
            return match fs::symlink_metadata(root) {
                Err(meta) if meta.kind() == io::ErrorKind::NotFound => Ok(root.join(relative)),
                _ => Err(e),
            };
        }
        Err(e) => return Err(e),
    };
    let mut path = root.to_path_buf();
    for part in components {
        path.push(part.as_os_str());
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_symlink() => {
                if !fs::canonicalize(&path)?.starts_with(&canonical_root) {
                    return Err(invalid());
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        }
    }
    Ok(root.join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_path_relative_to_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = Path::new("Audiobooks/book/01.mp3");
        assert_eq!(resolve(root, path).unwrap(), root.join(path));
        assert!(resolve(root, Path::new("")).is_err());
        assert!(resolve(root, Path::new("../missing.mp3")).is_err());
        assert!(resolve(root, &root.join("absolute.mp3")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_resolves_links_within_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library");
        let inner = root.join("actual");
        fs::create_dir_all(&inner).unwrap();
        std::os::unix::fs::symlink(&inner, root.join("internal")).unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("external")).unwrap();
        assert!(resolve(&root, Path::new("internal/recording.mp3")).is_ok());
        assert!(resolve(&root, Path::new("external/recording.mp3")).is_err());
    }
}
