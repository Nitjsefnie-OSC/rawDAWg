//! Content-addressed asset import into a project folder (PROJECT_FORMAT.md §3).
//! The original file is never modified; the copy lives under
//! `assets/sha256/<hash>.<ext>` and is referenced by hash.

use crate::model::{Asset, AssetKind};
use crate::persist::ASSETS_DIR;
use rawdawg_types::AssetId;
use std::path::{Path, PathBuf};

/// Maximum accepted asset size (2 GiB; larger files are rejected explicitly).
pub const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum AssetError {
    #[error("I/O error at {path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error("file is too large ({0} bytes)")]
    TooLarge(u64),
    #[error("unsupported file type .{0}")]
    Unsupported(String),
    #[error("hash mismatch after copy (disk error?)")]
    HashMismatch,
    #[error("{0}")]
    Refused(String),
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> AssetError + '_ {
    move |source| AssetError::Io { path: path.to_path_buf(), source }
}

/// Kind by extension; `None` for files we do not import.
pub fn kind_for_extension(ext: &str) -> Option<AssetKind> {
    match ext.to_ascii_lowercase().as_str() {
        "wav" | "flac" | "mp3" => Some(AssetKind::Audio),
        "sf2" => Some(AssetKind::Sf2),
        "mid" | "midi" => Some(AssetKind::Midi),
        _ => None,
    }
}

/// Hash a file's content (streaming).
pub fn hash_file(path: &Path) -> Result<AssetId, AssetError> {
    use sha2::Digest;
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(io(path))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf).map_err(io(path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(AssetId::from_digest(&digest))
}

/// Copy `source` into the project's managed asset store and return its record.
/// Importing the same content twice returns the same id and does not copy again, unless the
/// stored copy is damaged: it is replaced then.
pub fn import_asset(project_dir: &Path, source: &Path) -> Result<Asset, AssetError> {
    import_asset_checked(project_dir, source, &[], |_, _| Ok(())).map(|i| i.asset)
}

/// What [`import_asset_checked`] took in.
#[derive(Debug)]
pub struct Imported {
    pub asset: Asset,
    /// The project had this content, but its file was missing or damaged: it is whole again, and
    /// whatever was read from the old one is stale.
    pub restored: bool,
}

/// Whether the file at `path` is there and holds exactly the content `id`, `bytes` long.
fn is_whole(path: &Path, id: &AssetId, bytes: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == bytes) && hash_file(path).is_ok_and(|h| h == *id)
}

/// The name of an asset's file in the store; `None` when its path leads anywhere else.
fn stored_name(asset: &Asset) -> Option<&str> {
    asset.path.strip_prefix(ASSETS_DIR)?.strip_prefix('/').filter(|n| !n.contains('/') && crate::validate::is_safe_relative_path(&asset.path))
}

