//! Disk usage analysis and deletion safety rules. Nothing is ever deleted permanently:
//! removal always goes through the Trash (see `trash.rs`).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use rayon::prelude::*;

use crate::dirmap::DirMap;
use crate::{home, tr, trf};

/// Files at least this big appear in the "Large files" list.
const BIG_FILE: u64 = 50 * 1000 * 1000;
/// Files at least this big are remembered for the "Not used lately" analysis.
const TRACK_FILE: u64 = 20 * 1000 * 1000;
const TRACK_KEEP: usize = 4000;

#[derive(Clone, Copy, Default, Debug)]
pub struct DirStat {
    pub size: u64,
    pub files: u64,
    /// Latest modification inside (unix seconds).
    pub modified: i64,
    /// Latest use inside: max(last read, last modification).
    pub used: i64,
    /// Bytes taken by photos, video and music.
    pub media: u64,
}

impl DirStat {
    fn merge(self, b: DirStat) -> DirStat {
        DirStat {
            size: self.size + b.size,
            files: self.files + b.files,
            modified: self.modified.max(b.modified),
            used: self.used.max(b.used),
            media: self.media + b.media,
        }
    }
}

/// A remembered large file.
#[derive(Clone, Debug)]
pub struct FileRec {
    pub size: u64,
    pub path: PathBuf,
    pub modified: i64,
    pub used: i64,
    pub media: bool,
}

/// Scan results, filled in the background.
pub struct ScanShared {
    pub dirs: Mutex<DirMap>,
    pub big: Mutex<Vec<FileRec>>,
    inodes: Mutex<HashSet<(u64, u64)>>,
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub errors: AtomicU64,
    pub done: AtomicBool,
    pub cancel: AtomicBool,
    /// Remember every folder (a full scan) or only add up the total (measuring one item).
    keep_dirs: bool,
}

impl ScanShared {
    fn new() -> ScanShared {
        Self::with_dirs(true)
    }

    pub fn dir(&self, p: &Path) -> Option<DirStat> {
        self.dirs.lock().unwrap().get(p)
    }

    fn with_dirs(keep_dirs: bool) -> ScanShared {
        ScanShared {
            keep_dirs,
            dirs: Mutex::new(DirMap::new()),
            big: Mutex::new(Vec::new()),
            inodes: Mutex::new(HashSet::new()),
            files: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            done: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
        }
    }
}

pub struct Scan {
    pub root: PathBuf,
    pub shared: Arc<ScanShared>,
    pub started: std::time::Instant,
    pub finished_in: Option<std::time::Duration>,
    /// Set when the results were loaded from the cache of an earlier scan (unix time of that scan).
    pub cached_at: Option<i64>,
}

fn make_pool(name: &'static str, background: bool) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(crate::work_threads())
        .thread_name(move |i| format!("macpilot-{name}-{i}"))
        .start_handler(move |_| {
            if background {
                crate::background_qos();
            }
        })
        .build()
        .expect("thread pool")
}

/// Low-priority thread pools. Each kind of work gets its own pool: while macOS shows a permission
/// dialog, file access blocks, and one stalled job must not freeze the others.
pub fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| make_pool("measure", true))
}

pub fn apps_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| make_pool("apps", true))
}

impl Scan {
    pub fn start(root: PathBuf) -> Scan {
        let shared = Arc::new(ScanShared::new());
        let s = shared.clone();
        let r = root.clone();
        std::thread::spawn(move || {
            let mt = fs::symlink_metadata(&r).map(|m| m.mtime()).unwrap_or(0);
            // A pool per scan, so a scan stuck on a permission dialog never blocks a new one.
            // Normal priority: the user is usually waiting for the result.
            make_pool("scan", false).install(|| walk(&s, &r, mt));
            s.done.store(true, Ordering::SeqCst);
        });
        Scan { root, shared, started: std::time::Instant::now(), finished_in: None, cached_at: None }
    }

    /// Results of the last finished scan of `root`, if they were saved (see [`Scan::save_cache`]).
    pub fn load_cache(root: &Path) -> Option<Scan> {
        let data = fs::read(cache_path()).ok()?;
        let (cached_root, at, dirs, big) = cache::decode(&data)?;
        if cached_root != root {
            return None;
        }
        let shared = ScanShared::new();
        shared.files.store(dirs.get(root).map(|d| d.files).unwrap_or(0), Ordering::Relaxed);
        shared.bytes.store(dirs.get(root).map(|d| d.size).unwrap_or(0), Ordering::Relaxed);
        *shared.dirs.lock().unwrap() = dirs;
        *shared.big.lock().unwrap() = big;
        shared.done.store(true, Ordering::Relaxed);
        Some(Scan {
            root: root.to_path_buf(),
            shared: Arc::new(shared),
            started: std::time::Instant::now(),
            finished_in: Some(std::time::Duration::ZERO),
            cached_at: Some(at),
        })
    }

    /// Save a finished scan in the background, so the next launch shows results at once.
    pub fn save_cache(&self) {
        if !self.done() || self.cached_at.is_some() || self.shared.cancel.load(Ordering::Relaxed) {
            return;
        }
        let (shared, root) = (self.shared.clone(), self.root.clone());
        std::thread::spawn(move || {
            let data = {
                let dirs = shared.dirs.lock().unwrap();
                let big = shared.big.lock().unwrap();
                cache::encode(&root, now_unix(), &dirs, &big)
            };
            let path = cache_path();
            let tmp = path.with_extension("tmp");
            if let Some(dir) = path.parent() {
                let _ = fs::create_dir_all(dir);
            }
            if fs::write(&tmp, data).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        });
    }

    pub fn done(&self) -> bool {
        self.shared.done.load(Ordering::Relaxed)
    }

