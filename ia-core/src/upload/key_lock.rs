//! One multipart upload of a key at a time on this machine.
//!
//! IA-S3 completes a multipart upload asynchronously: the completion POST
//! only queues a task, and the upload id stays listed as in progress until
//! that task runs. Two `ia-cli` processes uploading the same file to the same
//! item at once can both find one in-progress upload, both resume it and
//! both complete it. IA then queues two completion tasks for one upload id;
//! the second fails, because the first already joined the parts, and its
//! red row blocks the item's later tasks until IA staff clear it (reported
//! by IA staff on 2026-12-04).
//!
//! So a multipart upload holds an advisory lock on a file named for its S3
//! URL (host, item and key) from its resume check until it returns, and a
//! second process uploading the same key waits for the first. Its resume
//! check then sees the first run's completion task and starts a new upload
//! (`multipart::try_resume`).
//!
//! The lock files live under `uploads` in the cache root the download
//! connection slots use, unless the caller names another directory
//! ([`crate::upload::UploadOpts::lock_dir`]).
//!
//! On Unix a lock file is removed when its upload finishes. Removing a
//! file other processes may be waiting on is safe only with both halves of
//! this rule: the holder unlinks the file while it still holds the lock,
//! and a process that takes a lock checks that the path still names the
//! file it locked (same device and inode), and opens the path again if
//! not. A process that waited on a removed file therefore never goes on
//! holding a lock that a third process, on a new file of the same name,
//! holds too. On Windows the files are left in place: the standard library
//! has no stable way to compare file identities there.
//!
//! One case is not covered: in a shared `IA_CACHE_DIR` whose `uploads`
//! directory a user cannot write, that user opens another user's lock file
//! read-only. If the holder removes it while that user waits, the waiter
//! cannot create a new one and goes on without the lock, with a warning, as
//! it already does when no lock file exists there.

use std::path::{Path, PathBuf};

use md5::{Digest, Md5};

/// A held upload lock; dropping it releases the lock (and on Unix removes
/// the file). Holds nothing when the lock could not be taken for a reason
/// other than another holder (an unwritable directory), in which case the
/// upload goes on without it.
#[derive(Debug)]
pub(crate) struct KeyLock {
    held: Option<Held>,
}

/// The locked file and its path.
#[derive(Debug)]
struct Held {
    file: std::fs::File,
    /// Read only by the Unix removal in [`KeyLock`]'s `Drop`.
    #[cfg_attr(not(unix), allow(dead_code))]
    path: PathBuf,
}

impl KeyLock {
    /// Whether the lock is held.
    #[cfg(test)]
    fn held(&self) -> bool {
        self.held.is_some()
    }
}

impl Drop for KeyLock {
    fn drop(&mut self) {
        let Some(held) = self.held.take() else {
            return;
        };
        // Unlink while the lock is still held: a process that takes the lock
        // afterwards sees the path no longer names its file and opens it
        // again (`same_file`). The file is unlocked when `held.file` closes.
        // Only this lock's own file is removed: if something else removed it
        // and another process locked a new file at the path, that one stays.
        #[cfg(unix)]
        if same_file(&held.file, &held.path) {
            if let Err(e) = std::fs::remove_file(&held.path) {
                tracing::debug!(
                    path = %held.path.display(),
                    error = %e,
                    "upload lock file not removed"
                );
            }
        }
        drop(held.file);
    }
}

/// Lock the upload of `key` to `identifier` at `s3_url`, waiting while
/// another process (or another upload in this one) holds it. The lock file
/// is in `dir`, or when that is `None`, in `uploads` under the `ia` cache
/// root.
pub(crate) async fn lock_upload(
    dir: Option<&Path>,
    s3_url: &str,
    identifier: &str,
    key: &str,
) -> KeyLock {
    let dir = match dir {
        Some(dir) => dir.to_path_buf(),
        None => crate::download::default_cache_root()
            .unwrap_or_else(std::env::temp_dir)
            .join("uploads"),
    };
    lock_at(dir.join(lock_name(s3_url)), identifier, key).await
}

/// The lock file's name for an upload to `s3_url`.
pub(crate) fn lock_name(s3_url: &str) -> String {
    let digest = Md5::digest(s3_url.as_bytes());
    format!("{}.lock", crate::upload::checksum::to_hex(&digest))
}

/// Lock `path`, creating it and its directory as needed.
async fn lock_at(path: PathBuf, identifier: &str, key: &str) -> KeyLock {
    let (identifier, key) = (identifier.to_string(), key.to_string());
    let held = tokio::task::spawn_blocking(move || lock_file(path, &identifier, &key))
        .await
        .ok()
        .flatten();
    KeyLock { held }
}

