//! Native macOS pieces egui does not cover: the menu bar item, hiding the window to the menu bar,
//! and launch at login through `SMAppService`. Everything here runs on the main thread.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSCellImagePosition, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem};
use objc2_foundation::NSString;
use objc2_service_management::{SMAppService, SMAppServiceStatus};

define_class!(
    // Receives clicks on the menu bar menu.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MacPilotMenuTarget"]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    impl MenuTarget {
        #[unsafe(method(openWindow:))]
        fn open_window(&self, _sender: Option<&AnyObject>) {
            show_window();
        }

        #[unsafe(method(quickClean:))]
        fn quick_clean(&self, _sender: Option<&AnyObject>) {
            QUICK_CLEAN.store(true, std::sync::atomic::Ordering::Relaxed);
            show_window();
        }

        #[unsafe(method(quitTopApp:))]
        fn quit_top_app(&self, sender: Option<&AnyObject>) {
            set_top_app_choice(sender, true);
        }

        #[unsafe(method(showTopApp:))]
        fn show_top_app(&self, sender: Option<&AnyObject>) {
            set_top_app_choice(sender, false);
            show_window();
        }

        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                NSApplication::sharedApplication(mtm).terminate(None);
            }
        }
    }
);

/// "Quick cleanup…" was chosen in the menu bar menu.
static QUICK_CLEAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether "Quick cleanup…" was chosen in the menu bar menu since the last call.
pub fn take_quick_clean() -> bool {
    QUICK_CLEAN.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// An app chosen in the menu bar menu: its row (the item's tag) and whether to quit it; -1 for none.
static TOP_APP: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(-1);

fn set_top_app_choice(sender: Option<&AnyObject>, quit: bool) {
    let Some(sender) = sender else { return };
    let tag: isize = unsafe { msg_send![sender, tag] };
    if tag >= 0 {
        TOP_APP.store(tag * 2 + isize::from(quit), std::sync::atomic::Ordering::Relaxed);
    }
}

/// The app of the menu bar menu chosen since the last call: (its row in `StatusInfo::apps`, quit?).
/// `false` means "show it in MacPilot".
pub fn take_top_app() -> Option<(usize, bool)> {
    let v = TOP_APP.swap(-1, std::sync::atomic::Ordering::Relaxed);
    (v >= 0).then_some(((v / 2) as usize, v % 2 == 1))
}

struct StatusMenu {
    item: Retained<NSStatusItem>,
    /// Read-only lines at the top of the menu (CPU, memory, disk…).
    lines: Vec<Retained<NSMenuItem>>,
    /// The busiest apps: a header, then one item each with "Quit" and "Show in MacPilot" in a submenu.
    apps_header: Retained<NSMenuItem>,
    apps: Vec<(Retained<NSMenuItem>, Retained<NSMenuItem>, Retained<NSMenuItem>)>,
    clean: Retained<NSMenuItem>,
    open: Retained<NSMenuItem>,
    quit: Retained<NSMenuItem>,
    _target: Retained<MenuTarget>,
    title: String,
}

thread_local! {
    static STATUS: RefCell<Option<StatusMenu>> = const { RefCell::new(None) };
}

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

fn menu_item(mtm: MainThreadMarker, title: &str, action: Option<objc2::runtime::Sel>, key: &str) -> Retained<NSMenuItem> {
    unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &ns(title), action, &ns(key)) }
}

/// What the menu bar item shows.
pub struct StatusInfo<'a> {
    /// Short text next to the icon, e.g. "CPU 23% · RAM 81%".
    pub title: &'a str,
    /// Shown on hover, so it is clear the item belongs to MacPilot.
    pub tooltip: &'a str,
    pub lines: &'a [String],
    /// Header over the busiest apps, and each one's line ("Firefox — 23 %").
    pub apps_title: &'a str,
    pub apps: &'a [String],
    pub quit_app_label: &'a str,
    pub show_app_label: &'a str,
    pub clean_label: &'a str,
    pub open_label: &'a str,
    pub quit_label: &'a str,
}

