//! MacPilot — the window app.

mod access_view;
mod apps_view;
mod autostart;
mod battery_view;
mod clean_view;
mod disk_view;
mod history_view;
mod icons;
mod mac;
mod overview;
mod procs_view;
mod settings_view;
mod startup_view;
mod widgets;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use macpilot::actionlog::Kind;
use macpilot::apps::{AppInfo, Orphan};
use macpilot::clean::{self, Target};
use macpilot::devjunk::Junk;
use macpilot::disk::{self, DirStat, Entry, Scan, StaleItem};
use macpilot::dupes::DupScan;
use macpilot::procs::{self, Monitor, Snapshot};
use macpilot::settings::{BarItem, Settings, Theme};
use macpilot::startup::StartupItem;
use macpilot::{fmt, tr, trf};

use widgets::{self as w, C, Level, Txt};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Overview,
    Procs,
    Battery,
    Disk,
    Clean,
    Apps,
    Startup,
    History,
    Settings,
}

/// What each process listens on (pid → "8080 (local)").
type Ports = Arc<HashMap<u32, Vec<String>>>;

/// Disk volumes and big folders outside the home folder, gathered in the background.
#[derive(Clone, Default)]
pub struct SpaceInfo {
    pub volumes: Option<macpilot::space::Volumes>,
    pub snapshots: Vec<String>,
    /// Space macOS frees by itself when needed.
    pub purgeable: Option<u64>,
    /// Folders outside the home folder: (path, kind, size once measured).
    pub outside: Vec<(PathBuf, &'static str, Option<u64>)>,
    pub measuring: bool,
}

/// Battery state, refreshed in the background.
#[derive(Clone, Default)]
pub struct PowerInfo {
    /// `None` until the first reading, then `Some(None)` on Macs without a battery.
    pub battery: Option<Option<macpilot::battery::Battery>>,
    pub blockers: Vec<macpilot::battery::SleepBlocker>,
}

impl PowerInfo {
    pub fn battery(&self) -> Option<&macpilot::battery::Battery> {
        self.battery.as_ref().and_then(|b| b.as_ref())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProcView {
    Apps,
    Flat,
    Tree,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Pid,
    Count,
    Cpu,
    Mem,
    Power,
    Net,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DiskMode {
    Summary,
    List,
    Map,
    Big,
    Stale,
    Dupes,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CleanMode {
    System,
    Dev,
    /// What MacPilot moved to the Trash, with "Put Back".
    History,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AppsMode {
    Installed,
    Updates,
    Leftovers,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Sel {
    Pid(u32),
    Group(String),
}

pub enum Action {
    Signal {
        targets: Vec<procs::Target>,
        sig: i32,
        admin: bool,
    },
    QuitApp {
        app: PathBuf,
        main_pid: Option<u32>,
    },
    Trash {
        paths: Vec<PathBuf>,
        size: u64,
    },
    EmptyTrash,
    Startup {
        item: StartupItem,
        on: bool,
    },
    /// Local Time Machine snapshots, by date.
    DeleteSnapshots(Vec<String>),
}

pub struct Confirm {
    pub title: String,
    pub lines: Vec<(String, Level)>,
    pub action: Action,
    pub button: String,
    pub danger: bool,
    /// Word the user must type to confirm a dangerous action.
    pub require: Option<&'static str>,
    pub input: String,
}

impl Confirm {
    pub fn new(title: impl Into<String>, lines: Vec<(String, Level)>, action: Action, button: impl Into<String>) -> Confirm {
        Confirm { title: title.into(), lines, action, button: button.into(), danger: false, require: None, input: String::new() }
    }
}

pub enum Msg {
    Trashed {
        paths: Vec<PathBuf>,
        size: u64,
        result: Result<(), String>,
    },
    Signalled {
        result: Result<(), String>,
        pids: Vec<u32>,
        sig: i32,
    },
    Measured(usize, DirStat),
    /// Build output found in these scan results.
    Junk(Arc<disk::ScanShared>, Vec<Junk>),
    Apps(Vec<AppInfo>),
    Orphans(Vec<Orphan>),
    Leftovers(PathBuf, Vec<(PathBuf, u64)>),
    Startup(Vec<StartupItem>),
    /// The item's label, whether it was turned on, and how it went.
    StartupChanged(String, bool, Result<(), String>),
    TrashEmptied(Result<(), String>),
    Update(Result<Option<macpilot::update::Release>, String>),
    /// The new version is downloaded and checked (the path of the new app), or why not.
    UpdateReady(Result<PathBuf, String>),
    PutBack {
        path: PathBuf,
        at: i64,
        result: Result<(), macpilot::trash::PutBackError>,
    },
    AutoCleaned {
        paths: Vec<PathBuf>,
        size: u64,
        result: Result<(), String>,
    },
    /// What the scheduled cleanup would take right now: (items, bytes).
    AutoPreview(usize, u64),
    SnapshotsDeleted(Result<usize, String>),
    AppUpdates(macpilot::appupdates::Report),
    AppUpdated {
        update: macpilot::appupdates::Update,
        result: Result<(), String>,
    },
}

pub struct Gui {
    pub page: Page,
    pub settings: Settings,
    pub snap: Arc<Snapshot>,
    shared_snap: Arc<Mutex<Arc<Snapshot>>>,
    pub ports: Arc<Mutex<Ports>>,
    pub cpu_hist: VecDeque<f32>,
    pub mem_hist: VecDeque<f32>,
    last_hist: Instant,
    pub disks: sysinfo::Disks,
    last_disks: Instant,
    pub tx: Sender<Msg>,
    rx: Receiver<Msg>,
    pub ctx: egui::Context,
    pub confirm: Option<Confirm>,
    pub toast: Option<(String, Level, Instant)>,
    pub pending: Vec<(u32, String, Instant)>,

    // Processes
    pub view: ProcView,
    pub sort: SortKey,
    pub sort_desc: bool,
    pub filter: String,
    pub only_mine: bool,
    pub sel: Option<Sel>,
    pub focus_search: bool,

    /// Network use per process (pid → rate), refreshed every 3 seconds.
    pub net: Arc<Mutex<Arc<HashMap<u32, macpilot::net::Rate>>>>,
    /// Temperatures and fans; `None` on Macs without readable sensors.
    pub sensors: Arc<Mutex<Option<macpilot::sensors::Sensors>>>,
    /// Journal of what went to the Trash through MacPilot.
    pub trash_log: Vec<macpilot::trashlog::Entry>,
    /// Journal of everything MacPilot did (the History page).
    pub actions: Vec<macpilot::actionlog::Entry>,
    pub history_filter: history_view::Filter,
    /// The new version is being downloaded.
    pub update_installing: bool,
    auto_clean_running: bool,
    /// What the scheduled cleanup would take now, and when that was measured.
    pub auto_preview: Option<(usize, u64)>,
    auto_preview_at: Option<Instant>,
    pub auto_preview_running: bool,
    /// Newer versions of installed apps (after "Check for updates" on the Apps page).
    pub app_updates: Option<macpilot::appupdates::Report>,
    pub app_updates_checking: bool,
    /// Apps whose update is running now.
    pub app_updating: HashSet<PathBuf>,

    // Battery
    pub power: Arc<Mutex<PowerInfo>>,
    pub battery_hist: Vec<macpilot::battery::Sample>,
    /// Chart range: 1 or 7 days.
    pub battery_days: i64,
    last_battery_sample: Option<(i64, bool)>,

    pub settings_tab: settings_view::SettingsTab,

    // Disk
    pub space: Arc<Mutex<SpaceInfo>>,
    /// "What changed" period, days, and the result: (baseline time, changes).
    pub changes_days: i64,
    pub changes: Option<(Option<i64>, Vec<macpilot::space::Change>)>,
    pub scan: Option<Scan>,
    /// Fresh scan running in the background while `scan` shows cached results.
    pub rescan: Option<Scan>,
    /// On battery with a fresh cache the refresh waits for the power adapter.
    rescan_when_plugged: bool,
    pub cwd: PathBuf,
    pub entries: Vec<Entry>,
    pub entries_err: Option<String>,
    pub last_list: Instant,
    pub disk_sel: Option<PathBuf>,
    pub disk_mode: DiskMode,
    pub big: Vec<(u64, PathBuf)>,
    pub path_input: String,
    pub stale_days: i64,
    pub stale: Vec<StaleItem>,
    pub stale_dirty: bool,
    pub stale_checked: HashSet<PathBuf>,
    /// Large files ticked for the Trash.
    pub big_checked: HashSet<PathBuf>,
    pub dupes: Option<Arc<DupScan>>,
    /// For each duplicate group (keyed by its first path): the copy to keep.
    pub dupes_keep: HashMap<PathBuf, PathBuf>,
    /// Duplicate groups (by first path) the user chose to clean up. Nothing is selected by default.
    pub dupes_selected: HashSet<PathBuf>,

    // Cleanup
    pub clean_mode: CleanMode,
    pub targets: Vec<Target>,
    /// Ids of the cleanup places ticked on the Cleanup page; the safe ones from the start.
    pub clean_checked: HashSet<&'static str>,
    pub junk: Vec<Junk>,
    pub junk_dirty: bool,
    /// Looking for it right now, in the background.
    pub junk_looking: bool,
    pub junk_checked: HashSet<PathBuf>,

    // Apps
    pub apps_mode: AppsMode,
    pub apps: Option<Vec<AppInfo>>,
    pub orphans: Option<Vec<Orphan>>,
    pub orphans_checked: HashSet<PathBuf>,
    pub app_sel: Option<PathBuf>,
    pub leftovers: HashMap<PathBuf, Vec<(PathBuf, u64)>>,
    pub leftover_checked: HashSet<PathBuf>,
    pub apps_filter: String,

    // Startup
    pub startup: Option<Vec<StartupItem>>,

    pub autostart: bool,
    pub full_disk_access: bool,
    /// Menu bar item: when it was last updated.
    last_status: Option<Instant>,
    /// The apps listed in the menu bar menu, in its order: (bundle, its processes, group key).
    menu_apps: Vec<(PathBuf, Vec<u32>, String)>,
    /// Notifications: when each kind was last sent, and when the rules last ran.
    notified: HashMap<String, Instant>,
    last_alert_check: Instant,
    /// Update check: a newer release, the last error, and when it last ran.
    pub update: Option<macpilot::update::Release>,
    pub update_error: Option<String>,
    pub update_checking: bool,
    update_checked: Option<Instant>,
    /// GitHub answered in this session: only then "latest" is a checked fact.
    pub update_verified: bool,
    started: Instant,
    /// Scan progress watchdog: macOS blocks file access while a permission dialog is open.
    scan_files_seen: u64,
    scan_last_progress: Instant,
    pub scan_stalled: bool,
    #[allow(dead_code)]
    shot: Option<Shot>,
}

/// Developer screenshot mode: MACPILOT_SHOT=path.png (feature "dev-tools").
#[allow(dead_code)]
struct Shot {
    path: PathBuf,
    started: Instant,
    requested: bool,
    sent: bool,
}

impl Gui {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // MACPILOT_FRESH=1 (developer screenshots): look like a first launch.
        let settings = if cfg!(feature = "dev-tools") && std::env::var("MACPILOT_FRESH").is_ok() { Settings::default() } else { Settings::load() };
        match std::env::var("MACPILOT_LANG").ok().and_then(|l| macpilot::i18n::Lang::from_code(&l)) {
            Some(l) => macpilot::i18n::set_lang(l),
            None => settings.apply_lang(),
        }
        widgets::setup_style(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx, settings.theme);
        let ctx = cc.egui_ctx.clone();

        // Processes are collected in the background so the window never stutters.
        let first = Monitor::new();
        let shared_snap = Arc::new(Mutex::new(Arc::new(first.snap.clone())));
        {
            let shared = shared_snap.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let mut mon = first;
                loop {
                    // Hidden, only the menu bar (CPU, memory, the busiest app) and the alerts read it.
                    nap(Duration::from_millis(1500), Duration::from_secs(10));
                    mon.refresh();
                    *shared.lock().unwrap() = Arc::new(mon.snap.clone());
                    ctx.request_repaint();
                }
            });
        }
        // Listening ports, refreshed every 10 seconds while the Processes page is open: nothing else
        // shows them, and `lsof` looks through the open files of every process.
        let ports = Arc::new(Mutex::new(Arc::new(HashMap::new())));
        {
            let ports = ports.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                macpilot::background_qos();
                loop {
                    nap_while(ports_wanted, Duration::ZERO, Duration::MAX);
                    let p = Arc::new(procs::listening_ports());
                    *ports.lock().unwrap() = p;
                    ctx.request_repaint();
                    std::thread::sleep(Duration::from_secs(10));
                }
            });
        }

        // Disk volumes (what macOS, swap and files take): at start and every 10 minutes.
        let space = Arc::new(Mutex::new(SpaceInfo::default()));
        {
            let space = space.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                macpilot::background_qos();
                loop {
                    let v = macpilot::space::volumes();
                    let snaps = macpilot::space::local_snapshots();
                    let purgeable = mac::purgeable();
                    {
                        let mut s = space.lock().unwrap();
                        s.volumes = v;
                        s.snapshots = snaps;
                        s.purgeable = purgeable;
                    }
                    ctx.request_repaint();
                    std::thread::sleep(Duration::from_secs(600));
                }
            });
        }
        // Network per process: two readings of `nettop` three seconds apart give the rates.
        let net = Arc::new(Mutex::new(Arc::new(HashMap::new())));
        {
            let net = net.clone();
            std::thread::spawn(move || {
                macpilot::background_qos();
                let mut meter = macpilot::net::Meter::default();
                loop {
                    let rates = meter.sample();
                    *net.lock().unwrap() = Arc::new(rates);
                    // Elsewhere only the total in the menu bar menu needs it.
                    nap_while(net_wanted, Duration::from_secs(3), Duration::from_secs(20));
                }
            });
        }
        // Temperatures and fans.
        let sensors = Arc::new(Mutex::new(None));
        {
            let sensors = sensors.clone();
            std::thread::spawn(move || {
                macpilot::background_qos();
                let Some(smc) = macpilot::sensors::Smc::open() else { return };
                loop {
                    *sensors.lock().unwrap() = Some(smc.read());
                    nap(Duration::from_secs(3), Duration::from_secs(15));
                }
            });
        }
        // Battery: every 5 seconds; health (a slower call) every 5 minutes.
        let power = Arc::new(Mutex::new(PowerInfo::default()));
        {
            let power = power.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                macpilot::background_qos();
                let mut health: Option<(Option<u32>, Option<String>)> = None;
                for i in 0u64.. {
                    let mut b = macpilot::battery::read();
                    if let Some(b) = &mut b {
                        if i % 60 == 0 || health.is_none() {
                            macpilot::battery::read_health(b);
                            health = Some((b.health, b.condition.clone()));
                        } else if let Some((h, c)) = &health {
                            b.health = *h;
                            b.condition = c.clone();
                        }
                    }
                    let blockers = if i % 2 == 0 || i < 2 { Some(macpilot::battery::sleep_blockers()) } else { None };
                    let has = b.is_some();
                    {
                        let mut p = power.lock().unwrap();
                        p.battery = Some(b);
                        if let Some(bl) = blockers {
                            p.blockers = bl;
                        }
                    }
                    ctx.request_repaint();
                    if !has && i > 0 {
                        break; // no battery: nothing will change
                    }
                    // Hidden, the battery alerts (hot, draining) still need it, just not as often.
                    nap(Duration::from_secs(5), Duration::from_secs(30));
                }
            });
        }

        let (tx, rx) = channel();
        let targets = clean::targets();
        // Startup items, apps and leftovers of removed apps — in the background.
        {
            let tx = tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                macpilot::background_qos();
                let _ = tx.send(Msg::Startup(macpilot::startup::list()));
                ctx.request_repaint();
                let apps = macpilot::apps::list();
                let orphans = macpilot::apps::orphans(&apps);
                let _ = tx.send(Msg::Apps(apps));
                let _ = tx.send(Msg::Orphans(orphans));
                ctx.request_repaint();
            });
        }

        let home = macpilot::home();
        let snap = shared_snap.lock().unwrap().clone();
        let stale_days = settings.stale_days;
        let mut g = Gui {
            page: Page::Overview,
            snap,
            shared_snap,
            ports,
            cpu_hist: VecDeque::new(),
            mem_hist: VecDeque::new(),
            last_hist: Instant::now() - Duration::from_secs(5),
            disks: sysinfo::Disks::new_with_refreshed_list(),
            last_disks: Instant::now(),
            tx,
            rx,
            ctx,
            confirm: None,
            toast: None,
            pending: Vec::new(),
            view: ProcView::Apps,
            sort: SortKey::Mem,
            sort_desc: true,
            filter: String::new(),
            only_mine: false,
            sel: None,
            focus_search: false,
            settings_tab: settings_view::SettingsTab::default(),
            space,
            changes_days: 7,
            changes: None,
            net,
            sensors,
            trash_log: macpilot::trashlog::load(),
            actions: macpilot::actionlog::load(),
            history_filter: history_view::Filter::All,
            update_installing: false,
            auto_clean_running: false,
            auto_preview: None,
            auto_preview_at: None,
            auto_preview_running: false,
            app_updates: None,
            app_updates_checking: false,
            app_updating: HashSet::new(),
            power,
            battery_hist: macpilot::battery::load_history(),
            battery_days: 1,
            last_battery_sample: None,
            scan: None,
            rescan: None,
            rescan_when_plugged: false,
            cwd: home.clone(),
            entries: Vec::new(),
            entries_err: None,
            last_list: Instant::now() - Duration::from_secs(60),
            disk_sel: None,
            // The map shows at a glance where the space went.
            disk_mode: DiskMode::Map,
            big: Vec::new(),
            path_input: fmt::path(&home),
            stale_days,
            stale: Vec::new(),
            stale_dirty: true,
            stale_checked: HashSet::new(),
            big_checked: HashSet::new(),
            dupes: None,
            dupes_keep: HashMap::new(),
            dupes_selected: HashSet::new(),
            clean_mode: CleanMode::System,
            clean_checked: targets.iter().filter(|t| t.cleanable() && clean::target_safety(t) == disk::DelSafety::Safe).map(|t| t.id).collect(),
            targets,
            junk: Vec::new(),
            junk_dirty: true,
            junk_looking: false,
            junk_checked: HashSet::new(),
            apps_mode: AppsMode::Installed,
            apps: None,
            orphans: None,
            orphans_checked: HashSet::new(),
            app_sel: None,
            leftovers: HashMap::new(),
            leftover_checked: HashSet::new(),
            apps_filter: String::new(),
            startup: None,
            autostart: {
                autostart::migrate();
                autostart::enabled()
            },
            last_status: None,
            menu_apps: Vec::new(),
            notified: HashMap::new(),
            last_alert_check: Instant::now(),
            update: None,
            update_error: None,
            update_checking: false,
            update_checked: None,
            update_verified: false,
            started: Instant::now(),
            full_disk_access: macpilot::has_full_disk_access(),
            scan_files_seen: 0,
            scan_last_progress: Instant::now(),
            scan_stalled: false,
            shot: None,
            settings,
        };
        // Nothing is read from the home folder until the user agreed (asked on the Disk and Cleanup pages).
        macpilot::disk::set_excluded(g.settings.excluded_paths());
        if g.settings.file_access {
            g.remeasure_targets();
            if g.settings.scan_on_start {
                g.start_home_scan();
            }
        }
        if g.settings.notifications {
            mac::init_notifications();
        }
        g.dev_setup();
        g
    }

    /// Developer options for automated UI checks: MACPILOT_PAGE=disk:map etc.
    fn dev_setup(&mut self) {
        if let Ok(p) = std::env::var("MACPILOT_SHOT") {
            self.shot = Some(Shot { path: PathBuf::from(p), started: Instant::now(), requested: false, sent: false });
        }
        // MACPILOT_HIDDEN=1: start in the menu bar, as after closing the window (to measure idle use).
        if std::env::var("MACPILOT_HIDDEN").is_ok() {
            mac::hide_window();
        }
        match std::env::var("MACPILOT_THEME").as_deref() {
            Ok("dark") => apply_theme(&self.ctx, Theme::Dark),
            Ok("light") => apply_theme(&self.ctx, Theme::Light),
            _ => {}
        }
        // MACPILOT_FAKE_UPDATE=9.9.9 (developer screenshots): look as if that version were out.
        if let Some(v) = std::env::var("MACPILOT_FAKE_UPDATE").ok().filter(|_| cfg!(feature = "dev-tools")) {
            self.update = Some(macpilot::update::Release { url: String::new(), tag: format!("v{v}"), version: v });
        }
        let Ok(page) = std::env::var("MACPILOT_PAGE") else { return };
        let page = page.trim_end_matches(":check");
        let (page, sub) = page.split_once(':').unwrap_or((page, ""));
        let p = match page {
            "procs" => Page::Procs,
            "battery" => Page::Battery,
            "disk" => Page::Disk,
            "clean" => Page::Clean,
            "apps" => Page::Apps,
            "startup" => Page::Startup,
            "activity" => Page::History,
            "settings" => Page::Settings,
            "privacy" => {
                self.settings_tab = settings_view::SettingsTab::Privacy;
                Page::Settings
            }
            _ => Page::Overview,
        };
        self.go_page(p);
        match sub {
            "map" => self.disk_mode = DiskMode::Map,
            "summary" => self.disk_mode = DiskMode::Summary,
            "big" => self.disk_mode = DiskMode::Big,
            "stale" => self.disk_mode = DiskMode::Stale,
            "dupes" => {
                self.disk_mode = DiskMode::Dupes;
                self.start_dupes();
            }
            "dev" => self.clean_mode = CleanMode::Dev,
            "history" => self.clean_mode = CleanMode::History,
            "cleanup" => self.settings_tab = settings_view::SettingsTab::Disk,
            "leftovers" => self.apps_mode = AppsMode::Leftovers,
            "updates" => self.apps_mode = AppsMode::Updates,
            "flat" => self.view = ProcView::Flat,
            _ => {}
        }
    }

    pub fn toast(&mut self, s: impl Into<String>, l: Level) {
        self.toast = Some((s.into(), l, Instant::now()));
    }

    pub fn go_page(&mut self, p: Page) {
        self.page = p;
        if matches!(p, Page::Disk | Page::Clean | Page::Overview) && self.scan.is_none() && self.settings.file_access {
            self.start_home_scan();
        }
    }

    pub fn save_settings(&mut self) {
        if let Err(e) = self.settings.save() {
            self.toast(trf("Could not save settings: {0}", &[&e]), Level::Danger);
        }
    }

    /// Re-translate everything that stores translated text.
    pub fn language_changed(&mut self) {
        self.settings.apply_lang();
        let old: HashMap<&str, DirStat> = self.targets.iter().filter_map(|t| t.stat.map(|s| (t.id, s))).collect();
        let mut fresh = clean::targets();
        for t in &mut fresh {
            t.stat = old.get(t.id).copied();
        }
        self.targets = fresh;
        self.stale_dirty = true;
        self.junk_dirty = true;
        self.save_settings();
    }

    fn logic(&mut self, ctx: &egui::Context) {
        let procs = self.page == Page::Procs;
        let net = self.settings.menu_bar && self.settings.bar_items.contains(&BarItem::Network);
        if PROCS_SHOWN.swap(procs, Ordering::Relaxed) != procs || NET_IN_BAR.swap(net, Ordering::Relaxed) != net {
            wake_readers();
        }
        let latest = self.shared_snap.lock().unwrap().clone();
        if !Arc::ptr_eq(&latest, &self.snap) {
            self.snap = latest;
            self.check_pending();
        }
        if self.last_hist.elapsed() >= Duration::from_millis(1500) {
            self.last_hist = Instant::now();
            push_hist(&mut self.cpu_hist, self.snap.cpu_total);
            let m = self.snap.mem_used as f32 / self.snap.mem_total.max(1) as f32 * 100.0;
            push_hist(&mut self.mem_hist, m);
        }
        if self.last_disks.elapsed() >= Duration::from_secs(5) {
            self.disks.refresh(true);
            self.last_disks = Instant::now();
            // Full Disk Access was just granted: scan again to include what was skipped.
            let fda = macpilot::full_disk_access_cached();
            if fda && !self.full_disk_access {
                self.full_disk_access = true;
                self.remeasure_targets();
                if self.scan.as_ref().is_some_and(|s| s.root == macpilot::home()) {
                    self.rescan = Some(Scan::start(macpilot::home()));
                }
            }
            self.full_disk_access = fda;
        }
        while let Ok(m) = self.rx.try_recv() {
            self.on_msg(m);
        }
        let scanning = self.scan.as_ref().is_some_and(|s| !s.done());
        if let Some(s) = self.scan.as_ref().filter(|_| scanning) {
            let files = s.shared.files.load(std::sync::atomic::Ordering::Relaxed);
            if files != self.scan_files_seen {
                self.scan_files_seen = files;
                self.scan_last_progress = Instant::now();
            }
            let stalled = self.scan_last_progress.elapsed() > Duration::from_secs(5);
            if stalled && !self.scan_stalled {
                // Show partial results now; they are rebuilt when the scan finishes.
                self.stale_dirty = true;
                self.junk_dirty = true;
            }
            self.scan_stalled = stalled;
        } else {
            self.scan_stalled = false;
            self.scan_last_progress = Instant::now();
        }
        if self.page == Page::Disk {
            let period = if scanning { 600 } else { 5000 };
            if self.last_list.elapsed() >= Duration::from_millis(period) {
                self.reload_dir();
            }
        }
        if scanning || self.dupes.as_ref().is_some_and(|d| !d.done()) {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
        if let Some(s) = &mut self.scan {
            if s.done() && s.finished_in.is_none() {
                s.finished_in = Some(s.started.elapsed());
                if s.root == macpilot::home() {
                    s.save_cache();
                    macpilot::space::save_summary(s);
                }
                self.changes = None;
                self.stale_dirty = true;
                self.junk_dirty = true;
                self.reload_dir();
            }
        }
        // The fresh scan replaces the cached results once it is complete.
        if self.rescan.as_ref().is_some_and(|s| s.done()) {
            if let Some(mut fresh) = self.rescan.take() {
                fresh.finished_in = Some(fresh.started.elapsed());
                fresh.save_cache();
                macpilot::space::save_summary(&fresh);
                self.changes = None;
                self.scan = Some(fresh);
                self.stale_dirty = true;
                self.junk_dirty = true;
                self.reload_dir();
            }
        }
        if self.rescan.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        self.refresh_stale();
        self.refresh_junk();
        self.refresh_changes();
        if let Some((_, _, t)) = &self.toast {
            if t.elapsed() > Duration::from_secs(10) {
                self.toast = None;
            }
        }
        self.log_battery();
        self.auto_clean();
        self.alerts();
        if self.rescan_when_plugged && self.power.lock().unwrap().battery().is_some_and(|b| b.plugged) {
            self.rescan_when_plugged = false;
            self.rescan = Some(Scan::start(macpilot::home()));
        }
        self.update_menu_bar();
        // Once a day (the app may run for weeks in the menu bar); the first check a little after launch.
        let due = match self.update_checked {
            None => self.started.elapsed() > Duration::from_secs(3),
            Some(t) => t.elapsed() > Duration::from_secs(24 * 3600),
        };
        if due && self.settings.check_updates && macpilot::update::repo().is_some() {
            self.check_updates();
        }
        // In the menu bar only the menu bar item and the alerts need the clock, and they are fine
        // with a tick every few seconds (the monitors wake the app when they have something new).
        ctx.request_repaint_after(if mac::window_shown() { Duration::from_millis(1000) } else { Duration::from_secs(5) });
    }

    fn on_msg(&mut self, m: Msg) {
        match m {
            Msg::Update(r) => {
                self.update_checking = false;
                match r {
                    // MACPILOT_FAKE_UPDATE (developer screenshots) keeps its made-up version.
                    Ok(_) if cfg!(feature = "dev-tools") && std::env::var("MACPILOT_FAKE_UPDATE").is_ok() => {}
                    Ok(u) => {
                        self.update = u;
                        self.update_error = None;
                        self.update_verified = true;
                    }
                    Err(e) => self.update_error = Some(e),
                }
            }
            Msg::Measured(i, st) => {
                if let Some(t) = self.targets.get_mut(i) {
                    t.stat = Some(st);
                }
            }
            Msg::Junk(scan, mut junk) => {
                // Another scan has taken its place meanwhile: its own search is on the way.
                if !self.scan.as_ref().is_some_and(|s| Arc::ptr_eq(&s.shared, &scan)) {
                    return;
                }
                // Saved results may name things removed since.
                junk.retain(|j| std::fs::symlink_metadata(&j.path).is_ok());
                let cutoff = disk::now_unix() - self.settings.junk_days * 86_400;
                self.junk_checked = junk.iter().filter(|j| j.project_modified < cutoff).map(|j| j.path.clone()).collect();
                self.junk = junk;
                self.junk_looking = false;
            }
            Msg::Apps(mut a) => {
                // Keep an app that was dropped on the window before the list was ready.
                if let Some(sel) = self.app_sel.as_ref().filter(|p| p.is_dir() && !a.iter().any(|x| &x.path == *p)) {
                    a.insert(0, macpilot::apps::info(sel, None));
                }
                if let Some(x) = self.app_sel.as_ref().and_then(|p| a.iter().find(|x| &x.path == p)).cloned() {
                    self.load_leftovers(&x);
                }
                self.apps = Some(a);
            }
            Msg::Orphans(o) => self.orphans = Some(o),
            Msg::Leftovers(app, l) => {
                // Everything found is pre-selected, except very large folders (games, documents).
                for (p, size) in &l {
                    if *size < 1_000_000_000 {
                        self.leftover_checked.insert(p.clone());
                    }
                }
                self.leftovers.insert(app, l);
            }
            Msg::Startup(s) => self.startup = Some(s),
            Msg::StartupChanged(label, on, r) => {
                match r {
                    Ok(()) => {
                        self.log(if on { Kind::StartupOn } else { Kind::StartupOff }, 0, 0, label);
                        self.toast(tr("Startup item updated."), Level::Ok)
                    }
                    Err(e) => self.toast(trf("Could not change the startup item: {0}", &[&e]), Level::Danger),
                }
                self.reload_startup();
            }
            Msg::TrashEmptied(r) => {
                match r {
                    Ok(()) => {
                        macpilot::trashlog::mark_emptied(&mut self.trash_log);
                        let size = self.targets.iter().find(|t| t.id == "trash").and_then(|t| t.stat).map_or(0, |s| s.size);
                        self.log(Kind::EmptyTrash, 0, size, "");
                        self.toast(tr("The Trash is empty."), Level::Ok)
                    }
                    Err(e) => self.toast(trf("Could not empty the Trash: {0}", &[&e]), Level::Danger),
                }
                self.remeasure_by_id("trash");
            }
            Msg::Signalled { result, pids, sig } => match result {
                Ok(()) => {
                    if sig == libc::SIGTERM {
                        for p in &pids {
                            let name = self.snap.get(*p).map(|x| x.name.clone()).unwrap_or_default();
                            self.pending.push((*p, name, Instant::now()));
                        }
                    }
                    let n = pids.len();
                    let names: Vec<String> = pids.iter().map(|p| self.snap.get(*p).map_or_else(|| format!("PID {p}"), |x| x.name.clone())).collect();
                    self.log(if sig == libc::SIGKILL { Kind::ForceQuit } else { Kind::Quit }, n as u64, 0, macpilot::actionlog::names(&names));
                    let msg = if sig == libc::SIGKILL {
                        trf("Force quit: {0}.", &[&fmt::n(n as u64, fmt::Noun::Process)])
                    } else {
                        trf("Asked to quit: {0}.", &[&fmt::n(n as u64, fmt::Noun::Process)])
                    };
                    self.toast(msg, Level::Ok);
                }
                Err(e) => self.toast(trf("Failed: {0}", &[&e]), Level::Danger),
            },
            Msg::Trashed { paths, size, result } => {
                match result {
                    Ok(()) => {
                        let what = if paths.len() == 1 { fmt::path(&paths[0]) } else { fmt::n(paths.len() as u64, fmt::Noun::Item) };
                        self.toast(
                            trf("Moved to the Trash: {0}. {1} will be freed when you empty the Trash.", &[&what, &fmt::bytes(size)]),
                            Level::Ok,
                        );
                    }
                    Err(e) => self.toast(trf("Some items could not be moved to the Trash: {0}", &[&e]), Level::Danger),
                }
                self.journal(&paths, size, Kind::Trash);
                self.after_trash(&paths);
            }
            Msg::AutoCleaned { paths, size, result } => {
                self.auto_clean_running = false;
                if result.is_ok() && size > 0 {
                    let text = trf("{0} of caches and logs are in the Trash. Empty it to free the space.", &[&fmt::bytes(size)]);
                    self.toast(format!("{} {text}", tr("Scheduled cleanup done.")), Level::Ok);
                    if self.settings.notifications {
                        mac::notify("clean:auto", tr("Scheduled cleanup done."), &text);
                    }
                }
                self.journal(&paths, size, Kind::AutoClean);
                self.after_trash(&paths);
            }
            Msg::AutoPreview(n, size) => {
                self.auto_preview_running = false;
                self.auto_preview = Some((n, size));
            }
            Msg::SnapshotsDeleted(r) => {
                match r {
                    Ok(n) => {
                        self.log(Kind::Snapshots, n as u64, 0, "");
                        self.toast(trf("Snapshots deleted: {0}", &[&n]), Level::Ok)
                    }
                    // Empty: the password dialog was cancelled.
                    Err(e) if e.is_empty() => {}
                    Err(e) => self.toast(trf("Could not delete the snapshots: {0}", &[&e]), Level::Danger),
                }
                self.refresh_space();
            }
            Msg::AppUpdates(r) => {
                self.app_updates_checking = false;
                self.app_updates = Some(r);
            }
            Msg::AppUpdated { update, result } => {
                self.app_updating.remove(&update.app);
                use macpilot::appupdates::Source;
                match (result, &update.source) {
                    (Ok(()), Source::Homebrew { .. }) => {
                        self.log(Kind::AppUpdate, 0, 0, format!("{} {}", update.name, update.latest));
                        self.toast(trf("{0} is updated to {1}.", &[&update.name, &update.latest]), Level::Ok);
                        if let Some(r) = &mut self.app_updates {
                            r.updates.retain(|u| u.app != update.app);
                        }
                    }
                    (Ok(()), Source::AppStore { .. }) => self.toast(trf("The App Store is open: update {0} there.", &[&update.name]), Level::Info),
                    (Ok(()), Source::Sparkle) => self.toast(trf("{0} is open: it will offer the update itself.", &[&update.name]), Level::Info),
                    (Err(e), _) => self.toast(trf("Could not update {0}: {1}", &[&update.name, &e]), Level::Danger),
                }
            }
            Msg::UpdateReady(r) => {
                self.update_installing = false;
                match r.and_then(|app| macpilot::update::install_on_quit(&app)) {
                    // The helper swaps the app as soon as this process is gone, and opens it again.
                    Ok(()) => mac::quit(),
                    Err(e) => self.toast(trf("Could not update: {0}", &[&e]), Level::Danger),
                }
            }
            Msg::PutBack { path, at, result } => {
                use macpilot::trash::PutBackError as E;
                match result {
                    Ok(()) => {
                        macpilot::trashlog::mark_restored(&mut self.trash_log, &path, at);
                        self.log(Kind::PutBack, 1, 0, fmt::path(&path));
                        self.toast(trf("Put back: {0}", &[&fmt::path(&path)]), Level::Ok);
                        self.reload_dir();
                    }
                    Err(E::Occupied) => self.toast(trf("Something is already at {0}. Move it away first.", &[&fmt::path(&path)]), Level::Warn),
                    Err(E::NotInTrash) => {
                        self.toast(tr("It is not in the Trash any more."), Level::Warn);
                        if let Some(e) = self.trash_log.iter_mut().find(|e| e.path == path && e.at == at) {
                            e.state = macpilot::trashlog::State::Emptied;
                        }
                        macpilot::trashlog::save(&self.trash_log);
                    }
                    Err(E::Ambiguous(_)) => {
                        self.toast(tr("Several items with this name are in the Trash. It is open now — use Put Back there."), Level::Warn);
                        macpilot::trash::open_trash();
                    }
                    Err(E::Other(e)) => self.toast(trf("Could not put it back: {0}", &[&e]), Level::Danger),
                }
            }
        }
    }

    /// Write what really left its place into the journal (see the History tab of Cleanup).
    fn journal(&mut self, paths: &[PathBuf], total: u64, kind: Kind) {
        let gone: Vec<(PathBuf, u64)> = paths
            .iter()
            .filter(|p| std::fs::symlink_metadata(p).is_err())
            .map(|p| {
                let known = self.scan.as_ref().and_then(|s| s.size_of(p)).map(|d| d.size);
                (p.clone(), known.unwrap_or(if paths.len() == 1 { total } else { 0 }))
            })
            .collect();
        if !gone.is_empty() {
            let what = match gone.as_slice() {
                [one] => fmt::path(&one.0),
                all => macpilot::actionlog::names(&all.iter().map(|g| g.0.file_name().unwrap_or_default().to_string_lossy()).collect::<Vec<_>>()),
            };
            self.log(kind, gone.len() as u64, total, what);
            macpilot::trashlog::record(&mut self.trash_log, gone, disk::now_unix());
        }
    }

    /// Write an action into the journal of the History page.
    pub fn log(&mut self, kind: Kind, count: u64, size: u64, what: impl Into<String>) {
        let entry = macpilot::actionlog::Entry { at: disk::now_unix(), kind, count, size, what: what.into() };
        macpilot::actionlog::record(&mut self.actions, entry);
    }

    /// Clean everything ticked on the Cleanup page (the safe places, unless changed there),
    /// from anywhere: one confirmation, no list to go through.
    pub fn quick_clean(&mut self) {
        if !self.settings.file_access {
            self.go_page(Page::Clean);
            return;
        }
        clean_view::quick_clean(self);
    }

    /// Put an item of the journal back where it was.
    pub fn put_back(&mut self, path: PathBuf, at: i64) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let result = macpilot::trash::put_back(&path);
            let _ = tx.send(Msg::PutBack { path, at, result });
            ctx.request_repaint();
        });
    }

    /// Download the new version, check it, and swap it in.
    pub fn install_update(&mut self) {
        let Some(release) = self.update.clone() else { return };
        if self.update_installing {
            return;
        }
        self.update_installing = true;
        self.toast(tr("Downloading and checking the new version…"), Level::Ok);
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::UpdateReady(macpilot::update::download(&release)));
            ctx.request_repaint();
        });
    }

    /// What the scheduled cleanup takes. `None` until the app list is there: which caches belong
    /// to running apps is not known before.
    fn auto_clean_paths(&self) -> Option<Vec<PathBuf>> {
        let apps = self.apps.as_ref()?;
        let running: Vec<(String, String)> = apps
            .iter()
            .filter(|a| macpilot::apps::is_running(&a.path, &self.snap))
            .map(|a| (a.bundle_id.to_lowercase(), a.name.to_lowercase()))
            .collect();
        let busy = |name: &str| {
            let n = name.to_lowercase();
            running.iter().any(|(id, app)| (!id.is_empty() && (n == *id || n.starts_with(&format!("{id}.")))) || n == *app)
        };
        Some(macpilot::clean::auto_paths(&self.targets, &busy))
    }

    /// Measure what the scheduled cleanup would take now (for Settings); at most once a minute.
    pub fn preview_auto_clean(&mut self) {
        if self.auto_preview_running || !self.settings.file_access || self.auto_preview_at.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            return;
        }
        let Some(paths) = self.auto_clean_paths() else { return };
        self.auto_preview_running = true;
        self.auto_preview_at = Some(Instant::now());
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            macpilot::background_qos();
            let size = paths.iter().map(|p| disk::measure(p).size).sum();
            let _ = tx.send(Msg::AutoPreview(paths.len(), size));
            ctx.request_repaint();
        });
    }

    /// "Run now" in Settings: the same selection as the schedule, but asked about first.
    pub fn ask_auto_clean_now(&mut self) {
        let Some(paths) = self.auto_clean_paths().filter(|p| !p.is_empty()) else {
            self.toast(tr("Nothing to clean up right now."), Level::Info);
            return;
        };
        let size = self.auto_preview.map(|p| p.1).unwrap_or(0);
        let lines = vec![
            (format!("{}, {}", fmt::n(paths.len() as u64, fmt::Noun::Item), fmt::bytes(size)), Level::Info),
            (tr("Caches of apps that are not running, logs and previews. Apple's caches and running apps are left alone.").into(), Level::Info),
            (tr("Everything goes to the Trash and is listed in Cleanup → History.").into(), Level::Ok),
        ];
        self.auto_preview_at = None;
        self.confirm = Some(Confirm::new(tr("Clean up now?"), lines, Action::Trash { paths, size }, tr("Clean")));
    }

    /// Ask the App Store, Homebrew and the apps' own update feeds for newer versions.
    pub fn check_app_updates(&mut self) {
        if self.app_updates_checking {
            return;
        }
        let Some(apps) = self.apps.clone() else { return };
        self.app_updates_checking = true;
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::AppUpdates(macpilot::appupdates::check(&apps)));
            ctx.request_repaint();
        });
    }

    /// Update one app the way its source does it.
    pub fn update_app(&mut self, update: macpilot::appupdates::Update) {
        if !self.app_updating.insert(update.app.clone()) {
            return;
        }
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let result = macpilot::appupdates::start(&update);
            let _ = tx.send(Msg::AppUpdated { update, result });
            ctx.request_repaint();
        });
    }

    /// Read the volumes and snapshots again (after snapshots were deleted).
    fn refresh_space(&self) {
        let (space, ctx) = (self.space.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let (v, snaps, purgeable) = (macpilot::space::volumes(), macpilot::space::local_snapshots(), mac::purgeable());
            let mut s = space.lock().unwrap();
            s.volumes = v;
            s.snapshots = snaps;
            s.purgeable = purgeable;
            drop(s);
            ctx.request_repaint();
        });
    }

    /// Scheduled cleanup: caches (not of running apps) and logs go to the Trash every N days.
    fn auto_clean(&mut self) {
        let days = self.settings.auto_clean_days;
        let now = disk::now_unix();
        if days <= 0
            || !self.settings.file_access
            || self.auto_clean_running
            || self.started.elapsed() < Duration::from_secs(120)
            || now - self.settings.auto_clean_last < days * 86_400
        {
            return;
        }
        let Some(paths) = self.auto_clean_paths() else { return };
        self.settings.auto_clean_last = now;
        self.save_settings();
        if paths.is_empty() {
            return;
        }
        self.auto_clean_running = true;
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            macpilot::background_qos();
            let size = paths.iter().map(|p| disk::measure(p).size).sum();
            let result = macpilot::trash::move_to_trash(&paths);
            let _ = tx.send(Msg::AutoCleaned { paths, size, result });
            ctx.request_repaint();
        });
    }

    /// Update every list after items went to the Trash.
    fn after_trash(&mut self, paths: &[PathBuf]) {
        let gone: Vec<PathBuf> = paths.iter().filter(|p| std::fs::symlink_metadata(p).is_err()).cloned().collect();
        for scan in self.scan.iter().chain(self.rescan.iter()) {
            for p in &gone {
                let st = scan.size_of(p).unwrap_or_default();
                scan.forget(p, st.size, st.files);
            }
        }
        let is_gone = |p: &PathBuf| gone.iter().any(|g| p.starts_with(g));
        self.stale.retain(|i| !is_gone(&i.path));
        self.big.retain(|(_, p)| !is_gone(p));
        self.junk.retain(|j| !is_gone(&j.path));
        if let Some(o) = &mut self.orphans {
            for x in o.iter_mut() {
                x.items.retain(|(p, _)| !is_gone(p));
                x.size = x.items.iter().filter_map(|(_, s)| *s).sum();
            }
            o.retain(|x| !x.items.is_empty());
        }
        if let Some(a) = &mut self.apps {
            a.retain(|x| !is_gone(&x.path));
        }
        for l in self.leftovers.values_mut() {
            l.retain(|(p, _)| !is_gone(p));
        }
        if let Some(d) = &self.dupes {
            d.remove_paths(&gone);
        }
        if self.disk_sel.as_ref().is_some_and(is_gone) {
            self.disk_sel = None;
        }
        if self.app_sel.as_ref().is_some_and(is_gone) {
            self.app_sel = None;
        }
        for set in [&mut self.stale_checked, &mut self.big_checked, &mut self.junk_checked, &mut self.orphans_checked, &mut self.leftover_checked] {
            set.retain(|p| !is_gone(p));
        }
        let to_measure: Vec<usize> =
            self.targets.iter().enumerate().filter(|(_, t)| gone.iter().any(|g| g.starts_with(&t.path))).map(|(i, _)| i).collect();
        for i in to_measure {
            self.remeasure(i);
        }
        self.remeasure_by_id("trash");
        self.reload_dir();
    }

    pub fn remeasure(&mut self, i: usize) {
        let Some(t) = self.targets.get_mut(i) else { return };
        t.stat = None;
        let (id, p) = (t.id, t.path.clone());
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Measured(i, clean::measure_target(id, &p)));
            ctx.request_repaint();
        });
    }

    /// Open Settings on the Privacy tab.
    pub fn open_privacy(&mut self) {
        self.settings_tab = settings_view::SettingsTab::Privacy;
        self.go_page(Page::Settings);
    }

    /// The user agreed that MacPilot reads the home folder.
    pub fn grant_file_access(&mut self) {
        self.settings.file_access = true;
        self.save_settings();
        macpilot::disk::set_excluded(self.settings.excluded_paths());
        self.remeasure_targets();
        self.start_home_scan();
    }

    /// Stop reading files: forget the scan and every list built from it.
    pub fn revoke_file_access(&mut self) {
        self.settings.file_access = false;
        self.save_settings();
        self.junk_looking = false;
        self.scan = None;
        self.rescan = None;
        self.rescan_when_plugged = false;
        self.dupes = None;
        self.stale.clear();
        self.junk.clear();
        self.big.clear();
        self.entries.clear();
        self.changes = None;
        for t in &mut self.targets {
            t.stat = None;
        }
    }

    /// The excluded folders changed: apply them and scan again without (or with) them.
    pub fn exclusions_changed(&mut self) {
        self.save_settings();
        macpilot::disk::set_excluded(self.settings.excluded_paths());
        if self.settings.file_access {
            self.remeasure_targets();
            self.start_scan(macpilot::home());
        }
    }

    pub fn remeasure_targets(&mut self) {
        for i in 0..self.targets.len() {
            self.remeasure(i);
        }
    }

    pub fn remeasure_by_id(&mut self, id: &str) {
        if let Some(i) = self.targets.iter().position(|t| t.id == id) {
            self.remeasure(i);
        }
    }

    pub fn reload_startup(&mut self) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Startup(macpilot::startup::list()));
            ctx.request_repaint();
        });
    }

    pub fn load_leftovers(&mut self, app: &AppInfo) {
        if self.leftovers.contains_key(&app.path) {
            return;
        }
        self.leftovers.insert(app.path.clone(), Vec::new());
        let app = app.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let l = macpilot::apps::leftovers(&app);
            let _ = tx.send(Msg::Leftovers(app.path.clone(), l));
            ctx.request_repaint();
        });
    }

    fn check_pending(&mut self) {
        let mut still = Vec::new();
        let mut msg = None;
        for (pid, name, t) in std::mem::take(&mut self.pending) {
            if !self.snap.alive(pid) {
                msg = Some((trf("“{0}” (PID {1}) has quit.", &[&name, &pid]), Level::Ok));
            } else if t.elapsed() > Duration::from_secs(8) {
                msg = Some((
                    trf("“{0}” did not quit within 8 s — it may be waiting for an answer in a dialog. You can force quit it.", &[&name]),
                    Level::Warn,
                ));
            } else {
                still.push((pid, name, t));
            }
        }
        self.pending = still;
        if let Some((m, l)) = msg {
            self.toast(m, l);
        }
    }

    pub fn execute(&mut self, a: Action) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        match a {
            Action::Signal { targets, sig, admin } => {
                std::thread::spawn(move || {
                    let result = if admin {
                        procs::send_signal_admin(&targets, sig)
                    } else {
                        let errs: Vec<String> =
                            targets.iter().filter_map(|t| procs::send_signal(*t, sig).err().map(|e| format!("PID {}: {e}", t.pid))).collect();
                        if errs.is_empty() { Ok(()) } else { Err(errs.join("; ")) }
                    };
                    let pids = targets.iter().map(|t| t.pid).collect();
                    let _ = tx.send(Msg::Signalled { result, pids, sig });
                    ctx.request_repaint();
                });
            }
            Action::QuitApp { app, main_pid } => {
                procs::quit_app(&app);
                let name = procs::bundle_name(&app);
                self.log(Kind::QuitApp, 1, 0, name.clone());
                if let Some(p) = main_pid {
                    self.pending.push((p, name.clone(), Instant::now()));
                }
                self.toast(trf("Asked “{0}” to quit. If it asks about saving, answer in the app.", &[&name]), Level::Info);
            }
            Action::Trash { paths, size } => {
                self.toast(tr("Moving to the Trash…"), Level::Info);
                std::thread::spawn(move || {
                    let result = macpilot::trash::move_to_trash(&paths);
                    let _ = tx.send(Msg::Trashed { paths, size, result });
                    ctx.request_repaint();
                });
            }
            Action::DeleteSnapshots(dates) => {
                std::thread::spawn(move || {
                    let _ = tx.send(Msg::SnapshotsDeleted(macpilot::space::delete_snapshots(&dates)));
                    ctx.request_repaint();
                });
            }
            Action::EmptyTrash => {
                std::thread::spawn(move || {
                    let _ = tx.send(Msg::TrashEmptied(macpilot::trash::empty_trash()));
                    ctx.request_repaint();
                });
            }
            Action::Startup { item, on } => {
                std::thread::spawn(move || {
                    let _ = tx.send(Msg::StartupChanged(item.label.clone(), on, macpilot::startup::set_enabled(&item, on)));
                    ctx.request_repaint();
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // Disk
    // ------------------------------------------------------------------

    /// Drop an app on the window to uninstall it (like AppCleaner), or a file or folder to find it on the disk.
    fn handle_drop(&mut self, ctx: &egui::Context) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if hovering {
            let rect = ctx.content_rect();
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drop")));
            p.rect_filled(rect, 0, Color32::from_black_alpha(150));
            let inner = rect.shrink(24.0);
            p.rect_stroke(inner, 16, egui::Stroke::new(3.0, widgets::C::accent()), egui::StrokeKind::Inside);
            p.text(
                inner.center(),
                egui::Align2::CENTER_CENTER,
                tr("Drop an app to uninstall it"),
                w::semibold_font(w::ty::LARGE_TITLE),
                Color32::WHITE,
            );
            p.text(
                inner.center() + egui::vec2(0.0, 36.0),
                egui::Align2::CENTER_CENTER,
                tr("or a file or folder to see it on the disk"),
                egui::FontId::proportional(w::ty::HEADLINE),
                Color32::from_gray(220),
            );
        }
        let Some(path) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty())) else {
            return;
        };
        let is_app = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("app")) && path.is_dir();
        if is_app {
            self.go_page(Page::Apps);
            self.apps_mode = AppsMode::Installed;
            // An app outside the Applications folders (Downloads, a disk image…) is added to the list.
            if let Some(apps) = &mut self.apps {
                if !apps.iter().any(|a| a.path == path) {
                    apps.insert(0, macpilot::apps::info(&path, None));
                }
                if let Some(a) = apps.iter().find(|a| a.path == path).cloned() {
                    self.load_leftovers(&a);
                }
            }
            self.app_sel = Some(path);
        } else if let Some(parent) = path.parent() {
            self.go_page(Page::Disk);
            self.disk_mode = DiskMode::List;
            self.go(parent.to_path_buf());
            self.disk_sel = Some(path);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    /// "latest version" / "0.8.0 is available" / … next to the version number, its color and the hover.
    pub fn version_status(&self, ui: &egui::Ui) -> (String, egui::Color32, &'static str) {
        if self.update_checking {
            (tr("checking…").to_string(), C::dim(ui), tr("Asking GitHub for the latest release"))
        } else if let Some(u) = &self.update {
            (trf("{0} is available", &[&u.version]), C::accent(), tr("Open the update"))
        } else if self.update_verified {
            (tr("latest version").to_string(), C::green(), tr("Checked against the releases on GitHub. Click to check again."))
        } else if self.update_error.is_some() {
            (tr("could not check").to_string(), C::yellow(), tr("Click to check for updates"))
        } else {
            (tr("not checked").to_string(), C::dim(ui), tr("Click to check for updates"))
        }
    }

    /// The version with its status; a click checks again or opens the update.
    pub fn version_line(&mut self, ui: &mut egui::Ui, prefix: &str) {
        let (status, color, hover) = self.version_status(ui);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(RichText::new(format!("{prefix}{} ·", env!("CARGO_PKG_VERSION"))).callout().color(C::dim(ui)));
            let r = ui.add(egui::Label::new(RichText::new(status).callout().color(color)).sense(egui::Sense::click()));
            if r.on_hover_text(hover).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                if self.update.is_some() {
                    self.settings_tab = settings_view::SettingsTab::General;
                    self.go_page(Page::Settings);
                } else {
                    self.check_updates();
                }
            }
        });
    }

    pub fn check_updates(&mut self) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        self.update_checked = Some(Instant::now());
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Update(macpilot::update::check()));
            ctx.request_repaint();
        });
    }

    /// Measure the big folders outside the home folder (once; /Library alone can take half a minute).
    pub fn measure_outside(&mut self) {
        {
            let mut s = self.space.lock().unwrap();
            if s.measuring || !s.outside.is_empty() {
                return;
            }
            s.measuring = true;
            s.outside = macpilot::space::outside_home().into_iter().map(|(p, k)| (p, k, None)).collect();
        }
        let (space, ctx) = (self.space.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let paths: Vec<PathBuf> = space.lock().unwrap().outside.iter().map(|o| o.0.clone()).collect();
            for (i, p) in paths.iter().enumerate() {
                let size = disk::measure(p).size;
                if let Some(o) = space.lock().unwrap().outside.get_mut(i) {
                    o.2 = Some(size);
                }
                ctx.request_repaint();
            }
            space.lock().unwrap().measuring = false;
        });
    }

    /// How the home folder changed since the saved summary closest to `changes_days` ago.
    pub fn refresh_changes(&mut self) {
        if self.changes.is_some() || !self.scan_ready() {
            return;
        }
        let Some(scan) = self.scan.as_ref().filter(|s| s.root == macpilot::home()) else { return };
        let now_at = scan.cached_at.unwrap_or_else(disk::now_unix);
        let result = match macpilot::space::baseline(self.changes_days, now_at) {
            Some(base) => {
                let now = macpilot::space::summary(&scan.shared.dirs.lock().unwrap(), &scan.root);
                (Some(base.at), macpilot::space::changes(&now, &base.sizes, &scan.root, 300_000_000))
            }
            None => (None, Vec::new()),
        };
        self.changes = Some(result);
    }

    /// Send a notification unless the same one went out within `every`.
    fn alert(&mut self, id: &str, every: Duration, title: &str, body: &str) {
        if self.notified.get(id).is_some_and(|t| t.elapsed() < every) {
            return;
        }
        self.notified.insert(id.to_string(), Instant::now());
        mac::notify(id, title, body);
    }

    /// Rare, important problems worth a notification even when the window is closed.
    fn alerts(&mut self) {
        // A click on a notification opens the page it is about.
        if let Some(id) = mac::take_clicked() {
            let (kind, rest) = id.split_once(':').unwrap_or((id.as_str(), ""));
            match kind {
                "loop" | "energy" => {
                    self.view = ProcView::Apps;
                    self.sel = Some(Sel::Group(rest.to_string()));
                    self.go_page(Page::Procs);
                }
                "disk" => {
                    self.disk_mode = DiskMode::Summary;
                    self.go_page(Page::Disk);
                }
                _ => self.go_page(Page::Battery),
            }
        }
        if !self.settings.notifications || self.last_alert_check.elapsed() < Duration::from_secs(30) {
            return;
        }
        self.last_alert_check = Instant::now();
        let hours = |h: u64| Duration::from_secs(h * 3600);
        let snap = self.snap.clone();
        let groups = snap.groups();

        // An app stuck spawning copies of itself.
        if let Some(gr) = groups.iter().filter(|g| g.pids.len() >= 300).max_by_key(|g| g.pids.len()) {
            let title = trf("“{0}” is running {1}", &[&gr.label, &fmt::n(gr.pids.len() as u64, fmt::Noun::Process)]);
            let body = tr("That is abnormal and usually means the app is stuck in a loop. Quit and reopen it.");
            self.alert(&format!("loop:{}", gr.key), hours(6), &title, body);
        }

        // The disk is nearly full.
        if let Some((avail, total)) = widgets::data_volume(&self.disks) {
            if avail < 10_000_000_000 || (avail as f64) < total as f64 * 0.05 {
                let title = trf("Only {0} free on the disk", &[&fmt::bytes(avail)]);
                let body = tr("macOS needs free space for updates, swap and snapshots. Open MacPilot to see what takes the space.");
                self.alert("disk:low", hours(6), &title, body);
            }
        }

        // Battery.
        let power = self.power.lock().unwrap().clone();
        if let Some(b) = power.battery() {
            if b.temperature >= 45.0 {
                let title = trf("The battery is hot: {0}", &[&fmt::celsius(b.temperature)]);
                let body = tr("Heat wears batteries fastest. Heavy apps, charging on a soft surface or in the sun make it worse.");
                self.alert("battery:hot", hours(1), &title, body);
            }
            if b.needs_service() {
                let h = b.health_pct().map(|h| format!("{h}%")).unwrap_or_default();
                self.alert("battery:service", hours(24 * 7), tr("The battery needs service"), &trf("Maximum capacity: {0} of new.", &[&h]));
            }
            if !b.plugged {
                if let Some(bl) = power.blockers.iter().find(|bl| bl.seconds >= 3600) {
                    let name = battery_view::blocker_name(self, bl);
                    let title = trf("“{0}” keeps the Mac awake", &[&name]);
                    let body = trf("For {0} already. On battery this drains it even while you are away.", &[&fmt::duration(bl.seconds)]);
                    self.alert(&format!("awake:{name}"), hours(3), &title, &body);
                }
                let heavy = groups
                    .iter()
                    .filter(|g| g.power.is_some_and(|w| w >= 8.0))
                    .max_by(|a, b| a.power.unwrap_or(0.0).total_cmp(&b.power.unwrap_or(0.0)));
                if let Some(gr) = heavy {
                    let title = trf("“{0}” uses a lot of energy", &[&gr.label]);
                    let body =
                        trf("{0} right now. Quit it when you do not need it, and the charge lasts longer.", &[&fmt::watts(gr.power.unwrap_or(0.0))]);
                    self.alert(&format!("energy:{}", gr.key), hours(3), &title, &body);
                }
            }
        }
    }

    /// Remember the charge every 5 minutes (and when the charger is connected or removed) for the history chart.
    fn log_battery(&mut self) {
        let Some(b) = self.power.lock().unwrap().battery().cloned() else { return };
        let now = disk::now_unix();
        let due = match self.last_battery_sample {
            None => true,
            Some((t, plugged)) => now - t >= 300 || plugged != b.plugged,
        };
        if !due {
            return;
        }
        let s = macpilot::battery::Sample { ts: now, percent: b.percent, plugged: b.plugged, watts: b.watts };
        macpilot::battery::append_history(s, &self.battery_hist);
        self.battery_hist.push(s);
        let cutoff = now - 15 * 86_400;
        self.battery_hist.retain(|x| x.ts >= cutoff);
        self.last_battery_sample = Some((now, b.plugged));
    }

    /// CPU and memory in the menu bar, refreshed every two seconds.
    fn update_menu_bar(&mut self) {
        if !self.settings.menu_bar {
            if self.last_status.take().is_some() {
                mac::set_status(None);
            }
            return;
        }
        if self.last_status.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return;
        }
        self.last_status = Some(Instant::now());
        let s = &self.snap;
        let mem_r = s.mem_used as f32 / s.mem_total.max(1) as f32;
        let mut lines =
            vec![trf("CPU: {0}", &[&fmt::pct(s.cpu_total)]), trf("Memory: {0} of {1}", &[&fmt::bytes(s.mem_used), &fmt::bytes(s.mem_total)])];
        if let Some((avail, total)) = widgets::data_volume(&self.disks) {
            lines.push(trf("Disk: {0} free of {1}", &[&fmt::bytes(avail), &fmt::bytes(total)]));
        }
        if let Some(b) = self.power.lock().unwrap().battery() {
            lines.push(battery_view::menu_line(b));
        }
        if let Some(line) = self.sensors.lock().unwrap().as_ref().and_then(overview::sensors_line) {
            lines.push(line);
        }
        let (down, up) = self.net.lock().unwrap().values().fold((0.0, 0.0), |a, r| (a.0 + r.down, a.1 + r.up));
        lines.push(trf("Network: ↓ {0} · ↑ {1}", &[&fmt::rate(down), &fmt::rate(up)]));
        if let Some(p) = s.procs.iter().filter(|p| p.cpu >= 20.0).max_by(|a, b| a.cpu.total_cmp(&b.cpu)) {
            lines.push(trf("Busiest: {0} — {1} CPU", &[&p.app_name().unwrap_or_else(|| p.name.clone()), &fmt::pct(p.cpu)]));
        } else {
            lines.push(tr("Nothing is using much CPU").to_string());
        }
        // The busiest apps the user may quit (not macOS parts, not MacPilot).
        let mut groups: Vec<_> = s.groups().iter().filter(|g| g.safety == procs::Safety::User && g.app.is_some()).collect();
        groups.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
        groups.truncate(3);
        let apps: Vec<String> = groups.iter().map(|g| format!("{} — {}", g.label, fmt::pct(g.cpu))).collect();
        self.menu_apps = groups.into_iter().filter_map(|g| Some((g.app.clone()?, g.pids.clone(), g.key.clone()))).collect();
        let mut parts = Vec::new();
        for item in &self.settings.bar_items {
            match item {
                BarItem::Cpu => parts.push(format!("CPU {:.0}%", s.cpu_total)),
                BarItem::Memory => parts.push(format!("RAM {:.0}%", mem_r * 100.0)),
                BarItem::Disk => {
                    if let Some((avail, _)) = widgets::data_volume(&self.disks) {
                        parts.push(format!("SSD {}", fmt::bytes(avail)));
                    }
                }
                BarItem::Network => parts.push(format!("↓{}", fmt::rate(down))),
                BarItem::Temperature => {
                    if let Some(t) = self.sensors.lock().unwrap().as_ref().and_then(|x| x.cpu) {
                        parts.push(fmt::temp(t));
                    }
                }
                BarItem::Battery => {
                    if let Some(b) = self.power.lock().unwrap().battery() {
                        parts.push(format!("BAT {}%", b.percent));
                    }
                }
            }
        }
        let title = parts.join(" · ");
        mac::set_status(Some(mac::StatusInfo {
            title: &title,
            tooltip: tr("MacPilot — CPU and memory use"),
            lines: &lines,
            apps_title: tr("Busiest apps"),
            apps: &apps,
            quit_app_label: tr("Quit"),
            show_app_label: tr("Show in MacPilot"),
            clean_label: tr("Quick cleanup…"),
            open_label: tr("Open MacPilot"),
            quit_label: tr("Quit MacPilot"),
        }));
    }

    /// Home folder: show the last saved results at once and refresh them in the background.
    pub fn start_home_scan(&mut self) {
        let home = macpilot::home();
        match Scan::load_cache(&home) {
            Some(cached) => {
                macpilot::space::save_summary(&cached);
                // A full scan costs several watts for a while: on battery a cache from today is good enough.
                let age = cached.cached_at.map(|t| disk::now_unix() - t).unwrap_or(i64::MAX);
                self.scan = Some(cached);
                // Started again within the hour (an update, a crash): the results are still fresh.
                let fresh = age < 3600;
                // Asked last: reading the battery starts a program and waits for it.
                if !fresh && age < 86_400 && macpilot::battery::read().is_some_and(|b| !b.plugged) {
                    self.rescan_when_plugged = true;
                } else if !fresh {
                    self.rescan = Some(Scan::start(home.clone()));
                }
                self.stale_dirty = true;
                self.junk_dirty = true;
                self.go(home);
            }
            None => self.start_scan(home),
        }
    }

    pub fn start_scan(&mut self, root: PathBuf) {
        self.rescan = None;
        self.rescan_when_plugged = false;
        self.junk_looking = false;
        self.scan = Some(Scan::start(root.clone()));
        self.big.clear();
        self.stale.clear();
        self.junk.clear();
        self.stale_dirty = true;
        self.junk_dirty = true;
        self.go(root);
    }

    pub fn start_dupes(&mut self) {
        let root = self.scan.as_ref().map(|s| s.root.clone()).unwrap_or_else(macpilot::home);
        self.dupes_keep.clear();
        self.dupes_selected.clear();
        self.dupes = Some(DupScan::start(root, self.settings.dupes_min_mb * 1_000_000));
    }

    pub fn go(&mut self, p: PathBuf) {
        let from = self.cwd.clone();
        self.cwd = p;
        self.path_input = fmt::path(&self.cwd);
        self.reload_dir();
        self.disk_sel = if self.entries.iter().any(|e| e.path == from) { Some(from) } else { None };
    }

    pub fn reload_dir(&mut self) {
        self.last_list = Instant::now();
        match disk::list_dir(&self.cwd, self.scan.as_ref()) {
            Ok(v) => {
                self.entries = v;
                self.entries_err = None;
            }
            Err(e) => {
                self.entries.clear();
                self.entries_err = Some(e);
            }
        }
        if let Some(s) = &self.scan {
            self.big = s.big_files();
        }
    }

    /// Results can be built once the scan is done — or from the finished part while it waits for a permission dialog.
    pub fn scan_ready(&self) -> bool {
        self.scan.as_ref().is_some_and(|s| s.done()) || self.scan_stalled
    }

    pub fn refresh_stale(&mut self) {
        if !self.scan_ready() {
            return;
        }
        let Some(scan) = &self.scan else { return };
        if !self.stale_dirty {
            return;
        }
        self.stale = disk::stale_items(scan, self.stale_days * 86_400);
        if scan.cached_at.is_some() {
            // Cached results may name things removed since.
            self.stale.retain(|i| std::fs::symlink_metadata(&i.path).is_ok());
        }
        let alive: HashSet<PathBuf> = self.stale.iter().map(|i| i.path.clone()).collect();
        self.stale_checked.retain(|p| alive.contains(p));
        self.stale_dirty = false;
    }

    pub fn refresh_junk(&mut self) {
        if !self.scan_ready() {
            return;
        }
        let Some(scan) = &self.scan else { return };
        if !self.junk_dirty {
            return;
        }
        // It looks for project files next to thousands of folders: long enough to be felt in the window.
        self.junk_dirty = false;
        self.junk_looking = true;
        let (scan, tx, ctx) = (scan.shared.clone(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let junk = macpilot::devjunk::find(&scan);
            let _ = tx.send(Msg::Junk(scan, junk));
            ctx.request_repaint();
        });
    }

    pub fn dir_total(&self) -> u64 {
        self.scan.as_ref().and_then(|s| s.dir(&self.cwd)).map(|d| d.size).unwrap_or_else(|| self.entries.iter().filter_map(|e| e.size).sum())
    }

    #[cfg(feature = "dev-tools")]
    fn handle_shot(&mut self, ctx: &egui::Context) {
        let Some((started, requested, path)) = self.shot.as_ref().map(|s| (s.started, s.requested, s.path.clone())) else { return };
        let busy = self.scan.as_ref().is_some_and(|s| !s.done())
            || self.rescan.is_some()
            || self.dupes.as_ref().is_some_and(|d| !d.done())
            || self.apps.is_none()
            || self.app_updates_checking
            || self.junk_looking
            || self.orphans.is_none()
            || self.startup.is_none()
            // Without the permission to read files nothing gets measured: do not wait for it.
            || (self.settings.file_access && self.targets.iter().any(|t| t.stat.is_none() && disk::present(&t.path)));
        if std::env::var("MACPILOT_DEBUG").is_ok() && busy {
            let waiting: Vec<&str> = self.targets.iter().filter(|t| t.stat.is_none() && disk::present(&t.path)).map(|t| t.id).collect();
            eprintln!(
                "busy: scan={} files={} dupes={} apps={} orphans={} startup={} targets={waiting:?}",
                self.scan.as_ref().is_some_and(|s| !s.done()),
                self.scan.as_ref().map(|s| s.shared.files.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(0),
                self.dupes.as_ref().is_some_and(|d| !d.done()),
                self.apps.is_none(),
                self.orphans.is_none(),
                self.startup.is_none()
            );
        }
        // Permission dialogs can stall the scan; do not wait forever.
        // MACPILOT_SHOT_EARLY=1 captures without waiting (to see loading states).
        let busy = busy && started.elapsed() < Duration::from_secs(30) && std::env::var("MACPILOT_SHOT_EARLY").is_err();
        if started.elapsed() > Duration::from_secs(4) && !busy && !requested {
            if std::env::var("MACPILOT_SELECT").is_ok() {
                overview::dev_select(self);
            }
            if let Some(s) = &mut self.shot {
                s.requested = true;
                s.started = Instant::now();
            }
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        // Give the selection a moment to render, then capture once.
        let sent = self.shot.as_ref().is_some_and(|s| s.sent);
        if requested && !sent && started.elapsed() > Duration::from_millis(800) {
            if let Some(s) = &mut self.shot {
                s.sent = true;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }
        let img =
            ctx.input(|i| i.raw.events.iter().find_map(|e| if let egui::Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None }));
        if let Some(img) = img {
            let [w, h] = img.size;
            let mut buf = image::RgbaImage::new(w as u32, h as u32);
            for (i, px) in img.pixels.iter().enumerate() {
                buf.put_pixel((i % w) as u32, (i / w) as u32, image::Rgba(px.to_array()));
            }
            let _ = buf.save(&path);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    #[cfg(not(feature = "dev-tools"))]
    fn handle_shot(&mut self, _ctx: &egui::Context) {}
}

pub fn apply_theme(ctx: &egui::Context, t: Theme) {
    ctx.set_theme(match t {
        Theme::Dark => egui::ThemePreference::Dark,
        Theme::Light => egui::ThemePreference::Light,
        Theme::System => egui::ThemePreference::System,
    });
}

/// Sleep `shown` while the window is open and `hidden` while MacPilot sits in the menu bar — and
/// wake up as soon as the window opens again, so nothing on screen is stale.
/// Each reading spawns a process or walks every process, so a menu bar app that sat idle all day
/// used ~3% CPU when every monitor kept the window's pace.
fn nap(shown: Duration, hidden: Duration) {
    nap_while(mac::window_shown, shown, hidden);
}

/// The Processes page is on screen (the background readers have no other way to know).
static PROCS_SHOWN: AtomicBool = AtomicBool::new(false);
/// The menu bar item shows the network speed.
static NET_IN_BAR: AtomicBool = AtomicBool::new(false);

fn ports_wanted() -> bool {
    PROCS_SHOWN.load(Ordering::Relaxed) && mac::window_shown()
}

fn net_wanted() -> bool {
    NET_IN_BAR.load(Ordering::Relaxed) || ports_wanted()
}

/// Wakes the background readers early: the window opened, or another page needs its readings now.
static WAKE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

pub fn wake_readers() {
    // Taking the lock first means nobody is between looking at the flags and falling asleep.
    drop(WAKE.0.lock().unwrap());
    WAKE.1.notify_all();
}

/// Sleep `fast` while someone needs the reading, `slow` otherwise; a change is noticed at once
/// (see [`wake_readers`]).
fn nap_while(wanted: fn() -> bool, fast: Duration, slow: Duration) {
    let start = Instant::now();
    let mut lock = WAKE.0.lock().unwrap();
    loop {
        let want = if wanted() { fast } else { slow };
        let left = want.saturating_sub(start.elapsed());
        if left.is_zero() {
            return;
        }
        lock = WAKE.1.wait_timeout(lock, left.min(Duration::from_secs(60))).unwrap().0;
    }
}

fn push_hist(h: &mut VecDeque<f32>, v: f32) {
    h.push_back(v);
    while h.len() > 60 {
        h.pop_front();
    }
}

impl eframe::App for Gui {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        Gui::logic(self, ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        widgets::begin_frame(&ctx);
        self.handle_shot(&ctx);

        self.handle_drop(&ctx);

        // Hidden to the menu bar: nobody sees the pages, so they are not laid out at all (the
        // Processes table alone is hundreds of rows). `logic` above keeps the menu and alerts going.
        if !mac::window_shown() {
            return;
        }

        // With the menu bar item on, closing the window keeps MacPilot running there (⌘Q quits).
        if self.settings.menu_bar && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            mac::hide_window();
        }

        // ⌘1…⌘9 switch pages (in sidebar order), ⌘F searches processes, ⌘, opens settings,
        // ⇧⌘K is the quick cleanup.
        let pages: Vec<Page> = self.nav_items().into_iter().map(|(p, _, _)| p).collect();
        let keys = [
            egui::Key::Num1,
            egui::Key::Num2,
            egui::Key::Num3,
            egui::Key::Num4,
            egui::Key::Num5,
            egui::Key::Num6,
            egui::Key::Num7,
            egui::Key::Num8,
            egui::Key::Num9,
        ];
        let mut go = None;
        let mut search = false;
        let mut quick = false;
        ctx.input(|i| {
            if i.modifiers.command {
                for (k, p) in keys.iter().zip(pages) {
                    if i.key_pressed(*k) {
                        go = Some(p);
                    }
                }
                if i.key_pressed(egui::Key::Comma) {
                    go = Some(Page::Settings);
                }
                if i.key_pressed(egui::Key::F) {
                    go = Some(Page::Procs);
                    search = true;
                }
                quick = i.modifiers.shift && i.key_pressed(egui::Key::K);
            }
        });
        if let Some((i, quit)) = mac::take_top_app() {
            if let Some((app, pids, key)) = self.menu_apps.get(i).cloned() {
                if quit {
                    let main_pid = pids.iter().copied().find(|p| self.snap.get(*p).is_some_and(|x| x.is_main_app));
                    self.execute(Action::QuitApp { app, main_pid });
                } else {
                    self.view = ProcView::Apps;
                    self.sel = Some(Sel::Group(key));
                    self.go_page(Page::Procs);
                }
            }
        }
        if (quick || mac::take_quick_clean()) && self.confirm.is_none() {
            self.quick_clean();
        }
        if let Some(p) = go {
            self.go_page(p);
            self.focus_search |= search;
        }

        egui::Panel::left("nav").exact_size(214.0).resizable(false).frame(widgets::pane_frame(ui)).show(ui, |ui| self.sidebar(ui));

        egui::Panel::bottom("status")
            .frame(egui::Frame::new().fill(C::bg_bar(ui)).inner_margin(egui::Margin::symmetric(24, 8)))
            .show(ui, |ui| self.status_bar(ui));

        match self.page {
            Page::Overview => overview::show(self, ui),
            Page::Procs => procs_view::show(self, ui),
            Page::Battery => battery_view::show(self, ui),
            Page::Disk => disk_view::show(self, ui),
            Page::Clean => clean_view::show(self, ui),
            Page::Apps => apps_view::show(self, ui),
            Page::Startup => startup_view::show(self, ui),
            Page::History => history_view::show(self, ui),
            Page::Settings => settings_view::show(self, ui),
        }

        self.confirm_modal(&ctx);
    }
}

impl Gui {
    /// Sidebar pages; Battery only on Macs that have one.
    fn nav_items(&self) -> Vec<(Page, widgets::Icon, &'static str)> {
        let has_battery = self.power.lock().unwrap().battery().is_some();
        let mut v = vec![(Page::Overview, widgets::Icon::Overview, tr("Overview")), (Page::Procs, widgets::Icon::Procs, tr("Processes"))];
        if has_battery {
            v.push((Page::Battery, widgets::Icon::Battery, tr("Battery")));
        }
        v.extend([
            (Page::Disk, widgets::Icon::Disk, tr("Disk")),
            (Page::Clean, widgets::Icon::Clean, tr("Cleanup")),
            (Page::Apps, widgets::Icon::Apps, tr("Apps")),
            (Page::Startup, widgets::Icon::Startup, tr("Startup")),
            (Page::History, widgets::Icon::History, tr("Activity")),
            (Page::Settings, widgets::Icon::Settings, tr("Settings")),
        ]);
        v
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            widgets::app_logo(ui, 26.0);
            ui.label(RichText::new("MacPilot").section());
        });
        if macpilot::update::repo().is_some() {
            self.version_line(ui, "");
        }
        ui.add_space(w::sp::M);
        for (i, (p, icon, label)) in self.nav_items().into_iter().enumerate() {
            let badge = match p {
                Page::Startup => self.startup.as_ref().map(|s| s.iter().filter(|i| i.unwanted && !i.disabled).count()).filter(|n| *n > 0),
                Page::Settings => self.update.as_ref().map(|_| 1),
                _ => None,
            };
            let item = widgets::nav_item(ui, self.page == p, icon, label, badge);
            // The shortcut, so it can be learned.
            let item = if i < 9 { item.on_hover_text(format!("⌘{}", i + 1)) } else { item };
            if item.clicked() {
                self.go_page(p);
            }
        }
        let mut go = None;
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            let s = self.snap.clone();
            if let Some(b) = self.power.lock().unwrap().battery() {
                let (value, _) = battery_view::short_state(b);
                // The meter turns red when the charge is low.
                if widgets::side_meter(ui, tr("Battery"), &value, 1.0 - b.percent as f32 / 100.0, None).clicked() {
                    go = Some(Page::Battery);
                }
            }
            if let Some((avail, total)) = widgets::data_volume(&self.disks) {
                let r = total.saturating_sub(avail) as f32 / total.max(1) as f32;
                if widgets::side_meter(ui, tr("Disk"), &trf("{0} free", &[&fmt::bytes(avail)]), r, None).clicked() {
                    go = Some(Page::Disk);
                }
            }
            let mem_r = s.mem_used as f32 / s.mem_total.max(1) as f32;
            let mem = format!("{} / {}", fmt::bytes(s.mem_used), fmt::bytes(s.mem_total));
            if widgets::side_meter(ui, tr("Memory"), &mem, mem_r, Some(&self.mem_hist)).clicked()
                || widgets::side_meter(ui, "CPU", &fmt::pct0(s.cpu_total), s.cpu_total / 100.0, Some(&self.cpu_hist)).clicked()
            {
                go = Some(Page::Procs);
            }
        });
        if let Some(p) = go {
            self.go_page(p);
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if self.scan_stalled && self.toast.is_none() {
                ui.label(
                    RichText::new(tr("The scan is waiting for macOS: answer the permission dialog, or give MacPilot Full Disk Access in Settings."))
                        .color(C::yellow()),
                );
            } else {
                match &self.toast {
                    Some((s, l, _)) => {
                        ui.label(RichText::new(s).color(l.color(ui)));
                    }
                    None => {
                        let hint = match self.page {
                            Page::Overview => tr("MacPilot checks your Mac in the background. Nothing is removed without your confirmation."),
                            Page::Procs => tr("Select a process to see what it is. Right-click for actions. ⌘F to search."),
                            Page::Battery => tr("Energy is measured for your own apps. The display and macOS use the rest."),
                            Page::Disk => tr("Double-click to open a folder. Removal always goes to the Trash."),
                            Page::Clean => tr("Cleanup moves items to the Trash — everything can be restored."),
                            Page::Apps => tr("Uninstall removes the app and the files it left in your Library."),
                            Page::Startup => tr("Disabling is reversible: the item is kept and can be turned back on."),
                            Page::History => tr("The history is kept on this Mac only."),
                            Page::Settings => tr("Settings are saved automatically."),
                        };
                        ui.label(RichText::new(hint).color(C::dim(ui)));
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let s = &self.snap;
                if s.is_root() {
                    ui.label(RichText::new("root").color(C::red()));
                }
                ui.label(
                    RichText::new(trf(
                        "{0} · on for {1}",
                        &[&fmt::n(s.procs.len() as u64, fmt::Noun::Process), &fmt::duration(sysinfo::System::uptime())],
                    ))
                    .color(C::dim(ui)),
                );
            });
        });
    }

    fn confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(c) = &mut self.confirm else { return };
        let mut decision: Option<bool> = None;
        let resp = egui::Modal::new(egui::Id::new("confirm")).show(ctx, |ui| {
            ui.set_width(540.0);
            ui.add_space(w::sp::XS);
            let title_color = if c.danger { C::red() } else { C::accent() };
            ui.label(RichText::new(&c.title).section().color(title_color));
            ui.add_space(w::sp::S);
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for (s, l) in &c.lines {
                    ui.label(RichText::new(s).color(l.color(ui)));
                }
            });
            ui.add_space(w::sp::M);
            let ok_enabled = match c.require {
                Some(word) => {
                    ui.horizontal(|ui| {
                        ui.label(tr("To confirm, type"));
                        ui.label(RichText::new(word).semibold().color(C::red()));
                    });
                    let r = ui.add(egui::TextEdit::singleline(&mut c.input).hint_text(word).desired_width(200.0));
                    r.request_focus();
                    c.input.trim().eq_ignore_ascii_case(word)
                }
                None => true,
            };
            ui.add_space(w::sp::M);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let fill = if c.danger { C::red() } else { C::accent() };
                    let btn =
                        egui::Button::new(RichText::new(&c.button).semibold().color(Color32::WHITE)).fill(fill).min_size(egui::vec2(120.0, 30.0));
                    if ui.add_enabled(ok_enabled, btn).clicked() {
                        decision = Some(true);
                    }
                    if ui.add_enabled(true, egui::Button::new(tr("Cancel")).min_size(egui::vec2(90.0, 30.0))).clicked() {
                        decision = Some(false);
                    }
                });
            });
            if ok_enabled && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                decision = Some(true);
            }
        });
        if resp.should_close() && decision.is_none() {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                let c = self.confirm.take().unwrap();
                self.execute(c.action);
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }
}

