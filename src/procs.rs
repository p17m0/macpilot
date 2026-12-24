//! Processes: collection, safety classification, human-readable descriptions and control.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use sysinfo::{System, Users};

use crate::proclist::{self, Counters, Start, State};
use crate::{tr, trf};

/// How dangerous it is to stop a process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Safety {
    /// A regular process of the current user.
    #[default]
    User,
    /// A system process or another user's process: needs explicit confirmation.
    System,
    /// MacPilot itself: quit it by closing the window.
    Own,
    /// Vital to macOS: stopping it is blocked.
    Critical,
}

impl Safety {
    pub fn label(self) -> &'static str {
        match self {
            Safety::User => tr("yours"),
            Safety::System => tr("system"),
            Safety::Critical => tr("critical"),
            Safety::Own => "MacPilot",
        }
    }

    pub fn explain(self) -> &'static str {
        match self {
            Safety::User => tr("Your process. Safe to stop; unsaved work in it may be lost."),
            Safety::System => {
                tr("System or another user's process. macOS usually restarts it, but stopping it may cause glitches. Type “yes” to confirm.")
            }
            Safety::Critical => tr("Vital to macOS. Stopping it would freeze the Mac, log you out or restart it — blocked."),
            Safety::Own => tr("This is MacPilot itself. To quit it, close the window or press ⌘Q."),
        }
    }

    /// Stopping is not offered.
    pub fn blocked(self) -> bool {
        matches!(self, Safety::Critical | Safety::Own)
    }
}

/// What stays the same while a process runs. Read once and shared by all snapshots.
#[derive(Debug, Default)]
pub struct ProcId {
    pub pid: u32,
    pub start: Start,
    pub name: String,
    pub exe: Option<PathBuf>,
    pub cmd: String,
    /// The folder it worked in when it was first seen; [`Snapshot::running_in`] asks for the current one.
    pub cwd: Option<PathBuf>,
    pub user: String,
    pub uid: Option<u32>,
    pub safety: Safety,
    /// The outermost .app bundle the process belongs to.
    pub app: Option<PathBuf>,
    /// The app's main process (can be quit like ⌘Q).
    pub is_main_app: bool,
    /// Name, app and command line in lower case, for the search (made on the first search).
    search: OnceLock<String>,
}

/// A process: what it is (see [`ProcId`], reachable directly: `p.name`) and what it does right now.
#[derive(Clone, Debug)]
pub struct ProcInfo {
    pub id: Arc<ProcId>,
    pub ppid: Option<u32>,
    pub cpu: f32,
    pub mem: u64,
    pub vmem: u64,
    pub status: &'static str,
    pub stopped: bool,
    pub run_time: u64,
    /// Bytes since the previous refresh.
    pub disk_read: u64,
    pub disk_write: u64,
    /// Energy use, watts (CPU and GPU work of the process). `None` for other users' processes.
    pub power: Option<f32>,
}

impl std::ops::Deref for ProcInfo {
    type Target = ProcId;
    fn deref(&self) -> &ProcId {
        &self.id
    }
}

impl ProcId {
    pub fn app_name(&self) -> Option<String> {
        self.app.as_ref().map(|a| bundle_name(a))
    }

    /// Whether the search `needle` (in lower case) finds this process: by name, app, command line or PID.
    pub fn found_by(&self, needle: &str) -> bool {
        let text = self.search.get_or_init(|| format!("{}\n{}\n{}", self.name, self.app_name().unwrap_or_default(), self.cmd).to_lowercase());
        needle.is_empty() || text.contains(needle) || needle.parse() == Ok(self.pid)
    }

    /// The process as something to send signals to.
    pub fn target(&self) -> Target {
        Target { pid: self.pid, start: self.start }
    }
}

/// One particular process. A pid alone may belong to another process by the time the user has
/// confirmed the dialog; together with the start time it cannot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub pid: u32,
    pub start: Start,
}

impl Target {
    pub fn alive(&self) -> bool {
        proclist::start_of(self.pid) == Some(self.start)
    }
}

pub fn bundle_name(app: &Path) -> String {
    app.file_name().map(|n| n.to_string_lossy().trim_end_matches(".app").to_string()).unwrap_or_default()
}

