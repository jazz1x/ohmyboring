//! Opening a file that is about to be locked.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Make `path` if it is not there, close it, and open it again as `how` says; `how` does not
/// create. The handle that comes back is the one to lock.
// On a Docker Desktop bind mount, no other process sees a flock on the descriptor that made the file.
pub(crate) fn open_after_making(path: &Path, how: &OpenOptions) -> io::Result<File> {
    make_then_open(path, how).and_then(|opened| opened)
}

/// [`open_after_making`] with its two steps told apart: the outer error is the file not being
/// made, the inner result is what the second open said.
pub(crate) fn make_then_open(path: &Path, how: &OpenOptions) -> io::Result<io::Result<File>> {
    drop(OpenOptions::new().append(true).create(true).open(path)?);
    #[cfg(test)]
    BETWEEN.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(path);
        }
    });
    Ok(how.open(path))
}

#[cfg(test)]
type Hook = Box<dyn Fn(&Path)>;

#[cfg(test)]
thread_local! {
    /// Test only: what happens between the making and the second open (the file goes away).
    pub(crate) static BETWEEN: std::cell::RefCell<Option<Hook>> =
        const { std::cell::RefCell::new(None) };
}

// A call site that makes and opens in one step never reaches this, so its test sees it succeed.
#[cfg(test)]
pub(crate) struct LockFileLost;

#[cfg(test)]
impl LockFileLost {
    pub(crate) fn between_the_opens() -> Self {
        BETWEEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|path: &Path| {
                let _ = std::fs::remove_file(path);
            }));
        });
        Self
    }
}

#[cfg(test)]
impl Drop for LockFileLost {
    fn drop(&mut self) {
        BETWEEN.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_handle_given_is_opened_again_not_the_one_that_made_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        BETWEEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(|p: &Path| {
                let _ = std::fs::remove_file(p);
            }));
        });
        let gone = open_after_making(&tmp.path().join("a.lock"), OpenOptions::new().append(true));
        BETWEEN.with(|h| *h.borrow_mut() = None);
        assert_eq!(gone.unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn an_absent_file_is_made_and_a_present_one_is_left_as_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.lock");
        let how = {
            let mut how = OpenOptions::new();
            how.read(true).write(true);
            how
        };
        open_after_making(&path, &how).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        std::fs::write(&path, "kept").unwrap();
        open_after_making(&path, &how).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"kept");
    }
}