    pub fn dir(&self, p: &Path) -> Option<DirStat> {
        self.shared.dir(p)
    }

    pub fn covers(&self, p: &Path) -> bool {
        p.starts_with(&self.root)
    }

    /// After moving something to the Trash, subtract it from all parent folders.
    pub fn forget(&self, p: &Path, size: u64, files: u64) {
        let mut dirs = self.shared.dirs.lock().unwrap();
        dirs.remove_tree(p);
        let mut cur = p.parent();
        while let Some(d) = cur {
            dirs.get_mut_apply(d, |st| {
                st.size = st.size.saturating_sub(size);
                st.files = st.files.saturating_sub(files);
            });
            if d == self.root {
                break;
            }
            cur = d.parent();
        }
        drop(dirs);
        self.shared.big.lock().unwrap().retain(|f| !f.path.starts_with(p));
    }

    /// Size of a path from the scan (folder or tracked file), if known.
    pub fn size_of(&self, p: &Path) -> Option<DirStat> {
        self.dir(p).or_else(|| {
            self.shared.big.lock().unwrap().iter().find(|f| f.path == p).map(|f| DirStat {
                size: f.size,
                files: 1,
                modified: f.modified,
                used: f.used,
                media: if f.media { f.size } else { 0 },
            })
        })
    }

    pub fn big_files(&self) -> Vec<(u64, PathBuf)> {
        let mut v: Vec<(u64, PathBuf)> =
            self.shared.big.lock().unwrap().iter().filter(|f| f.size >= BIG_FILE).map(|f| (f.size, f.path.clone())).collect();
        v.sort_by_key(|a| std::cmp::Reverse(a.0));
        v
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.shared.cancel.store(true, Ordering::Relaxed);
    }
}

fn cache_path() -> PathBuf {
    home().join("Library/Caches/MacPilot/scan-v2.bin")
}

/// Scan cache: the folder tree (see [`DirMap::encode`]) and the large files, numbers as varints.
/// About 25 bytes per folder; a home folder with 250 000 folders takes ~6 MB and loads in ~0.1 s.
mod cache {
    use super::FileRec;
    use crate::dirmap::{DirMap, Reader, put};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    const MAGIC: &[u8] = b"MACPILOT-SCAN-2\n";

    pub fn encode(root: &Path, at: i64, dirs: &DirMap, big: &[FileRec]) -> Vec<u8> {
        let mut out = Vec::with_capacity(dirs.len() * 28 + 64);
        out.extend_from_slice(MAGIC);
        let rb = root.as_os_str().as_bytes();
        put(&mut out, rb.len() as u64);
        out.extend_from_slice(rb);
        put(&mut out, at.max(0) as u64);
        dirs.encode(&mut out);
        put(&mut out, big.len() as u64);
        for f in big {
            let b = f.path.as_os_str().as_bytes();
            put(&mut out, b.len() as u64);
            out.extend_from_slice(b);
            for v in [f.size, f.modified.max(0) as u64, f.used.max(0) as u64, u64::from(f.media)] {
                put(&mut out, v);
            }
        }
        out
    }

    type Decoded = (PathBuf, i64, DirMap, Vec<FileRec>);

    pub fn decode(b: &[u8]) -> Option<Decoded> {
        let mut r = Reader { b: b.strip_prefix(MAGIC)?, i: 0 };
        let rl = r.num()? as usize;
        let root = PathBuf::from(OsStr::from_bytes(r.bytes(rl)?));
        let at = r.num()? as i64;
        let dirs = DirMap::decode(&mut r)?;
        let n = r.num()? as usize;
        let mut big = Vec::with_capacity(n.min(100_000));
        for _ in 0..n {
            let len = r.num()? as usize;
            let path = PathBuf::from(OsStr::from_bytes(r.bytes(len)?));
            let (size, modified, used, media) = (r.num()?, r.num()? as i64, r.num()? as i64, r.num()? != 0);
            big.push(FileRec { size, path, modified, used, media });
        }
        (r.i == r.b.len()).then_some((root, at, dirs, big))
    }
}

/// Paths we never walk: other volumes, virtual file systems and APFS firmlink duplicates.
pub fn skip_dir(p: &Path) -> bool {
    matches!(p.to_str(), Some("/System/Volumes" | "/Volumes" | "/dev" | "/net" | "/home" | "/cores"))
}

/// Space actually used on disk (accounts for APFS compression and sparse files).
pub fn alloc_size(md: &fs::Metadata) -> u64 {
    md.blocks() * 512
}

/// Last use of a file: max(last read, last modification).
pub fn used_time(md: &fs::Metadata) -> i64 {
    md.atime().max(md.mtime())
}

pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Photos, video and music.
pub fn is_media(p: &Path) -> bool {
    p.file_name().is_some_and(is_media_name)
}

/// The same by the file name alone. Asked for every file of a scan, so nothing is allocated.
fn is_media_name(name: &OsStr) -> bool {
    let Some(ext) = Path::new(name).extension().map(|e| e.as_bytes()) else { return false };
    let mut low = [0u8; 16];
    let Some(low) = low.get_mut(..ext.len()) else { return false };
    low.copy_from_slice(ext);
    low.make_ascii_lowercase();
    matches!(
        &*low,
        b"jpg"
            | b"jpeg"
            | b"png"
            | b"heic"
            | b"heif"
            | b"gif"
            | b"tif"
            | b"tiff"
            | b"webp"
            | b"bmp"
            | b"raw"
            | b"dng"
            | b"cr2"
            | b"cr3"
            | b"nef"
            | b"arw"
            | b"orf"
            | b"rw2"
            | b"raf"
            | b"psd"
            | b"mov"
            | b"mp4"
            | b"m4v"
            | b"avi"
            | b"mkv"
            | b"mts"
            | b"m2ts"
            | b"3gp"
            | b"webm"
            | b"mp3"
            | b"m4a"
            | b"flac"
            | b"wav"
            | b"aac"
            | b"aiff"
            | b"aif"
            | b"ogg"
            | b"photoslibrary"
            | b"aplibrary"
            | b"fcpbundle"
            | b"imovielibrary"
    )
}