/// Processes of one app (all Chrome helpers → "Google Chrome").
#[derive(Clone, Debug)]
pub struct AppGroup {
    pub key: String,
    pub label: String,
    pub app: Option<PathBuf>,
    pub pids: Vec<u32>,
    pub cpu: f32,
    pub mem: u64,
    /// Watts, summed over the processes macOS reports it for (`None`: none of them).
    pub power: Option<f32>,
    pub safety: Safety,
}

/// A cheap-to-clone picture of the system, safe to pass between threads.
#[derive(Clone, Default)]
pub struct Snapshot {
    pub my_uid: u32,
    pub my_pid: u32,
    pub procs: Vec<ProcInfo>,
    pub by_pid: HashMap<u32, usize>,
    groups: Arc<Vec<AppGroup>>,
    pub cpu_total: f32,
    pub cpu_count: usize,
    pub mem_used: u64,
    pub mem_total: u64,
    pub swap_used: u64,
    pub swap_total: u64,
    /// macOS memory pressure: 1 normal, 2 warning, 4 critical.
    pub pressure: u32,
}

pub struct Monitor {
    sys: System,
    users: Users,
    seen: HashMap<u32, Seen>,
    /// Reused for the arguments of new processes.
    buf: Vec<u8>,
    pub snap: Snapshot,
}

/// A process as of the refresh its rates are counted from.
struct Seen {
    at: u64,
    was: Counters,
    /// `None`: a process without a path (`kernel_task`, one that is just ending) — not shown.
    id: Option<Arc<ProcId>>,
    rates: Rates,
}

#[derive(Clone, Copy, Default)]
struct Rates {
    cpu: f32,
    disk_read: u64,
    disk_write: u64,
    power: Option<f32>,
}

impl std::ops::Deref for Monitor {
    type Target = Snapshot;
    fn deref(&self) -> &Snapshot {
        &self.snap
    }
}

impl Default for Monitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Monitor {
    pub fn new() -> Self {
        let mut m = Monitor {
            sys: System::new(),
            users: Users::new_with_refreshed_list(),
            seen: HashMap::new(),
            buf: Vec::new(),
            snap: Snapshot { my_uid: unsafe { libc::getuid() }, my_pid: std::process::id(), ..Default::default() },
        };
        m.refresh();
        m
    }

    pub fn refresh(&mut self) {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        let list = proclist::all();
        let (ticks, unix) = (proclist::ticks(), crate::disk::now_unix().max(0) as u64);
        let mut seen = HashMap::with_capacity(list.len());
        let mut procs = Vec::with_capacity(list.len());
        for now in list {
            // It has ended; only its parent has not looked at the result yet. Nothing to show or stop.
            if now.state == State::Zombie {
                continue;
            }
            let pid = now.pid;
            let before = self.seen.remove(&pid).filter(|s| s.was.start == now.start);
            let entry = match before {
                Some(s) => {
                    // The same process running another program (a shell that became `node`).
                    let same = s.was.comm == now.comm && s.was.uid == now.uid;
                    let id = if same { s.id } else { self.identify(&now) };
                    let secs = ticks_to_secs(ticks.saturating_sub(s.at));
                    // Two refreshes in a row: too short to tell a rate, the last one still holds.
                    if secs < 0.2 { Seen { id, ..s } } else { Seen { at: ticks, rates: rates(&s.was, &now, secs), was: now, id } }
                }
                None => Seen { at: ticks, was: now, id: self.identify(&now), rates: Rates::default() },
            };
            if let Some(id) = &entry.id {
                let r = entry.rates;
                procs.push(ProcInfo {
                    id: id.clone(),
                    ppid: (now.ppid > 0).then_some(now.ppid),
                    cpu: r.cpu,
                    mem: now.mem,
                    vmem: now.vmem,
                    status: status_text(now.state),
                    stopped: now.state == State::Stopped,
                    run_time: unix.saturating_sub(now.start.0),
                    disk_read: r.disk_read,
                    disk_write: r.disk_write,
                    power: r.power,
                });
            }
            seen.insert(pid, entry);
        }
        self.seen = seen;
        let s = &mut self.snap;
        s.by_pid = procs.iter().enumerate().map(|(i, p)| (p.pid, i)).collect();
        s.groups = Arc::new(group(&procs));
        s.procs = procs;
        s.cpu_total = self.sys.global_cpu_usage();
        s.cpu_count = self.sys.cpus().len();
        s.mem_used = self.sys.used_memory();
        s.mem_total = self.sys.total_memory();
        s.swap_used = self.sys.used_swap();
        s.swap_total = self.sys.total_swap();
        s.pressure = memory_pressure();
    }