/// Developer option for automated UI checks: MACPILOT_SIZE=1060x640.
fn dev_size() -> Option<[f32; 2]> {
    let v = std::env::var("MACPILOT_SIZE").ok()?;
    let (w, h) = v.split_once('x')?;
    Some([w.parse().ok()?, h.parse().ok()?])
}

fn main() -> eframe::Result {
    // `MacPilot --autostart on|off|status` toggles or shows launch at login without opening a window.
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--autostart") {
        if args.get(i + 1).map(String::as_str) == Some("status") {
            let how = if mac::login_item_supported() { "login item" } else { "LaunchAgent" };
            let state = if autostart::needs_approval() {
                "needs approval in System Settings"
            } else if autostart::enabled() {
                "on"
            } else {
                "off"
            };
            println!("Launch at login ({how}): {state}");
            return Ok(());
        }
        let on = args.get(i + 1).map(String::as_str) != Some("off");
        match autostart::set(on) {
            Ok(()) => println!("Launch at login {}", if on { "enabled" } else { "disabled" }),
            Err(e) => eprintln!("Error: {e}"),
        }
        return Ok(());
    }
    // An empty icon keeps the one from the app bundle; otherwise eframe shows its own logo in the Dock.
    let vp = egui::ViewportBuilder::default()
        .with_icon(Arc::new(egui::IconData::default()))
        .with_title("MacPilot")
        .with_inner_size(dev_size().unwrap_or([1320.0, 840.0]))
        .with_min_inner_size([1200.0, 640.0]);
    let opts = eframe::NativeOptions { viewport: vp, ..Default::default() };
    eframe::run_native("MacPilot", opts, Box::new(|cc| Ok(Box::new(Gui::new(cc)))))
}
