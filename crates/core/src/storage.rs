//! Where the cache lives and how much room separated stems may take: `storage.toml` in the config folder.
//!
//! ```toml
//! cache_dir = "/big/disk/dubplate-cache"   # analysis, waveforms (and stems, unless stems_dir is set)
//! stems_dir = "/other/disk/stems"          # optional
//! stems_max_gb = 50.0                      # optional: no limit when left out
//! ```
//!
//! Everything in the cache can be made again from the music, so a limit only costs time: the stems of the tracks
//! played least recently are deleted first, and separated again when they are next wanted.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::RwLock;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Storage {
    /// The folder for analysis and waveforms (and stems, unless `stems_dir` is set). `None`: the platform's own.
    pub cache_dir: Option<PathBuf>,
    /// The folder for separated stems. `None`: the cache folder.
    pub stems_dir: Option<PathBuf>,
    /// The most the stems may take, in GB (10⁹ bytes). `None`: no limit.
    pub stems_max_gb: Option<f64>,
}

/// The extensions of the files Dubplate keeps in its cache, other than stems.
pub const CACHE_EXTS: [&str; 4] = ["bin", "DAT", "wave", "drums"];
pub const STEMS_EXT: &str = "stems";

static CURRENT: RwLock<Option<Storage>> = RwLock::new(None);

fn settings_path() -> PathBuf {
    crate::paths::config_dir().join("storage.toml")
}

/// `~/x` becomes the home folder's `x` (the file may be written by hand); an empty path is no choice.
fn expand(p: PathBuf) -> Option<PathBuf> {
    let s = p.to_string_lossy();
    if s.trim().is_empty() {
        return None;
    }
    match s.strip_prefix("~/") {
        Some(rest) => Some(crate::paths::home_dir().join(rest)),
        None => Some(p),
    }
}

impl Storage {
    fn tidy(mut self) -> Self {
        self.cache_dir = self.cache_dir.and_then(expand);
        self.stems_dir = self.stems_dir.and_then(expand);
        self.stems_max_gb = self.stems_max_gb.filter(|g| g.is_finite() && *g > 0.0);
        self
    }

    /// The limit in bytes, if there is one.
    pub fn stems_max_bytes(&self) -> Option<u64> {
        self.stems_max_gb.map(|g| (g * 1e9) as u64)
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.cache_dir.clone().unwrap_or_else(|| crate::paths::dirs().cache)
    }

    pub fn stems_dir(&self) -> PathBuf {
        self.stems_dir.clone().unwrap_or_else(|| self.cache_dir())
    }
}

fn load_file() -> Storage {
    match std::fs::read_to_string(settings_path()) {
        Ok(s) => toml::from_str::<Storage>(&s)
            .map_err(|e| log::warn!("storage.toml: {e}; using the default folders"))
            .unwrap_or_default()
            .tidy(),
        Err(_) => Storage::default(),
    }
}

/// The settings in use (read from `storage.toml` the first time).
pub fn current() -> Storage {
    if let Some(s) = CURRENT.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return s.clone();
    }
    let mut w = CURRENT.write().unwrap_or_else(|e| e.into_inner());
    w.get_or_insert_with(load_file).clone()
}

/// Uses `s` from now on and saves it. Files already in the old folders stay there: see [`move_files`].
pub fn set(s: Storage) -> std::io::Result<()> {
    let s = s.tidy();
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(s.clone());
    std::fs::create_dir_all(crate::paths::config_dir())?;
    let text = toml::to_string_pretty(&s).map_err(|e| std::io::Error::other(e.to_string()))?;
    std::fs::write(settings_path(), text)
}

pub fn cache_dir() -> PathBuf {
    current().cache_dir()
}

pub fn stems_dir() -> PathBuf {
    current().stems_dir()
}