    /// The slow part, once per process: its program, arguments, owner and what they say about it.
    fn identify(&mut self, c: &Counters) -> Option<Arc<ProcId>> {
        let program = proclist::program(c.pid, &mut self.buf)?;
        let exe = program.exe;
        let name = exe.file_name().unwrap_or_default().to_string_lossy().to_string();
        let user = self.users.iter().find(|u| **u.id() == c.uid).map(|u| u.name().to_string()).unwrap_or_else(|| c.uid.to_string());
        let app = outer_app(&exe);
        Some(Arc::new(ProcId {
            pid: c.pid,
            start: c.start,
            safety: classify(c.pid, &name, Some(&exe), Some(c.uid), self.snap.my_uid, self.snap.my_pid),
            is_main_app: app.as_deref().is_some_and(|a| is_main_exe_of(&exe, a)),
            app,
            name,
            cmd: program.args.iter().map(|s| s.to_string_lossy()).collect::<Vec<_>>().join(" "),
            cwd: proclist::cwd(c.pid),
            user,
            uid: Some(c.uid),
            exe: Some(exe),
            search: OnceLock::new(),
        }))
    }
}

/// How much of everything a process used per second (disk: in all) between two readings.
fn rates(was: &Counters, now: &Counters, secs: f64) -> Rates {
    let per_sec = |a: u64, b: u64| b.saturating_sub(a) as f64 / secs;
    Rates {
        cpu: (ticks_to_secs(now.cpu.saturating_sub(was.cpu)) / secs * 100.0) as f32,
        disk_read: now.disk_read.saturating_sub(was.disk_read),
        disk_write: now.disk_written.saturating_sub(was.disk_written),
        power: was.energy.zip(now.energy).map(|(a, b)| (per_sec(a, b) / 1e9) as f32),
    }
}

/// Kernel clock ticks (24 MHz on Apple Silicon, nanoseconds on Intel) to seconds.
fn ticks_to_secs(t: u64) -> f64 {
    static SCALE: OnceLock<f64> = OnceLock::new();
    let scale = SCALE.get_or_init(proclist::seconds_per_tick);
    t as f64 * scale
}