/// Personal folders the user can keep MacPilot out of: (key, path relative to home).
pub const PERSONAL: &[(&str, &str)] = &[
    ("Desktop", "Desktop"),
    ("Documents", "Documents"),
    ("Downloads", "Downloads"),
    ("Movies", "Movies"),
    ("Music", "Music"),
    ("Pictures", "Pictures"),
    ("iCloud Drive", "Library/Mobile Documents"),
];

static EXCLUDED: std::sync::RwLock<Vec<PathBuf>> = std::sync::RwLock::new(Vec::new());

/// Folders MacPilot must never open (chosen in Settings → Privacy).
pub fn set_excluded(paths: Vec<PathBuf>) {
    *EXCLUDED.write().unwrap() = paths;
}

pub fn is_excluded(p: &Path) -> bool {
    EXCLUDED.read().unwrap().iter().any(|e| p.starts_with(e))
}

/// Folders of other apps' data (sandbox containers). Since macOS 14 opening some of them waits
/// for a privacy decision that may never come, which would hang the calling thread forever.
/// Whether looking at `p` is fine without a macOS dialog: anything inside another app's container
/// needs Full Disk Access (otherwise macOS asks "…would like to access data from other apps").
pub fn reachable(p: &Path) -> bool {
    let home = home();
    let inside = ["Library/Containers", "Library/Group Containers"]
        .iter()
        .any(|base| p.strip_prefix(home.join(base)).is_ok_and(|rest| rest.components().count() >= 2));
    !is_excluded(p) && (!inside || crate::full_disk_access_cached())
}

/// `p` exists and can be looked at without a permission dialog.
pub fn present(p: &Path) -> bool {
    reachable(p) && fs::symlink_metadata(p).is_ok()
}

fn needs_guard(p: &Path) -> bool {
    let home = home();
    ["Library/Containers", "Library/Group Containers"]
        .iter()
        .any(|base| p.strip_prefix(home.join(base)).is_ok_and(|rest| (1..=2).contains(&rest.components().count())))
}

/// Directory entries with metadata (symlinks not followed). Reading guarded folders happens on a
/// helper thread with a timeout; if macOS blocks, the folder is treated as not accessible.
pub fn read_entries(p: &Path) -> std::io::Result<Vec<(PathBuf, std::ffi::OsString, fs::Metadata)>> {
    guarded(p, |p| Ok(fs::read_dir(p)?.flatten().filter_map(|e| e.metadata().ok().map(|m| (e.path(), e.file_name(), m))).collect()))
}

fn guarded<T: Send + 'static>(p: &Path, read: fn(&Path) -> std::io::Result<T>) -> std::io::Result<T> {
    if is_excluded(p) {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "excluded in MacPilot settings"));
    }
    if !needs_guard(p) {
        return read(p);
    }
    // Without Full Disk Access, macOS asks "…would like to access data from other apps" for every
    // app container, again on every launch. Skip them; the scan reports them as "no access".
    if !crate::full_disk_access_cached() {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "needs Full Disk Access"));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let q = p.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(read(&q));
    });
    rx.recv_timeout(std::time::Duration::from_secs(3))
        .unwrap_or_else(|_| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "blocked by macOS privacy protection")))
}

fn walk(s: &ScanShared, path: &Path, dir_mtime: i64) -> DirStat {
    let mut done = Vec::new();
    let st = walk_in(s, path, dir_mtime, &mut done);
    flush(s, &mut done);
    st
}

/// Measured folders go into the shared map in batches: one lock per folder kept a dozen threads
/// waiting on each other.
type Measured = Vec<(PathBuf, DirStat)>;

fn flush(s: &ScanShared, done: &mut Measured) {
    if s.keep_dirs && !done.is_empty() && !s.cancel.load(Ordering::Relaxed) {
        let mut dirs = s.dirs.lock().unwrap();
        for (p, st) in done.drain(..) {
            dirs.insert(&p, st);
        }
    }
    done.clear();
}

