# Changelog

## 0.9.2

- **Pause and Resume work**: a paused process is now shown as paused and offers Resume. The state was read only once, when the process appeared, so a paused one could not be resumed from MacPilot. Stop works on a paused process at once, too.
- **Duplicates**: files between 64 and 128 KB that differ only past the first 64 KB were taken for copies of each other; every file is now compared in full. Before anything goes to the Trash, MacPilot checks that the copy you keep and the ones you remove are still what they were at the time of the search. Files that are only in iCloud are skipped instead of being downloaded.
- **The right process**: a signal goes only to the process you chose, not to another one that got its number while the dialog was open.
- “Running from here right now” looks at the folder a program works in now, not the one it started in.
- **Lighter process list**: it comes straight from the kernel, and what never changes (path, arguments, owner) is read once per process. A refresh takes 7–9 ms instead of 24. Open ports are looked up only while the Processes page is open, and the background readers sleep until they are needed instead of checking four times a second.
- **Lighter scans**: disk scans and the duplicate finder use the fast cores only — the same speed or a little better for about half the CPU time. Looking for build folders no longer holds up the window.
- **Safer files**: settings and journals are written in one piece, so a crash or a full disk cannot leave half a file.

## 0.9.1

- Disk opens on the Map, now the first of its sections: where the space went, at a glance.
- **Menu bar**: choose what it shows next to the icon — CPU, memory, free space, network, temperature, battery, or nothing (Settings → General → Next to the icon). The digits keep one width, so the item does not twitch. Its menu lists the three busiest apps, each with Quit (like ⌘Q) and Show in MacPilot; parts of macOS are never offered.

## 0.9.0

- **Light and dark only**: the retro styles (Classic Macintosh, Windows 98 and XP, Nintendo, Game Boy, PlayStation 1 and 2, iOS 6 and 7) and the ten color palettes are gone — one clean look, light, dark or as in macOS. A style chosen earlier is simply forgotten.
- **First launch**: “Allow and scan” stands right under the explanation; the list of folders not to scan folds away under “Don't scan” instead of pushing the button below the window.
- **Disk**: the lists (Big files, Not used, Duplicates) start at the top — the startup disk card above them is gone (free space is in the sidebar and on Summary). Big files can be ticked and moved to the Trash together. The Share column no longer cuts its percentage.
- **Cleanup**: Old installers showed the size of the whole Downloads folder after a restart; it shows only the old disk images and packages it would remove. The Journal tab is now called Put Back, which is what it is for.
- **Clearer check boxes**: ticked ones are filled with the accent and a white tick, so a list shows at a glance what is selected.
- The big numbers on the Overview and the meters in the sidebar open their page (Processes, Disk, Battery); the sidebar shows each page's shortcut (⌘1…⌘9) on hover.
- **Faster disk scans**: folders are read with `getattrlistbulk` (names, sizes and dates of dozens of entries per system call instead of a `stat` for every file), and measured folders reach the results in batches instead of a lock per folder. A scan takes about half the time and 40–60% less CPU; measuring cleanup targets and apps is faster too.
- **Lighter start**: app sizes are remembered between launches (until the app changes, a week at most) — listing apps took ~4 s of CPU at every start, now ~0.2 s. The home folder is not scanned again when MacPilot restarts within an hour of the last scan (after an update, for example).

## 0.8.3

- **Much lighter in the menu bar**: with the window closed MacPilot used about 3–7% of a core all day, because every monitor kept the window's pace (the process list every 1.5 s, `nettop` every 3 s, the battery every 5 s, `lsof` every 10 s). Hidden, it now reads processes every 10 s, network every 20 s, sensors every 15 s and the battery every 30 s, skips the open ports entirely, and does not lay out pages nobody sees — about 1%. Everything catches up within a quarter of a second when the window opens.
- **Battery temperature** showed 0.0 °C on macOS 27, which no longer reports it in the battery's registry entry; it is now read from the battery's own sensors, and shown as "—" where there is none.
- **Homebrew works**: `brew install --cask p17m0/tap/macpilot`. The cask has the real address and checksum; every release attaches it filled in, and pushes it to the tap when the `HOMEBREW_TAP_TOKEN` secret is set (see docs/RELEASING.md).
- **README**: new screenshots (Activity, Quick cleanup, the new icon), a picture of all the styles, and the features added since 0.7: Quick cleanup, the History page, themes and retro styles.
- Disk → Summary no longer starts with a nearly empty card: the scan line stands on its own.
- Windows 98: the remaining buttons (Check now, Run now…, Clear history, Up, the confirmation dialog) have the 3D bevel too.
- CI takes screenshots of every page in every style at the smallest window (`scripts/screenshots.sh`) and keeps them as a build artifact.