/// The files in `dir` with one of `exts`: (path, size, last modified).
fn files_with(dir: &Path, exts: &[&str]) -> Vec<(PathBuf, u64, SystemTime)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .filter_map(|e| {
            let path = e.path();
            let ext = path.extension()?.to_str()?;
            if !exts.contains(&ext) {
                return None;
            }
            let md = e.metadata().ok().filter(|m| m.is_file())?;
            Some((path, md.len(), md.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
        })
        .collect()
}

/// How many stems files there are and how many bytes they take.
pub fn stems_usage() -> (usize, u64) {
    let f = files_with(&stems_dir(), &[STEMS_EXT]);
    (f.len(), f.iter().map(|x| x.1).sum())
}

/// Marks a stems file as just used, so the limit deletes it last. Its time is only ever moved forwards, so the
/// check that the music is not newer than its stems still holds.
pub fn touch(path: &Path) {
    if let Ok(f) = std::fs::File::options().write(true).open(path) {
        let _ = f.set_modified(SystemTime::now());
    }
}

/// Deletes the stems used least recently until they fit the limit, never `keep` (the ones just made). Returns the
/// files deleted and the bytes freed.
pub fn enforce_stems_limit(keep: Option<&Path>) -> (usize, u64) {
    let s = current();
    let Some(max) = s.stems_max_bytes() else { return (0, 0) };
    let mut files = files_with(&s.stems_dir(), &[STEMS_EXT]);
    plan_eviction(&mut files, max, keep)
        .into_iter()
        .filter_map(|(p, size)| match std::fs::remove_file(&p) {
            Ok(()) => {
                log::info!("stems limit: deleted {}", p.display());
                Some(size)
            }
            Err(e) => {
                log::warn!("stems limit: {}: {e}", p.display());
                None
            }
        })
        .fold((0, 0), |(n, b), size| (n + 1, b + size))
}

/// Which files to delete, oldest first, to bring the total to `max` or under.
fn plan_eviction(files: &mut [(PathBuf, u64, SystemTime)], max: u64, keep: Option<&Path>) -> Vec<(PathBuf, u64)> {
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort_by_key(|f| f.2);
    let mut out = Vec::new();
    for (p, size, _) in files.iter() {
        if total <= max {
            break;
        }
        if keep == Some(p.as_path()) {
            continue;
        }
        total -= size;
        out.push((p.clone(), *size));
    }
    out
}

/// Progress of [`move_files`]: files done out of the total (added to, so one can follow several moves).
#[derive(Default)]
pub struct MoveProgress {
    pub done: AtomicUsize,
    pub total: AtomicUsize,
    pub failed: AtomicUsize,
    /// Set by whoever runs the move when it has all been done.
    pub finished: AtomicBool,
}

/// Moves the files with one of `exts` from `from` to `to` (renamed when on the same disk, else copied then deleted).
/// A file already in `to` is kept and the old one deleted: both are only a cache.
pub fn move_files(from: &Path, to: &Path, exts: &[&str], progress: &MoveProgress) -> std::io::Result<()> {
    if same_dir(from, to) {
        return Ok(());
    }
    let files = files_with(from, exts);
    progress.total.fetch_add(files.len(), Ordering::Relaxed);
    std::fs::create_dir_all(to)?;
    for (src, _, _) in files {
        let dst = to.join(src.file_name().unwrap_or_default());
        let res = if dst.exists() {
            std::fs::remove_file(&src)
        } else {
            std::fs::rename(&src, &dst).or_else(|_| copy_then_delete(&src, &dst))
        };
        if let Err(e) = res {
            log::warn!("moving {}: {e}", src.display());
            progress.failed.fetch_add(1, Ordering::Relaxed);
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

fn copy_then_delete(src: &Path, dst: &Path) -> std::io::Result<()> {
    // Copied under another name first, so a copy cut short is never taken for a whole file.
    let part = dst.with_extension("part");
    std::fs::copy(src, &part)?;
    if let Ok(t) = std::fs::metadata(src).and_then(|m| m.modified()) {
        if let Ok(f) = std::fs::File::options().write(true).open(&part) {
            let _ = f.set_modified(t);
        }
    }
    std::fs::rename(&part, dst)?;
    std::fs::remove_file(src)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn the_limit_deletes_the_least_recently_used_first_and_never_the_new_one() {
        let mut files = vec![
            (PathBuf::from("new"), 40, at(1)), // just written, but with the music's old time
            (PathBuf::from("b"), 30, at(20)),
            (PathBuf::from("a"), 30, at(10)),
            (PathBuf::from("c"), 30, at(30)),
        ];
        let out = plan_eviction(&mut files, 80, Some(Path::new("new")));
        let names: Vec<_> = out.iter().map(|x| x.0.to_str().unwrap()).collect();
        assert_eq!(names, ["a", "b"]);
    }

    #[test]
    fn under_the_limit_nothing_goes() {
        let mut files = vec![(PathBuf::from("a"), 30, at(10))];
        assert!(plan_eviction(&mut files, 30, None).is_empty());
    }

    #[test]
    fn a_hand_written_file_may_use_the_home_folder_and_leave_things_out() {
        let s: Storage = toml::from_str("cache_dir = \"~/dj-cache\"\nstems_max_gb = 0").unwrap();
        let s = s.tidy();
        assert_eq!(s.cache_dir, Some(crate::paths::home_dir().join("dj-cache")));
        assert_eq!(s.stems_max_gb, None, "0 means no limit");
        assert_eq!(s.stems_dir(), s.cache_dir());
        assert_eq!(toml::from_str::<Storage>("").unwrap(), Storage::default());
    }

    #[test]
    fn moving_takes_only_the_named_files_and_keeps_what_is_already_there() {
        let base = std::env::temp_dir().join(format!("dubplate-move-{}", std::process::id()));
        let (from, to) = (base.join("from"), base.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("x.wave"), "old").unwrap();
        std::fs::write(from.join("y.bin"), "y").unwrap();
        std::fs::write(from.join("z.stems"), "z").unwrap();
        std::fs::write(from.join("notes.txt"), "n").unwrap();
        std::fs::write(to.join("x.wave"), "kept").unwrap();
        let p = MoveProgress::default();
        move_files(&from, &to, &CACHE_EXTS, &p).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("x.wave")).unwrap(), "kept");
        assert_eq!(std::fs::read_to_string(to.join("y.bin")).unwrap(), "y");
        assert!(!from.join("x.wave").exists() && !from.join("y.bin").exists());
        assert!(from.join("z.stems").exists() && from.join("notes.txt").exists());
        assert_eq!((p.done.load(Ordering::Relaxed), p.total.load(Ordering::Relaxed)), (2, 2));
        let _ = std::fs::remove_dir_all(base);
    }
}