/// [`import_asset`] of a file `check` accepts (given the kind it is taken in as). It is given the
/// copy the store keeps (or has already), never `source`, which another program may write to
/// meanwhile. Content one of the project's assets (`known`) has already comes back as that asset,
/// whatever extension `source` has (also one no asset has), and into that asset's file. A file in the store that does not
/// hold the content its name says (cut short, damaged) is replaced.
pub fn import_asset_checked(project_dir: &Path, source: &Path, known: &[Asset], check: impl FnOnce(&Path, AssetKind) -> Result<(), String>) -> Result<Imported, AssetError> {
    let ext = source.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let meta = std::fs::metadata(source).map_err(io(source))?;
    // an extension that says nothing (`kick.wav.bak`): only content the project has is taken in,
    // looked at only when it is as long as one of its assets
    let kind = kind_for_extension(&ext);
    if kind.is_none() && known.iter().all(|a| a.bytes != meta.len()) {
        return Err(AssetError::Unsupported(ext));
    }
    if meta.len() > MAX_ASSET_BYTES {
        return Err(AssetError::TooLarge(meta.len()));
    }
    let id = hash_file(source)?;
    let had = known.iter().find(|a| a.id == id && stored_name(a).is_some());
    let asset = match (had, kind) {
        (Some(a), _) => a.clone(),
        (None, None) => return Err(AssetError::Unsupported(ext)),
        (None, Some(kind)) => Asset {
            path: format!("{ASSETS_DIR}/{}.{ext}", id.as_hex()),
            id: id.clone(),
            kind,
            source_name: source.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            original_rate_hz: None,
            channels: None,
            frames: None,
            bytes: meta.len(),
        },
    };
    // (inside the project folder that is there: a folder that is gone is not made again)
    let dir = crate::persist::make_dirs_in(project_dir, ASSETS_DIR).map_err(io(&project_dir.join(ASSETS_DIR)))?;
    let file_name = stored_name(&asset).expect("a path in the store");
    let dest = dir.join(file_name);
    let whole = is_whole(&dest, &id, meta.len());
    if whole {
        check(&dest, asset.kind).map_err(AssetError::Refused)?;
    } else {
        // (a damaged file stays where it is until the whole one takes its place)
        let tmp = dir.join(format!("{file_name}.tmp-{}", std::process::id()));
        let staged = (|| {
            std::fs::copy(source, &tmp).map_err(io(&tmp))?;
            if hash_file(&tmp)? != id {
                return Err(AssetError::HashMismatch);
            }
            check(&tmp, asset.kind).map_err(AssetError::Refused)?;
            std::fs::rename(&tmp, &dest).map_err(io(&dest))
        })();
        if staged.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        staged?;
    }
    Ok(Imported { restored: !whole && had.is_some(), asset })
}

