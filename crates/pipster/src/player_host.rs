use crate::menu;
use crate::prefs::{self, AppPrefs};
use crate::ui::MainWindow;
use crate::updater::{self, CheckResult};
use pipster_governor::CapDecision;
use pipster_player::{PlayerCorePool, PlayerId};
use slint::{ComponentHandle, Weak};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
#[cfg(target_os = "macos")]
use std::time::Duration;

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "mkv", "webm", "avi", "m4v", "wmv", "flv", "mpeg", "mpg", "ts", "m2ts", "ogv",
];

const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "heic", "heif", "tif", "tiff", "webp", "bmp", "avif",
    "gif",
];

fn media_extensions() -> Vec<&'static str> {
    let mut all = Vec::with_capacity(VIDEO_EXTENSIONS.len() + IMAGE_EXTENSIONS.len());
    all.extend_from_slice(VIDEO_EXTENSIONS);
    all.extend_from_slice(IMAGE_EXTENSIONS);
    all
}

fn extension_is(path: &Path, list: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| list.iter().any(|ok| e.eq_ignore_ascii_case(ok)))
        .unwrap_or(false)
}

pub struct AppController {
    pool: PlayerCorePool,
    prefs: RefCell<AppPrefs>,
    players: RefCell<HashSet<PlayerId>>,
    #[cfg(target_os = "macos")]
    image_windows: RefCell<Vec<crate::image_viewer::ImageWindow>>,
    /// Second raise after Mission Control finishes reordering.
    #[cfg(target_os = "macos")]
    raise_minis_again: slint::Timer,
    main: RefCell<Option<Weak<MainWindow>>>,
    metrics: bool,
}

impl AppController {
    pub fn new(prefs: AppPrefs, metrics: bool) -> Rc<Self> {
        let mut prefs = prefs;
        // Always run uncapped unless an advanced user edited prefs manually.
        prefs.governor.max_active = pipster_governor::UNLIMITED_ACTIVE;
        prefs.governor.pause_oldest_when_over_cap = false;

        let pool = PlayerCorePool::new(
            pipster_governor::ResourceGovernor::new(prefs.governor.clone()),
            pipster_governor::MpvLowRamProfile::default(),
        );
        Rc::new(Self {
            pool,
            prefs: RefCell::new(prefs),
            players: RefCell::new(HashSet::new()),
            #[cfg(target_os = "macos")]
            image_windows: RefCell::new(Vec::new()),
            #[cfg(target_os = "macos")]
            raise_minis_again: slint::Timer::default(),
            main: RefCell::new(None),
            metrics,
        })
    }

    pub fn bind_main(self: &Rc<Self>, main: &MainWindow) {
        *self.main.borrow_mut() = Some(main.as_weak());
        self.sync_main_ui(main);

        let this = Rc::clone(self);
        main.on_open_files(move || {
            this.open_files_dialog();
        });

        let this = Rc::clone(self);
        main.on_close_all_windows(move || {
            this.close_all_windows_public();
        });

        let this = Rc::clone(self);
        main.on_new_empty_player(move || {
            this.spawn_player(None);
        });

        // Hiding the library window used to leave mpv and image PiPs running.
        let this = Rc::clone(self);
        main.window().on_close_requested(move || {
            this.close_all_windows_public();
            slint::CloseRequestResponse::HideWindow
        });

        self.start_ui_timer();
    }

    fn upgrade_main(&self) -> Option<MainWindow> {
        self.main.borrow().as_ref()?.upgrade()
    }

    pub fn upgrade_main_public(&self) -> Option<MainWindow> {
        self.upgrade_main()
    }

    fn sync_main_ui(&self, main: &MainWindow) {
        self.refresh_mpv_status_on(main);
        self.refresh_main_counters_on(main);
    }

