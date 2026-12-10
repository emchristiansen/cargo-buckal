//! Optional destination confinement for a caller staging a generation.
//!
//! Cargo's own cache materialization is not generator output and does not use this boundary.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static OUTPUT_ROOT: OnceLock<PathBuf> = OnceLock::new();

pub(crate) fn confine(root: &Path) -> io::Result<()> {
    OUTPUT_ROOT.set(root.canonicalize()?).map_err(|_| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "generation output root already selected",
        )
    })
}

/// Check the resolved write location, including existing symlink ancestors.
pub(crate) fn check_write(path: impl AsRef<Path>) -> io::Result<()> {
    match OUTPUT_ROOT.get() {
        Some(root) => within(root, path.as_ref()),
        None => Ok(()),
    }
}

/// Write `content` to `path` unless the file already holds exactly these bytes.
///
/// A regeneration that changes nothing then writes nothing. A workspace has about a thousand generated BUCK files; writing
/// each one unchanged costs filesystem writes (on 2026-12-10 a full run spent most of 170 s waiting on ZFS write
/// throttling) and sends every watching Buck2 daemon a change event for every package, so the next build re-reads them
/// all. The guarantee covers migration's outputs (the BUCK files and `buckal.snap`); `init`, `new` and the asset
/// extraction still write their files directly.
///
/// Only a regular file (following a symlink) whose length equals the new content's is read, and the read is bounded to
/// that length plus one byte to confirm end of file. Any other target, such as a FIFO, a missing file, a file of another
/// length or one that cannot be read, takes the plain write path, and the write reports any error.
pub(crate) fn write_if_changed(path: impl AsRef<Path>, content: &str) -> io::Result<()> {
    let path = path.as_ref();
    if holds_exactly(path, content.as_bytes()) {
        return Ok(());
    }
    std::fs::write(path, content)
}

/// Whether `path` is a regular file holding exactly `expected`; any doubt answers `false`.
fn holds_exactly(path: &Path, expected: &[u8]) -> bool {
    use std::io::Read;
    let is_candidate = |metadata: &std::fs::Metadata| {
        metadata.is_file() && metadata.len() == expected.len() as u64
    };
    // Stat before opening: opening a FIFO for reading would wait for a writer.
    match std::fs::metadata(path) {
        Ok(metadata) if is_candidate(&metadata) => {}
        _ => return false,
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    match file.metadata() {
        Ok(metadata) if is_candidate(&metadata) => {}
        _ => return false,
    }
    let mut existing = vec![0; expected.len()];
    if file.read_exact(&mut existing).is_err() || existing != expected {
        return false;
    }
    let mut extra = [0u8; 1];
    matches!(file.read(&mut extra), Ok(0))
}

/// Removal unlinks the leaf itself rather than following a leaf symlink.
pub(crate) fn check_remove(path: impl AsRef<Path>) -> io::Result<()> {
    let path = std::path::absolute(path)?;
    check_write(path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot remove the filesystem root",
        )
    })?)
}

fn within(root: &Path, destination: &Path) -> io::Result<()> {
    let root = root.canonicalize()?;
    let mut ancestor = std::path::absolute(destination)?;
    if ancestor
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        // Existing paths can be resolved exactly; a missing path with `..` must not have its unresolved suffix silently discarded.
        ancestor = ancestor.canonicalize()?;
    }
    loop {
        match ancestor.symlink_metadata() {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !ancestor.pop() {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    // A dangling existing symlink refuses here instead of being mistaken for an absent directory.
    let resolved = ancestor.canonicalize()?;
    if !resolved.starts_with(root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "generation refuses discarded cache output or another external destination: {}",
                destination.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{within, write_if_changed};

    #[cfg(unix)]
    #[test]
    fn an_unchanged_file_is_not_written() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("BUCK");
        std::fs::write(&path, "same").unwrap();
        // An old mtime shows a rewrite even under a user that may write a read-only file.
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        // A read-only file: for an unprivileged user any write fails, so success means nothing was written.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        write_if_changed(&path, "same").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), old);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "same");
    }

    #[test]
    fn a_larger_stale_file_is_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("BUCK");
        std::fs::write(&path, "same and then a stale tail").unwrap();
        write_if_changed(&path, "same").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "same");
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_target_is_written_not_read() {
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("BUCK");
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader_path = path.clone();
        let reader_sender = sender.clone();
        std::thread::spawn(move || {
            let read = std::fs::read_to_string(&reader_path).unwrap();
            reader_sender.send(Some(read)).unwrap();
        });
        let writer_path = path.clone();
        std::thread::spawn(move || {
            write_if_changed(&writer_path, "content").unwrap();
            sender.send(None).unwrap();
        });
        // Both ends finish only if the generator writes; a generator that reads would leave both waiting.
        let mut delivered = None;
        for _ in 0..2 {
            if let Some(read) = receiver.recv_timeout(Duration::from_secs(60)).unwrap() {
                delivered = Some(read);
            }
        }
        assert_eq!(delivered.as_deref(), Some("content"));
    }

    #[test]
    fn a_changed_or_missing_file_is_written() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("BUCK");
        write_if_changed(&path, "first").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        write_if_changed(&path, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
    }

    #[test]
    fn missing_children_below_internal_parent_are_supported() {
        let root = tempfile::tempdir().unwrap();
        within(root.path(), &root.path().join("new/child/BUCK")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn nested_external_link_is_refused_without_walking_unrelated_inputs() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        std::os::unix::fs::symlink(cache.path(), outside.path().join("nested")).unwrap();
        assert!(within(root.path(), &root.path().join("link/nested/new/BUCK")).is_err());
        within(root.path(), &root.path().join("BUCK")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn internal_file_link_preserves_its_destination() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("definition"), "").unwrap();
        std::os::unix::fs::symlink("definition", root.path().join("BUCK")).unwrap();
        within(root.path(), &root.path().join("BUCK")).unwrap();
    }
}
