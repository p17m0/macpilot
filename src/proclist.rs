//! The process list straight from the kernel (`sysctl` and `libproc`).
//!
//! One call lists every process with its parent, owner and state; what changes in the user's own
//! ones (CPU time, memory, disk, energy) takes two more calls per process. What does not change
//! (path, arguments, working folder) is read once, when a process is first seen — reading the
//! arguments and environment of every process on every refresh was more than half of its cost.

use std::ffi::{OsStr, OsString};
use std::mem::{size_of, zeroed};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

/// Tells a process from a later one that got the same pid: seconds and microseconds of its start.
pub type Start = (u64, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Running,
    /// Every thread is waiting for something.
    Waiting,
    /// Paused with SIGSTOP.
    Stopped,
    Zombie,
    /// Another user's process: macOS does not say.
    Unknown,
}

/// What a process has used so far, and its state right now.
#[derive(Clone, Copy, Debug)]
pub struct Counters {
    pub pid: u32,
    pub ppid: u32,
    /// Whose rights it has: root for a program like `login`, whoever started it.
    pub uid: u32,
    pub start: Start,
    /// The short name the kernel keeps: it changes when the process becomes another program (`exec`).
    pub comm: [u8; 17],
    pub state: State,
    /// CPU time in the units of [`ticks`].
    pub cpu: u64,
    pub mem: u64,
    pub vmem: u64,
    pub disk_read: u64,
    pub disk_written: u64,
    /// Nanojoules (macOS 13+, own processes only).
    pub energy: Option<u64>,
}

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
}

/// The clock CPU time is counted in; stands still while the Mac sleeps.
pub fn ticks() -> u64 {
    unsafe { mach_absolute_time() }
}

pub fn seconds_per_tick() -> f64 {
    let mut t = Timebase { numer: 1, denom: 1 };
    unsafe { mach_timebase_info(&mut t) };
    t.numer as f64 / t.denom.max(1) as f64 / 1e9
}

/// `struct kinfo_proc` (sys/sysctl.h), which the libc crate does not have on macOS. Only what is
/// used here is named; the layout is a stable part of the system's interface (`ps`, `lldb`…).
#[repr(C)]
#[derive(Clone, Copy)]
struct KinfoProc {
    start: libc::timeval,
    _a: [u64; 2],
    _flag: i32,
    stat: u8,
    pid: i32,
    _b: [u8; 199],
    comm: [u8; 17],
    _c: [u64; 16],
    _d: [u32; 7],
    euid: u32,
    _f: [u32; 34],
    ppid: i32,
    _e: [u32; 21],
}
const _: () = {
    assert!(size_of::<KinfoProc>() == 648);
    assert!(std::mem::offset_of!(KinfoProc, stat) == 36);
    assert!(std::mem::offset_of!(KinfoProc, pid) == 40);
    assert!(std::mem::offset_of!(KinfoProc, comm) == 243);
    assert!(std::mem::offset_of!(KinfoProc, euid) == 420);
    assert!(std::mem::offset_of!(KinfoProc, ppid) == 560);
};

/// Processes from `sysctl kern.proc.…`: all of them, or one.
fn kinfo(what: libc::c_int, arg: u32) -> Vec<KinfoProc> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, what, arg as libc::c_int];
    let mut call = |out: *mut libc::c_void, len: &mut usize| unsafe {
        libc::sysctl(mib.as_mut_ptr(), mib.len() as libc::c_uint, out, len, std::ptr::null_mut(), 0) == 0
    };
    let size = size_of::<KinfoProc>();
    // New processes may start between asking for the size and reading: try again with more room.
    for room in [32, 256, 2048] {
        let mut len = 0usize;
        if !call(std::ptr::null_mut(), &mut len) {
            break;
        }
        let mut v: Vec<KinfoProc> = Vec::with_capacity(len / size + room);
        len = v.capacity() * size;
        if call(v.as_mut_ptr().cast(), &mut len) {
            // The kernel filled `len` bytes with whole records.
            unsafe { v.set_len(len / size) };
            return v;
        }
    }
    Vec::new()
}

/// Every process, lowest pid first.
pub fn all() -> Vec<Counters> {
    let me = unsafe { libc::getuid() };
    let mut v: Vec<Counters> = kinfo(libc::KERN_PROC_ALL, 0).iter().filter(|k| k.pid >= 0).map(|k| counters_of(k, me)).collect();
    v.sort_unstable_by_key(|c| c.pid);
    v
}