## 0.8.2

- **Fixes for narrow windows** (the smallest window, or any with the side panel open):
  - Buttons no longer draw over the big numbers on Disk → Duplicates and Not used, Cleanup and Apps → Leftovers: when text and buttons do not fit side by side, the buttons move under the text.
  - Processes keeps Memory and Safety in sight: the less important columns (Energy, Network, PID, User, Status) give way first. The *network* badge stays whole; a long name is cut short instead, with the full name on hover.
  - The Disk list, Big files and Not used tables fit next to the side panel: *Modified* gives way first, and the Removal badges are no longer cut off.
  - The big numbers on the Overview shrink to fit their card instead of ending in "…".
- Dates from six months to a year ago were light yellow and hard to read on light and gray backgrounds; they are now a darker shade of the warning color.
- Disk → Summary says why its free space differs from the sidebar's: the sidebar counts what macOS can free by itself.

## 0.8.1

- **Two iOS styles** (Settings → Style): **iOS 6** — the glossy blue-gray navigation bar with an engraved title, rounded white groups on blue-gray, shiny buttons, blue switches, Helvetica; and **iOS 7** — flat white with hairlines, big light headers, everything you can press in the tint color, outlined buttons and segments, green switches.
- Fixed: *Check for updates* could fail with "403". MacPilot asked GitHub's API, which answers 403 after 60 anonymous requests an hour from one address (a shared or VPN address runs out quickly). It now reads the latest version from the release page itself, which has no such limit; the API is only a fallback.

## 0.8.0

- **Color themes**: Settings → Colors offers ten palettes for the standard style — MacPilot (the blue it always had), Graphite, Ocean, Forest, Sunset, Rose, Nord, Dracula, Solarized and Midnight (true black in the dark theme). Each has a light and a dark variant and follows the Appearance setting; the accent, the backgrounds, the cards and the buttons all take the palette's tint.
- **Retro styles** (Settings → Style): next to the standard look and the Macintosh there are now **Windows 98** (gray 3D bevels, a navy title bar, block progress bars, check boxes, MS Sans Serif), **Windows XP** (the blue Luna title bar, green buttons, an orange glow under the mouse, Tahoma and Trebuchet), **Nintendo** (the gray, black and red of the NES with chunky outlines), **Game Boy** (four shades of green), **PlayStation** (console gray with the colors of △ ○ ✕ □) and **PlayStation 2** (the dark blue glow of its browser). Each brings its own colors, typeface, title bar, buttons and switches; styles that are light or dark by nature ignore the Appearance setting.
- **The Macintosh style, closer to the original**: text is set in Geneva (pixels stay for titles and names), so long lines read well in every language; the title bar has a close box; the main button is the thick-outlined default button; the empty part of meters is a real 1-bit dither instead of gray.
- **New icon**: a pixel-art Macintosh in aviator goggles — the pilot of your Mac — on a yellow tile, from the same 16×16 grid as the little computer of the empty states. The sidebar shows it too; in the Classic style it is drawn in ink on paper.

## 0.7.5

- **Quick cleanup**: one confirmation moves everything ticked in Cleanup (the safe places, unless you changed that) to the Trash, without opening the list — the button next to *Recommendations* on the Overview, *Quick cleanup…* in the menu bar menu, or ⇧⌘K on any page.
- **History** (a new page): what MacPilot did on this Mac in the last 90 days — moved to the Trash, emptied the Trash, put back, stopped, paused or force quit a process, quit an app, switched a startup item, deleted snapshots, updated an app. Filter by kind; *Put things back…* opens the Trash journal. Kept in `~/Library/Application Support/MacPilot/actions.tsv`, never sent anywhere.
- Fixed: in Settings the text of a row wrapped far from its controls, and the *new version* box ran its text under the buttons. Rows now give the text all the room the controls leave; the new version is the first row of the updates box.

