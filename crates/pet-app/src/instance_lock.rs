//! Single-instance guard: two copies would double-count usage and race on the
//! state files.

use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

#[derive(Debug)]
pub enum LockError {
    /// Another process holds the lock.
    AlreadyRunning,
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => write!(f, "another instance is already running"),
            Self::Io(err) => write!(f, "cannot take the instance lock: {err}"),
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AlreadyRunning => None,
            Self::Io(err) => Some(err),
        }
    }
}

/// An exclusive OS file lock, held until the value is dropped. The OS also
/// releases it if the process dies, so a crash never leaves a stale lock.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    /// Takes the lock without blocking.
    pub fn acquire(path: &Path) -> Result<Self, LockError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(LockError::Io)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(LockError::AlreadyRunning),
            Err(TryLockError::Error(err)) => Err(LockError::Io(err)),
        }
    }
}

impl Drop for InstanceLock {
    /// Releases the lock explicitly instead of relying on the file being
    /// closed. On Unix the lock belongs to the open file description, so a
    /// child process forked while the lock was held (before its `exec` closes
    /// the inherited descriptor) would otherwise keep it alive for a moment
    /// after this handle is gone, and an immediate re-acquire would fail.
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second handle to the same open file (what a forked child holds until
    /// its `exec`) must not keep the lock alive once the owner is dropped.
    #[test]
    fn dropping_the_lock_frees_it_even_while_a_duplicate_handle_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.lock");

        let lock = InstanceLock::acquire(&path).unwrap();
        let duplicate = lock._file.try_clone().unwrap();
        assert!(matches!(
            InstanceLock::acquire(&path),
            Err(LockError::AlreadyRunning)
        ));

        drop(lock);
        InstanceLock::acquire(&path).expect("lock is free again");
        drop(duplicate);
    }
}