/// Group processes by app, in the order of their first process.
fn group(procs: &[ProcInfo]) -> Vec<AppGroup> {
    #[derive(PartialEq, Eq, Hash)]
    enum Key<'a> {
        App(&'a Path),
        Name(&'a str),
    }
    let mut index: HashMap<Key, usize> = HashMap::new();
    let mut out: Vec<AppGroup> = Vec::new();
    for p in procs {
        let key = p.app.as_deref().map_or(Key::Name(&p.name), Key::App);
        let i = *index.entry(key).or_insert_with(|| {
            let (key, label) = match &p.app {
                Some(app) => (app.to_string_lossy().to_string(), bundle_name(app)),
                None => (format!("name:{}", p.name), p.name.clone()),
            };
            let app = p.app.clone();
            out.push(AppGroup { key, label, app, pids: Vec::new(), cpu: 0.0, mem: 0, power: None, safety: Safety::User });
            out.len() - 1
        });
        let g = &mut out[i];
        g.pids.push(p.pid);
        g.cpu += p.cpu;
        g.mem += p.mem;
        if let Some(w) = p.power {
            g.power = Some(g.power.unwrap_or(0.0) + w);
        }
        g.safety = g.safety.max(p.safety);
    }
    out
}

fn memory_pressure() -> u32 {
    let mut v: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    let name = c"kern.memorystatus_vm_pressure_level";
    let r = unsafe { libc::sysctlbyname(name.as_ptr(), &mut v as *mut _ as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) };
    if r == 0 { v as u32 } else { 1 }
}

impl Snapshot {
    pub fn is_root(&self) -> bool {
        self.my_uid == 0
    }

    pub fn get(&self, pid: u32) -> Option<&ProcInfo> {
        self.by_pid.get(&pid).map(|&i| &self.procs[i])
    }

    pub fn alive(&self, pid: u32) -> bool {
        self.by_pid.contains_key(&pid)
    }

    pub fn cpu_total(&self) -> f32 {
        self.cpu_total
    }
    pub fn cpu_count(&self) -> usize {
        self.cpu_count
    }
    pub fn mem_used(&self) -> u64 {
        self.mem_used
    }
    pub fn mem_total(&self) -> u64 {
        self.mem_total
    }
    pub fn swap_used(&self) -> u64 {
        self.swap_used
    }
    pub fn swap_total(&self) -> u64 {
        self.swap_total
    }

    /// Processes grouped by app (counted once per refresh).
    pub fn groups(&self) -> &[AppGroup] {
        &self.groups
    }

    pub fn group(&self, key: &str) -> Option<&AppGroup> {
        self.groups.iter().find(|g| g.key == key)
    }

    /// Your processes whose program is inside `path`, or that work in a folder inside it right now.
    pub fn running_in(&self, path: &Path) -> Vec<&ProcInfo> {
        let inside = |p: &&ProcInfo| {
            p.exe.as_deref().is_some_and(|e| e.starts_with(path))
                || proclist::cwd(p.pid).as_deref().or(p.cwd.as_deref()).is_some_and(|c| c.starts_with(path))
        };
        self.procs.iter().filter(inside).collect()
    }

    /// These processes as something to send signals to; the ones already gone are left out.
    pub fn targets(&self, pids: &[u32]) -> Vec<Target> {
        pids.iter().filter_map(|p| self.get(*p)).map(|p| p.target()).collect()
    }

    /// Depth-first order of the process tree: (pid, depth).
    pub fn tree_order(&self, visible: &HashSet<u32>, cmp: &dyn Fn(&ProcInfo, &ProcInfo) -> std::cmp::Ordering) -> Vec<(u32, usize)> {
        let mut children: HashMap<Option<u32>, Vec<u32>> = HashMap::new();
        for p in &self.procs {
            if !visible.contains(&p.pid) {
                continue;
            }
            // A root is a process whose parent is hidden or gone.
            let parent = p.ppid.filter(|pp| visible.contains(pp) && *pp != p.pid);
            children.entry(parent).or_default().push(p.pid);
        }
        for v in children.values_mut() {
            v.sort_by(|a, b| cmp(self.get(*a).unwrap(), self.get(*b).unwrap()));
        }
        let mut out = Vec::with_capacity(visible.len());
        let mut stack: Vec<(u32, usize)> = children.get(&None).map(|v| v.iter().rev().map(|p| (*p, 0)).collect()).unwrap_or_default();
        let mut seen = HashSet::new();
        while let Some((pid, depth)) = stack.pop() {
            if !seen.insert(pid) {
                continue;
            }
            out.push((pid, depth));
            if let Some(ch) = children.get(&Some(pid)) {
                for c in ch.iter().rev() {
                    stack.push((*c, depth + 1));
                }
            }
        }
        out
    }
}

fn status_text(s: State) -> &'static str {
    match s {
        State::Running => tr("running"),
        State::Waiting => tr("waiting"),
        State::Stopped => tr("PAUSED"),
        State::Zombie => tr("zombie"),
        State::Unknown => "—",
    }
}

/// The outermost `.app` in a path (Chrome.app for helpers inside it).
pub fn outer_app(exe: &Path) -> Option<PathBuf> {
    let b = exe.as_os_str().as_bytes();
    let mut from = 0;
    while let Some(i) = b[from..].windows(4).position(|w| w == b".app") {
        let end = from + i + 4;
        if b.get(end).is_none_or(|c| *c == b'/') {
            return Some(PathBuf::from(OsStr::from_bytes(&b[..end])));
        }
        from = end;
    }
    None
}

/// `X.app/Contents/MacOS/X` at the top level of the bundle `app` — its main executable.
fn is_main_exe_of(exe: &Path, app: &Path) -> bool {
    exe.parent().and_then(|d| d.strip_prefix(app).ok()) == Some(Path::new("Contents/MacOS"))
}

/// Stopping these would freeze the Mac, log you out or restart it.
const CRITICAL: &[&str] = &[
    "kernel_task",
    "launchd",
    "WindowServer",
    "loginwindow",
    "logd",
    "configd",
    "securityd",
    "opendirectoryd",
    "diskarbitrationd",
    "fseventsd",
    "notifyd",
    "powerd",
    "watchdogd",
    "kextd",
    "kernelmanagerd",
    "coreservicesd",
    "launchservicesd",
    "runningboardd",
    "trustd",
    "syspolicyd",
    "amfid",
    "endpointsecurityd",
    "sandboxd",
    "distnoted",
    "UserEventAgent",
    "thermalmonitord",
    "hidd",
    "apfsd",
    "mDNSResponder",
    "tccd",
    "cfprefsd",
    "backboardd",
];

