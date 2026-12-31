//! One export at a time gives its files their names in a folder.
//!
//! An export replaces a mix and its stems together. Two that do so in the same folders at once,
//! from two rawDAWg windows or from the command line, would leave the mix of one with the stems of
//! the other, and one that fails would put its earlier files back over the other's new ones. So an
//! export holds every folder it writes into for that step (some renames). The system lets go of a
//! folder when the process that holds it ends, however it ends.

use std::fs::File;
use std::path::PathBuf;

/// Folders held for the step in which an export's files get their names.
pub(crate) struct HeldFolders {
    /// (closing one lets go of it)
    _held: Vec<File>,
}

enum Hold {
    Held(File),
    /// Another export has it.
    Busy,
    /// This file system has no such locks (some network folders), or we may not make one there: the
    /// export goes on without, as it did before there were any.
    Unavailable,
}

impl HeldFolders {
    /// All of `folders` or none: `None` while another export has one of them. Never waits with some
    /// of them held, so two exports cannot wait for each other.
    pub(crate) fn try_all(folders: &[PathBuf]) -> Option<Self> {
        let mut held = Vec::with_capacity(folders.len());
        #[cfg(unix)]
        let mut seen = Vec::new();
        for folder in folders {
            // one folder under two names (a bind mount) is held once
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let id = std::fs::metadata(folder).ok().map(|m| (m.dev(), m.ino()));
                if id.is_some() && seen.contains(&id) {
                    continue;
                }
                seen.push(id);
            }
            match hold(folder) {
                Hold::Held(f) => held.push(f),
                Hold::Busy => return None,
                Hold::Unavailable => log::debug!("{} cannot be held for an export", folder.display()),
            }
        }
        Some(Self { _held: held })
    }
}

/// The folder itself is locked: nothing is made in it, and it may be one we cannot write into (a
/// link leads to a file there).
#[cfg(unix)]
fn hold(folder: &std::path::Path) -> Hold {
    let Ok(f) = File::open(folder) else { return Hold::Unavailable };
    match f.try_lock() {
        Ok(()) => Hold::Held(f),
        Err(std::fs::TryLockError::WouldBlock) => Hold::Busy,
        Err(std::fs::TryLockError::Error(_)) => Hold::Unavailable,
    }
}

/// The file in a folder that stands for it on Windows.
#[cfg(any(windows, test))]
const LOCK_FILE: &str = "rawdawg-export.lock";

/// A file in it that nobody else can open while we have it open. (A folder has no lock of its own
/// here, and one opened for us alone would shut out Explorer.)
///
/// Normally there is none: we make one, and it goes when we close it. Only a file that this very call
/// made may go like that (`CREATE_NEW`). One that is there already is not ours, whatever is in it: it
/// is opened as it is, only to have it to ourselves, and stays. An export that finds the file of
/// another one there cannot open it, so whichever way it was opened, only one has it.
#[cfg(windows)]
fn hold(folder: &std::path::Path) -> Hold {
    use std::os::windows::fs::OpenOptionsExt;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const DELETE: u32 = 0x0001_0000;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let file = folder.join(LOCK_FILE);
    let (mut made, mut there) = (std::fs::OpenOptions::new(), std::fs::OpenOptions::new());
    made.write(true).create_new(true).access_mode(GENERIC_WRITE | DELETE).share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    there.read(true).access_mode(GENERIC_READ).share_mode(0);
    for _ in 0..40 {
        let e = match made.open(&file) {
            Ok(f) => return Hold::Held(f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match there.open(&file) {
                Ok(f) => return Hold::Held(f),
                Err(e) => e,
            },
            Err(e) => e,
        };
        match e.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION) => return Hold::Busy,
            // it is on its way out (the one who had it has just closed it), or we may not write here
            Some(ERROR_ACCESS_DENIED) => std::thread::sleep(std::time::Duration::from_millis(5)),
            // it went between the two
            _ if e.kind() == std::io::ErrorKind::NotFound && folder.is_dir() => {}
            _ => return Hold::Unavailable,
        }
    }
    Hold::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_held_by_one_at_a_time_and_nothing_is_left_in_it() {
        let root = std::env::temp_dir().join(format!("rawdawg-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let [a, b, c] = ["a", "b", "c"].map(|n| root.join(n));
        [&a, &b, &c].iter().for_each(|d| std::fs::create_dir_all(d).unwrap());
        let first = HeldFolders::try_all(&[a.clone(), b.clone()]).expect("free");
        assert!(HeldFolders::try_all(&[c.clone(), b.clone()]).is_none(), "b is held");
        let other = HeldFolders::try_all(std::slice::from_ref(&c)).expect("the one that got no b let go of c");
        drop(first);
        assert!(HeldFolders::try_all(&[a.clone(), b.clone()]).is_some(), "let go");
        drop(other);
        // (a folder that cannot be held stops no export)
        assert!(HeldFolders::try_all(&[root.join("gone")]).is_some());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&a, root.join("link")).unwrap();
            assert!(HeldFolders::try_all(&[a.clone(), root.join("link")]).is_some(), "one folder, two names");
        }
        assert!([&a, &b, &c].iter().all(|d| std::fs::read_dir(d).unwrap().next().is_none()));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_file_that_has_the_name_of_the_lock_is_used_as_it_is_and_stays() {
        // review of 2026-12-31 (6571584095): on Windows it was deleted when the export let go
        let root = std::env::temp_dir().join(format!("rawdawg-held-theirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let theirs = root.join(LOCK_FILE);
        std::fs::write(&theirs, b"theirs").unwrap();
        let folder = std::slice::from_ref(&root);
        for _ in 0..2 {
            let held = HeldFolders::try_all(folder).expect("free");
            assert!(HeldFolders::try_all(folder).is_none(), "held with their file too");
            drop(held);
            assert_eq!(std::fs::read(&theirs).unwrap(), b"theirs");
        }
        // (one that is read-only as well)
        let mut only_read = std::fs::metadata(&theirs).unwrap().permissions();
        let before = only_read.clone();
        only_read.set_readonly(true);
        std::fs::set_permissions(&theirs, only_read).unwrap();
        let held = HeldFolders::try_all(folder).expect("free");
        assert!(HeldFolders::try_all(folder).is_none());
        drop(held);
        assert_eq!(std::fs::read(&theirs).unwrap(), b"theirs");
        std::fs::set_permissions(&theirs, before).unwrap();
        // without it, ours comes and goes
        std::fs::remove_file(&theirs).unwrap();
        drop(HeldFolders::try_all(folder).expect("free"));
        assert!(!theirs.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