## 0.7.4

- **Cleanup in one click**: System junk is one list instead of a wall of cards. The safe places are ticked from the start, *Clean selected* moves them all to the Trash after a single confirmation, and the Trash with *Empty Trash…* stays in sight at the top. A click on a row ticks it; the right-click menu cleans one place, opens it or shows it in Finder.

## 0.7.3

- **Page headers stay put**: on Disk and Apps the tabs no longer jump when you switch between sections with and without the side panel; the header is laid out for the width with the panel on all of them. The Classic style wraps its header in a narrow window too.

## 0.7.2

- **Apps → Updates**: *Check now* asks the App Store about apps installed from it, Homebrew about its casks and the update feeds of apps that have one (Sparkle), and lists the apps with a newer version. App Store apps open their store page, casks are upgraded with `brew upgrade --cask`, the others are opened so they update themselves. Nothing is asked until you press the button.
- **Cleanup → Old installers**: disk images and installer packages (.dmg, .pkg, .xip, .iso) lying in Downloads for more than a month. Only they go to the Trash; the rest of Downloads stays.
- **Disk → Summary → Time Machine snapshots**: the local snapshots with their age, *Delete…* for one or all (macOS may ask for the administrator password), and how much macOS can free by itself ("purgeable").
- **Cleanup on a schedule shows what it would take**: Settings → Disk and Cleanup shows the size and number of items right now, and *Run now…* does the same cleanup at once, after a confirmation.
- Fixed: in a narrow window the scan buttons of the Disk page covered its tabs. The page header now puts the buttons, and then the tabs, on rows of their own; the smallest window is a little wider (1200 pt) so the tables fit next to the side panel.

## 0.7.1

- **The version is always in sight**: under the logo in the sidebar and at the bottom of Settings, with its status — *latest version* (only after GitHub confirmed it), *checking…*, *X is available* or *could not check*. A click checks again or opens the update. The first check now runs a few seconds after launch.

## 0.7.0

- **Network per app**: a *Network* column on the Processes page (sortable; hover for download, upload and totals), the overall traffic in the menu bar menu, and `macpilot net` in the terminal.
- **Sensors**: processor temperature and fan speed on the Overview and in the menu bar menu, a recommendation when the processor is very hot, and `macpilot sensors`.
- **Cleanup → History**: everything MacPilot moved to the Trash in the last 90 days — when, what and how much — with *Put Back* while it is still in the Trash.
- **Update inside the app**: *Update and relaunch* — on the Overview as soon as a new version is out, and in Settings — downloads the new release, checks its SHA-256 and code signature, replaces the app and opens it again (the old app is restored if anything fails). Releases without a Developer ID signature are a different app to macOS, so it may ask for permissions again.
- **Cleanup on a schedule** (off by default; Settings → Disk and Cleanup → weekly or monthly): caches of apps that are not running, logs and previews go to the Trash. Apple's caches and anything not marked *safe* are never touched, and everything shows up in History.

## 0.6.1

- **Menu bar item you can recognize**: a gauge icon (it follows light and dark menu bars) and labeled values — "CPU 23% · RAM 81%" instead of bare numbers. Hovering shows "MacPilot — CPU and memory use".

## 0.6.0