/// Show or update the menu bar item; `None` removes it.
pub fn set_status(info: Option<StatusInfo>) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    STATUS.with(|cell| {
        let mut cur = cell.borrow_mut();
        let Some(info) = info else {
            if let Some(s) = cur.take() {
                NSStatusBar::systemStatusBar().removeStatusItem(&s.item);
            }
            return;
        };
        // Rebuild when the number of lines changes; otherwise only retitle.
        if cur.as_ref().is_some_and(|s| s.lines.len() != info.lines.len() || s.apps.len() != info.apps.len()) {
            if let Some(s) = cur.take() {
                NSStatusBar::systemStatusBar().removeStatusItem(&s.item);
            }
        }
        if cur.is_none() {
            let item = NSStatusBar::systemStatusBar().statusItemWithLength(-1.0); // NSVariableStatusItemLength
            let target: Retained<MenuTarget> = unsafe { msg_send![MenuTarget::alloc(mtm), init] };
            let menu = NSMenu::new(mtm);
            let mut lines = Vec::new();
            for _ in info.lines {
                let l = menu_item(mtm, "", None, "");
                l.setEnabled(false);
                menu.addItem(&l);
                lines.push(l);
            }
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            let apps_header = menu_item(mtm, "", None, "");
            apps_header.setEnabled(false);
            let mut apps = Vec::new();
            if !info.apps.is_empty() {
                menu.addItem(&apps_header);
                for i in 0..info.apps.len() {
                    let row = menu_item(mtm, "", None, "");
                    let sub = NSMenu::new(mtm);
                    let quit = menu_item(mtm, "", Some(sel!(quitTopApp:)), "");
                    let show = menu_item(mtm, "", Some(sel!(showTopApp:)), "");
                    for x in [&quit, &show] {
                        x.setTag(i as isize);
                        unsafe { x.setTarget(Some(&target)) };
                        sub.addItem(x);
                    }
                    row.setSubmenu(Some(&sub));
                    menu.addItem(&row);
                    apps.push((row, quit, show));
                }
                menu.addItem(&NSMenuItem::separatorItem(mtm));
            }
            let clean = menu_item(mtm, info.clean_label, Some(sel!(quickClean:)), "");
            let open = menu_item(mtm, info.open_label, Some(sel!(openWindow:)), "");
            let quit = menu_item(mtm, info.quit_label, Some(sel!(quitApp:)), "q");
            for i in [&clean, &open, &quit] {
                unsafe { i.setTarget(Some(&target)) };
                menu.addItem(i);
            }
            // Without this, disabled lines stay grey but items without an action would be greyed too.
            menu.setAutoenablesItems(false);
            item.setMenu(Some(&menu));
            if let Some(b) = item.button(mtm) {
                // A template symbol (macOS 11+) tints itself for light and dark menu bars.
                if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("gauge.medium"), Some(&ns("MacPilot")))
                    .or_else(|| NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("speedometer"), Some(&ns("MacPilot"))))
                {
                    img.setTemplate(true);
                    b.setImage(Some(&img));
                    b.setImagePosition(NSCellImagePosition::ImageLeading);
                }
            }
            if let Some(b) = item.button(mtm) {
                // Digits of one width: the item does not twitch as the numbers change.
                let size = objc2_app_kit::NSFont::systemFontSize();
                // (Called by name: the typed binding needs a feature for the weight type.)
                let font: Option<Retained<objc2_app_kit::NSFont>> =
                    unsafe { msg_send![<objc2_app_kit::NSFont as objc2::ClassType>::class(), monospacedDigitSystemFontOfSize: size, weight: 0.0f64] };
                b.setFont(font.as_deref());
            }
            *cur = Some(StatusMenu { item, lines, apps_header, apps, clean, open, quit, _target: target, title: String::new() });
        }
        let s = cur.as_mut().expect("status menu");
        if s.title != info.title {
            if let Some(b) = s.item.button(mtm) {
                b.setTitle(&ns(info.title));
            }
            s.title = info.title.to_string();
        }
        if let Some(b) = s.item.button(mtm) {
            b.setToolTip(Some(&ns(info.tooltip)));
        }
        for (item, text) in s.lines.iter().zip(info.lines) {
            item.setTitle(&ns(text));
        }
        s.apps_header.setTitle(&ns(info.apps_title));
        for ((row, quit, show), text) in s.apps.iter().zip(info.apps) {
            row.setTitle(&ns(text));
            quit.setTitle(&ns(info.quit_app_label));
            show.setTitle(&ns(info.show_app_label));
        }
        s.clean.setTitle(&ns(info.clean_label));
        s.open.setTitle(&ns(info.open_label));
        s.quit.setTitle(&ns(info.quit_label));
    });
}

