//! Asset resolution for instrument compilation. Decoding happens here, off the
//! audio thread; processors receive immutable `Arc`s.

use rawdawg_project::Project;
use rawdawg_sampler::SampleAsset;
use rawdawg_sampler::sf2::SoundFont;
use rawdawg_types::AssetId;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Resolve project assets by content id. Implementations must be cheap on
/// repeated calls (cache) and never panic on missing/corrupt files.
pub trait AssetResolver {
    /// Resident decoded sample, or `None` when missing, corrupt, or too long to live in
    /// memory (then `stream_info` describes it for streaming playback).
    fn sample(&self, id: &AssetId) -> Option<Arc<SampleAsset>>;
    fn soundfont(&self, id: &AssetId) -> Option<Arc<SoundFont>>;
    /// Rate/channels/length and path of an audio asset for streaming (long files).
    fn stream_info(&self, _id: &AssetId) -> Option<rawdawg_sampler::stream::StreamInfo> {
        None
    }
    /// Human-readable problems encountered while resolving (missing/corrupt).
    fn problems(&self) -> Vec<String> {
        vec![]
    }
}

/// Resolver with no assets (tests, projects without media).
pub struct NoAssets;

impl AssetResolver for NoAssets {
    fn sample(&self, _: &AssetId) -> Option<Arc<SampleAsset>> {
        None
    }
    fn soundfont(&self, _: &AssetId) -> Option<Arc<SoundFont>> {
        None
    }
}

/// Longest asset decoded whole (per asset): 2 minutes at the file's rate.
pub const RESIDENT_MAX_SECONDS: f64 = 120.0;
/// Total resident decoded audio across assets (frames × channels), ≈ 230 MB of f32.
pub const RESIDENT_BUDGET_SAMPLES: usize = 60_000_000;

/// Decodes and caches a project folder's assets.
pub struct ProjectAssetCache {
    project_dir: Option<PathBuf>,
    paths: HashMap<AssetId, PathBuf>,
    names: HashMap<AssetId, String>,
    samples: Mutex<HashMap<AssetId, Option<Arc<SampleAsset>>>>,
    fonts: Mutex<HashMap<AssetId, Option<Arc<SoundFont>>>>,
    infos: Mutex<HashMap<AssetId, Option<rawdawg_sampler::stream::StreamInfo>>>,
    problems: Mutex<Vec<String>>,
    /// The files that could not be loaded, what each was to be (a sample, a SoundFont), and why.
    silent: Mutex<Vec<(AssetId, &'static str, String)>>,
}

impl ProjectAssetCache {
    pub fn new(project_dir: Option<PathBuf>) -> Self {
        Self {
            project_dir,
            paths: HashMap::new(),
            names: HashMap::new(),
            samples: Mutex::new(HashMap::new()),
            fonts: Mutex::new(HashMap::new()),
            infos: Mutex::new(HashMap::new()),
            problems: Mutex::new(Vec::new()),
            silent: Mutex::new(Vec::new()),
        }
    }

    /// Point the cache at a (possibly new) project; keeps decoded data for ids that still resolve.
    pub fn sync(&mut self, project_dir: Option<PathBuf>, project: &Project) {
        if self.project_dir != project_dir {
            self.samples.lock().map(|mut m| m.clear()).ok();
            self.fonts.lock().map(|mut m| m.clear()).ok();
            self.infos.lock().map(|mut m| m.clear()).ok();
            self.project_dir = project_dir;
        }
        self.paths.clear();
        self.names.clear();
        if let Some(dir) = &self.project_dir {
            for a in &project.assets {
                if let Some(p) = rawdawg_project::assets::asset_path(dir, a) {
                    self.paths.insert(a.id.clone(), p);
                    self.names.insert(a.id.clone(), a.source_name.clone());
                }
            }
        }
        self.problems.lock().map(|mut p| p.clear()).ok();
        self.silent.lock().map(|mut p| p.clear()).ok();
    }

    /// Register a decoded sample directly (e.g. right after import) to avoid a second decode.
    pub fn insert_sample(&self, id: AssetId, asset: Arc<SampleAsset>) {
        if let Ok(mut m) = self.samples.lock() {
            m.insert(id, Some(asset));
        }
    }

    /// The file of `id` is another one than was read (it was restored): what is kept of it, also
    /// that it could not be read, goes, and the next use reads the file.
    pub fn forget(&self, id: &AssetId) {
        self.samples.lock().map(|mut m| m.remove(id)).ok();
        self.fonts.lock().map(|mut m| m.remove(id)).ok();
        self.infos.lock().map(|mut m| m.remove(id)).ok();
    }

    pub fn project_dir(&self) -> Option<&PathBuf> {
        self.project_dir.as_ref()
    }

    /// Why the media file `id` could not be loaded as `what`, if that was tried and failed: what
    /// plays it is silent. (`problems` also has remarks about files that do play.)
    pub(crate) fn why_silent(&self, id: &AssetId, what: &str) -> Option<String> {
        self.silent.lock().ok()?.iter().find(|(i, w, _)| i == id && *w == what).map(|(.., why)| why.clone())
    }

    /// What keeps a file that can be read out of memory: its own length, or the total budget.
    fn oversize(&self, id: &AssetId) -> Option<Oversize> {
        let info = self.stream_info(id)?;
        let seconds = info.frames as f64 / f64::from(info.sample_rate.max(1));
        if seconds > RESIDENT_MAX_SECONDS {
            return Some(Oversize::Long { seconds });
        }
        let used: usize = self.samples.lock().map(|m| m.values().flatten().map(|a| a.frames() * a.channels.len()).sum()).unwrap_or(0);
        let need = info.frames as usize * usize::from(info.channels.clamp(1, 2));
        (used + need > RESIDENT_BUDGET_SAMPLES).then_some(Oversize::NoRoom)
    }

