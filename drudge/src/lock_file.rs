//! Opening a file that is about to be locked.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Make `path` if it is not there, close it, and open it again as `how` says; `how` does not
/// create. The handle that comes back is the one to lock.
// On a Docker Desktop bind mount, no other process sees a flock on the descriptor that made the file.
pub(crate) fn open_after_making(path: &Path, how: &OpenOptions) -> io::Result<File> {
    open_in_two_steps(path, how, || {})
}

fn open_in_two_steps(path: &Path, how: &OpenOptions, between: impl FnOnce()) -> io::Result<File> {
    drop(OpenOptions::new().append(true).create(true).open(path)?);
    between();
    how.open(path)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_handle_given_is_opened_again_not_the_one_that_made_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.lock");
        let gone = open_in_two_steps(&path, OpenOptions::new().append(true), || {
            let _ = std::fs::remove_file(&path);
        });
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