    fn refresh_mpv_status_on(&self, main: &MainWindow) {
        match pipster_player::resolve_mpv() {
            Ok(path) => {
                main.set_mpv_ok(true);
                main.set_mpv_status(format!("mpv: ready ({})", path.display()).into());
            }
            Err(_) => {
                main.set_mpv_ok(false);
                main.set_mpv_status("mpv not found — install with: brew install mpv".into());
            }
        }
    }

    pub fn mute_on_spawn(&self) -> bool {
        self.prefs.borrow().governor.mute_on_spawn
    }

    pub fn set_mute_on_spawn(self: &Rc<Self>, mute: bool) {
        {
            let mut prefs = self.prefs.borrow_mut();
            prefs.governor.mute_on_spawn = mute;
            prefs.governor.max_active = pipster_governor::UNLIMITED_ACTIVE;
            prefs.governor.pause_oldest_when_over_cap = false;
            self.pool.set_governor_config(prefs.governor.clone());
            prefs::save(&prefs);
        }
        menu::sync_pref_checks(self);
        if let Some(main) = self.upgrade_main() {
            let label = if mute { "On" } else { "Off" };
            main.set_status_text(format!("Mute on spawn: {label}.").into());
        }
    }

    pub fn loop_file_on_spawn(&self) -> bool {
        self.prefs.borrow().governor.loop_file_on_spawn
    }

    pub fn set_loop_file_on_spawn(self: &Rc<Self>, enabled: bool) {
        {
            let mut prefs = self.prefs.borrow_mut();
            prefs.governor.loop_file_on_spawn = enabled;
            prefs.governor.max_active = pipster_governor::UNLIMITED_ACTIVE;
            prefs.governor.pause_oldest_when_over_cap = false;
            self.pool.set_governor_config(prefs.governor.clone());
            prefs::save(&prefs);
        }
        menu::sync_pref_checks(self);
        if let Some(main) = self.upgrade_main() {
            let label = if enabled { "On" } else { "Off" };
            main.set_status_text(format!("Loop File: {label}.").into());
        }
    }

    pub fn recent_paths(&self) -> Vec<PathBuf> {
        self.prefs.borrow().recent.clone()
    }

    pub fn clear_recent_public(self: &Rc<Self>) {
        self.prefs.borrow_mut().recent.clear();
        prefs::save(&self.prefs.borrow());
        menu::refresh_recent(self);
        if let Some(main) = self.upgrade_main() {
            main.set_status_text("Recent cleared.".into());
        }
    }

    fn refresh_main_counters(&self) {
        if let Some(main) = self.upgrade_main() {
            self.refresh_main_counters_on(&main);
        }
    }

    fn refresh_main_counters_on(&self, main: &MainWindow) {
        main.set_open_windows(self.pool.active_count() as i32);
        main.set_playing_windows(self.pool.playing_count() as i32);
    }