/// Space macOS can free by itself when something needs it ("purgeable": snapshots, caches,
/// files that are also in iCloud). The difference between what Finder calls available and what is really free.
pub fn purgeable() -> Option<u64> {
    use objc2_foundation::{NSNumber, NSURL, NSURLVolumeAvailableCapacityForImportantUsageKey, NSURLVolumeAvailableCapacityKey};
    let url = NSURL::fileURLWithPath(&NSString::from_str("/"));
    let read = |key| unsafe {
        let mut value = None;
        url.getResourceValue_forKey_error(&mut value, key).ok()?;
        value.and_then(|v| v.downcast::<NSNumber>().ok()).map(|n| n.unsignedLongLongValue())
    };
    let (important, free) = unsafe { (read(NSURLVolumeAvailableCapacityForImportantUsageKey)?, read(NSURLVolumeAvailableCapacityKey)?) };
    Some(important.saturating_sub(free))
}

/// Quit the app (as ⌘Q does).
pub fn quit() {
    if let Some(mtm) = MainThreadMarker::new() {
        NSApplication::sharedApplication(mtm).terminate(None);
    }
}

/// Whether the window is open (not hidden to the menu bar). The background monitors slow down
/// while it is not.
static WINDOW_SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn window_shown() -> bool {
    WINDOW_SHOWN.load(std::sync::atomic::Ordering::Relaxed)
}

/// Hide the window and the Dock icon; MacPilot keeps running in the menu bar.
pub fn hide_window() {
    WINDOW_SHOWN.store(false, std::sync::atomic::Ordering::Relaxed);
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    for w in app.windows().iter() {
        if w.canBecomeMainWindow() {
            w.orderOut(None);
        }
    }
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
}

/// Bring the window back, with the Dock icon.
pub fn show_window() {
    WINDOW_SHOWN.store(true, std::sync::atomic::Ordering::Relaxed);
    crate::wake_readers();
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    for w in app.windows().iter() {
        if w.canBecomeMainWindow() {
            if w.isMiniaturized() {
                w.deminiaturize(None);
            }
            w.makeKeyAndOrderFront(None);
        }
    }
    #[allow(deprecated)] // `activate` needs macOS 14
    app.activateIgnoringOtherApps(true);
}

// ---------------------------------------------------------------------------
// Launch at login (macOS 13+)
// ---------------------------------------------------------------------------

/// `SMAppService` exists (macOS 13+) and we run from an app bundle, which it needs.
pub fn login_item_supported() -> bool {
    AnyClass::get(c"SMAppService").is_some() && std::env::current_exe().ok().and_then(|e| macpilot::procs::outer_app(&e)).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LoginItem {
    On,
    /// Registered, but switched off in System Settings → Login Items.
    NeedsApproval,
    Off,
}

pub fn login_item() -> LoginItem {
    let s = unsafe { SMAppService::mainAppService().status() };
    match s {
        SMAppServiceStatus::Enabled => LoginItem::On,
        SMAppServiceStatus::RequiresApproval => LoginItem::NeedsApproval,
        _ => LoginItem::Off,
    }
}

pub fn set_login_item(on: bool) -> Result<(), String> {
    let svc = unsafe { SMAppService::mainAppService() };
    let r = unsafe { if on { svc.registerAndReturnError() } else { svc.unregisterAndReturnError() } };
    r.map_err(|e| e.localizedDescription().to_string())
}

pub fn open_login_items_settings() {
    unsafe { SMAppService::openSystemSettingsLoginItems() };
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

use objc2::runtime::ProtocolObject;
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationPresentationOptions, UNNotificationRequest,
    UNNotificationResponse, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};

define_class!(
    // Shows banners while MacPilot is in front and opens the right page on a click.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MacPilotNotificationDelegate"]
    struct NotifyDelegate;

    unsafe impl NSObjectProtocol for NotifyDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for NotifyDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _c: &UNUserNotificationCenter,
            _n: &UNNotification,
            done: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            done.call((UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(&self, _c: &UNUserNotificationCenter, r: &UNNotificationResponse, done: &block2::DynBlock<dyn Fn()>) {
            let id = r.notification().request().identifier().to_string();
            *CLICKED.lock().unwrap() = Some(id);
            show_window();
            done.call(());
        }
    }
);

static CLICKED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

thread_local! {
    static NOTIFY: RefCell<Option<Retained<NotifyDelegate>>> = const { RefCell::new(None) };
}

/// Notifications need a real app bundle (the notification center refuses a bare binary).
fn can_notify() -> bool {
    std::env::current_exe().ok().and_then(|e| macpilot::procs::outer_app(&e)).is_some()
}

/// Start listening for clicks on notifications. Permission is asked later, with the first real one.
pub fn init_notifications() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    if !can_notify() || NOTIFY.with(|n| n.borrow().is_some()) {
        return;
    }
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let delegate: Retained<NotifyDelegate> = unsafe { msg_send![NotifyDelegate::alloc(mtm), init] };
    center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    NOTIFY.with(|n| *n.borrow_mut() = Some(delegate));
}

/// Show a notification. The same `id` replaces the previous one instead of stacking up.
/// The first one asks macOS for permission (so the question comes with a reason) and is sent once allowed.
pub fn notify(id: &str, title: &str, body: &str) {
    if !can_notify() || NOTIFY.with(|n| n.borrow().is_none()) {
        return;
    }
    let (id, title, body) = (id.to_string(), title.to_string(), body.to_string());
    let done = block2::RcBlock::new(move |granted: objc2::runtime::Bool, _err: *mut objc2_foundation::NSError| {
        if !granted.as_bool() {
            return;
        }
        let content = UNMutableNotificationContent::new();
        content.setTitle(&ns(&title));
        content.setBody(&ns(&body));
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&ns(&id), &content, None);
        UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(&request, None);
    });
    // Asks only the first time; afterwards it answers at once with the user's choice.
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound, &done);
}

