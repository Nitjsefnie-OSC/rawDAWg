//! Where a folder is, whatever path leads to it: by its identity in the file system, which links, bind
//! mounts and junctions share with the folder they lead to and a resolved path does not always show.

use std::path::Path;

/// A folder's identity in the file system, whatever path leads to it (a link, a bind mount or a
/// junction to a folder is that folder): device and inode on Unix, volume serial number and file
/// index on Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderId {
    volume: u64,
    index: u64,
}

impl FolderId {
    /// The identity of the folder at `dir`; `None` when there is none, or it cannot be told.
    pub fn at(dir: &Path) -> Option<FolderId> {
        let md = std::fs::metadata(dir).ok().filter(std::fs::Metadata::is_dir)?;
        Self::of(dir, &md).ok()
    }

    /// The file system the folder is on. (On Unix its device number, which can change with a restart.)
    pub(crate) fn volume(&self) -> u64 {
        self.volume
    }

    /// The identity of `dir`, whose metadata `md` says it is a folder. Nothing is read from it:
    /// on Unix the metadata holds the identity; on Windows the folder is opened for its
    /// attributes only (also a folder that may be written into but not listed).
    #[cfg(unix)]
    fn of(_dir: &Path, md: &std::fs::Metadata) -> std::io::Result<FolderId> {
        use std::os::unix::fs::MetadataExt;
        Ok(FolderId { volume: md.dev(), index: md.ino() })
    }

    #[cfg(windows)]
    fn of(dir: &Path, _md: &std::fs::Metadata) -> std::io::Result<FolderId> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, GetFileInformationByHandle};
        // a folder is opened as a handle only with backup semantics; attributes are all it needs
        let folder = std::fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir)?;
        // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid value of that plain C struct.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `folder` is an open handle that lives across the call, and `info` is a writable
        // BY_HANDLE_FILE_INFORMATION the call fills in.
        if unsafe { GetFileInformationByHandle(folder.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(FolderId { volume: u64::from(info.dwVolumeSerialNumber), index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow) })
    }

    #[cfg(not(any(unix, windows)))]
    fn of(_dir: &Path, _md: &std::fs::Metadata) -> std::io::Result<FolderId> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// What tells a folder from every other one, whatever its name and what is in it: a copy of it, its restored
/// backup or a file system's snapshot is another folder. It stays the same when the computer restarts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Born {
    /// The file system it is on. (A device number can change with a restart: only for comparing now.)
    pub volume: u64,
    /// Its number there. One that is deleted gives its number to a later one, so it does not do alone.
    pub index: u64,
    /// When it was made (ns since 1970), which no copy takes along on Unix, and on Windows not with the
    /// number.
    pub made_ns: u128,
}

impl Born {
    /// `None` when there is no folder at `dir`, or the file system does not tell.
    pub(crate) fn of(dir: &Path) -> Option<Born> {
        let md = std::fs::metadata(dir).ok().filter(std::fs::Metadata::is_dir)?;
        let FolderId { volume, index } = FolderId::of(dir, &md).ok()?;
        let made_ns = md.created().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
        Some(Born { volume, index, made_ns })
    }
}

/// Where a folder is, or will be once `create_dir_all` has made what is missing of it: the
/// nearest part that exists, by identity ([`FolderId`]), followed by the names still to be
/// created.
#[derive(Clone, Debug)]
pub struct Place {
    existing: FolderId,
    missing: Vec<std::ffi::OsString>,
}

/// Why a [`Place`] could not be told.
#[derive(Debug)]
pub enum Unplaced {
    /// A `..` among the names still to be created: it resolves through a folder not made yet
    /// (on Windows `std::path::absolute` has already taken `..` off the path text, as Windows
    /// does when it opens a path, so this does not happen there).
    Unclear,
    /// The file system's own answer: the nearest existing part is not a folder, or it cannot
    /// be looked at.
    Io(std::io::Error),
}

impl Place {
    pub fn of(dir: &Path) -> Result<Place, Unplaced> {
        use std::path::Component;
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        let abs = std::path::absolute(dir).map_err(Unplaced::Io)?;
        let mut existing = abs.as_path();
        let mut missing: Vec<Component<'_>> = Vec::new();
        loop {
            match std::fs::metadata(existing) {
                // only a folder is looked into: anything else (a file, a named pipe) is not
                // opened at all (opening a pipe waits for a writer)
                Ok(md) if !md.is_dir() => {
                    return Err(Unplaced::Io(std::io::Error::new(std::io::ErrorKind::NotADirectory, format!("{} is not a folder", existing.display()))));
                }
                Ok(md) => {
                    let id = FolderId::of(existing, &md).map_err(Unplaced::Io)?;
                    let mut names = Vec::new();
                    for c in missing.iter().rev() {
                        match c {
                            Component::Normal(name) => names.push(name.to_os_string()),
                            Component::CurDir => {}
                            _ => return Err(Unplaced::Unclear),
                        }
                    }
                    return Ok(Place { existing: id, missing: names });
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let (Some(name), Some(parent)) = (existing.components().next_back(), existing.parent()) else { return Err(Unplaced::Io(e)) };
                    missing.push(name);
                    existing = parent;
                }
                Err(e) => return Err(Unplaced::Io(e)),
            }
        }
    }
}

impl PartialEq for Place {
    /// The same existing folder, and the same names to be created below it (compared without
    /// letter case where the file system usually ignores it).
    fn eq(&self, other: &Place) -> bool {
        let same_name = |a: &std::ffi::OsString, b: &std::ffi::OsString| {
            if cfg!(any(windows, target_os = "macos")) { a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase() } else { a == b }
        };
        self.existing == other.existing && self.missing.len() == other.missing.len() && self.missing.iter().zip(&other.missing).all(|(a, b)| same_name(a, b))
    }
}