    pub fn close_all_windows_public(self: &Rc<Self>) {
        self.pool.close_all();
        self.players.borrow_mut().clear();
        #[cfg(target_os = "macos")]
        {
            let mut windows = self.image_windows.borrow_mut();
            for win in windows.drain(..) {
                win.window.close();
            }
        }
        self.refresh_main_counters();
        #[cfg(target_os = "macos")]
        self.drop_host_to_normal_if_no_minis();
        if let Some(main) = self.upgrade_main() {
            main.set_status_text("Closed all windows.".into());
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn pool_handle(&self) -> PlayerCorePool {
        self.pool.clone()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn mpv_pids(&self) -> Vec<u32> {
        self.pool.pids()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn quit_mpv(&self, pid: u32) -> bool {
        let closed = self.pool.quit_pid(pid);
        if closed {
            self.refresh_main_counters();
            self.drop_host_to_normal_if_no_minis();
        }
        closed
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn image_window_numbers(&self) -> Vec<i64> {
        self.image_windows
            .borrow()
            .iter()
            .map(|w| w.window.windowNumber() as i64)
            .collect()
    }

    /// Keep PiPs above other apps, and let the library window come in front of them.
    pub fn on_host_stack_event(self: &Rc<Self>, event: crate::file_drop::HostStackEvent) {
        #[cfg(target_os = "macos")]
        {
            use crate::file_drop::HostStackEvent;
            match event {
                HostStackEvent::Show => {
                    self.raise_minis_if_buried();
                    if self.host_window_is_focused() {
                        self.bring_host_to_front();
                    }
                    self.schedule_raise_mini_windows();
                }
                HostStackEvent::Click => self.bring_host_to_front(),
                HostStackEvent::Blur => self.lower_host_if_app_inactive(),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = event;
        }
    }

    #[cfg(target_os = "macos")]
    fn raise_mini_windows_now(&self) {
        self.raise_minis_if_buried();
        if self.host_window_is_focused() {
            self.bring_host_to_front();
        }
    }

    #[cfg(target_os = "macos")]
    fn raise_minis_if_buried(&self) {
        let mpv: HashSet<u32> = self.pool.active_pids().into_iter().collect();
        let images: HashSet<i64> = self.image_window_numbers().into_iter().collect();
        if !crate::close_hotkey::any_mini_buried(&mpv, &images, self.host_window_number()) {
            return;
        }
        self.pool.raise_active_windows();
        for win in self.image_windows.borrow().iter() {
            win.raise_above_others();
        }
    }

    /// PiPs use the floating level, so a normal library window can never pass them.
    /// Match that level and order this window to the front of it.
    #[cfg(target_os = "macos")]
    fn bring_host_to_front(&self) {
        if !self.has_open_minis() {
            return;
        }
        self.with_host_ns_window(|window| {
            window.setLevel(objc2_app_kit::NSFloatingWindowLevel);
            // Floating level is left out of Mission Control unless this is set.
            crate::image_viewer::keep_in_mission_control(window);
            window.orderFront(None);
        });
    }

    #[cfg(target_os = "macos")]
    fn lower_host_if_app_inactive(&self) {
        if Self::host_app_is_active() {
            return;
        }
        self.with_host_ns_window(|window| {
            window.setLevel(objc2_app_kit::NSNormalWindowLevel);
            crate::image_viewer::keep_in_mission_control(window);
        });
    }

    #[cfg(target_os = "macos")]
    fn drop_host_to_normal_if_no_minis(&self) {
        if self.has_open_minis() {
            return;
        }
        self.with_host_ns_window(|window| {
            window.setLevel(objc2_app_kit::NSNormalWindowLevel);
            crate::image_viewer::keep_in_mission_control(window);
        });
    }

    #[cfg(target_os = "macos")]
    fn has_open_minis(&self) -> bool {
        !self.pool.active_pids().is_empty() || !self.image_windows.borrow().is_empty()
    }

    #[cfg(target_os = "macos")]
    fn host_window_number(&self) -> Option<i64> {
        self.with_host_ns_window(|window| window.windowNumber() as i64)
    }

    #[cfg(target_os = "macos")]
    fn with_host_ns_window<T>(&self, f: impl FnOnce(&objc2_app_kit::NSWindow) -> T) -> Option<T> {
        use objc2_app_kit::NSView;
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use slint::winit_030::WinitWindowAccessor;

        let main = self.upgrade_main()?;
        main.window()
            .with_winit_window(|window| {
                let handle = window.window_handle().ok()?;
                let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
                    return None;
                };
                let view = unsafe { &*appkit.ns_view.as_ptr().cast::<NSView>() };
                let ns_window = view.window()?;
                Some(f(&ns_window))
            })
            .flatten()
    }

    #[cfg(target_os = "macos")]
    fn schedule_raise_mini_windows(self: &Rc<Self>) {
        let app = Rc::downgrade(self);
        self.raise_minis_again.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(450),
            move || {
                let Some(app) = app.upgrade() else {
                    return;
                };
                if app.host_window_is_focused() {
                    app.raise_mini_windows_now();
                }
            },
        );
    }

    #[cfg(target_os = "macos")]
    fn host_app_is_active() -> bool {
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            return true;
        };
        objc2_app_kit::NSApplication::sharedApplication(mtm).isActive()
    }

    #[cfg(target_os = "macos")]
    fn host_window_is_focused(&self) -> bool {
        use slint::winit_030::WinitWindowAccessor;
        self.upgrade_main()
            .and_then(|main| main.window().with_winit_window(|window| window.has_focus()))
            .unwrap_or(false)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn close_image_window(&self, number: i64) -> bool {
        let mut windows = self.image_windows.borrow_mut();
        let Some(pos) = windows
            .iter()
            .position(|w| w.window.windowNumber() as i64 == number)
        else {
            return false;
        };
        let window = windows.remove(pos).window;
        drop(windows);
        window.close();
        self.drop_host_to_normal_if_no_minis();
        true
    }

    /// Check GitHub Releases for a newer build.
    /// `interactive`: show status + dialogs even when already up to date.
    pub fn check_for_updates(self: &Rc<Self>, interactive: bool) {
        let weak = self.main.borrow().clone();
        if interactive {
            if let Some(main) = weak.as_ref().and_then(|w| w.upgrade()) {
                main.set_status_text("Checking for updates…".into());
            }
        }
        std::thread::spawn(move || {
            let result = updater::check_for_update();
            let _ = slint::invoke_from_event_loop(move || {
                handle_update_check_result(weak, result, interactive);
            });
        });
    }

    pub fn open_files_dialog(self: &Rc<Self>) {
        let exts = media_extensions();
        let files = rfd::FileDialog::new()
            .add_filter("Media", &exts)
            .add_filter("Video", VIDEO_EXTENSIONS)
            .add_filter("Images", IMAGE_EXTENSIONS)
            .pick_files();
        if let Some(files) = files {
            for path in files {
                self.open_media(&path);
            }
        }
    }

    /// Open a video or image path. Images always use the zoomable viewer on macOS
    /// (mpv stills have no pan/zoom UX).
    pub fn open_media(self: &Rc<Self>, path: &Path) {
        if looks_like_image(path) {
            self.open_image(path);
        } else {
            self.spawn_player(Some(path));
        }
    }

    fn open_image(self: &Rc<Self>, path: &Path) {
        #[cfg(target_os = "macos")]
        {
            self.open_tiled_image(path);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let info = match pipster_image::probe(path) {
                Ok(info) => info,
                Err(err) => {
                    if let Some(main) = self.upgrade_main() {
                        main.set_status_text(format!("Image probe failed: {err}").into());
                    }
                    return;
                }
            };

            if pipster_image::needs_shrink(&info) {
                match pipster_image::ensure_fit_preview(path, pipster_image::PREVIEW_MAX_PIXEL_SIZE)
                {
                    Ok(preview) => {
                        self.spawn_player_ex(Some(&preview.path), Some(path), true, true);
                    }
                    Err(err) => {
                        if let Some(main) = self.upgrade_main() {
                            main.set_status_text(format!("Image preview failed: {err}").into());
                        }
                    }
                }
            } else {
                self.spawn_player_ex(Some(path), Some(path), true, false);
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn open_tiled_image(self: &Rc<Self>, path: &Path) {
        if let Some(main) = self.upgrade_main() {
            main.set_status_text("Preparing image tiles…".into());
        }
        crate::image_jobs::start_open(path.to_path_buf());
    }

    #[cfg(target_os = "macos")]
    pub fn drain_image_jobs(self: &Rc<Self>) {
        use crate::image_jobs::ImageJobEvent;
        for event in crate::image_jobs::take() {
            match event {
                ImageJobEvent::OverviewReady { source, root, meta } => {
                    match crate::image_viewer::open_tiled_window(source.clone(), root, meta) {
                        Ok(win) => {
                            self.prefs.borrow_mut().push_recent(source.clone());
                            prefs::save(&self.prefs.borrow());
                            menu::refresh_recent(self);
                            let name = source
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| source.display().to_string());
                            if let Some(main) = self.upgrade_main() {
                                main.set_status_text(
                                format!(
                                    "Opened: {name} — scroll zoom · drag pan · 0=fit · resize keeps ratio"
                                )
                                .into(),
                            );
                            }
                            self.image_windows.borrow_mut().push(win);
                        }
                        Err(err) => {
                            if let Some(main) = self.upgrade_main() {
                                main.set_status_text(format!("Image window failed: {err}").into());
                            }
                        }
                    }
                }
                ImageJobEvent::PyramidComplete { root, meta } => {
                    for w in self.image_windows.borrow().iter() {
                        if w.pyramid_root == root {
                            w.refresh_meta(meta.clone());
                        }
                    }
                    if let Some(main) = self.upgrade_main() {
                        main.set_status_text("Image tiles ready (full zoom).".into());
                    }
                }
                ImageJobEvent::Failed { message } => {
                    tracing::warn!(%message, "image job failed");
                    if let Some(main) = self.upgrade_main() {
                        main.set_status_text(message.into());
                    }
                }
            }
        }
    }

    pub fn spawn_player(self: &Rc<Self>, path: Option<&Path>) {
        self.spawn_player_ex(path, path, false, false);
    }

    /// `load_path` is what mpv opens; `recent_path` is stored in Recents (original).
    fn spawn_player_ex(
        self: &Rc<Self>,
        load_path: Option<&Path>,
        recent_path: Option<&Path>,
        still: bool,
        preview: bool,
    ) {
        let (id, decision) = match self.pool.acquire() {
            Ok(v) => v,
            Err(err) => {
                if let Some(main) = self.upgrade_main() {
                    main.set_status_text(format!("Failed to create player: {err}").into());
                }
                return;
            }
        };

        if matches!(decision, CapDecision::Reject) {
            let _ = self.pool.release(id);
            if let Some(main) = self.upgrade_main() {
                main.set_status_text("Could not open another player.".into());
            }
            return;
        }

        let mute = self.prefs.borrow().governor.mute_on_spawn;
        let loop_file = self.prefs.borrow().governor.loop_file_on_spawn;
        let _ = self.pool.with_core_mut(id, |c| {
            let _ = c.set_muted(mute);
        });

        if let Some(path) = load_path {
            let load_result = self.pool.with_core_mut(id, |c| {
                if still {
                    c.load_still(path)
                } else {
                    c.load_video(path, loop_file)
                }
            });
            match load_result {
                Some(Ok(())) => {
                    let recent = recent_path.unwrap_or(path);
                    self.prefs.borrow_mut().push_recent(recent.to_path_buf());
                    prefs::save(&self.prefs.borrow());
                    menu::refresh_recent(self);
                }
                Some(Err(err)) => {
                    if let Some(main) = self.upgrade_main() {
                        main.set_status_text(format!("Load failed: {err}").into());
                    }
                }
                None => {}
            }
        }

        self.players.borrow_mut().insert(id);

        if let Some(main) = self.upgrade_main() {
            let name = recent_path
                .or(load_path)
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "Idle player".into());
            let status = if preview {
                format!("Opened (preview): {name}")
            } else {
                format!("Opened: {name}")
            };
            main.set_status_text(status.into());
            self.sync_main_ui(&main);
        }

        if self.metrics {
            tracing::info!(
                %id,
                still,
                preview,
                open = self.pool.active_count(),
                playing = self.pool.playing_count(),
                "spawn_player"
            );
        }
    }

    fn start_ui_timer(self: &Rc<Self>) {
        use std::sync::Once;
        static START: Once = Once::new();
        let this = Rc::clone(self);
        START.call_once(move || {
            let timer = Box::leak(Box::new(slint::Timer::default()));
            timer.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_millis(500),
                move || {
                    for id in this.pool.reap_dead() {
                        this.players.borrow_mut().remove(&id);
                    }
                    #[cfg(target_os = "macos")]
                    {
                        this.drain_image_jobs();
                        this.image_windows.borrow_mut().retain(|w| w.is_visible());
                    }
                    this.refresh_main_counters();
                },
            );
        });
    }
}

fn handle_update_check_result(
    weak: Option<Weak<MainWindow>>,
    result: Result<CheckResult, String>,
    interactive: bool,
) {
    match result {
        Ok(CheckResult::UpToDate { current }) => {
            if interactive {
                if let Some(main) = weak.as_ref().and_then(|w| w.upgrade()) {
                    main.set_status_text(format!("Pipster {current} is up to date.").into());
                }
            }
        }
        Ok(CheckResult::Available(update)) => {
            if let Some(main) = weak.as_ref().and_then(|w| w.upgrade()) {
                main.set_status_text(format!("Update available: v{}", update.version).into());
            }
            let notes = update.notes.trim();
            let detail = if notes.is_empty() {
                format!(
                    "Pipster {} is available (you have {}).\n\nDownload and install now?",
                    update.version,
                    updater::current_version()
                )
            } else {
                let short: String = notes.chars().take(400).collect();
                format!(
                    "Pipster {} is available (you have {}).\n\n{}\n\nDownload and install now?",
                    update.version,
                    updater::current_version(),
                    short
                )
            };
            let yes = rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Info)
                .set_title("Update Available")
                .set_description(&detail)
                .set_buttons(rfd::MessageButtons::YesNo)
                .show();
            if yes == rfd::MessageDialogResult::Yes {
                install_update(weak, update);
            } else {
                updater::open_release_page(&update.tag);
            }
        }
        Err(err) => {
            tracing::warn!(%err, "update check failed");
            if interactive {
                if let Some(main) = weak.as_ref().and_then(|w| w.upgrade()) {
                    main.set_status_text(format!("Update check failed: {err}").into());
                }
            }
        }
    }
}

fn install_update(weak: Option<Weak<MainWindow>>, update: updater::AvailableUpdate) {
    if let Some(main) = weak.as_ref().and_then(|w| w.upgrade()) {
        main.set_status_text(format!("Downloading v{}…", update.version).into());
    }
    std::thread::spawn(move || {
        let outcome = updater::download_update(&update).and_then(|staged| {
            if updater::current_app_bundle().is_some() {
                updater::apply_and_relaunch(&staged)
            } else {
                let _ = std::process::Command::new("open")
                    .arg(staged.parent().unwrap_or(staged.as_path()))
                    .status();
                Err("Downloaded update — not running from Pipster.app; opened the folder.".into())
            }
        });
        let _ = slint::invoke_from_event_loop(move || match outcome {
            Ok(()) => {}
            Err(msg) => {
                if let Some(main) = weak.as_ref().and_then(|w| w.upgrade()) {
                    main.set_status_text(msg.into());
                }
            }
        });
    });
}

pub fn is_probably_video(path: &Path) -> bool {
    extension_is(path, VIDEO_EXTENSIONS)
}

pub fn is_probably_image(path: &Path) -> bool {
    extension_is(path, IMAGE_EXTENSIONS)
}

/// Prefer extension, then file-content sniff so PNG/JPEG with a missing or
/// wrong suffix still open in the image viewer instead of mpv.
pub fn looks_like_image(path: &Path) -> bool {
    if is_probably_image(path) {
        return true;
    }
    // Known video containers win even if ImageIO can read a poster frame.
    if is_probably_video(path) {
        return false;
    }
    pipster_image::looks_like_image(path)
}

pub fn is_probably_media(path: &Path) -> bool {
    is_probably_video(path) || looks_like_image(path)
}

pub fn apply_cli_paths(app: &Rc<AppController>, paths: &[PathBuf]) {
    for path in paths {
        if path.is_file() {
            app.open_media(path);
        }
    }
}