pub fn classify(pid: u32, name: &str, exe: Option<&Path>, uid: Option<u32>, my_uid: u32, my_pid: u32) -> Safety {
    if pid == my_pid {
        return Safety::Own;
    }
    if pid <= 1 || CRITICAL.contains(&name) {
        return Safety::Critical;
    }
    let sys_path = exe.is_some_and(|e| {
        let s = e.to_string_lossy();
        s.starts_with("/System/") || s.starts_with("/usr/libexec/") || s.starts_with("/usr/sbin/") || s.starts_with("/sbin/")
    });
    if sys_path || uid != Some(my_uid) {
        return Safety::System;
    }
    Safety::User
}

/// What the process is, in plain words.
pub fn describe(p: &ProcInfo) -> String {
    let exe_name = p.exe.as_ref().and_then(|e| e.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    for n in [p.name.as_str(), exe_name.as_str()] {
        if let Some(d) = known(n) {
            return d.to_string();
        }
    }
    let exe_s = p.exe.as_ref().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
    if let Some(app) = p.app_name() {
        if p.is_main_app {
            return if exe_s.starts_with("/System/") {
                trf("Built-in macOS app “{0}” — main process.", &[&app])
            } else {
                trf("App “{0}” — main process.", &[&app])
            };
        }
        return trf("Helper process of “{0}” (tabs, rendering, plug-ins and so on).", &[&app]);
    }
    let s = if exe_s.starts_with("/System/") || exe_s.starts_with("/usr/libexec/") || exe_s.starts_with("/usr/sbin/") {
        tr("A macOS background service. launchd starts it and restarts it if needed.")
    } else if exe_s.starts_with("/opt/homebrew/") || exe_s.starts_with("/usr/local/") {
        tr("A program installed with Homebrew or by hand.")
    } else if exe_s.starts_with("/usr/bin/") || exe_s.starts_with("/bin/") {
        tr("A standard macOS command-line tool.")
    } else if exe_s.contains("/.cargo/") {
        tr("A tool installed with Cargo (Rust).")
    } else if exe_s.contains("/.nvm/") || exe_s.ends_with("/node") {
        tr("A Node.js process.")
    } else if exe_s.is_empty() {
        tr("Path not available (usually a root process — macOS hides its details).")
    } else {
        tr("Unknown process — check its path and command line below.")
    };
    s.to_string()
}

fn known(name: &str) -> Option<&'static str> {
    Some(match name {
        "kernel_task" => tr("The macOS kernel. High CPU often means the Mac is hot and the kernel is throttling to cool it down."),
        "launchd" => tr("PID 1 — the parent of all processes. Starts services and watches them."),
        "WindowServer" => tr("Draws everything on screen. Uses more CPU with several displays, transparency and animations."),
        "loginwindow" => tr("Your login session. Stopping it logs you out."),
        "Finder" => tr("Finder: files and the desktop. Safe to relaunch."),
        "Dock" => tr("Dock, Mission Control and Launchpad. Restarts automatically."),
        "SystemUIServer" | "ControlCenter" => tr("Menu bar icons and Control Center."),
        "NotificationCenter" => tr("Notifications and widgets."),
        "WindowManager" => tr("Window management and Stage Manager."),
        "mds" | "mds_stores" | "mdworker" | "mdworker_shared" | "mdbulkimport" | "corespotlightd" => {
            tr("Spotlight indexing. Heavy use after updates or copying many files is normal and passes.")
        }
        "backupd" | "backupd-helper" => tr("Time Machine backups."),
        "cloudd" | "bird" | "fileproviderd" => tr("iCloud and cloud drives syncing (iCloud Drive, Dropbox, Google Drive…)."),
        "photoanalysisd" | "mediaanalysisd" => tr("Photo and video analysis (faces, objects, Live Text). Runs while the Mac is idle."),
        "photolibraryd" => tr("The Photos library."),
        "softwareupdated" => tr("Checks for and downloads macOS updates."),
        "nsurlsessiond" => tr("Background downloads for macOS and apps."),
        "trustd" | "securityd" | "secd" => tr("Certificates, keychain and encryption."),
        "syspolicyd" | "XprotectService" | "XProtect" | "XProtectPluginService" | "amfid" => {
            tr("Built-in security: Gatekeeper, XProtect antivirus and code signature checks.")
        }
        "coreaudiod" => tr("Sound. If audio stops working, restarting it often helps (it relaunches itself)."),
        "bluetoothd" => tr("Bluetooth."),
        "airportd" | "WiFiAgent" => tr("Wi-Fi."),
        "mDNSResponder" => tr("DNS and Bonjour. Without it the internet does not work."),
        "configd" => tr("Network configuration."),
        "powerd" => tr("Power and sleep."),
        "hidd" => tr("Keyboard, mouse and trackpad."),
        "corebrightnessd" => tr("Display brightness and Night Shift."),
        "runningboardd" => tr("Manages the lifecycle of app processes."),
        "cfprefsd" => tr("Stores app settings (plist files)."),
        "logd" => tr("System log."),
        "fseventsd" => tr("Tracks file changes (for Spotlight, Time Machine, IDEs)."),
        "sharingd" | "rapportd" => tr("AirDrop, Handoff and Continuity with your other Apple devices."),
        "identityservicesd" | "imagent" => tr("iMessage and FaceTime."),
        "suggestd" | "assistantd" | "Siri" | "knowledge-agent" | "biomed" | "duetexpertd" => tr("Siri and suggestions."),
        "akd" | "accountsd" => tr("Apple ID and internet accounts."),
        "tccd" => tr("Privacy permissions (camera, microphone, file access)."),
        "locationd" => tr("Location services."),
        "com.apple.WebKit.WebContent" => tr("A Safari tab or a web view inside an app. Many of them are normal."),
        "com.apple.WebKit.Networking" | "com.apple.WebKit.GPU" => tr("WebKit helper (Safari and web views)."),
        "node" => tr("Node.js — a script or a dev server (npm, vite, next…)."),
        "python" | "python3" | "Python" => tr("A Python script."),
        "ruby" => tr("A Ruby script."),
        "java" => tr("A Java app (Gradle, IntelliJ, Minecraft…)."),
        "com.docker.backend" | "com.docker.virtualization" | "com.docker.build" | "Docker Desktop" => {
            tr("Docker. Its virtual machine can use a lot of memory.")
        }
        "com.apple.Virtualization.VirtualMachine" => tr("A virtual machine (Docker, UTM, OrbStack, simulators…)."),
        "zsh" | "bash" | "fish" | "sh" | "login" => tr("A terminal shell."),
        "sshd" | "sshd-session" => tr("SSH server — someone is connected to this Mac, or Remote Login is on."),
        "ssh" => tr("SSH client — a connection to a remote server."),
        "ssh-agent" | "gpg-agent" => tr("Keeps SSH/GPG keys in memory."),
        "Terminal" | "iTerm2" => tr("Terminal."),
        "cargo" | "rustc" | "rust-analyzer" => tr("Rust tools (build, compiler, editor support)."),
        "thermalmonitord" => tr("Temperature monitoring."),
        "watchdogd" => tr("Watchdog. Stopping it restarts the Mac."),
        "screencaptureui" => tr("Screenshots and screen recording."),
        "ReportCrash" | "spindump" => tr("Collects crash and hang reports."),
        "VTDecoderXPCService" => tr("Hardware video decoding."),
        "MTLCompilerService" => tr("Compiles Metal shaders (graphics)."),
        "usbmuxd" | "AMPDevicesAgent" => tr("Talks to your iPhone or iPad over USB."),
        "postgres" | "mysqld" | "redis-server" | "mongod" => tr("A database server (usually for development)."),
        "nginx" | "httpd" => tr("A web server."),
        "ollama" => tr("Ollama — local AI models (can use a lot of memory and GPU)."),
        "SourceKitService" | "XCBBuildService" => tr("Xcode helper (code completion, building)."),
        "macpilot" | "macpilot-gui" | "MacPilot" => tr("This app (MacPilot)."),
        _ => return None,
    })
}