/// One process; `None` when there is none with this pid.
pub fn one(pid: u32) -> Option<Counters> {
    let me = unsafe { libc::getuid() };
    kinfo(libc::KERN_PROC_PID, pid).iter().find(|k| k.pid as u32 == pid).map(|k| counters_of(k, me))
}

/// `proc_pidinfo` into a plain C structure; `None` unless the kernel filled all of it.
fn pid_info<T: Copy>(pid: u32, flavor: libc::c_int) -> Option<T> {
    let mut info: T = unsafe { zeroed() };
    let size = size_of::<T>() as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, flavor, 0, (&raw mut info).cast(), size) };
    (n == size).then_some(info)
}

/// Disk and energy counters: (bytes read, bytes written, nanojoules).
fn usage(pid: u32) -> (u64, u64, Option<u64>) {
    // `rusage_info_v6` (macOS 13+). The size must match the kernel's structure.
    #[repr(C)]
    struct V6 {
        uuid: [u8; 16],
        v0: [u64; 16],
        disk_read: u64,
        disk_written: u64,
        v4: [u64; 17],
        flags: u64,
        user_ptime: u64,
        system_ptime: u64,
        pinstructions: u64,
        pcycles: u64,
        energy_nj: u64,
        rest: [u64; 15],
    }
    const _: () = assert!(size_of::<V6>() == 464);
    const RUSAGE_INFO_V6: libc::c_int = 6;
    let mut v6: V6 = unsafe { zeroed() };
    if unsafe { libc::proc_pid_rusage(pid as libc::c_int, RUSAGE_INFO_V6, (&raw mut v6).cast()) } == 0 {
        return (v6.disk_read, v6.disk_written, (v6.energy_nj > 0).then_some(v6.energy_nj));
    }
    let mut v2: libc::rusage_info_v2 = unsafe { zeroed() };
    if unsafe { libc::proc_pid_rusage(pid as libc::c_int, libc::RUSAGE_INFO_V2, (&raw mut v2).cast()) } == 0 {
        return (v2.ri_diskio_bytesread, v2.ri_diskio_byteswritten, None);
    }
    (0, 0, None)
}

fn counters_of(k: &KinfoProc, me: u32) -> Counters {
    let pid = k.pid as u32;
    // CPU and memory are only given for the user's own processes (to root, for everyone's).
    let task = if k.euid == me || me == 0 { pid_info::<libc::proc_taskinfo>(pid, libc::PROC_PIDTASKINFO) } else { None };
    let state = match (u32::from(k.stat), &task) {
        (libc::SSTOP, _) => State::Stopped,
        (libc::SZOMB, _) => State::Zombie,
        (_, Some(t)) if t.pti_numrunning > 0 => State::Running,
        (_, Some(_)) => State::Waiting,
        _ => State::Unknown,
    };
    let (disk_read, disk_written, energy) = if task.is_some() { usage(pid) } else { (0, 0, None) };
    Counters {
        pid,
        ppid: k.ppid.max(0) as u32,
        uid: k.euid,
        start: start(k),
        comm: k.comm,
        state,
        cpu: task.map_or(0, |t| t.pti_total_user + t.pti_total_system),
        mem: task.map_or(0, |t| t.pti_resident_size),
        vmem: task.map_or(0, |t| t.pti_virtual_size),
        disk_read,
        disk_written,
        energy,
    }
}

fn start(k: &KinfoProc) -> Start {
    (k.start.tv_sec.max(0) as u64, k.start.tv_usec.max(0) as u64)
}

/// When the process with this pid started; `None` when there is none.
pub fn start_of(pid: u32) -> Option<Start> {
    kinfo(libc::KERN_PROC_PID, pid).iter().find(|k| k.pid as u32 == pid && u32::from(k.stat) != libc::SZOMB).map(start)
}

/// The program a process runs, and its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub exe: PathBuf,
    pub args: Vec<OsString>,
}

/// Other users' processes give their path only; `None` when even that is not known.
pub fn program(pid: u32, buf: &mut Vec<u8>) -> Option<Program> {
    if let Some(p) = proc_args(pid, buf).and_then(parse_args) {
        return Some(p);
    }
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid as libc::c_int, path.as_mut_ptr().cast(), path.len() as u32) };
    if n <= 0 {
        return None;
    }
    path.truncate(n as usize);
    Some(Program { exe: PathBuf::from(OsString::from_vec(path)), args: Vec::new() })
}

