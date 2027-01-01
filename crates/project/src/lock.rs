//! Advisory single-writer project lock (`recovery/lock.json`): pid, host and time. A
//! second opener sees the holder and opens read-only unless it takes the lock over; a
//! stale lock is reclaimed: on this host one whose process is gone, whose pid was reused or
//! that was written before the last boot (however old or young it is); from another host one
//! older than `STALE_AFTER`.
//!
//! The folders of never-saved projects lie side by side in rawDAWg's per-user area, and windows
//! recover, take over and delete them. There, taking a lock, letting go of it and deleting the folder
//! are each one step for every other window: they happen under one OS file lock ([`WORKING_GUARD`]).
//! So nobody can take a folder that is being deleted, and of two that want one, one gets it. That goes by
//! which folder it is, not by the path or by whose it is ([`ProjectLock::acquire_beside`]).

use crate::place::{Born, FolderId};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const LOCK_FILE: &str = "recovery/lock.json";
pub const STALE_AFTER: Duration = Duration::from_secs(6 * 3600);
/// The file beside the never-saved projects' folders whose OS lock is held while one of them changes
/// hands or is deleted. It is empty and stays.
pub const WORKING_GUARD: &str = "folders.lock";
/// The file in a never-saved project's folder that says rawDAWg made it for one: it holds the folder's
/// name and what tells that folder from any other ([`mark_for`]). Only the folder it was written for is ever
/// deleted ([`ProjectLock::end_working`]). That a folder lies in the per-user area is no proof: a saved
/// project can be mounted there (review 6577347864), and so can a backup, which has a copy of the file
/// (review 6578706738).
pub const WORKING_MARK: &str = "never-saved";
/// How long another window may hold [`WORKING_GUARD`] (it deletes a folder) before we give up.
const GUARD_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    pub pid: u32,
    pub host: String,
    pub acquired_unix_ms: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("project is open elsewhere (pid {} on {} since {} ms)", .0.pid, .0.host, .0.acquired_unix_ms)]
    Held(LockInfo),
    #[error("could not write the lock: {0}")]
    Io(String),
    #[error("{} is gone: another rawDAWg window saved or discarded that project", .0.display())]
    Gone(PathBuf),
    #[error("another rawDAWg window is busy in {}", .0.display())]
    Busy(PathBuf),
}

pub struct ProjectLock {
    path: PathBuf,
    pub info: LockInfo,
    /// Of a never-saved project's folder: this session may end it ([`ProjectLock::end_working`]).
    working: bool,
    /// The folder's path in the per-user area, if it is in there: it changes hands under that guard.
    guarded: Option<PathBuf>,
}

/// What became of a never-saved project's folder ([`ProjectLock::end_working`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Deleted,
    /// It stays, and nobody holds it.
    Stays,
    /// It stays, and nobody holds it: nothing says that rawDAWg made it ([`WORKING_MARK`]), so what is in
    /// it is not ours to delete.
    NotMade,
    /// Nothing in it was touched: another window has taken it over, or it could not be told.
    NotOurs,
}

/// What [`WORKING_MARK`] holds in the folder `born`, called `name`.
fn mark_for(name: &std::ffi::OsStr, born: &Born) -> String {
    format!("{}\n{} {}\n", name.to_string_lossy(), born.index, born.made_ns)
}

/// Whether `mark` was written for the folder `born`, called `name`, in an area on the file system
/// `area_volume`. A folder that is made there is on the same one: another one's is mounted, and may be a
/// snapshot, in which a folder has the number and the time of the one it shows.
fn marks(mark: &[u8], name: &std::ffi::OsStr, born: &Born, area_volume: u64) -> bool {
    born.volume == area_volume && mark == mark_for(name, born).as_bytes()
}

/// Whether the folder `dir` is one that rawDAWg made there for a never-saved project ([`WORKING_MARK`]).
/// Not where the file system does not tell when a folder was made.
pub fn is_made_working(dir: &Path) -> bool {
    let (Ok(mark), Some(name), Some(area)) = (std::fs::read(dir.join(WORKING_MARK)), dir.file_name(), dir.parent()) else { return false };
    let (Some(born), Some(area)) = (Born::of(dir), FolderId::at(area)) else { return false };
    marks(&mark, name, &born, area.volume())
}

/// Mark the folder `dir`, which was just made for a never-saved project. (Where the file system does not
/// tell enough of it there is no mark, and the folder stays when the project is done.)
fn mark_working(dir: &Path) -> std::io::Result<()> {
    match (dir.file_name(), Born::of(dir)) {
        (Some(name), Some(born)) => std::fs::write(dir.join(WORKING_MARK), mark_for(name, &born)),
        _ => Ok(()),
    }
}