fn walk_in(s: &ScanShared, path: &Path, dir_mtime: i64, done: &mut Measured) -> DirStat {
    // Excluded folders are skipped quietly (they are not "no access").
    if s.cancel.load(Ordering::Relaxed) || is_excluded(path) {
        return DirStat::default();
    }
    // Names with sizes and dates in one call per few dozen entries (see `bulk`).
    let rd = match guarded(path, crate::bulk::read) {
        Ok(rd) => rd,
        Err(_) => {
            s.errors.fetch_add(1, Ordering::Relaxed);
            return DirStat::default();
        }
    };
    // Adding or removing an entry changes the folder itself — that counts as activity too.
    let mut st = DirStat { modified: dir_mtime, used: dir_mtime, ..Default::default() };
    let mut subdirs = Vec::new();
    // Directory entries do not follow symlinks, so nothing is counted twice.
    for e in rd {
        if e.is_dir {
            let path = path.join(&e.name);
            if !skip_dir(&path) {
                subdirs.push((path, e.mtime));
            }
            continue;
        }
        let size = e.alloc;
        if e.nlink > 1 && !s.inodes.lock().unwrap().insert((e.dev, e.ino)) {
            continue; // another hard link to a file we already counted
        }
        let used = e.atime.max(e.mtime);
        st.size += size;
        st.files += 1;
        st.modified = st.modified.max(e.mtime);
        st.used = st.used.max(used);
        let media = is_media_name(&e.name);
        if media {
            st.media += size;
        }
        if size >= TRACK_FILE && s.keep_dirs {
            let mut big = s.big.lock().unwrap();
            big.push(FileRec { size, path: path.join(&e.name), modified: e.mtime, used, media });
            if big.len() > TRACK_KEEP * 2 {
                big.sort_by_key(|a| std::cmp::Reverse(a.size));
                big.truncate(TRACK_KEEP);
            }
        }
    }
    s.files.fetch_add(st.files, Ordering::Relaxed);
    s.bytes.fetch_add(st.size, Ordering::Relaxed);
    let (sub, mut rest) = subdirs
        .par_iter()
        .fold(
            || (DirStat::default(), Vec::new()),
            |(acc, mut v), (d, mt)| {
                let st = walk_in(s, d, *mt, &mut v);
                if v.len() >= 1024 {
                    flush(s, &mut v);
                }
                (acc.merge(st), v)
            },
        )
        .reduce(
            || (DirStat::default(), Vec::new()),
            |(a, mut va), (b, mut vb)| {
                va.append(&mut vb);
                (a.merge(b), va)
            },
        );
    st = st.merge(sub);
    if s.keep_dirs {
        done.append(&mut rest);
        done.push((path.to_path_buf(), st));
    }
    st
}

/// Measure one path synchronously. Inside a thread pool it runs on that pool;
/// otherwise on the shared low-priority "measure" pool.
pub fn measure(path: &Path) -> DirStat {
    if !reachable(path) {
        return DirStat::default();
    }
    // Only the total is needed: no per-folder map, no list of large files.
    let s = ScanShared::with_dirs(false);
    match fs::symlink_metadata(path) {
        Ok(md) if md.is_dir() && rayon::current_thread_index().is_some() => walk(&s, path, md.mtime()),
        Ok(md) if md.is_dir() => pool().install(|| walk(&s, path, md.mtime())),
        Ok(md) => DirStat {
            size: alloc_size(&md),
            files: 1,
            modified: md.mtime(),
            used: used_time(&md),
            media: if is_media(path) { alloc_size(&md) } else { 0 },
        },
        Err(_) => DirStat::default(),
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: Option<u64>,
    pub files: Option<u64>,
    /// Last modification (for folders: latest inside), unix seconds.
    pub mtime: Option<i64>,
    /// Last use (read or modification), unix seconds.
    pub used: Option<i64>,
}

/// List a folder; folder sizes come from the scan results.
pub fn list_dir(dir: &Path, scan: Option<&Scan>) -> Result<Vec<Entry>, String> {
    if is_excluded(dir) {
        return Err(tr("You excluded this folder in Settings → Privacy, so MacPilot does not open it.").into());
    }
    let rd = read_entries(dir).map_err(|e| perm_hint(&e))?;
    let dirs = scan.map(|s| s.shared.dirs.lock().unwrap());
    let mut out = Vec::new();
    for (path, name, md) in rd {
        let is_dir = md.is_dir();
        let (size, files, mtime, used) = if is_dir {
            match dirs.as_ref().and_then(|d| d.get(&path)).as_ref() {
                Some(st) => (Some(st.size), Some(st.files), Some(st.modified), Some(st.used)),
                None if skip_dir(&path) => (Some(0), None, None, None),
                None => (None, None, None, None),
            }
        } else {
            (Some(alloc_size(&md)), None, Some(md.mtime()), Some(used_time(&md)))
        };
        out.push(Entry { name: name.to_string_lossy().to_string(), path, is_dir, is_link: md.file_type().is_symlink(), size, files, mtime, used });
    }
    out.sort_by(|a, b| b.size.unwrap_or(0).cmp(&a.size.unwrap_or(0)).then_with(|| a.name.cmp(&b.name)));
    Ok(out)
}

pub fn perm_hint(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        tr("No access. Give MacPilot Full Disk Access: System Settings → Privacy & Security → Full Disk Access.").into()
    } else {
        e.to_string()
    }
}

// ---------------------------------------------------------------------------
// Not used lately
// ---------------------------------------------------------------------------

/// Folders with nothing used for a while are listed from this size.
pub const STALE_DIR_MIN: u64 = 100 * 1000 * 1000;
/// Single files — from this size.
pub const STALE_FILE_MIN: u64 = TRACK_FILE;

#[derive(Clone, Debug)]
pub struct StaleItem {
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub files: u64,
    pub modified: i64,
    pub used: i64,
    pub safety: DelSafety,
    pub why: String,
}

/// Never offered as "not used lately": media libraries, app data, cloud folders, system and protected places.
fn stale_excluded(p: &Path) -> bool {
    let home = home();
    let Ok(rel) = p.strip_prefix(&home) else { return true };
    const EXCL: &[&str] = &[
        "Pictures",
        "Movies",
        "Music",
        "Library/Application Support",
        "Library/Containers",
        "Library/Group Containers",
        "Library/Mobile Documents",
        "Library/CloudStorage",
        "Library/Mail",
        "Library/Messages",
        "Library/Photos",
        "Library/Keychains",
        "Library/Preferences",
        "Library/Accounts",
        "Library/Calendars",
        "Library/Safari",
        "Library/Metadata",
        ".Trash",
        ".ssh",
        ".gnupg",
    ];
    EXCL.iter().any(|x| rel.starts_with(x)) || is_media(p) || in_media_folder(rel)
}