/// The id of a notification the user clicked since the last call.
pub fn take_clicked() -> Option<String> {
    CLICKED.lock().unwrap().take()
}

// ---------------------------------------------------------------------------
// Choosing folders
// ---------------------------------------------------------------------------

/// The standard "choose a folder" dialog; returns the chosen folders (empty when cancelled).
pub fn choose_folders(prompt: &str, message: &str) -> Vec<std::path::PathBuf> {
    let Some(mtm) = MainThreadMarker::new() else { return Vec::new() };
    let panel = objc2_app_kit::NSOpenPanel::openPanel(mtm);
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setAllowsMultipleSelection(true);
    panel.setCanCreateDirectories(false);
    panel.setPrompt(Some(&ns(prompt)));
    panel.setMessage(Some(&ns(message)));
    if panel.runModal() != objc2_app_kit::NSModalResponseOK {
        return Vec::new();
    }
    panel.URLs().iter().filter_map(|u| u.path()).map(|p| std::path::PathBuf::from(p.to_string())).collect()
}

// ---------------------------------------------------------------------------
// File icons
// ---------------------------------------------------------------------------

/// The Finder icon of `path` (of a Unix executable when `None`), drawn at `px`×`px` pixels.
/// Premultiplied RGBA, top row first.
pub fn icon_rgba(path: Option<&std::path::Path>, px: usize) -> Option<Vec<u8>> {
    use objc2::AnyThread;
    use objc2_app_kit::{NSBitmapImageRep, NSDeviceRGBColorSpace, NSGraphicsContext, NSWorkspace};
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    MainThreadMarker::new()?;
    let ws = NSWorkspace::sharedWorkspace();
    let image = match path {
        Some(p) => ws.iconForFile(&ns(p.to_str()?)),
        // Any Unix executable has the generic "exec" icon.
        None => ws.iconForFile(&ns("/bin/sh")),
    };
    let n = px as isize;
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            n,
            n,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            n * 4,
            32,
        )
    }?;
    let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&ctx));
    image.drawInRect(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(px as f64, px as f64)));
    ctx.flushGraphics();
    NSGraphicsContext::restoreGraphicsState_class();
    let data = rep.bitmapData();
    if data.is_null() {
        return None;
    }
    let row = rep.bytesPerRow() as usize;
    let mut out = Vec::with_capacity(px * px * 4);
    for y in 0..px {
        // SAFETY: the bitmap has `px` rows of `row` >= px * 4 bytes and lives as long as `rep`.
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(data.add(y * row), px * 4) });
    }
    Some(out)
}