/// The blocking half of [`lock_at`].
fn lock_file(path: PathBuf, identifier: &str, key: &str) -> Option<Held> {
    let unlocked = |e: &std::io::Error| {
        tracing::warn!(
            identifier,
            key,
            path = %path.display(),
            error = %e,
            "cannot take the upload lock; uploading without it"
        );
    };
    let mut announced = false;
    let mut vanished = 0;
    loop {
        // Inside the loop: the directory may have been removed while this
        // process waited on a file in it.
        if let Some(dir) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(dir) {
                unlocked(&e);
                return None;
            }
        }
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path);
        let file = match opened {
            Ok(file) => file,
            // A lock file another user created (in a shared IA_CACHE_DIR)
            // may not be writable here; a lock needs only read access.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let Ok(file) = std::fs::File::open(&path) else {
                    unlocked(&e);
                    return None;
                };
                file
            }
            // The directory was removed between its creation and the open.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && vanished < 3 => {
                vanished += 1;
                continue;
            }
            Err(e) => {
                unlocked(&e);
                return None;
            }
        };
        // Called through the trait: from Rust 1.89 `File` has inherent lock
        // methods with other error types, which would win otherwise.
        match fs4::FileExt::try_lock(&file) {
            Ok(()) => {}
            Err(fs4::TryLockError::WouldBlock) => {
                if !announced {
                    announced = true;
                    tracing::warn!(
                        identifier,
                        key,
                        "another upload of this file to this item is running; waiting for it \
                         to finish"
                    );
                }
                // A wait cut short by a signal is resumed.
                let mut waited = fs4::FileExt::lock(&file);
                while matches!(&waited, Err(e) if e.kind() == std::io::ErrorKind::Interrupted) {
                    waited = fs4::FileExt::lock(&file);
                }
                if let Err(e) = waited {
                    unlocked(&e);
                    return None;
                }
            }
            Err(fs4::TryLockError::Error(e)) => {
                unlocked(&e);
                return None;
            }
        }
        // The holder this one waited for may have removed the file before
        // letting go; then this lock is on a file no other process can find,
        // and the path must be opened and locked again.
        if same_file(&file, &path) {
            return Some(Held { file, path });
        }
    }
}

/// Whether `path` still names the open file `file`. Only a missing path
/// or another file at it says no: when either side cannot be read, the
/// lock is kept rather than retried without end.
#[cfg(unix)]
fn same_file(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(locked) = file.metadata() else {
        return true;
    };
    match std::fs::metadata(path) {
        Ok(now) => locked.dev() == now.dev() && locked.ino() == now.ino(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Whether `path` still names the open file `file`: always, since lock
/// files are not removed on this platform.
#[cfg(not(unix))]
fn same_file(_file: &std::fs::File, _path: &Path) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn each_upload_target_has_its_own_lock() {
        let a = lock_name("https://s3.us.archive.org/item/a.bin");
        assert_eq!(a, lock_name("https://s3.us.archive.org/item/a.bin"));
        assert_ne!(a, lock_name("https://s3.us.archive.org/item/b.bin"));
        assert_ne!(a, lock_name("https://s3.us.archive.org/other/a.bin"));
        assert_ne!(a, lock_name("http://127.0.0.1:8080/item/a.bin"));
        assert!(a.ends_with(".lock") && a.len() == 32 + 5, "{a}");
    }

    /// A second upload of the same target waits until the first lets go,
    /// then holds the lock itself.
    #[tokio::test]
    async fn a_second_upload_of_the_same_target_waits_for_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uploads").join("k.lock");
        let first = lock_at(path.clone(), "item", "a.bin").await;
        assert!(first.held());

        let second = tokio::spawn(lock_at(path, "item", "a.bin"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!second.is_finished(), "the second lock must wait");

        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(10), second)
            .await
            .expect("the second lock must be taken once the first is released")
            .unwrap();
        assert!(second.held());
    }

    /// Uploads of other targets do not wait.
    #[tokio::test]
    async fn another_target_does_not_wait() {
        let dir = tempfile::tempdir().unwrap();
        let first = lock_at(dir.path().join("a.lock"), "item", "a.bin").await;
        let other = tokio::time::timeout(
            Duration::from_secs(10),
            lock_at(dir.path().join("b.lock"), "item", "b.bin"),
        )
        .await
        .expect("a lock on another target must not wait");
        assert!(first.held() && other.held());
    }

    /// A finished upload removes its lock file, so lock files do not pile
    /// up in the cache directory, one per file ever uploaded.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_released_lock_removes_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uploads").join("k.lock");
        let lock = lock_at(path.clone(), "item", "a.bin").await;
        assert!(lock.held() && path.exists());
        drop(lock);
        assert!(!path.exists(), "the lock file was left behind");
    }

    /// A holder whose file something else removed, and replaced with a file
    /// another upload now holds, does not remove that file when it lets go.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_release_leaves_a_file_another_holder_locked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uploads").join("k.lock");
        let first = lock_at(path.clone(), "item", "a.bin").await;
        std::fs::remove_file(&path).unwrap();
        let second = tokio::time::timeout(
            Duration::from_secs(10),
            lock_at(path.clone(), "item", "a.bin"),
        )
        .await
        .expect("a new file at the path is not locked by the first holder");
        assert!(second.held());
        drop(first);
        assert!(path.exists(), "the second holder's file was removed");
        drop(second);
        assert!(!path.exists());
    }

    /// The removal cannot let two holders in: an upload that waited on a
    /// file the first holder removed does not keep a lock on the removed
    /// file; it locks the file now at the path, so a third upload of the
    /// same target still waits.
    #[tokio::test]
    async fn a_waiter_on_a_removed_lock_file_holds_the_lock_at_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uploads").join("k.lock");
        let first = lock_at(path.clone(), "item", "a.bin").await;
        let second = tokio::spawn(lock_at(path.clone(), "item", "a.bin"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!second.is_finished(), "the second lock must wait");

        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(10), second)
            .await
            .expect("the second lock must be taken once the first is released")
            .unwrap();
        assert!(second.held());

        let third = tokio::spawn(lock_at(path, "item", "a.bin"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !third.is_finished(),
            "a third upload took the lock while the second held it"
        );
        drop(second);
        let third = tokio::time::timeout(Duration::from_secs(10), third)
            .await
            .expect("the third lock must be taken once the second is released")
            .unwrap();
        assert!(third.held());
    }
}