/// Send a signal. Returns a readable error.
pub fn send_signal(t: Target, sig: i32) -> Result<(), String> {
    if !t.alive() {
        return Err(tr("the process has already exited").into());
    }
    let pid = t.pid as libc::pid_t;
    let paused = sig == libc::SIGTERM && proclist::one(t.pid).is_some_and(|c| c.state == State::Stopped);
    if unsafe { libc::kill(pid, sig) } == 0 {
        // A paused process gets the request to quit only once it runs again.
        if paused {
            unsafe { libc::kill(pid, libc::SIGCONT) };
        }
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    Err(match err.raw_os_error() {
        Some(libc::EPERM) => tr("not allowed — the process belongs to another user or root").into(),
        Some(libc::ESRCH) => tr("the process has already exited").into(),
        _ => err.to_string(),
    })
}

/// Send a signal as administrator: macOS shows its own password prompt.
pub fn send_signal_admin(targets: &[Target], sig: i32) -> Result<(), String> {
    let list = targets.iter().filter(|t| t.alive()).map(|t| t.pid.to_string()).collect::<Vec<_>>().join(" ");
    if list.is_empty() {
        return Err(tr("the process has already exited").into());
    }
    let script = format!("do shell script \"/bin/kill -{sig} {list}\" with administrator privileges");
    let out = std::process::Command::new("osascript").arg("-e").arg(script).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    Err(if err.contains("-128") { tr("Cancelled.").into() } else { err.trim().to_string() })
}

/// Quit an app like ⌘Q — it can save its state and ask about unsaved documents.
/// Runs in the background because the app may show a save dialog.
pub fn quit_app(app: &Path) {
    let path = app.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("tell application \"{path}\" to quit");
    std::thread::spawn(move || {
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
}

/// Listening network ports per process (TCP listen + UDP), via `lsof`.
pub fn listening_ports() -> HashMap<u32, Vec<String>> {
    let out = crate::run_output("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-iUDP", "-F", "pPn"]);
    let mut m: HashMap<u32, Vec<String>> = HashMap::new();
    let (mut pid, mut proto) = (0u32, String::new());
    for line in out.lines() {
        let (tag, val) = line.split_at(1);
        match tag {
            "p" => pid = val.parse().unwrap_or(0),
            "P" => proto = val.to_string(),
            "n" if pid > 0 => {
                // "*:3000", "127.0.0.1:5432", "[::1]:8080"; skip connected UDP sockets ("a->b").
                if val.contains("->") {
                    continue;
                }
                let port = val.rsplit(':').next().unwrap_or("");
                if port.is_empty() || port == "*" {
                    continue;
                }
                let local = val.starts_with("127.") || val.starts_with("[::1]") || val.starts_with("localhost");
                let entry = if local { format!("{proto} {port} ({})", tr("local")) } else { format!("{proto} {port}") };
                let v = m.entry(pid).or_default();
                if !v.contains(&entry) {
                    v.push(entry);
                }
            }
            _ => {}
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_processes() {
        assert_eq!(classify(1, "launchd", None, Some(0), 501, 9999), Safety::Critical);
        assert_eq!(classify(300, "WindowServer", None, Some(88), 501, 9999), Safety::Critical);
        assert_eq!(classify(9999, "macpilot", None, Some(501), 501, 9999), Safety::Own);
        assert_eq!(classify(500, "mds", Some(Path::new("/System/Library/mds")), Some(0), 501, 1), Safety::System);
        assert_eq!(classify(600, "node", Some(Path::new("/opt/homebrew/bin/node")), Some(501), 501, 1), Safety::User);
    }

    #[test]
    fn app_bundles() {
        let helper = Path::new(
            "/Applications/Google Chrome.app/Contents/Frameworks/X.framework/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper",
        );
        let app = outer_app(helper).unwrap();
        assert_eq!(app, Path::new("/Applications/Google Chrome.app"));
        assert!(!is_main_exe_of(helper, &app));
        assert!(is_main_exe_of(Path::new("/Applications/Safari.app/Contents/MacOS/Safari"), Path::new("/Applications/Safari.app")));
        assert_eq!(outer_app(Path::new("/Applications/Safari.app")).unwrap(), Path::new("/Applications/Safari.app"));
        assert_eq!(outer_app(Path::new("/opt/my.application/x.apple")), None);
        assert_eq!(outer_app(Path::new("/a.apps/b.app/c")).unwrap(), Path::new("/a.apps/b.app"));
    }

    fn proc(pid: u32, name: &str, app: Option<&str>, mem: u64) -> ProcInfo {
        let id = ProcId { pid, name: name.into(), app: app.map(Into::into), cmd: format!("/bin/{name} --Port 80"), ..Default::default() };
        ProcInfo {
            id: Arc::new(id),
            ppid: None,
            cpu: 1.0,
            mem,
            vmem: 0,
            status: "",
            stopped: false,
            run_time: 0,
            disk_read: 0,
            disk_write: 0,
            power: None,
        }
    }

    #[test]
    fn groups_and_search() {
        let chrome = Some("/Applications/Chrome.app");
        let procs = [proc(10, "node", None, 5), proc(11, "Chrome", chrome, 100), proc(12, "node", None, 7), proc(13, "Helper", chrome, 50)];
        let g = group(&procs);
        assert_eq!(
            g.iter().map(|g| (g.label.as_str(), g.mem, g.pids.clone())).collect::<Vec<_>>(),
            [("node", 12, vec![10, 12]), ("Chrome", 150, vec![11, 13])]
        );
        assert_eq!((g[0].key.as_str(), g[1].key.as_str()), ("name:node", "/Applications/Chrome.app"));
        let found = |needle: &str| procs.iter().filter(|p| p.found_by(needle)).map(|p| p.pid).collect::<Vec<_>>();
        assert_eq!(found("chrome"), [11, 13], "a helper is found by its app");
        assert_eq!(found("--port"), [10, 11, 12, 13]);
        assert_eq!(found("12"), [12]);
        assert_eq!(found(""), [10, 11, 12, 13]);
    }

    #[test]
    fn rates_between_refreshes() {
        let me = proclist::one(std::process::id()).unwrap();
        let second = (1.0 / proclist::seconds_per_tick()) as u64;
        let was = Counters { cpu: 5 * second, disk_read: 100, disk_written: 10, energy: Some(1_000_000_000), ..me };
        let now = Counters { cpu: 6 * second, disk_read: 400, disk_written: 10, energy: Some(5_000_000_000), ..me };
        let r = rates(&was, &now, 2.0);
        assert!((r.cpu - 50.0).abs() < 0.1, "a second of CPU in two seconds: {}", r.cpu);
        assert_eq!((r.disk_read, r.disk_write), (300, 0));
        assert!((r.power.unwrap() - 2.0).abs() < 0.001);
        assert_eq!(rates(&Counters { energy: None, ..was }, &now, 2.0).power, None);
    }

    /// Pausing is seen, "Stop" works on a paused process, and a stale target is never signalled.
    #[test]
    fn pause_resume_and_stop() {
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id();
        let mut m = Monitor::new();
        let t = m.get(pid).expect("a new process is listed").target();
        let wait = |m: &mut Monitor, stopped: bool| {
            (0..100).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                m.refresh();
                m.get(pid).is_some_and(|p| p.stopped == stopped)
            })
        };
        send_signal(t, libc::SIGSTOP).unwrap();
        assert!(wait(&mut m, true), "the pause is seen");
        send_signal(t, libc::SIGCONT).unwrap();
        assert!(wait(&mut m, false), "the resume is seen");
        let other = Target { start: (t.start.0 - 1, 0), ..t };
        assert!(send_signal(other, libc::SIGKILL).is_err(), "another process that had this pid");
        assert!(t.alive());
        send_signal(t, libc::SIGSTOP).unwrap();
        assert!(wait(&mut m, true));
        send_signal(t, libc::SIGTERM).unwrap();
        // Before `wait` it is a zombie: gone for the user all the same.
        let gone = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            m.refresh();
            !m.alive(pid)
        });
        assert!(gone && !t.alive());
        child.wait().unwrap();
        assert!(!t.alive());
    }

    /// A process that becomes another program (`exec`) is shown as that program.
    #[test]
    fn sees_exec() {
        let mut child = std::process::Command::new("sh").args(["-c", "sleep 0.4; exec sleep 60"]).spawn().unwrap();
        let mut m = Monitor::new();
        let name = |m: &Monitor| m.get(child.id()).map(|p| p.name.clone());
        assert_ne!(name(&m).as_deref(), Some("sleep"));
        let seen = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            m.refresh();
            name(&m).as_deref() == Some("sleep")
        });
        let _ = child.kill();
        let _ = child.wait();
        assert!(seen);
    }
}