    /// Why `holder` ("a sampler"), which needs the whole of an audio file in memory, has nothing
    /// of `id`, for the user; `None` when the file is in memory, or cannot be read at all. Only
    /// audio clips play the others, from disk.
    pub fn too_big_for(&self, id: &AssetId, holder: &str) -> Option<String> {
        if self.samples.lock().is_ok_and(|m| m.contains_key(id)) {
            return None;
        }
        let name = self.name_of(id);
        Some(match self.oversize(id)? {
            Oversize::Long { seconds } => {
                // (rounded up: a file just over the limit does not read as being at it)
                let s = seconds.ceil() as u64;
                format!("{name} lasts {}:{:02}, and {holder} holds up to {:.0} minutes", s / 60, s % 60, RESIDENT_MAX_SECONDS / 60.0)
            }
            Oversize::NoRoom => format!("{name} does not fit into memory beside the project's other samples"),
        })
    }

    /// The name the user knows a media file by; its id when the project has none for it.
    pub(crate) fn name_of(&self, id: &AssetId) -> String {
        self.names.get(id).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| id.as_hex()[..12].to_owned())
    }

    /// A media file that is there and holds no sound at all.
    pub(crate) fn is_empty(&self, id: &AssetId) -> bool {
        self.sample(id).is_some_and(|s| s.frames() == 0)
    }

    /// Note a file that could not be loaded, by the name the user knows.
    fn note_silent(&self, id: &AssetId, what: &'static str, path: &std::path::Path, why: &str) {
        let name = self.names.get(id).filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| path.display().to_string());
        self.silent_because(
            id,
            what,
            if path.exists() { format!("{what} {name} could not be loaded: {why}") } else { format!("{what} {name} is missing from the project folder (relink needed)") },
        );
    }

    /// Note a sound the project plays and has no file of: only its id is known.
    fn note_unknown(&self, id: &AssetId, what: &'static str) {
        self.silent_because(id, what, format!("{what} {} is missing from the project (relink needed)", &id.as_hex()[..12]));
    }

    fn silent_because(&self, id: &AssetId, what: &'static str, msg: String) {
        if let Ok(mut p) = self.silent.lock()
            && !p.iter().any(|(i, w, _)| i == id && *w == what)
        {
            p.push((id.clone(), what, msg.clone()));
        }
        self.note(msg);
    }

    fn note(&self, msg: String) {
        if let Ok(mut p) = self.problems.lock()
            && !p.contains(&msg)
        {
            p.push(msg);
        }
    }
}

/// Why an audio file is not kept in memory as a whole.
enum Oversize {
    Long { seconds: f64 },
    NoRoom,
}

impl AssetResolver for ProjectAssetCache {
    fn sample(&self, id: &AssetId) -> Option<Arc<SampleAsset>> {
        if let Ok(m) = self.samples.lock()
            && let Some(v) = m.get(id)
        {
            return v.clone();
        }
        // (audio clips play such a file from disk)
        if self.oversize(id).is_some() {
            return None;
        }
        let result = match self.paths.get(id) {
            Some(path) => match rawdawg_sampler::decode_file(path) {
                Ok(a) => Some(match self.names.get(id) {
                    Some(n) if !n.is_empty() => Arc::new(SampleAsset { name: n.clone(), sample_rate: a.sample_rate, channels: a.channels.clone() }),
                    _ => a,
                }),
                Err(e) => {
                    self.note_silent(id, "sample", path, &e.to_string());
                    None
                }
            },
            None => {
                self.note_unknown(id, "sample");
                None
            }
        };
        if let Ok(mut m) = self.samples.lock() {
            m.insert(id.clone(), result.clone());
        }
        result
    }

    fn stream_info(&self, id: &AssetId) -> Option<rawdawg_sampler::stream::StreamInfo> {
        if let Ok(m) = self.infos.lock()
            && let Some(v) = m.get(id)
        {
            return v.clone();
        }
        let result = self.paths.get(id).and_then(|path| match rawdawg_sampler::stream::probe(path) {
            Ok(info) => Some(info),
            Err(e) => {
                self.note(format!("{} could not be probed: {e}", path.display()));
                None
            }
        });
        if let Ok(mut m) = self.infos.lock() {
            m.insert(id.clone(), result.clone());
        }
        result
    }

    fn soundfont(&self, id: &AssetId) -> Option<Arc<SoundFont>> {
        if let Ok(m) = self.fonts.lock()
            && let Some(v) = m.get(id)
        {
            return v.clone();
        }
        let result = match self.paths.get(id) {
            Some(path) => match std::fs::read(path).map_err(|e| e.to_string()).and_then(|bytes| rawdawg_sampler::sf2::parse(&bytes).map_err(|e| e.to_string())) {
                Ok(f) => {
                    for w in f.warnings() {
                        self.note(format!("SoundFont {}: {w}", f.name));
                    }
                    Some(Arc::new(f))
                }
                Err(e) => {
                    self.note_silent(id, "SoundFont", path, &e);
                    None
                }
            },
            None => {
                self.note_unknown(id, "SoundFont");
                None
            }
        };
        if let Ok(mut m) = self.fonts.lock() {
            m.insert(id.clone(), result.clone());
        }
        result
    }

    fn problems(&self) -> Vec<String> {
        self.problems.lock().map(|p| p.clone()).unwrap_or_default()
    }
}