/// Folders whose name says photos/video/music ("Photos", "Camera", "Видео", …).
fn in_media_folder(rel: &Path) -> bool {
    const WORDS: &[&str] = &[
        "photo",
        "фото",
        "фотк",
        "camera",
        "dcim",
        "video",
        "видео",
        "movie",
        "фильм",
        "film",
        "music",
        "музык",
        "musique",
        "musik",
        "música",
        "wedding",
        "свадьб",
        "bilder",
        "fotos",
        "vidéo",
        "vídeo",
    ];
    rel.components().any(|c| {
        let n = c.as_os_str().to_string_lossy().to_lowercase();
        WORDS.iter().any(|w| n.contains(w))
    })
}

/// Containers that hold whole tool versions (safe to remove one version entirely).
const VERSION_CONTAINERS: &[&str] = &[
    "versions",
    "toolchains",
    "dists",
    "system-images",
    "iOS DeviceSupport",
    "watchOS DeviceSupport",
    "tvOS DeviceSupport",
    "sdks",
    "installations",
    "envs",
    "ndk",
    "avd",
];

/// In regular folders any file or folder can be offered. In service areas (~/.something, ~/Library)
/// only whole units are: a cache, a whole tool (~/.flet) or a whole version (~/.rbenv/versions/3.1.2).
/// Removing a single file from inside a tool would break it.
fn stale_eligible(p: &Path, is_dir: bool) -> bool {
    let Ok(rel) = p.strip_prefix(home()) else { return false };
    let first = rel.components().next().map(|c| c.as_os_str().to_string_lossy().to_string()).unwrap_or_default();
    let service = first.starts_with('.') || first == "Library";
    if !service {
        return true;
    }
    if !is_dir {
        return false;
    }
    if deletion_safety(p).0 == DelSafety::Safe {
        return true;
    }
    if first.starts_with('.') && rel.components().count() == 1 {
        return true;
    }
    let name_of = |q: Option<&Path>| q.and_then(|x| x.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let parent = name_of(p.parent());
    let grand = name_of(p.parent().and_then(|x| x.parent()));
    VERSION_CONTAINERS.contains(&parent.as_str()) || (VERSION_CONTAINERS.contains(&grand.as_str()) && !parent.starts_with('.'))
}

/// Things not used for a while: the top-most such folders plus separate large files.
pub fn stale_items(scan: &Scan, older_than_secs: i64) -> Vec<StaleItem> {
    let cutoff = now_unix() - older_than_secs;
    let dirs = scan.shared.dirs.lock().unwrap();
    // Cheap checks on the numbers first; paths are built only for the survivors.
    let mut cands: Vec<(PathBuf, DirStat)> = dirs
        .iter()
        .filter(|(_, st)| st.used > 0 && st.used < cutoff && st.size >= STALE_DIR_MIN && st.media * 2 < st.size)
        .map(|(i, st)| (dirs.path(i), st))
        .filter(|(p, _)| *p != scan.root && !stale_excluded(p) && stale_eligible(p, true))
        .collect();
    drop(dirs);
    // Shallow folders first, so nested ones are not listed twice.
    cands.sort_by_key(|(p, _)| p.components().count());
    let mut chosen: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();
    for (p, st) in cands {
        if p.ancestors().skip(1).any(|a| chosen.contains(a)) {
            continue;
        }
        let (safety, why) = deletion_safety(&p);
        if safety == DelSafety::Blocked {
            continue;
        }
        chosen.insert(p.clone());
        out.push(StaleItem { path: p, is_dir: true, size: st.size, files: st.files, modified: st.modified, used: st.used, safety, why });
    }
    let files: Vec<FileRec> = scan.shared.big.lock().unwrap().clone();
    for f in files {
        if f.media || f.used >= cutoff || f.size < STALE_FILE_MIN || stale_excluded(&f.path) || !stale_eligible(&f.path, false) {
            continue;
        }
        if f.path.ancestors().skip(1).any(|a| chosen.contains(a)) {
            continue;
        }
        let (safety, why) = deletion_safety(&f.path);
        if safety == DelSafety::Blocked {
            continue;
        }
        out.push(StaleItem { path: f.path, is_dir: false, size: f.size, files: 1, modified: f.modified, used: f.used, safety, why });
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.size));
    out
}

// ---------------------------------------------------------------------------
// Deletion safety
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelSafety {
    /// Caches, build output and the like — recreated automatically.
    Safe,
    /// User data — can be removed, but make sure it is not needed.
    Careful,
    /// System or important — removal is blocked.
    Blocked,
}

impl DelSafety {
    pub fn label(self) -> &'static str {
        match self {
            DelSafety::Safe => tr("safe"),
            DelSafety::Careful => tr("careful"),
            DelSafety::Blocked => tr("protected"),
        }
    }
}