/// The path in `area` of the folder that `dir` leads to, if it is one of those there: by its identity, so
/// whichever path `dir` is. (A link in there to another folder is none.)
pub fn folder_in(area: &Path, dir: &Path) -> Option<PathBuf> {
    let id = FolderId::at(dir)?;
    let folders = std::fs::read_dir(area).ok()?.flatten();
    folders.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).find(|folder| FolderId::at(folder).as_ref() == Some(&id))
}

/// The guard of the never-saved projects' folders, held until dropped. `None` where the file system
/// has no such locks, or the area cannot be written into: it goes on without, as before there was one.
struct WorkingGuard {
    _held: Option<std::fs::File>,
}

impl WorkingGuard {
    fn hold(dir: &Path, wait: Duration) -> Result<Self, LockError> {
        let area = dir.parent().unwrap_or(Path::new("."));
        let Ok(file) = std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(area.join(WORKING_GUARD)) else { return Ok(Self { _held: None }) };
        let started = std::time::Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _held: Some(file) }),
                Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < wait => std::thread::sleep(Duration::from_millis(5)),
                Err(std::fs::TryLockError::WouldBlock) => return Err(LockError::Busy(area.to_path_buf())),
                Err(std::fs::TryLockError::Error(_)) => return Ok(Self { _held: None }),
            }
        }
    }
}

/// This machine's name as the lock records it, read from the system and not from a shell
/// variable: `HOSTNAME` is exported to some windows of a desktop session and not to others, and
/// a lock is judged by its process only when both name the machine alike (`is_live`). Read once.
pub fn hostname() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        #[cfg(target_os = "linux")]
        if let Ok(n) = std::fs::read_to_string("/proc/sys/kernel/hostname")
            && !n.trim().is_empty()
        {
            return n.trim().to_owned();
        }
        // (Windows sets COMPUTERNAME for every process)
        std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "unknown host".into())
    })
    .clone()
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_millis() as u64).unwrap_or(0)
}

/// How far process start and boot times may lag a lock's own time stamp (coarse clocks, small
/// wall-clock adjustments) before a pid counts as reused.
const CLOCK_MARGIN_MS: u64 = 30_000;

/// Whether `info` still plausibly guards a live process. On this machine the process itself
/// decides (whether it runs and started before the record), however old the record is: a
/// project open all day stays held. Another machine's record can only be judged by its age: it
/// counts as live until it is older than `STALE_AFTER`.
pub fn is_live(info: &LockInfo) -> bool {
    is_live_at(info, now_ms())
}

/// `is_live` at the time `now` (unix ms): only the record's age is measured against it; when
/// this machine and its processes started is always read from the system.
fn is_live_at(info: &LockInfo, now: u64) -> bool {
    let fresh = now.saturating_sub(info.acquired_unix_ms) <= STALE_AFTER.as_millis() as u64;
    if info.host != hostname() {
        return fresh; // another machine: nothing to check here, the age rule decides
    }
    if info.pid == std::process::id() {
        return false; // our own earlier lock (crash in this process id is not possible)
    }
    // written before this machine last started: whatever runs under that pid now is another process
    if boot_unix_ms().is_some_and(|boot| info.acquired_unix_ms.saturating_add(CLOCK_MARGIN_MS) < boot) {
        return false;
    }
    match process_start_unix_ms(info.pid) {
        ProcessState::Gone => false,
        // started after the lock was written: the pid was reused by another program
        ProcessState::StartedAt(ms) => ms <= info.acquired_unix_ms.saturating_add(CLOCK_MARGIN_MS),
        ProcessState::Unknown => fresh, // running, start unknown (or not ours to query): the age tells
    }
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
enum ProcessState {
    Gone,
    StartedAt(u64),
    Unknown,
}

/// When this machine started (unix ms), where the OS tells.
#[cfg(target_os = "linux")]
fn boot_unix_ms() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let secs: u64 = stat.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
    Some(secs * 1000)
}

/// Linux: `/proc/<pid>/stat` field 22 is the start time in clock ticks after boot (USER_HZ,
/// 100 on every architecture rawDAWg targets).
#[cfg(target_os = "linux")]
fn process_start_unix_ms(pid: u32) -> ProcessState {
    const USER_HZ: u64 = 100;
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return if Path::new(&format!("/proc/{pid}")).exists() { ProcessState::Unknown } else { ProcessState::Gone };
    };
    // the command name (field 2) is in parentheses and may hold spaces: count after the last ')'
    let ticks = stat.rfind(')').and_then(|i| stat[i + 1..].split_whitespace().nth(22 - 3)).and_then(|t| t.parse::<u64>().ok());
    match (ticks, boot_unix_ms()) {
        (Some(t), Some(boot)) => ProcessState::StartedAt(boot + t * 1000 / USER_HZ),
        _ => ProcessState::Unknown,
    }
}

