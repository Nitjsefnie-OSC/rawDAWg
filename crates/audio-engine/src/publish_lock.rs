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

/// A file in it that nobody else can open while we have it open, and that goes when we close it.
/// (A folder has no lock of its own here, and one opened for us alone would shut out Explorer.)
#[cfg(windows)]
fn hold(folder: &std::path::Path) -> Hold {
    use std::os::windows::fs::OpenOptionsExt;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const DELETE: u32 = 0x0001_0000;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).access_mode(GENERIC_WRITE | DELETE).share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    for _ in 0..40 {
        match open.open(folder.join("rawdawg-export.lock")) {
            Ok(f) => return Hold::Held(f),
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => return Hold::Busy,
            // it is on its way out (the one who had it has just closed it), or we may not write here
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => std::thread::sleep(std::time::Duration::from_millis(5)),
            Err(_) => return Hold::Unavailable,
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
}