/// Absolute path of an asset inside a project folder (validated relative path).
pub fn asset_path(project_dir: &Path, asset: &Asset) -> Option<PathBuf> {
    if !crate::validate::is_safe_relative_path(&asset.path) {
        return None;
    }
    Some(project_dir.join(&asset.path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_is_content_addressed_and_idempotent() {
        let root = std::env::temp_dir().join(format!("rawdawg-assets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let src = root.join("tone.wav");
        std::fs::write(&src, b"RIFFfakewavdata").unwrap();
        let project = root.join("P.rawdawg");
        // only into a project folder that is there: one that is not is never made
        assert!(import_asset(&project, &src).is_err() && !project.exists());
        std::fs::create_dir(&project).unwrap();
        let a = import_asset(&project, &src).unwrap();
        assert_eq!(a.kind, AssetKind::Audio);
        assert!(a.path.starts_with("assets/sha256/") && a.path.ends_with(".wav"));
        assert_eq!(a.source_name, "tone.wav");
        assert!(asset_path(&project, &a).unwrap().is_file());
        let b = import_asset(&project, &src).unwrap();
        assert_eq!(a.id, b.id);
        assert!(std::fs::read(&src).unwrap() == b"RIFFfakewavdata", "source untouched");
        assert!(matches!(import_asset(&project, &root.join("missing.wav")), Err(AssetError::Io { .. })));
        // a check sees what the store will hold, not the file it came from: what another program
        // writes there meanwhile does not get in
        std::fs::write(&src, b"good").unwrap();
        let seen = std::cell::RefCell::new(Vec::new());
        let look = |p: &Path, _: AssetKind| {
            std::fs::write(&src, b"damaged").unwrap();
            seen.borrow_mut().push(std::fs::read(p).unwrap());
            Ok(())
        };
        let c = import_asset_checked(&project, &src, &[], look).unwrap().asset;
        assert_eq!(std::fs::read(asset_path(&project, &c).unwrap()).unwrap(), b"good");
        std::fs::write(&src, b"good").unwrap();
        import_asset_checked(&project, &src, &[], look).unwrap();
        assert_eq!(*seen.borrow(), [b"good", b"good"], "also a file the store has already");
        // a refused one leaves nothing behind
        let files = || std::fs::read_dir(project.join(ASSETS_DIR)).unwrap().count();
        let before = files();
        std::fs::write(&src, b"damaged").unwrap();
        assert!(matches!(import_asset_checked(&project, &src, &[], |_, _| Err("no".into())), Err(AssetError::Refused(why)) if why == "no"));
        assert_eq!(files(), before);
        std::fs::write(root.join("x.exe"), b"nope").unwrap();
        assert!(matches!(import_asset(&project, &root.join("x.exe")), Err(AssetError::Unsupported(_))));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn importing_the_original_repairs_a_missing_or_damaged_copy() {
        const SOUND: &[u8] = b"RIFF a whole sound";
        let root = std::env::temp_dir().join(format!("rawdawg-assets-repair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("P.rawdawg");
        std::fs::create_dir_all(&project).unwrap();
        let (src, renamed) = (root.join("kick.wav"), root.join("kick.mp3"));
        std::fs::write(&src, SOUND).unwrap();
        std::fs::write(&renamed, SOUND).unwrap();
        let asset = import_asset(&project, &src).unwrap();
        let known = [asset.clone()];
        let stored = asset_path(&project, &asset).unwrap();
        let names = || std::fs::read_dir(project.join(ASSETS_DIR)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        let ok = |_: &Path, _: AssetKind| Ok(());
        // whole: nothing is restored, and the other extension does not make a second file
        for from in [&src, &renamed] {
            let i = import_asset_checked(&project, from, &known, ok).unwrap();
            assert!(!i.restored && i.asset == asset, "{i:?}");
        }
        // cut short, changed at the same length, gone: each from the original under either name
        for damage in [Some(&SOUND[..5]), Some(&b"RIFF a wrong sound"[..]), None] {
            for from in [&src, &renamed] {
                match damage {
                    Some(bytes) => std::fs::write(&stored, bytes).unwrap(),
                    None => std::fs::remove_file(&stored).unwrap(),
                }
                // refused: what is there stays as it is
                let seen = std::cell::Cell::new(None);
                let refuse = |p: &Path, kind: AssetKind| {
                    seen.set(Some((std::fs::read(p).unwrap() == SOUND, kind)));
                    Err("no".to_owned())
                };
                assert!(matches!(import_asset_checked(&project, from, &known, refuse), Err(AssetError::Refused(_))));
                assert_eq!(seen.get(), Some((true, AssetKind::Audio)), "the check sees the whole copy");
                assert_eq!(std::fs::read(&stored).ok().as_deref(), damage);
                assert_eq!(names().len(), usize::from(damage.is_some()), "{:?}", names());
                let i = import_asset_checked(&project, from, &known, ok).unwrap();
                assert!(i.restored && i.asset == asset, "{i:?}");
                assert_eq!(std::fs::read(&stored).unwrap(), SOUND);
                assert_eq!(names().len(), 1, "{:?}", names());
            }
        }
        // a backup, whose extension says nothing, is known by its content; anything else is refused
        for name in ["kick.wav.bak", "kick"] {
            let backup = root.join(name);
            std::fs::write(&backup, SOUND).unwrap();
            std::fs::remove_file(&stored).unwrap();
            let i = import_asset_checked(&project, &backup, &known, ok).unwrap();
            assert!(i.restored && i.asset == asset && std::fs::read(&stored).unwrap() == SOUND, "{i:?}");
            for (bytes, known) in [(SOUND, &[][..]), (b"RIFF a wrong sound", &known), (b"RIFF", &known)] {
                std::fs::write(&backup, bytes).unwrap();
                assert!(matches!(import_asset_checked(&project, &backup, known, ok), Err(AssetError::Unsupported(_))));
            }
            assert_eq!(names().len(), 1, "{:?}", names());
        }
        // the plain import repairs its file too
        std::fs::write(&stored, b"RIFF").unwrap();
        import_asset(&project, &src).unwrap();
        assert_eq!(std::fs::read(&stored).unwrap(), SOUND);
        // an asset whose path leads out of the store never has that file written
        std::fs::write(project.join("project.json"), b"{}").unwrap();
        let astray = Asset { path: "project.json".into(), ..asset.clone() };
        let i = import_asset_checked(&project, &src, &[astray], ok).unwrap();
        assert!(!i.restored && i.asset.path == asset.path, "{i:?}");
        assert_eq!(std::fs::read(project.join("project.json")).unwrap(), b"{}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