#[cfg(target_os = "windows")]
fn boot_unix_ms() -> Option<u64> {
    // SAFETY: GetTickCount64 takes no arguments and only reads the system tick count.
    let up = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    now_ms().checked_sub(up)
}

/// Windows: whether `pid` still runs and when it was created. A process we may not query counts
/// as running: the safe side for a lock.
#[cfg(target_os = "windows")]
fn process_start_unix_ms(pid: u32) -> ProcessState {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, FILETIME, GetLastError, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: OpenProcess takes plain values and returns a process handle or null; a non-null
    // handle is only passed to GetExitCodeProcess and GetProcessTimes (which write into locals we
    // own and outlive the calls) and then closed exactly once before returning. GetLastError reads
    // this thread's error code.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return if GetLastError() == ERROR_ACCESS_DENIED { ProcessState::Unknown } else { ProcessState::Gone };
        }
        let mut code = 0u32;
        let exited = GetExitCodeProcess(handle, &mut code) != 0 && code != STILL_ACTIVE as u32;
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
        let timed = GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) != 0;
        CloseHandle(handle);
        if exited {
            return ProcessState::Gone;
        }
        // FILETIME: 100 ns intervals since 1601-01-01
        let since_1601 = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        match since_1601.checked_sub(116_444_736_000_000_000) {
            Some(t) if timed => ProcessState::StartedAt(t / 10_000),
            _ => ProcessState::Unknown,
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn boot_unix_ms() -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn process_start_unix_ms(_pid: u32) -> ProcessState {
    ProcessState::Unknown
}

impl ProjectLock {
    pub fn read(dir: &Path) -> Option<LockInfo> {
        let bytes = std::fs::read(dir.join(LOCK_FILE)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Take the lock of the project in `dir`; `force` takes over a live holder (the user's
    /// explicit choice). Only of a project that is there: it is checked before anything is
    /// written, and nothing is made outside it, so a project folder that is gone (moved aside by
    /// a replace, renamed, deleted) is never made again at its name. Writing inside the project
    /// is all it needs (nothing is made beside it).
    pub fn acquire(dir: &Path, force: bool) -> Result<Self, LockError> {
        Self::acquire_beside(None, dir, force)
    }

    /// [`Self::acquire`], of a project that may be one of the folders in the per-user `area`, by whatever
    /// path: then its lock changes hands as that of any folder there, or a window that has it by its path in
    /// the area could let go of ours. So it is for every folder that lies there, also one that rawDAWg cannot
    /// tell it made ([`is_made_working`]), which is only about what may be deleted (review 6580571279).
    pub fn acquire_beside(area: Option<&Path>, dir: &Path, force: bool) -> Result<Self, LockError> {
        let guarded = area.and_then(|area| folder_in(area, dir));
        let _guard = guarded.as_deref().map(|shown| WorkingGuard::hold(shown, GUARD_WAIT)).transpose()?;
        if !dir.join(crate::persist::PROJECT_FILE).is_file() {
            return Err(LockError::Io(format!("{} is not a project folder (any more)", dir.display())));
        }
        let mut lock = Self::write(dir, force, LockInfo::ours())?;
        lock.guarded = guarded;
        Ok(lock)
    }

    /// Take the lock of this session's per-user working folder (a never-saved project's), made if
    /// missing. Not for a folder the user chose: those are projects, locked with `acquire`.
    pub fn acquire_working(dir: &Path, force: bool) -> Result<Self, LockError> {
        if let Some(area) = dir.parent() {
            std::fs::create_dir_all(area).map_err(|e| LockError::Io(e.to_string()))?;
        }
        let _guard = WorkingGuard::hold(dir, GUARD_WAIT)?;
        match std::fs::create_dir(dir) {
            Ok(()) => mark_working(dir).map_err(|e| LockError::Io(e.to_string()))?,
            // (one that was there already is not marked: it need not be ours)
            Err(_) if dir.is_dir() => {}
            Err(e) => return Err(LockError::Io(e.to_string())),
        }
        Self::write(dir, force, LockInfo::ours()).map(|lock| lock.of_working(dir))
    }

    /// Take the lock of the working folder that another session left, or has: only of one that is
    /// there. One that was deleted meanwhile is never made again.
    pub fn acquire_left(dir: &Path, force: bool) -> Result<Self, LockError> {
        Self::acquire_left_as(dir, force, LockInfo::ours())
    }

    fn acquire_left_as(dir: &Path, force: bool, info: LockInfo) -> Result<Self, LockError> {
        if !dir.is_dir() {
            return Err(LockError::Gone(dir.to_path_buf()));
        }
        let _guard = WorkingGuard::hold(dir, GUARD_WAIT)?;
        if !dir.is_dir() {
            return Err(LockError::Gone(dir.to_path_buf()));
        }
        Self::write(dir, force, info).map(|lock| lock.of_working(dir))
    }

    /// This lock, of the never-saved project's folder `dir`.
    fn of_working(mut self, dir: &Path) -> Self {
        (self.working, self.guarded) = (true, Some(dir.to_path_buf()));
        self
    }

    /// This lock, of a project that was just put in its place: it changes hands like those of the other
    /// folders in the per-user `area`, if that place is in there ([`Self::acquire_beside`]).
    pub fn guarded_in(mut self, area: Option<&Path>) -> Self {
        self.guarded = area.zip(self.path.parent().and_then(Path::parent)).and_then(|(area, dir)| folder_in(area, dir));
        self
    }

    /// Clear up in the folder (`clear`), unless another window has taken it over. In one that lies in the
    /// per-user area nobody can take it meanwhile; a saved project's elsewhere is not asked about, as its lock
    /// has no such guard.
    pub fn clear_up(&self, clear: impl FnOnce()) {
        let Some(shown) = &self.guarded else { return clear() };
        let Ok(_guard) = WorkingGuard::hold(shown, GUARD_WAIT) else { return };
        let ours = self.path.parent().and_then(Path::parent).is_some_and(|dir| Self::read(dir).as_ref() == Some(&self.info));
        if ours {
            clear();
        }
    }

    /// This session is done with its working folder. While it is certainly ours, and nobody can take
    /// it, `finish` clears up in it and answers whether it has to stay; else it is deleted, if rawDAWg
    /// made it ([`WORKING_MARK`]), and only then let go. Nothing in it is touched when another window has
    /// taken it over.
    pub fn end_working(self, finish: impl FnOnce(&Path) -> bool) -> Ended {
        self.end_working_within(finish, GUARD_WAIT)
    }

    fn end_working_within(mut self, finish: impl FnOnce(&Path) -> bool, wait: Duration) -> Ended {
        let Some(dir) = self.path.parent().and_then(Path::parent).map(Path::to_path_buf).filter(|_| self.working) else { return Ended::NotOurs };
        let guard = WorkingGuard::hold(&dir, wait);
        // (from here the record goes under this guard, or stays)
        self.guarded = None;
        if guard.is_err() {
            // it stays with its record, like that of a crash: the next start offers it
            self.path = PathBuf::new();
            return Ended::NotOurs;
        }
        if Self::read(&dir).as_ref() != Some(&self.info) {
            return Ended::NotOurs;
        }
        if finish(&dir) {
            return self.let_go(Ended::Stays);
        }
        if !is_made_working(&dir) {
            return self.let_go(Ended::NotMade);
        }
        let _ = std::fs::remove_dir_all(&dir);
        self.let_go(Ended::Deleted)
    }

    /// Remove our record (the caller holds the guard and has looked that it is ours).
    fn let_go(&mut self, ended: Ended) -> Ended {
        let _ = std::fs::remove_file(std::mem::take(&mut self.path));
        ended
    }

    fn write(dir: &Path, force: bool, info: LockInfo) -> Result<Self, LockError> {
        let path = dir.join(LOCK_FILE);
        if let Some(existing) = Self::read(dir)
            && is_live(&existing)
            && !force
        {
            return Err(LockError::Held(existing));
        }
        crate::persist::make_dirs_in(dir, crate::persist::RECOVERY_DIR).map_err(|e| LockError::Io(format!("{}: {e}", dir.display())))?;
        std::fs::write(&path, serde_json::to_vec_pretty(&info).map_err(|e| LockError::Io(e.to_string()))?).map_err(|e| LockError::Io(e.to_string()))?;
        Ok(Self { path, info, working: false, guarded: None })
    }
}

impl LockInfo {
    fn ours() -> Self {
        Self { pid: std::process::id(), host: hostname(), acquired_unix_ms: now_ms() }
    }
}

impl ProjectLock {
    /// Take the lock of a folder nobody holds, atomically: the lock file is created only if none
    /// is there (a fresh Save As target has none; a writer that got there first does). Unlike
    /// `acquire`, a stale lock is not taken over.
    pub fn reserve(dir: &Path) -> Result<Self, LockError> {
        use std::io::Write;
        let path = dir.join(LOCK_FILE);
        crate::persist::make_dirs_in(dir, crate::persist::RECOVERY_DIR).map_err(|e| LockError::Io(format!("{}: {e}", dir.display())))?;
        let mut f = match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(LockError::Held(Self::read(dir).unwrap_or(LockInfo { pid: 0, host: "another rawDAWg".into(), acquired_unix_ms: 0 })));
            }
            Err(e) => return Err(LockError::Io(e.to_string())),
        };
        let lock = Self { path, info: LockInfo::ours(), working: false, guarded: None };
        f.write_all(&serde_json::to_vec_pretty(&lock.info).map_err(|e| LockError::Io(e.to_string()))?).and_then(|()| f.sync_all()).map_err(|e| LockError::Io(e.to_string()))?;
        Ok(lock)
    }

    /// The locked folder was renamed to `dir` (with the lock file in it): this lock now guards it.
    pub(crate) fn moved_to(&mut self, dir: &Path) {
        self.path = dir.join(LOCK_FILE);
    }
}

impl Drop for ProjectLock {
    fn drop(&mut self) {
        let Some(dir) = self.path.parent().and_then(Path::parent) else { return };
        let Ok(_guard) = self.guarded.as_deref().map(|shown| WorkingGuard::hold(shown, GUARD_WAIT)).transpose() else { return };
        if Self::read(dir).as_ref() == Some(&self.info) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child process that runs until killed.
    fn sleeper() -> std::process::Child {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = std::process::Command::new("ping");
            c.args(["-n", "60", "127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = std::process::Command::new("sleep");
            c.arg("60");
            c
        };
        cmd.stdout(std::process::Stdio::null()).spawn().expect("start a sleeping child process")
    }

    #[test]
    fn a_running_process_holds_the_lock_and_a_dead_or_reused_pid_does_not() {
        let mut child = sleeper();
        let lock = LockInfo { pid: child.id(), host: hostname(), acquired_unix_ms: now_ms() };
        assert!(is_live(&lock), "a running process on this machine holds its lock");
        // the same pid stamped an hour before that process started: the pid was reused
        let reused = LockInfo { acquired_unix_ms: now_ms() - 3_600_000, ..lock.clone() };
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        assert!(!is_live(&reused), "a process started after the lock is not its holder");
        // another machine's lock is honoured until it is stale
        assert!(is_live(&LockInfo { host: format!("{}-elsewhere", hostname()), ..reused.clone() }));
        let old = LockInfo { host: format!("{}-elsewhere", hostname()), acquired_unix_ms: now_ms() - STALE_AFTER.as_millis() as u64 - 1000, ..lock.clone() };
        assert!(!is_live(&old), "another machine's lock older than STALE_AFTER");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!is_live(&lock), "the process is gone");
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn a_lock_written_before_the_machine_started_is_stale() {
        let boot = boot_unix_ms().expect("boot time");
        assert!(boot < now_ms() && boot > now_ms() - 400 * 86_400_000, "a plausible boot time: {boot}");
        let mut child = sleeper();
        // our running child's pid, but stamped before the boot: not the same process
        let lock = LockInfo { pid: child.id(), host: hostname(), acquired_unix_ms: boot.saturating_sub(CLOCK_MARGIN_MS + 60_000) };
        assert!(!is_live(&lock));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_host_is_the_machine_name_not_a_shell_variable() {
        let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        assert_eq!(hostname(), name.trim());
    }

    #[test]
    fn a_running_holder_on_this_machine_keeps_its_lock_however_old_its_record() {
        let mut child = sleeper();
        std::thread::sleep(Duration::from_millis(50));
        let record = LockInfo { pid: child.id(), host: hostname(), acquired_unix_ms: now_ms() };
        // seven hours later (the session ran all day): only the record's age moves on, the
        // machine's and the process's start times are the real ones
        let later = record.acquired_unix_ms + 7 * 3_600_000;
        let here = is_live_at(&record, later);
        // another machine's record of that age is stale
        let elsewhere = is_live_at(&LockInfo { host: format!("{}-elsewhere", hostname()), ..record.clone() }, later);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(here, "this machine's running holder keeps it");
        assert!(!elsewhere);
        assert!(!is_live_at(&record, later), "and lets go once its process is gone");
    }

    #[test]
    fn a_crashed_holder_leaves_a_lock_that_the_next_open_takes() {
        let dir = std::env::temp_dir().join(format!("rawdawg-lock-crash-{}", now_ms())).join("Song.rawdawg");
        std::fs::create_dir_all(dir.join("recovery")).unwrap();
        std::fs::write(dir.join(crate::persist::PROJECT_FILE), "{}").unwrap();
        let mut child = sleeper();
        let info = LockInfo { pid: child.id(), host: hostname(), acquired_unix_ms: now_ms() };
        std::fs::write(dir.join(LOCK_FILE), serde_json::to_vec(&info).unwrap()).unwrap();
        assert!(matches!(ProjectLock::acquire(&dir, false), Err(LockError::Held(_))), "held while that process runs");
        child.kill().unwrap();
        child.wait().unwrap();
        let taken = ProjectLock::acquire(&dir, false).expect("a dead holder's lock is reclaimed without asking");
        assert_eq!(ProjectLock::read(&dir), Some(taken.info.clone()));
        drop(taken);
        assert!(ProjectLock::read(&dir).is_none(), "released on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two windows, by the processes they would run in, and a folder that a third left in a crash.
    fn two_windows() -> ([std::process::Child; 2], PathBuf, LockInfo) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let area = std::env::temp_dir().join(format!("rawdawg-lock-working-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&area);
        std::fs::create_dir_all(&area).unwrap();
        let crashed = LockInfo { acquired_unix_ms: 1, ..LockInfo::ours() };
        ([sleeper(), sleeper()], area, crashed)
    }

    fn of(window: &std::process::Child) -> LockInfo {
        LockInfo { pid: window.id(), ..LockInfo::ours() }
    }

    fn left_folder(area: &Path, name: String, crashed: Option<&LockInfo>) -> PathBuf {
        let dir = area.join(name);
        std::fs::create_dir_all(dir.join("recovery/takes")).unwrap();
        std::fs::write(dir.join(crate::persist::PROJECT_FILE), "{}").unwrap();
        mark_working(&dir).unwrap();
        for i in 0..20 {
            std::fs::write(dir.join(format!("recovery/takes/{i}.wav")), "sound").unwrap();
        }
        if let Some(crashed) = crashed {
            std::fs::write(dir.join(LOCK_FILE), serde_json::to_vec(crashed).unwrap()).unwrap();
        }
        dir
    }

    #[test]
    fn of_two_windows_that_want_a_left_folder_one_gets_it() {
        // review of 2026-12-31 (6572903175): both read that nobody held it, then both wrote their lock
        let (mut windows, area, crashed) = two_windows();
        for round in 0..200 {
            let dir = left_folder(&area, format!("{round}.rawdawg"), (round % 2 == 0).then_some(&crashed));
            let start = std::sync::Barrier::new(2);
            let got: Vec<_> = std::thread::scope(|s| {
                let both = [0, 1].map(|w| {
                    let (dir, start, info) = (&dir, &start, of(&windows[w]));
                    s.spawn(move || {
                        start.wait();
                        ProjectLock::acquire_left_as(dir, false, info)
                    })
                });
                both.into_iter().map(|t| t.join().unwrap()).collect()
            });
            let held: Vec<_> = got.iter().filter_map(|r| r.as_ref().ok()).collect();
            assert_eq!(held.len(), 1, "{round}");
            assert!(got.iter().any(|r| matches!(r, Err(LockError::Held(by)) if *by == held[0].info)), "{round}");
            assert_eq!(ProjectLock::read(&dir).as_ref(), Some(&held[0].info));
        }
        windows.iter_mut().for_each(|w| (w.kill().unwrap(), w.wait().unwrap()).0);
        let _ = std::fs::remove_dir_all(area);
    }

    #[test]
    fn a_left_folder_is_recovered_whole_or_deleted_and_never_both() {
        let (mut windows, area, crashed) = two_windows();
        for round in 0..150 {
            let dir = left_folder(&area, format!("{round}.rawdawg"), Some(&crashed));
            // held from before the other one looks, or not; it stays, or is deleted
            let (first, stays) = (round % 3 != 0, round % 5 == 0);
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                let discard = s.spawn(|| {
                    let before = first.then(|| ProjectLock::acquire_left_as(&dir, false, of(&windows[0])).unwrap());
                    start.wait();
                    let lock = before.or_else(|| ProjectLock::acquire_left_as(&dir, false, of(&windows[0])).ok())?;
                    Some(lock.end_working(|_| stays))
                });
                start.wait();
                let recovered = loop {
                    match ProjectLock::acquire_left_as(&dir, false, of(&windows[1])) {
                        Ok(lock) => break Some(lock),
                        Err(LockError::Held(by)) => assert_eq!(by.pid, windows[0].id()),
                        Err(LockError::Gone(_)) => break None,
                        Err(e) => panic!("{round}: {e}"),
                    }
                };
                // (whoever has it now has all of it, and keeps it)
                let discarded = discard.join().unwrap();
                match &recovered {
                    Some(lock) => {
                        assert!(matches!(discarded, None | Some(Ended::Stays)), "{round}: {discarded:?}");
                        assert_eq!(ProjectLock::read(&dir).as_ref(), Some(&lock.info), "{round}");
                        assert!(dir.join(crate::persist::PROJECT_FILE).is_file() && std::fs::read_dir(dir.join("recovery/takes")).unwrap().count() == 20, "{round}");
                    }
                    None => assert!(discarded == Some(Ended::Deleted) && !dir.exists(), "{round}: {discarded:?}"),
                }
            });
        }
        windows.iter_mut().for_each(|w| (w.kill().unwrap(), w.wait().unwrap()).0);
        let _ = std::fs::remove_dir_all(area);
    }

    #[test]
    fn a_folder_in_the_area_changes_hands_in_one_way_by_every_path() {
        // review of 2027-01-01 (6580571279): where the file system does not tell when a folder was made it
        // has no mark, and by another path its lock was taken without the guard: while the window that had it
        // by its own ended it, and then let go of the other one's lock
        let (mut windows, area, _) = two_windows();
        let wait = Duration::from_millis(200);
        for marked in [true, false] {
            let dir = area.join(format!("Mine {marked}.rawdawg"));
            let by_another = area.join("..").join(area.file_name().unwrap()).join(dir.file_name().unwrap());
            let take_over = || ProjectLock::acquire_beside(Some(&area), &by_another, true);
            for stays in [true, false] {
                let mine = ProjectLock::acquire_working(&dir, false).unwrap();
                std::fs::write(dir.join(crate::persist::PROJECT_FILE), "{}").unwrap();
                if !marked {
                    let _ = std::fs::remove_file(dir.join(WORKING_MARK));
                }
                let info = mine.info.clone();
                let (ended, theirs) = std::thread::scope(|s| {
                    let mut other = None;
                    let ended = mine.end_working(|dir| {
                        other = Some(s.spawn(take_over));
                        std::thread::sleep(wait);
                        assert_eq!(ProjectLock::read(dir), Some(info), "nobody has it while it is being ended");
                        stays
                    });
                    (ended, other.unwrap().join().unwrap())
                });
                let case = format!("marked: {marked}, stays: {stays}");
                if marked && !stays {
                    assert!(ended == Ended::Deleted && matches!(theirs, Err(LockError::Io(_))) && !dir.exists(), "{case}: gone for both");
                    continue;
                }
                assert_eq!(ended, if stays { Ended::Stays } else { Ended::NotMade }, "{case}");
                let theirs = theirs.unwrap();
                assert_eq!(ProjectLock::read(&dir).as_ref(), Some(&theirs.info), "{case}: theirs now");
                // they let go of it when nobody else is at it
                let busy = WorkingGuard::hold(&dir, GUARD_WAIT).unwrap();
                std::thread::scope(|s| {
                    s.spawn(|| drop(theirs));
                    std::thread::sleep(wait);
                    assert!(ProjectLock::read(&dir).is_some(), "{case}");
                    drop(busy);
                });
                assert!(ProjectLock::read(&dir).is_none(), "{case}");
                // what this session leaves there goes only while it is its own, and nobody takes it meanwhile
                let here = take_over().unwrap();
                let cleared = std::sync::atomic::AtomicBool::new(false);
                let clear = || cleared.store(true, std::sync::atomic::Ordering::SeqCst);
                let busy = WorkingGuard::hold(&dir, GUARD_WAIT).unwrap();
                std::thread::scope(|s| {
                    s.spawn(|| here.clear_up(clear));
                    std::thread::sleep(wait);
                    assert!(!cleared.load(std::sync::atomic::Ordering::SeqCst), "{case}: it waits");
                    drop(busy);
                });
                assert!(cleared.load(std::sync::atomic::Ordering::SeqCst), "{case}");
                let taken = ProjectLock::acquire_left_as(&dir, true, of(&windows[0])).unwrap();
                here.clear_up(|| panic!("not ours"));
                drop((here, taken));
                // by that path it is a saved project, which nothing ends
                assert_eq!(take_over().unwrap().end_working(|_| panic!("not ended")), Ended::NotOurs, "{case}");
            }
        }
        // a folder that is not in there needs no guard, also one that is called like one of them
        let elsewhere = left_folder(&area.join("other"), "Mine false.rawdawg".into(), None);
        let busy = WorkingGuard::hold(&area.join("Mine false.rawdawg"), GUARD_WAIT).unwrap();
        assert!(folder_in(&area, &elsewhere).is_none() && folder_in(&area, &area).is_none() && folder_in(&area, &area.join("none")).is_none());
        drop(ProjectLock::acquire_beside(Some(&area), &elsewhere, false).unwrap());
        drop(busy);
        windows.iter_mut().for_each(|w| (w.kill().unwrap(), w.wait().unwrap()).0);
        let _ = std::fs::remove_dir_all(area);
    }

    #[test]
    fn the_mark_is_for_the_one_folder_it_was_written_for() {
        let (name, born) = (std::ffi::OsStr::new("A.rawdawg"), Born { volume: 1, index: 2, made_ns: 3 });
        let mark = mark_for(name, &born);
        assert!(marks(mark.as_bytes(), name, &born, 1));
        // another name; a copy; a later folder that got the number of a deleted one; and one in a snapshot of
        // the file system, which is the same but for where it is
        assert!(!marks(mark.as_bytes(), std::ffi::OsStr::new("B.rawdawg"), &born, 1));
        assert!(!marks(mark.as_bytes(), name, &Born { index: 4, ..born.clone() }, 1));
        assert!(!marks(mark.as_bytes(), name, &Born { made_ns: 4, ..born.clone() }, 1));
        assert!(!marks(mark.as_bytes(), name, &Born { volume: 5, ..born.clone() }, 1));
        // (the device number of all of it can change with a restart)
        assert!(marks(mark.as_bytes(), name, &Born { volume: 5, ..born }, 5));
    }

    #[test]
    fn a_working_folder_is_ended_only_by_the_one_who_has_it() {
        let (mut windows, area, _) = two_windows();
        let dir = area.join("Mine.rawdawg");
        let mine = ProjectLock::acquire_working(&dir, false).unwrap();
        // taken over: nothing is touched, and its lock stays
        let theirs = ProjectLock::acquire_left_as(&dir, true, of(&windows[0])).unwrap();
        assert_eq!(mine.end_working(|_| panic!("not ours")), Ended::NotOurs);
        assert_eq!(ProjectLock::read(&dir).as_ref(), Some(&theirs.info));
        // it stays, let go of
        assert_eq!(theirs.end_working(|at| at == dir), Ended::Stays);
        assert!(dir.is_dir() && ProjectLock::read(&dir).is_none());
        // another window that never lets go of the guard: it is left like after a crash
        let mine = ProjectLock::acquire_left(&dir, false).unwrap();
        let info = mine.info.clone();
        let busy = WorkingGuard::hold(&dir, GUARD_WAIT).unwrap();
        assert_eq!(mine.end_working_within(|_| panic!("not certain"), Duration::from_millis(50)), Ended::NotOurs);
        assert_eq!(ProjectLock::read(&dir), Some(info));
        drop(busy);
        // let go by dropping it, and deleted
        drop(ProjectLock::acquire_left(&dir, false).unwrap());
        assert!(ProjectLock::read(&dir).is_none());
        assert_eq!(ProjectLock::acquire_left(&dir, false).unwrap().end_working(|_| false), Ended::Deleted);
        assert!(matches!(ProjectLock::acquire_left(&dir, true), Err(LockError::Gone(_))) && !dir.exists());
        // nor is a folder deleted that rawDAWg did not make here: without the mark, or with that of another
        // folder (it is a copy), also when a window took it for its own
        for mark in [None, Some("Mine.rawdawg"), Some("Found.rawdawg"), Some("")] {
            let found = left_folder(&area, "Found.rawdawg".into(), None);
            let own = std::fs::read_to_string(found.join(WORKING_MARK)).unwrap();
            std::fs::remove_file(found.join(WORKING_MARK)).unwrap();
            if let Some(mark) = mark {
                std::fs::write(found.join(WORKING_MARK), if mark == "Mine.rawdawg" { own.replace("Found", "Mine") } else { mark.into() }).unwrap();
            }
            for lock in [ProjectLock::acquire_left, ProjectLock::acquire_working] {
                assert_eq!(lock(&found, false).unwrap().end_working(|_| false), Ended::NotMade, "{mark:?}");
                assert!(ProjectLock::read(&found).is_none() && std::fs::read_dir(found.join("recovery/takes")).unwrap().count() == 20);
            }
            std::fs::remove_dir_all(found).unwrap();
        }
        // nor a copy of one that rawDAWg made, which has the file too, under the same name in its place
        // (review of 2026-12-31, 6578706738)
        let made = area.join("Copied.rawdawg");
        drop(ProjectLock::acquire_working(&made, false).unwrap());
        assert!(is_made_working(&made));
        let backup = area.join("backup").join("Copied.rawdawg");
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::copy(made.join(WORKING_MARK), backup.join(WORKING_MARK)).unwrap();
        std::fs::write(backup.join(crate::persist::PROJECT_FILE), "{}").unwrap();
        assert!(!is_made_working(&backup));
        std::fs::remove_dir_all(&made).unwrap();
        std::fs::rename(&backup, &made).unwrap();
        for lock in [ProjectLock::acquire_left, ProjectLock::acquire_working] {
            assert_eq!(lock(&made, false).unwrap().end_working(|_| false), Ended::NotMade);
            assert!(made.join(crate::persist::PROJECT_FILE).is_file() && ProjectLock::read(&made).is_none());
        }
        // the folder of a project the user saved is never deleted this way
        let saved = left_folder(&area, "Song.rawdawg".into(), None);
        assert_eq!(ProjectLock::acquire(&saved, false).unwrap().end_working(|_| false), Ended::NotOurs);
        assert!(saved.join(crate::persist::PROJECT_FILE).is_file() && ProjectLock::read(&saved).is_none());
        windows.iter_mut().for_each(|w| (w.kill().unwrap(), w.wait().unwrap()).0);
        let _ = std::fs::remove_dir_all(area);
    }
}