/// Decide whether a path can be removed safely, and explain why.
pub fn deletion_safety(p: &Path) -> (DelSafety, String) {
    use DelSafety::*;
    let home = home();
    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();

    // Only plain absolute paths: "a/../b" could step out of a safe folder into a protected one.
    if !p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir)) {
        return (Blocked, tr("Unusual path. Open the folder itself to remove things from it.").into());
    }
    if p.components().any(|c| c.as_os_str().eq_ignore_ascii_case(".git")) {
        return (Blocked, tr("Git history of a project. Removing it loses all commits.").into());
    }
    // The inside of an .app bundle — removing parts breaks the app.
    if let Some(app) = crate::procs::outer_app(p) {
        if app != p {
            return (Blocked, tr("Part of an app. Remove the whole app instead (see Apps).").into());
        }
    }
    if let Ok(rest) = p.strip_prefix("/Volumes") {
        if rest.components().count() >= 2 {
            return (Careful, tr("On an external or other volume. Make sure you do not need it.").into());
        }
        return (Blocked, tr("The root of a volume cannot be removed.").into());
    }
    if let Ok(rest) = p.strip_prefix("/Applications") {
        let n = rest.components().count();
        if n == 1 && name.ends_with(".app") {
            if name == "Safari.app" {
                return (Blocked, tr("Built-in Apple app.").into());
            }
            return (Careful, tr("An app. Use Apps → Uninstall to remove its leftovers too.").into());
        }
        if n == 0 {
            return (Blocked, tr("The Applications folder is part of the system.").into());
        }
        return (Careful, tr("An item in the Applications folder.").into());
    }
    let Ok(rel) = p.strip_prefix(&home) else {
        return (Blocked, tr("System area outside your home folder. Removing things here can break macOS or installed apps.").into());
    };
    // APFS is usually case-insensitive: ~/library/keychains is the same folder as ~/Library/Keychains.
    let rel_s = rel.to_string_lossy().to_lowercase();
    let rel = Path::new(&rel_s);
    let under = |t: &str| {
        let mut inner = rel.components();
        Path::new(t).components().all(|c| inner.next().is_some_and(|x| x.as_os_str().eq_ignore_ascii_case(c.as_os_str())))
    };
    if rel_s.is_empty() {
        return (Blocked, tr("This is your home folder.").into());
    }

    const PROTECTED_EXACT: &[&str] = &[
        "Library",
        "Library/Application Support",
        "Library/Preferences",
        "Library/Containers",
        "Library/Group Containers",
        "Library/Caches",
        "Library/Logs",
        "Library/Mobile Documents",
        "Library/CloudStorage",
        "Library/Developer",
        "Library/LaunchAgents",
        "Desktop",
        "Documents",
        "Downloads",
        "Pictures",
        "Movies",
        "Music",
        "Public",
        "Applications",
        ".Trash",
        ".config",
        ".local",
        ".cargo",
        ".rustup",
    ];
    if PROTECTED_EXACT.iter().any(|t| t.eq_ignore_ascii_case(&rel_s)) {
        return (Blocked, tr("A standard macOS folder. The folder itself stays; you can remove what is inside.").into());
    }
    const PROTECTED_TREE: &[&str] = &[
        "Library/Keychains",
        "Library/Accounts",
        "Library/Cookies",
        "Library/Preferences",
        "Library/Autosave Information",
        "Library/Photos",
        "Library/Mail",
        "Library/Messages",
        "Library/Calendars",
        "Library/Safari",
        "Library/Metadata",
        "Library/Sharing",
        "Library/IdentityServices",
        ".ssh",
        ".gnupg",
        ".rustup/toolchains",
    ];
    for t in PROTECTED_TREE {
        if under(t) {
            return (Blocked, trf("Important data (~/{0}): keys, passwords, mail, messages or settings. Removal is blocked.", &[t]));
        }
    }
    if name.to_lowercase().ends_with(".photoslibrary") {
        return (Blocked, tr("Photos library. Removing it removes all photos — use the Photos app.").into());
    }
    if under("Library/Mobile Documents") || under("Library/CloudStorage") {
        return (Careful, tr("Cloud folder (iCloud, Dropbox…): removal syncs and deletes it on ALL your devices.").into());
    }

    // The explanations are translated only when one is needed: this runs for every row of a list.
    type Why = fn() -> &'static str;
    const SAFE_TREE: &[(&str, Why)] = &[
        ("Library/Developer/Xcode/UserData/Previews", || tr("SwiftUI preview data — recreated when needed.")),
        ("Library/iTunes/iPhone Software Updates", || tr("Downloaded iPhone/iPad firmware — downloaded again when needed.")),
        ("Library/Containers/com.apple.mail/Data/Library/Mail Downloads", || tr("Mail attachments you opened — the originals stay in the messages.")),
        ("Library/Caches", || tr("App cache — recreated automatically.")),
        ("Library/Logs", || tr("Logs — safe to remove.")),
        ("Library/Developer/Xcode/DerivedData", || tr("Xcode build files — recreated on the next build.")),
        ("Library/Developer/Xcode/iOS DeviceSupport", || tr("iPhone debug symbols — downloaded again when a device connects.")),
        ("Library/Developer/Xcode/watchOS DeviceSupport", || tr("Apple Watch debug symbols — downloaded again when needed.")),
        ("Library/Developer/CoreSimulator/Caches", || tr("Simulator cache — recreated automatically.")),
        (".Trash", || tr("Already in the Trash.")),
        (".npm/_cacache", || tr("npm cache — downloaded again when needed.")),
        (".npm/_npx", || tr("npx cache.")),
        (".cache", || tr("Command-line tools cache.")),
        (".gradle/caches", || tr("Gradle cache — downloaded again when needed.")),
        (".cargo/registry", || tr("Cargo crate cache — downloaded again when needed.")),
        (".cargo/git", || tr("Cargo git dependency cache.")),
        (".bun/install/cache", || tr("Bun cache.")),
        ("Library/pnpm/store", || tr("pnpm store — downloaded again when needed.")),
        (".pnpm-store", || tr("pnpm store — downloaded again when needed.")),
    ];
    for (t, why) in SAFE_TREE {
        if under(t) {
            return (Safe, why().into());
        }
    }
    if let Some(kind) = crate::devjunk::artifact_kind(p).filter(|_| crate::devjunk::in_user_project(p)) {
        return (Safe, trf("Build output ({0}) — recreated by the next build.", &[&kind]));
    }
    match name.as_str() {
        "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" => return (Safe, tr("Python cache.").into()),
        ".DS_Store" => return (Safe, tr("Finder service file.").into()),
        _ => {}
    }
    if under("Library/Developer/Xcode/Archives") {
        return (Careful, tr("Xcode archives — needed to symbolicate crash reports of released builds.").into());
    }
    if under("Library/Developer/CoreSimulator/Devices") {
        return (Careful, tr("iOS simulator data. Better: `xcrun simctl delete unavailable`.").into());
    }
    if under("Library/Containers") || under("Library/Group Containers") || under("Library/Application Support") {
        return (Careful, tr("App data (settings, databases, cache). If the app is still used it may lose data.").into());
    }
    if under("Library") {
        return (Careful, tr("Service data in ~/Library. Remove only if you know what it is.").into());
    }
    if under("Downloads") {
        return (Careful, tr("Downloads — usually fine to remove once you no longer need the file.").into());
    }
    (Careful, tr("Your data. It goes to the Trash, so you can restore it.").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(rel: &str) -> PathBuf {
        home().join(rel)
    }

    #[test]
    fn blocks_system_and_important() {
        for p in ["/System/Library", "/usr/bin/ls", "/Library/Preferences", "/private/etc/hosts", "/", "/Applications"] {
            assert_eq!(deletion_safety(Path::new(p)).0, DelSafety::Blocked, "{p}");
        }
        for r in ["", "Library", "Documents", "Library/Keychains/login.keychain-db", ".ssh/id_ed25519", "Library/Caches", "Dev/app/.git"] {
            assert_eq!(deletion_safety(&h(r)).0, DelSafety::Blocked, "~/{r}");
        }
        assert_eq!(deletion_safety(Path::new("/Applications/Foo.app/Contents/MacOS/Foo")).0, DelSafety::Blocked);
    }

    #[test]
    fn media_by_extension() {
        for name in ["a.jpg", "A.JPG", "фото.HeIc", "x.photoslibrary", "x.imovielibrary", "b.tar.mp4"] {
            assert!(is_media(Path::new("/x").join(name).as_path()), "{name}");
        }
        for name in ["jpg", ".jpg", "a.jpgx", "a.", "a.txt", "a.averyveryverylongextension", "x.jpg/readme"] {
            assert!(!is_media(Path::new("/x").join(name).as_path()), "{name}");
        }
    }

    #[test]
    fn safe_and_careful() {
        assert_eq!(deletion_safety(&h("Library/Caches/com.foo")).0, DelSafety::Safe);
        assert_eq!(deletion_safety(&h("Library/Developer/Xcode/DerivedData/X")).0, DelSafety::Safe);
        assert_eq!(deletion_safety(&h("Documents/report.pdf")).0, DelSafety::Careful);
        assert_eq!(deletion_safety(&h("Library/Mobile Documents/x.txt")).0, DelSafety::Careful);
        assert_eq!(deletion_safety(Path::new("/Applications/Foo.app")).0, DelSafety::Careful);
    }

    /// Every protected place, including tricky spellings of it.
    #[test]
    fn protected_places_table() {
        let outside = [
            "/Library/LaunchDaemons/com.foo.plist",
            "/opt/homebrew/bin/brew",
            "/private/var/db",
            "/Volumes/Backup",
            "/Applications/Safari.app",
            "/Applications/Xcode.app/Contents/Developer",
            "relative/path",
        ];
        for p in outside {
            assert_eq!(deletion_safety(Path::new(p)).0, DelSafety::Blocked, "{p}");
        }
        let inside = [
            "Desktop",
            "Downloads",
            "Movies",
            "Public",
            "Applications/Foo.app/Contents/Resources",
            "Library/Application Support",
            "Library/Containers",
            "Library/Developer",
            "Library/LaunchAgents",
            "Library/Preferences/com.apple.finder.plist",
            "Library/Messages/chat.db",
            "Library/Mail/V10",
            "Library/Cookies/Cookies.binarycookies",
            "Library/Accounts/Accounts4.sqlite",
            "Library/Calendars/Calendar.sqlitedb",
            "Library/Safari/History.db",
            "Library/Photos/Libraries",
            ".gnupg/pubring.kbx",
            ".cargo",
            ".rustup/toolchains/stable-aarch64-apple-darwin",
            "Pictures/Photos Library.photoslibrary",
            "Dev/app/.git/objects/ab",
            "Dev/app/node_modules/pkg/.git",
            // Case and ".." tricks must not slip past the rules.
            "library/keychains/login.keychain-db",
            "LIBRARY/Messages",
            ".SSH/id_rsa",
            "Dev/app/.GIT",
            "Library/Caches/../Keychains/login.keychain-db",
            "Library/Caches/./x/../../Mail",
        ];
        for r in inside {
            assert_eq!(deletion_safety(&h(r)).0, DelSafety::Blocked, "~/{r}");
        }
    }

    #[test]
    fn safe_places_table() {
        for r in [
            "Library/Logs/DiagnosticReports/foo.ips",
            "Library/Developer/Xcode/DerivedData/App-abc",
            "Library/Developer/Xcode/iOS DeviceSupport/17.0",
            "Library/Developer/CoreSimulator/Caches/dyld",
            "library/caches/com.foo",
            ".npm/_cacache/index-v5",
            ".cache/pip",
            ".gradle/caches/8.5",
            ".cargo/registry/src",
            ".Trash/old.zip",
            "Dev/py/__pycache__",
            "Documents/.DS_Store",
        ] {
            assert_eq!(deletion_safety(&h(r)).0, DelSafety::Safe, "~/{r}");
        }
    }

    #[test]
    fn careful_places_table() {
        for p in ["/Volumes/USB/movie.mkv", "/Applications/Foo.app", "/Applications/Utilities/Foo.app"] {
            assert_eq!(deletion_safety(Path::new(p)).0, DelSafety::Careful, "{p}");
        }
        for r in [
            "Library/Application Support/Foo",
            "Library/Containers/com.foo.app",
            "Library/CloudStorage/Dropbox/report.docx",
            "Library/Mobile Documents/com~apple~CloudDocs/a.txt",
            "Library/Developer/Xcode/Archives/2024-01-01",
            "Library/Developer/CoreSimulator/Devices/ABCD",
            "Library/Something",
            "Downloads/installer.dmg",
            "Documents/thesis.pages",
            // Build folders count as junk only inside your projects, never inside tools.
            ".vscode/extensions/foo/node_modules",
        ] {
            assert_eq!(deletion_safety(&h(r)).0, DelSafety::Careful, "~/{r}");
        }
    }

    #[test]
    fn scan_cache_round_trip() {
        let root = h("");
        let mut dirs = DirMap::new();
        dirs.insert(&root, DirStat { size: 1 << 40, files: 3, modified: 1_700_000_000, used: 1_700_000_500, media: 7 });
        dirs.insert(&h("Dev"), DirStat { size: 10, files: 1, modified: 5, used: 6, media: 0 });
        dirs.insert(&h("Dev/проект"), DirStat { size: 4, files: 1, modified: 0, used: -3, media: 0 });
        let big = vec![FileRec { size: 99, path: h("Dev/big.bin"), modified: 1, used: 2, media: true }];
        let data = cache::encode(&root, 42, &dirs, &big);
        let (r, at, d, b) = cache::decode(&data).expect("decodes");
        assert_eq!((r, at, d.len(), b.len()), (root, 42, 3, 1));
        assert_eq!(d.get(&h("Dev/проект")).unwrap().size, 4);
        assert_eq!(d.get(&h("Dev/проект")).unwrap().used, 0, "negative times are clamped");
        assert_eq!(d.get(&h("")).unwrap().size, 1 << 40);
        assert!(b[0].media && b[0].path == h("Dev/big.bin"));
        // Truncated or foreign files are rejected instead of giving wrong numbers.
        assert!(cache::decode(&data[..data.len() - 3]).is_none());
        assert!(cache::decode(b"not a cache").is_none());
    }

    /// Load time of the real cache: `cargo test --release --lib real_cache -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_cache() {
        let t = std::time::Instant::now();
        let s = Scan::load_cache(&home()).expect("run MacPilot once to create the cache");
        let n = s.shared.dirs.lock().unwrap().len();
        println!("{n} folders loaded in {:?}", t.elapsed());
    }

    /// Speed of a full walk: `MACPILOT_BENCH=~/Dev:~/Library/Caches cargo test --release --lib bench_walk -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_walk() {
        for p in std::env::var("MACPILOT_BENCH").unwrap_or_default().split(':').filter(|p| !p.is_empty()) {
            let p = PathBuf::from(p.replacen('~', &home().to_string_lossy(), 1));
            let s = ScanShared::new();
            let t = std::time::Instant::now();
            let cpu = || {
                let mut u: libc::rusage = unsafe { std::mem::zeroed() };
                unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
                let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
                tv(u.ru_utime) + tv(u.ru_stime)
            };
            let c0 = cpu();
            let st = pool().install(|| walk(&s, &p, 0));
            println!(
                "{}: {} bytes, {} files, {} folders, {} errors — {:?}, {:.2} s CPU",
                p.display(),
                st.size,
                st.files,
                s.dirs.lock().unwrap().len(),
                s.errors.load(Ordering::Relaxed),
                t.elapsed(),
                cpu() - c0
            );
        }
    }

    /// Excluded folders are never opened: not by the scan, measuring, listing or the duplicate finder.
    #[test]
    fn excluded_folders_are_never_opened() {
        let root = std::env::temp_dir().join(format!("macpilot-excl-{}", std::process::id()));
        let secret = root.join("secret");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::create_dir_all(root.join("open")).unwrap();
        std::fs::write(secret.join("diary.txt"), vec![7u8; 200_000]).unwrap();
        std::fs::write(root.join("open/copy.txt"), vec![7u8; 200_000]).unwrap();
        std::fs::write(root.join("copy2.txt"), vec![7u8; 200_000]).unwrap();
        let before = measure(&root).size;
        set_excluded(vec![secret.clone()]);
        assert!(read_entries(&secret).is_err());
        assert!(list_dir(&secret, None).is_err());
        assert!(!reachable(&secret.join("diary.txt")));
        assert_eq!(measure(&secret).size, 0);
        assert!(measure(&root).size < before, "the excluded folder is not counted");
        // A scan does not count it as "no access" either.
        let scan = Scan::start(root.clone());
        while !scan.done() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(scan.shared.errors.load(Ordering::Relaxed), 0);
        assert!(scan.dir(&secret).is_none());
        // The duplicate finder sees the two open copies only.
        let d = crate::dupes::DupScan::start(root.clone(), 100_000);
        while !d.done() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let groups = d.groups.lock().unwrap().clone();
        assert_eq!(groups.len(), 1);
        assert!(groups[0].files.iter().all(|f| !f.path.starts_with(&secret)));
        set_excluded(Vec::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_rules() {
        // Media and app data are never offered.
        assert!(stale_excluded(&h("Pictures/old")));
        assert!(stale_excluded(&h("Docs/ФОТКИ/archive.zip")));
        assert!(stale_excluded(&h("Library/Application Support/Foo")));
        assert!(stale_excluded(&h("Docs/clip.mov")));
        assert!(!stale_excluded(&h("Dev/old-project")));
        // Inside tools only whole units.
        assert!(stale_eligible(&h(".flet"), true));
        assert!(stale_eligible(&h(".rbenv/versions/3.1.2"), true));
        assert!(!stale_eligible(&h(".rbenv/versions/3.1.2/lib/x.gem"), false));
        assert!(!stale_eligible(&h("Library/Android/sdk/emulator/qemu"), true));
        assert!(stale_eligible(&h("Dev/old/dump.sql"), false));
    }
}