- **Design pass** after the Macintosh classics (Tognazzini's guidelines, Atkinson's pixels, Kare's icons):
  - **Type**: real weights of San Francisco — Bold page titles, Semibold headings and names (egui's "strong" only changed the color). Small text uses SF Text instead of the tighter Display cut, SF Mono replaces the light default monospace, body text is 13 pt and darker. One scale of seven sizes instead of sixteen; Classic gets a bold pixel font too.
  - **Spacing** on a 4-point grid; wider page margins; table rows 28 pt (44 pt with two lines).
  - **Every page starts the same way**: title, its sections next to it, its actions on the right. Processes and Disk got titles; Disk's scan buttons moved up there and its sections read from the overview to the details.
  - **Color only where something needs attention**: normal values in plain text, meters in the accent color, yellow and red for real problems. Only system and critical processes are marked. Cleanup's buttons are tinted instead of a dozen bright green ones, and its cards come biggest first.
  - **Startup** shows names for people ("MacKeeper — Reminder") with the app's icon; the identifier is underneath and the program path on hover.
  - **Settings** in grouped boxes with dividers, as in System Settings.
  - **Disk → Summary**: gaps between the parts of the bar; pointing at a part lights up its line and back; what MacPilot cannot see is hatched instead of red. "What changed" shows the folder's name first.
  - **Icons**: a new sidebar set on one grid with filled variants for the selected page; Cleanup cards show the app they belong to (Xcode, Mail, Docker…) or the folder; a small pixel computer for empty and all-good states.
  - Same-height cards on the Overview, sparklines with a baseline, `commands` in SF Mono, percentages spaced as each language wants, and MacPilot no longer advises quitting itself for its energy use.

## 0.5.5

- **Nothing is read before you agree.** On the first launch MacPilot looks at no files: Processes, Battery, Apps and Startup work right away, and Disk and Cleanup first explain what they read (names, sizes and dates — never contents) and ask. Settings → Privacy can turn it off again.
- **Folders MacPilot never opens** (Settings → Privacy → Don't scan): switch on Desktop, Documents, Downloads, Movies, Music, Pictures or iCloud Drive, add any other folder, or use "Exclude from MacPilot" on the Disk page. They are never opened — not by the scan, the duplicate finder or cleanup.
- The notification permission is asked with the first real notification, not at launch.
- **Settings in tabs**: General, Privacy, Disk and Cleanup. Privacy has a "Don't scan" list — the standard folders with a switch each, and your own folders with "Add folder…".
- **Leftovers of removed apps, found much more completely**: 13 places of `~/Library` (Containers, Group Containers, Application Support, Application Scripts, Caches, Logs, Preferences and ByHost, Saved Application State, HTTPStorages, WebKit, Cookies, background downloads), by bundle id and by the app's name ("Application Support/Kiro"). Grouped per app, with helpers such as auto-updaters merged in. Sizes inside other apps' containers show as unknown without Full Disk Access instead of being dropped. Apple's data, Homebrew services and updaters shared with installed apps (Google Keystone, Microsoft AutoUpdate) are not listed. "Select all" selects everything and turns into "Deselect all".
- Uninstalling an app uses the same places and the same name matching.
- Tests for excluded folders (scan, measuring, listing, duplicates) and for the leftover search.
- README: how to open a non-notarized release on macOS 15 and later (right-click → Open no longer skips the warning).
- **Real app icons** in Apps, Processes and on the Disk page, as in Finder (grey in the Classic style). Processes that are not apps get the Unix executable icon.

## 0.5.0

- **Classic Macintosh style** (Settings → Style), light and dark: black and white (white on black in the dark theme), 1-pixel lines, square corners, hard drop shadows, striped page titles and a pixel font (Pixelify Sans, SIL OFL). The standard look stays the default.
- The logo in the window follows the style: in color normally, black and white in Classic.
- Page content is centered and at most 1180 px wide on large windows.
- **Disk → Summary**: the whole disk in one bar — your home folder, apps and other folders, macOS, swap, free space, and how much MacPilot cannot see (usually other apps' data such as Docker or virtual machine images, visible with Full Disk Access). Local Time Machine snapshots are listed.
- **What changed**: MacPilot keeps a small daily summary of the home folder (~30 KB a day, 35 days) and shows which folders grew or shrank over 1, 7 or 30 days. The Overview warns when your files grew by 5 GB or more.
- **Notifications** (can be turned off): an app stuck spawning hundreds of processes, a nearly full disk, a hot battery, an app draining the battery or keeping the Mac awake on battery power. A click opens the right page.
- **Less memory**: the folder map of a scan is a compact tree (18 MB instead of ~50 MB for 250 000 folders), and measuring cleanup targets, apps and leftovers no longer builds throwaway folder maps. The scan cache format is v2 (rebuilt once).
- The Overview says how much of the disk is hidden without Full Disk Access.

## 0.4.0

- **Battery page**: charge and time left, power drawn right now, health and condition exactly as System Settings reports them, charge cycles and temperature. A 24-hour / 7-day charge chart (MacPilot logs the charge every 5 minutes), average drain per hour, apps using energy now, and what keeps the Mac awake. Advice when the battery needs service, is hot, is near its rated cycles, or is low without Low Power Mode.
- **Energy column** in Processes: watts per process and per app (processor and graphics), from macOS's own energy counters.
- Overview warns about apps draining the battery, apps keeping the Mac awake on battery power, and battery health.
- The battery in the sidebar and the menu bar menu; `macpilot battery` in the terminal.
- On battery MacPilot uses today's scan cache instead of rescanning at launch, and refreshes it once the charger is connected.
- Segmented controls keep their order inside right-aligned rows (and for VoiceOver).

## 0.3.0

- **Signed and notarized releases**: `scripts/release.sh` and the release workflow sign with a Developer ID and notarize when the secrets are set (see `docs/RELEASING.md`). Releases now include a DMG, and there is a Homebrew cask. The `macpilot` command ships inside the app.
- **Instant start**: the last home-folder scan is cached (~7 MB, loads in ~0.1 s) and refreshed in the background.
- **Menu bar item** with CPU and memory, plus disk space and the busiest app in its menu. Closing the window keeps MacPilot running there.
- **Launch at login** is now a regular macOS login item (`SMAppService`); the old LaunchAgent is migrated automatically.
- **Update check**: once a day, against GitHub releases, and it can be turned off.
- **Drag and drop**: drop an app on the window to uninstall it, or a file or folder to find it on the disk.
- **VoiceOver** support (AccessKit).
- **Safety**: `deletion_safety` now also blocks paths with `..` and case variants of protected folders (`~/library/keychains`), and has many more tests.
- Disk header: the used space moved under the bar, so long translations no longer overlap the buttons.
- README screenshots in light and dark.
- **Permissions are asked once**: `./install.sh` signs with a stable local certificate (`scripts/local-signing.sh`), so macOS keeps Full Disk Access and the Finder permission across rebuilds. Without Full Disk Access, other apps' containers are skipped instead of triggering a dialog on every launch, and a fresh scan starts as soon as access is granted.
- The Dock icon is MacPilot's own again (eframe no longer replaces it with its logo).

## 0.2.0

- New app icon, in the app and in the docs.
- Wording pass in all five languages: plain explanations, localized numbers, sizes and plurals.
- Clearer recommendations: memory pressure mentions swap only when it is used, and high CPU is explained (“100% means one fully busy core”).
- MacPilot's own process gets its own label instead of “critical”.
- UI: the disk header and list columns fit, the side panel says “Home folder” instead of `~`, and empty cleanup places are hidden.
- README with screenshots.

## 0.1.0 — first public release

- **Window app** with a sidebar: Overview, Processes, Disk, Cleanup, Apps, Startup, Settings.
- **Overview** with recommendations and one-click actions.
- **Apps**: uninstall with leftovers; find leftovers of removed apps.
- **Startup items**: launch agents/daemons, reversible disable, adware and broken-item detection.
- **Developer junk**: build and dependency folders of all projects, ranked by project inactivity.
- **Duplicates** finder (content-based, opt-in removal, git-project copies flagged).
- **Disk**: *Modified* / *Opened* columns and “Not used” view with safe exclusions (media, app data, tool internals).
- **Open ports** per process.
- **Languages**: English, French, Spanish, German, Russian.
- **Settings**: language, theme, open at login, thresholds.
- Own Trash implementation (Finder, with fallback) — fewer dependencies; scans on separate low-priority pools with timeouts for privacy-protected folders.
- Command-line reports: `stale`, `junk`, `apps`, `leftovers`, `startup`, `dupes`.