fn proc_args(pid: u32, buf: &mut Vec<u8>) -> Option<&[u8]> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut call = |out: *mut libc::c_void, len: &mut usize| unsafe {
        libc::sysctl(mib.as_mut_ptr(), mib.len() as libc::c_uint, out, len, std::ptr::null_mut(), 0) == 0
    };
    let mut len = 0usize;
    if !call(std::ptr::null_mut(), &mut len) {
        return None;
    }
    if buf.len() < len {
        buf.resize(len, 0);
    }
    len = buf.len();
    if !call(buf.as_mut_ptr().cast(), &mut len) {
        return None;
    }
    buf.get(..len)
}

/// `KERN_PROCARGS2`: argc, the program's path, NULs, then the arguments separated by NULs (and the
/// environment, which is not looked at: it may hold secrets).
fn parse_args(data: &[u8]) -> Option<Program> {
    let (argc, rest) = data.split_first_chunk::<4>()?;
    let argc = i32::from_ne_bytes(*argc).max(0) as usize;
    let end = rest.iter().position(|c| *c == 0).unwrap_or(rest.len());
    let (exe, rest) = rest.split_at(end);
    if exe.is_empty() {
        return None;
    }
    let first = rest.iter().position(|c| *c != 0).unwrap_or(rest.len());
    let args = rest[first..].split(|c| *c == 0).take(argc).filter(|a| !a.is_empty()).map(|a| OsStr::from_bytes(a).to_os_string()).collect();
    Some(Program { exe: PathBuf::from(OsStr::from_bytes(exe)), args })
}

/// The folder a process works in right now (own processes only).
pub fn cwd(pid: u32) -> Option<PathBuf> {
    let info = pid_info::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO)?;
    let dir = &info.pvi_cdir;
    if dir.vip_vi.vi_stat.vst_dev == 0 {
        return None;
    }
    // The path is a flat 1024-byte buffer, declared as an array of arrays.
    let bytes = unsafe { std::slice::from_raw_parts((&raw const dir.vip_path).cast::<u8>(), size_of_val(&dir.vip_path)) };
    let end = bytes.iter().position(|c| *c == 0)?;
    (end > 0).then(|| PathBuf::from(OsStr::from_bytes(&bytes[..end])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_program_arguments() {
        let mut data = 3i32.to_ne_bytes().to_vec();
        data.extend_from_slice(b"/opt/My App/bin/tool\0\0\0\0tool\0--name\0\xd0\xaf b\0SECRET=1\0PATH=/bin\0");
        let p = parse_args(&data).unwrap();
        assert_eq!(p.exe, PathBuf::from("/opt/My App/bin/tool"));
        assert_eq!(p.args, ["tool", "--name", "Я b"], "the environment is not taken for arguments");
        assert_eq!(parse_args(&0i32.to_ne_bytes()), None);
        assert_eq!(parse_args(b"ab"), None);
    }

    #[test]
    fn knows_itself() {
        let me = std::process::id();
        let everyone = all();
        assert!(everyone.iter().any(|c| c.pid == me));
        let launchd = everyone.iter().find(|c| c.pid == 1).expect("other users' processes are listed too");
        assert_eq!((launchd.uid, launchd.ppid), (0, 0));
        assert!(launchd.comm.starts_with(b"launchd\0"));
        let c = one(me).unwrap();
        assert_eq!(c.ppid, std::os::unix::process::parent_id());
        assert_eq!((c.pid, c.uid), (me, unsafe { libc::getuid() }));
        assert!(c.mem > 0 && c.cpu > 0 && c.start.0 > 0);
        assert_eq!(start_of(me), Some(c.start));
        let p = program(me, &mut Vec::new()).unwrap();
        assert_eq!(p.exe.file_name(), std::env::current_exe().unwrap().file_name());
        assert_eq!(cwd(me).unwrap().canonicalize().unwrap(), std::env::current_dir().unwrap().canonicalize().unwrap());
        assert!(start_of(1).is_some(), "launchd");
        assert!(one(i32::MAX as u32).is_none());
    }
}
