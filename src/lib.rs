//! MacPilot core: processes, disk analysis, cleanup, apps and startup items.
//! Shared by the window app (`macpilot-gui`) and the terminal app (`macpilot`).

pub mod actionlog;
pub mod apps;
pub mod appupdates;
pub mod battery;
pub mod bulk;
pub mod clean;
pub mod devjunk;
pub mod dirmap;
pub mod disk;
pub mod dupes;
pub mod fmt;
pub mod i18n;
pub mod net;
pub mod plist;
pub mod proclist;
pub mod procs;
pub mod sensors;
pub mod settings;
pub mod space;
pub mod startup;
pub mod trash;
pub mod trashlog;
pub mod update;

pub use i18n::{tr, trf};

use std::path::PathBuf;

/// The user's home folder.
pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Write a whole file so that a crash or a full disk leaves the old one, never half of the new one:
/// the text goes to a file next to it, which then takes its place.
pub fn write_file(path: &std::path::Path, data: impl AsRef<[u8]>) -> std::io::Result<()> {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    // A settings file that is a link (kept in a dotfiles folder) stays one.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut tmp = path.clone().into_os_string();
    tmp.push(format!(".{}-{}.tmp", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let r = std::fs::write(&tmp, data).and_then(|()| std::fs::rename(&tmp, &path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// How many threads to give to heavy file work: the fast cores. More of them only wait for each
/// other in the file system — a scan with all 12 threads of an M3 Pro takes longer than with 6
/// and burns more than twice the CPU time.
pub fn work_threads() -> usize {
    let mut n: libc::c_int = 0;
    let mut len = std::mem::size_of_val(&n);
    let ok = unsafe { libc::sysctlbyname(c"hw.perflevel0.logicalcpu".as_ptr(), (&raw mut n).cast(), &mut len, std::ptr::null_mut(), 0) } == 0;
    let all = std::thread::available_parallelism().map_or(4, |n| n.get());
    let fast = if ok && n > 0 { n as usize } else { all };
    fast.clamp(4, 8).min(all.max(1))
}

/// Whether this app has Full Disk Access. The TCC database can only be opened with it,
/// and the check never triggers a permission dialog.
pub fn has_full_disk_access() -> bool {
    std::fs::File::open(home().join("Library/Application Support/com.apple.TCC/TCC.db")).is_ok()
}

/// [`has_full_disk_access`], re-checked at most every 10 seconds (it is asked for every guarded folder).
pub fn full_disk_access_cached() -> bool {
    static CACHE: std::sync::Mutex<Option<(std::time::Instant, bool)>> = std::sync::Mutex::new(None);
    let mut c = CACHE.lock().unwrap();
    match *c {
        Some((t, v)) if t.elapsed() < std::time::Duration::from_secs(10) => v,
        _ => {
            let v = has_full_disk_access();
            *c = Some((std::time::Instant::now(), v));
            v
        }
    }
}

/// Open System Settings → Privacy & Security → Full Disk Access.
pub fn open_full_disk_access_settings() {
    let _ = std::process::Command::new("open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles").spawn();
}

/// Open System Settings → Privacy & Security → Files and Folders.
pub fn open_files_and_folders_settings() {
    let _ = std::process::Command::new("open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders").spawn();
}

/// Run a command and return its stdout (empty on failure).
pub fn run_output(cmd: &str, args: &[&str]) -> String {
    std::process::Command::new(cmd)
        .args(args)
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// Lower the current thread's priority so background scans stay out of the way
/// (macOS schedules "utility" work on efficiency cores).
pub fn background_qos() {
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_files_whole() {
        let dir = std::env::temp_dir().join(format!("macpilot-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (file, link) = (dir.join("settings.conf"), dir.join("link.conf"));
        write_file(&file, "one").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        write_file(&link, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink(), "a link stays a link");
        assert!(write_file(&dir.join("missing/file"), "x").is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "nothing is left behind");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_few_threads() {
        assert!((1..=8).contains(&work_threads()));
    }
}
