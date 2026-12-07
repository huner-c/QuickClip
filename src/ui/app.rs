use crate::capture::engine::{CaptureEngine, EngineEvent, EngineMode};
use crate::config::{
    canonicalize_hotkey, default_settings_path, load_settings, save_settings, MonitorInfo,
    UserSettings, MAX_REPLAY_DURATION_SEC, MIN_REPLAY_DURATION_SEC, REPLAY_PRESET_DURATIONS,
};
use crate::system::hotkey::{GlobalHotkeyManager, HotkeyAction, HotkeyBindings};
use crate::system::monitors::{enumerate_monitors, resolve_monitor};
use crate::system::region_overlay::select_region_interactive;
use crate::system::startup::{is_run_at_startup_enabled, set_run_at_startup};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Frame, Key,
    Layout, Margin, RichText, Stroke, Vec2, ViewportCommand,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon as TrayIconImg, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GetWindowTextW, IsWindow, PostMessageW, SetForegroundWindow,
    ShowWindowAsync, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, SW_SHOWNOACTIVATE, WM_CLOSE,
};

static TRAY_ICON_PNG: &[u8] = include_bytes!("../../assets/quickclip.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditingHotkeySlot {
    Record,
    Replay,
    Screenshot,
}

#[derive(Clone)]
struct TrayMenuIds {
    show: MenuId,
    save_replay: MenuId,
    toggle_replay: MenuId,
    toggle_record: MenuId,
    screenshot: MenuId,
    quit: MenuId,
}

struct SharedAppState {
    settings: UserSettings,
    settings_path: PathBuf,
    monitors: Vec<MonitorInfo>,
    engine: CaptureEngine,
    hotkeys: Option<GlobalHotkeyManager>,
    startup_enabled: bool,
    status_message: String,
    encoder_badge: String,
    selecting_region: bool,
    quitting: bool,
    window_visible: bool,
    show_window_requested: bool,
    main_hwnd: usize,
    custom_duration_input: String,
    egui_ctx: Option<egui::Context>,
}

impl SharedAppState {
    fn selected_monitor(&self) -> Option<MonitorInfo> {
        resolve_monitor(&self.monitors, self.settings.monitor_index)
    }

    fn persist(&self) {
        if let Err(e) = save_settings(&self.settings, &self.settings_path) {
            log::warn!("Failed saving settings: {e}");
        }
    }

    fn request_repaint(&self) {
        if let Some(ref ctx) = self.egui_ctx {
            ctx.request_repaint();
        }
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_message = msg.into();
        self.request_repaint();
    }

    fn refresh_monitors(&mut self) {
        self.monitors = enumerate_monitors();
        if let Some(m) = resolve_monitor(&self.monitors, self.settings.monitor_index) {
            self.settings.monitor_index = m.index;
        }
        self.set_status(format!("{} ekran algılandı.", self.monitors.len()));
    }

    fn toggle_replay(&mut self, enabled: bool) {
        let mode = self.engine.snapshot_status().mode;
        if mode == EngineMode::Recording || self.selecting_region {
            self.set_status("Normal kayıt veya alan seçimi sürerken Anlık Tekrar değiştirilemez.");
            return;
        }
        self.settings.replay_enabled = enabled;
        self.persist();
        if enabled {
            if let Some(mon) = self.selected_monitor() {
                self.engine.start_replay(&self.settings, mon);
                self.set_status(format!(
                    "Anlık Tekrar açık (son {} sn RAM'de tutuluyor • Kaydet: {}).",
                    self.settings.replay_duration_sec, self.settings.replay_hotkey
                ));
            } else {
                self.settings.replay_enabled = false;
                self.set_status("Aktif ekran bulunamadığı için Anlık Tekrar başlatılamadı.");
            }
        } else {
            self.engine.stop_replay();
            self.encoder_badge.clear();
            self.set_status("Anlık Tekrar kapatıldı (0 MB arabellek).");
        }
        self.request_repaint();
    }

    fn set_replay_duration(&mut self, seconds: u32) {
        let clamped = seconds.clamp(MIN_REPLAY_DURATION_SEC, MAX_REPLAY_DURATION_SEC);
        self.settings.replay_duration_sec = clamped;
        self.custom_duration_input = clamped.to_string();
        self.engine.set_replay_duration_sec(clamped);
        self.persist();
        self.set_status(format!("Anlık Tekrar süresi: son {clamped} sn."));
    }

    fn save_replay_clip(&mut self) {
        let mode = self.engine.snapshot_status().mode;
        if mode != EngineMode::ReplayActive {
            self.set_status("Önce 'Anlık Tekrarı Aç' seçeneğini etkinleştirin.");
            return;
        }
        self.set_status(format!(
            "Son {} sn MP4 olarak kaydediliyor...",
            self.settings.replay_duration_sec
        ));
        self.engine.save_replay(&self.settings);
    }

    fn restart_replay_if_active(&mut self) {
        if self.settings.replay_enabled
            && self.engine.snapshot_status().mode == EngineMode::ReplayActive
        {
            if let Some(mon) = self.selected_monitor() {
                self.engine.start_replay(&self.settings, mon);
            }
        }
    }

    fn apply_hotkeys(&mut self, next: HotkeyBindings) -> Result<(), String> {
        let Some(ref mgr) = self.hotkeys else {
            self.settings.record_hotkey = next.record;
            self.settings.replay_hotkey = next.replay;
            self.settings.screenshot_hotkey = next.screenshot;
            self.persist();
            return Ok(());
        };
        let applied = mgr.apply_bindings(next)?;
        self.settings.record_hotkey = applied.record;
        self.settings.replay_hotkey = applied.replay;
        self.settings.screenshot_hotkey = applied.screenshot;
        self.persist();
        Ok(())
    }

    fn show_main_window(&mut self) -> usize {
        self.show_window_requested = true;
        self.window_visible = true;
        if let Some(ref ctx) = self.egui_ctx {
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            ctx.request_repaint();
        }
        self.main_hwnd
    }

    fn perform_shutdown(&mut self) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        self.engine.shutdown();
        self.hotkeys.take();
        if let Some(ref ctx) = self.egui_ctx {
            if !self.window_visible {
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            }
            ctx.send_viewport_cmd(ViewportCommand::Close);
            ctx.request_repaint();
        }
        if self.main_hwnd != 0 {
            unsafe {
                let hwnd = HWND(self.main_hwnd as *mut _);
                if IsWindow(hwnd).as_bool() {
                    let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
                    let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
        let _ = thread::Builder::new()
            .name("QuickClip-ExitWatchdog".into())
            .spawn(|| {
                thread::sleep(Duration::from_millis(2500));
                std::process::exit(0);
            });
    }
}

fn trigger_toggle_record(core: &Arc<Mutex<SharedAppState>>) {
    let (mode, region_mode, mon_opt, settings_snap, selecting) = {
        let mut st = core.lock().unwrap();
        let m = st.engine.snapshot_status().mode;
        if m == EngineMode::Recording {
            if let Some(mon) = st.selected_monitor() {
                st.set_status("Kayıt durduruluyor ve MP4 tamamlanıyor...");
                let cfg = st.settings.clone();
                st.engine.stop_recording(&cfg, mon);
            }
            return;
        }
        if st.selecting_region {
            return;
        }
        let mon = st.selected_monitor();
        let cfg = st.settings.clone();
        let rmode = st.settings.region_mode;
        if rmode {
            st.selecting_region = true;
            st.set_status("Kayıt için ekrandan dikdörtgen alan seçin...");
        }
        (m, rmode, mon, cfg, st.selecting_region)
    };

    let Some(monitor) = mon_opt else {
        let mut st = core.lock().unwrap();
        st.selecting_region = false;
        st.set_status("Kayıt başlatılamadı: ekran bulunamadı.");
        return;
    };

    if region_mode && selecting {
        let _ = mode;
        let core_clone = Arc::clone(core);
        let _ = thread::Builder::new()
            .name("QuickClip-RegRec".into())
            .spawn(move || {
                let picked = select_region_interactive(monitor.clone());
                let mut st = core_clone.lock().unwrap();
                st.selecting_region = false;
                if st.quitting {
                    return;
                }
                if let Some(region) = picked {
                    let cfg = st.settings.clone();
                    st.set_status(format!(
                        "Bölge ({}x{}) kaydediliyor...",
                        region.width, region.height
                    ));
                    st.engine.start_recording(&cfg, monitor, Some(region));
                } else {
                    st.set_status("Bölge seçimi iptal edildi.");
                }
            });
    } else {
        let mut st = core.lock().unwrap();
        st.set_status(format!(
            "Tam ekran kaydediliyor ({}) — durdurmak için {}.",
            monitor.width, settings_snap.record_hotkey
        ));
        st.engine.start_recording(&settings_snap, monitor, None);
    }
}

fn trigger_screenshot(core: &Arc<Mutex<SharedAppState>>) {
    let (region_mode, mon_opt, cfg, already_selecting) = {
        let mut st = core.lock().unwrap();
        if st.selecting_region {
            return;
        }
        let rmode = st.settings.region_mode;
        if rmode {
            st.selecting_region = true;
            st.set_status("Ekran görüntüsü için alan seçin (Esc: İptal)...");
        }
        (rmode, st.selected_monitor(), st.settings.clone(), false)
    };
    let _ = already_selecting;

    let Some(monitor) = mon_opt else {
        let mut st = core.lock().unwrap();
        st.selecting_region = false;
        st.set_status("Ekran bulunamadı.");
        return;
    };

    if region_mode {
        let core_clone = Arc::clone(core);
        let _ = thread::Builder::new()
            .name("QuickClip-RegShot".into())
            .spawn(move || {
                let picked = select_region_interactive(monitor.clone());
                let mut st = core_clone.lock().unwrap();
                st.selecting_region = false;
                if st.quitting {
                    return;
                }
                if let Some(region) = picked {
                    let cfg = st.settings.clone();
                    st.engine.take_screenshot(&cfg, monitor, Some(region));
                } else {
                    st.set_status("Ekran görüntüsü iptal edildi.");
                }
            });
    } else {
        let st = core.lock().unwrap();
        st.engine.take_screenshot(&cfg, monitor, None);
    }
}

pub fn run_gui(
    activate_flag: Arc<AtomicBool>,
    wake_cb_slot: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
) -> Result<(), String> {
    let settings_path = default_settings_path();
    let settings = load_settings(&settings_path);
    let monitors = enumerate_monitors();
    let startup_enabled = is_run_at_startup_enabled();

    let (ev_tx, ev_rx) = mpsc::channel::<EngineEvent>();
    let mut engine = CaptureEngine::new(&settings, ev_tx);

    let custom_duration_input = settings.replay_duration_sec.to_string();
    let mut initial_status = if settings.replay_enabled {
        format!(
            "Anlık Tekrar aktif (son {} sn • Kaydet: {})",
            settings.replay_duration_sec, settings.replay_hotkey
        )
    } else {
        format!(
            "Hazır (0 MB Replay RAM) — Kayıt: {} • Tekrar: {} • PNG: {}",
            settings.record_hotkey, settings.replay_hotkey, settings.screenshot_hotkey
        )
    };

    if settings.replay_enabled {
        if let Some(mon) = resolve_monitor(&monitors, settings.monitor_index) {
            engine.start_replay(&settings, mon);
        }
    }

    let core = Arc::new(Mutex::new(SharedAppState {
        settings: settings.clone(),
        settings_path,
        monitors,
        engine,
        hotkeys: None,
        startup_enabled,
        status_message: initial_status.clone(),
        encoder_badge: String::new(),
        selecting_region: false,
        quitting: false,
        window_visible: true,
        show_window_requested: false,
        main_hwnd: 0,
        custom_duration_input,
        egui_ctx: None,
    }));

    // Register global hotkeys
    let (hk_tx, hk_rx) = mpsc::channel::<HotkeyAction>();
    match GlobalHotkeyManager::start(move |act| {
        let _ = hk_tx.send(act);
    }) {
        Ok((mgr, _, _)) => {
            let init_bindings = HotkeyBindings {
                record: settings.record_hotkey.clone(),
                replay: settings.replay_hotkey.clone(),
                screenshot: settings.screenshot_hotkey.clone(),
            };
            if let Err(err) = mgr.apply_bindings(init_bindings) {
                initial_status = format!("Kısayol uyarısı: {err}");
            }
            if let Ok(mut st) = core.lock() {
                st.hotkeys = Some(mgr);
                st.status_message = initial_status;
            }
        }
        Err(e) => {
            if let Ok(mut st) = core.lock() {
                st.status_message = format!("Kısayol yöneticisi başlatılamadı: {e}");
            }
        }
    }

    // Build System Tray
    let (tray_icon, tray_ids) = create_tray_icon();

    // Wire single-instance wake callback
    let core_for_wake = Arc::clone(&core);
    if let Ok(mut slot) = wake_cb_slot.lock() {
        *slot = Some(Arc::new(move || {
            if let Ok(st) = core_for_wake.lock() {
                st.request_repaint();
            }
        }));
    }

    // Spawn lightweight coordinator loop so hotkeys, tray menu clicks, and single-instance
    // activation work even when the main window is minimized to the System Tray.
    let core_coord = Arc::clone(&core);
    let act_flag_coord = Arc::clone(&activate_flag);
    let coord_stop = Arc::new(AtomicBool::new(false));
    let coord_stop_clone = Arc::clone(&coord_stop);

    let coord_join = thread::Builder::new()
        .name("QuickClip-Coordinator".into())
        .spawn(move || {
            let menu_rx = MenuEvent::receiver();
            let tray_rx = TrayIconEvent::receiver();

            while !coord_stop_clone.load(Ordering::Relaxed) {
                // 1. Single-instance restore
                if act_flag_coord.swap(false, Ordering::SeqCst) {
                    let hwnd = core_coord
                        .lock()
                        .map(|mut st| st.show_main_window())
                        .unwrap_or(0);
                    win32_restore_and_focus(hwnd);
                }

                // 2. Engine events
                while let Ok(ev) = ev_rx.try_recv() {
                    if let Ok(mut st) = core_coord.lock() {
                        match ev {
                            EngineEvent::Status(s) => st.set_status(s),
                            EngineEvent::Error(e) => st.set_status(format!("Hata: {e}")),
                            EngineEvent::EncoderActive {
                                name,
                                is_hardware,
                                has_audio,
                            } => {
                                let hw_tag = if is_hardware { "GPU" } else { "Yazılım" };
                                let aud_tag = if has_audio { "Sesli" } else { "Sessiz" };
                                st.encoder_badge = format!("{name} ({hw_tag} • {aud_tag})");
                                st.request_repaint();
                            }
                            EngineEvent::ReplaySaved {
                                path,
                                duration_sec,
                                size_bytes,
                            } => {
                                let mb = size_bytes as f64 / (1024.0 * 1024.0);
                                let fname = path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("replay.mp4");
                                st.set_status(format!(
                                    "Tekrar kaydedildi: {fname} ({duration_sec:.1} sn • {mb:.1} MB)"
                                ));
                            }
                            EngineEvent::RecordingSaved {
                                path,
                                duration_sec,
                                size_bytes,
                            } => {
                                let mb = size_bytes as f64 / (1024.0 * 1024.0);
                                let fname = path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("clip.mp4");
                                st.set_status(format!(
                                    "Kayıt kaydedildi: {fname} ({duration_sec:.1} sn • {mb:.1} MB)"
                                ));
                            }
                            EngineEvent::ScreenshotSaved { path, width, height } => {
                                let fname = path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("shot.png");
                                st.set_status(format!(
                                    "Ekran görüntüsü: {fname} ({width}x{height})"
                                ));
                            }
                        }
                    }
                }

                // 3. Global hotkeys
                while let Ok(action) = hk_rx.try_recv() {
                    match action {
                        HotkeyAction::ToggleRecord => trigger_toggle_record(&core_coord),
                        HotkeyAction::SaveReplay => {
                            if let Ok(mut st) = core_coord.lock() {
                                let cfg = st.settings.clone();
                                st.save_replay_clip();
                                let _ = cfg;
                            }
                        }
                        HotkeyAction::Screenshot => trigger_screenshot(&core_coord),
                    }
                }

                // 4. Tray icon click -> show window
                while let Ok(ev) = tray_rx.try_recv() {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        ..
                    }
                    | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } = ev
                    {
                        let hwnd = core_coord
                            .lock()
                            .map(|mut st| st.show_main_window())
                            .unwrap_or(0);
                        win32_restore_and_focus(hwnd);
                    }
                }

                // 5. Tray menu actions
                if let Some(ref ids) = tray_ids {
                    while let Ok(ev) = menu_rx.try_recv() {
                        if ev.id == ids.show {
                            let hwnd = core_coord
                                .lock()
                                .map(|mut st| st.show_main_window())
                                .unwrap_or(0);
                            win32_restore_and_focus(hwnd);
                        } else if ev.id == ids.save_replay {
                            if let Ok(mut st) = core_coord.lock() {
                                st.save_replay_clip();
                            }
                        } else if ev.id == ids.toggle_replay {
                            if let Ok(mut st) = core_coord.lock() {
                                let next = !st.settings.replay_enabled;
                                st.toggle_replay(next);
                            }
                        } else if ev.id == ids.toggle_record {
                            trigger_toggle_record(&core_coord);
                        } else if ev.id == ids.screenshot {
                            trigger_screenshot(&core_coord);
                        } else if ev.id == ids.quit {
                            if let Ok(mut st) = core_coord.lock() {
                                st.perform_shutdown();
                            }
                            coord_stop_clone.store(true, Ordering::SeqCst);
                        }
                    }
                }

                thread::sleep(Duration::from_millis(35));
            }
        })
        .map_err(|e| format!("Koordinatör iş parçacığı başlatılamadı: {e}"))?;

    // Build window icon for eframe viewport
    let viewport_icon = load_eframe_icon();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("QuickClip — Zero-Copy Ekran Kayıt & Anlık Tekrar")
        .with_inner_size([475.0, 612.0])
        .with_min_inner_size([450.0, 565.0])
        .with_resizable(true);
    if let Some(ic) = viewport_icon {
        viewport = viewport.with_icon(Arc::new(ic));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let core_ui = Arc::clone(&core);
    let has_tray = tray_icon.is_some();

    let run_res = eframe::run_native(
        "QuickClip",
        options,
        Box::new(move |cc| {
            configure_fonts_and_style(&cc.egui_ctx);
            if let Ok(mut st) = core_ui.lock() {
                st.egui_ctx = Some(cc.egui_ctx.clone());
                st.main_hwnd = find_current_thread_main_hwnd();
            }
            Ok(Box::new(QuickClipEguiApp {
                core: core_ui,
                has_tray,
                editing_hotkey: None,
            }))
        }),
    );

    coord_stop.store(true, Ordering::SeqCst);
    let _ = coord_join.join();
    if let Ok(mut st) = core.lock() {
        st.perform_shutdown();
    }
    drop(tray_icon);

    run_res.map_err(|e| format!("Uygulama arayüzü hatası: {e}"))
}

struct QuickClipEguiApp {
    core: Arc<Mutex<SharedAppState>>,
    has_tray: bool,
    editing_hotkey: Option<EditingHotkeySlot>,
}

impl eframe::App for QuickClipEguiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Ok(mut st) = self.core.lock() {
            if st.main_hwnd == 0 {
                st.main_hwnd = find_current_thread_main_hwnd();
            }
        }

        // Minimize to System Tray on Close button unless Quitting
        if ctx.input(|i| i.viewport().close_requested()) {
            let quitting = self.core.lock().map(|s| s.quitting).unwrap_or(true);
            if !quitting && self.has_tray {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                if let Ok(mut st) = self.core.lock() {
                    st.window_visible = false;
                }
            }
        }

        // Handle interactive hotkey key capture if active
        if let Some(slot) = self.editing_hotkey {
            self.poll_hotkey_capture(ctx, slot);
        }

        // Snapshot lightweight UI data without holding lock during entire paint
        let (
            settings,
            monitors,
            eng_status,
            startup_enabled,
            status_message,
            encoder_badge,
            selecting_region,
            custom_dur_input,
        ) = {
            let st = self.core.lock().unwrap();
            (
                st.settings.clone(),
                st.monitors.clone(),
                st.engine.snapshot_status(),
                st.startup_enabled,
                st.status_message.clone(),
                st.encoder_badge.clone(),
                st.selecting_region,
                st.custom_duration_input.clone(),
            )
        };

        // Keep live timer / RAM meter updating smoothly while Recording or ReplayActive
        if eng_status.mode != EngineMode::Idle {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        let is_recording = eng_status.mode == EngineMode::Recording;
        let is_replay = eng_status.mode == EngineMode::ReplayActive;
        let can_edit_pipeline = !is_recording && !selecting_region;

        let panel_frame = Frame::NONE
            .fill(Color32::from_rgb(18, 20, 26))
            .inner_margin(Margin::same(14));

        egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 9.0);

                // --- 1. Header Card ---
                card_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (badge_txt, badge_bg, badge_fg) = match eng_status.mode {
                            EngineMode::Idle => (
                                "BOŞTA",
                                Color32::from_rgb(51, 65, 85),
                                Color32::from_rgb(203, 213, 225),
                            ),
                            EngineMode::ReplayActive => (
                                "ANLIK TEKRAR AKTİF",
                                Color32::from_rgb(6, 95, 70),
                                Color32::from_rgb(209, 250, 229),
                            ),
                            EngineMode::Recording => (
                                "KAYITTA",
                                Color32::from_rgb(153, 27, 27),
                                Color32::from_rgb(254, 226, 226),
                            ),
                        };

                        Frame::NONE
                            .fill(badge_bg)
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::symmetric(10, 4))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(badge_txt)
                                        .color(badge_fg)
                                        .strong()
                                        .size(11.5),
                                );
                            });

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if is_recording {
                                ui.label(
                                    RichText::new(format_mmss(eng_status.recording_elapsed_sec))
                                        .monospace()
                                        .strong()
                                        .size(19.0)
                                        .color(Color32::from_rgb(248, 250, 252)),
                                );
                            } else if is_replay {
                                let mb = eng_status.replay_stats.total_bytes as f64
                                    / (1024.0 * 1024.0);
                                ui.label(
                                    RichText::new(format!(
                                        "{mb:.1} MB • {:.0}/{} sn",
                                        eng_status.replay_stats.span_sec,
                                        settings.replay_duration_sec
                                    ))
                                    .monospace()
                                    .strong()
                                    .size(13.0)
                                    .color(Color32::from_rgb(110, 231, 183)),
                                );
                            } else {
                                ui.label(
                                    RichText::new("0.0 MB RAM")
                                        .monospace()
                                        .size(12.5)
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                            }
                        });
                    });

                    if !encoder_badge.is_empty() {
                        ui.label(
                            RichText::new(format!("Motor: {encoder_badge}"))
                                .size(11.5)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    }
                });

                // --- 2. Replay Buffer Card ---
                card_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let mut rep_on = settings.replay_enabled;
                        ui.add_enabled_ui(can_edit_pipeline, |ui| {
                            if ui
                                .checkbox(
                                    &mut rep_on,
                                    RichText::new("Anlık Tekrarı Aç (Son Dakikaları Yakala)")
                                        .strong()
                                        .size(13.5),
                                )
                                .changed()
                            {
                                if let Ok(mut st) = self.core.lock() {
                                    st.toggle_replay(rep_on);
                                }
                            }
                        });
                    });

                    if !settings.replay_enabled {
                        ui.label(
                            RichText::new(
                                "Kapalı: Arka planda GPU/RAM kullanılmaz (sadece kayıt ve ekran görüntüsü modu).",
                            )
                            .size(11.5)
                            .color(Color32::from_rgb(148, 163, 184)),
                        );
                    }

                    // Duration selector row (presets + custom seconds)
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Süre:")
                                .size(12.0)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                        for &sec in REPLAY_PRESET_DURATIONS {
                            let selected = settings.replay_duration_sec == sec;
                            let btn = egui::Button::new(format!("{sec} sn"))
                                .selected(selected)
                                .corner_radius(CornerRadius::same(5));
                            if ui.add(btn).clicked() {
                                if let Ok(mut st) = self.core.lock() {
                                    st.set_replay_duration(sec);
                                }
                            }
                        }

                        let mut dur_buf = custom_dur_input;
                        let edit = egui::TextEdit::singleline(&mut dur_buf)
                            .desired_width(40.0)
                            .hint_text("sn");
                        let resp = ui.add(edit);
                        if resp.changed() {
                            if let Ok(mut st) = self.core.lock() {
                                st.custom_duration_input = dur_buf.clone();
                            }
                        }
                        let enter_pressed =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if ui.small_button("Ayarla").clicked() || enter_pressed {
                            if let Ok(val) = dur_buf.trim().parse::<u32>() {
                                if let Ok(mut st) = self.core.lock() {
                                    st.set_replay_duration(val);
                                }
                            }
                        }
                    });

                    // Save Replay button + hotkey
                    ui.horizontal(|ui| {
                        let save_btn = egui::Button::new(
                            RichText::new(format!("Son {} sn Kaydet", settings.replay_duration_sec))
                                .strong()
                                .size(13.0)
                                .color(Color32::WHITE),
                        )
                        .fill(if is_replay {
                            Color32::from_rgb(15, 118, 110)
                        } else {
                            Color32::from_rgb(35, 45, 56)
                        })
                        .min_size(Vec2::new(220.0, 34.0))
                        .corner_radius(CornerRadius::same(6));

                        if ui.add_enabled(is_replay, save_btn).clicked() {
                            if let Ok(mut st) = self.core.lock() {
                                st.save_replay_clip();
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            self.hotkey_badge_ui(
                                ui,
                                EditingHotkeySlot::Replay,
                                &settings.replay_hotkey,
                            );
                        });
                    });
                });

                // --- 3. Manual Record & Screenshot Actions ---
                card_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let rec_label = if is_recording {
                            "Kaydı Durdur"
                        } else if settings.region_mode {
                            "Alan Seç & Kaydet (Video)"
                        } else {
                            "Kaydı Başlat"
                        };
                        let rec_fill = if is_recording {
                            Color32::from_rgb(220, 38, 38)
                        } else {
                            Color32::from_rgb(37, 99, 235)
                        };
                        let rec_btn = egui::Button::new(
                            RichText::new(rec_label)
                                .strong()
                                .size(13.5)
                                .color(Color32::WHITE),
                        )
                        .fill(rec_fill)
                        .min_size(Vec2::new(220.0, 36.0))
                        .corner_radius(CornerRadius::same(6));

                        if ui.add_enabled(!selecting_region, rec_btn).clicked() {
                            trigger_toggle_record(&self.core);
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            self.hotkey_badge_ui(
                                ui,
                                EditingHotkeySlot::Record,
                                &settings.record_hotkey,
                            );
                        });
                    });

                    ui.horizontal(|ui| {
                        let shot_label = if settings.region_mode {
                            "Alan Seç & Ekran Görüntüsü (PNG)"
                        } else {
                            "Ekran Görüntüsü Al (PNG)"
                        };
                        let shot_btn = egui::Button::new(
                            RichText::new(shot_label).strong().size(12.5),
                        )
                        .fill(Color32::from_rgb(37, 43, 56))
                        .min_size(Vec2::new(220.0, 31.0))
                        .corner_radius(CornerRadius::same(6));

                        if ui.add_enabled(!selecting_region, shot_btn).clicked() {
                            trigger_screenshot(&self.core);
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            self.hotkey_badge_ui(
                                ui,
                                EditingHotkeySlot::Screenshot,
                                &settings.screenshot_hotkey,
                            );
                        });
                    });
                });

                // --- 4. Capture Settings Card ---
                card_frame().show(ui, |ui| {
                    // Monitor row
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Ekran:")
                                .size(12.0)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                        let cur_label = resolve_monitor(&monitors, settings.monitor_index)
                            .map(|m| m.label())
                            .unwrap_or_else(|| "Ekran 1".into());

                        ui.add_enabled_ui(can_edit_pipeline, |ui| {
                            egui::ComboBox::from_id_salt("monitor_combo")
                                .selected_text(cur_label)
                                .width(315.0)
                                .show_ui(ui, |ui| {
                                    for mon in &monitors {
                                        if ui
                                            .selectable_label(
                                                mon.index == settings.monitor_index,
                                                mon.label(),
                                            )
                                            .clicked()
                                        {
                                            if let Ok(mut st) = self.core.lock() {
                                                st.settings.monitor_index = mon.index;
                                                st.persist();
                                                st.restart_replay_if_active();
                                                st.set_status(format!(
                                                    "Hedef ekran: {}",
                                                    mon.label()
                                                ));
                                            }
                                        }
                                    }
                                });

                            if ui.button("↻").on_hover_text("Ekranları yenile").clicked() {
                                if let Ok(mut st) = self.core.lock() {
                                    st.refresh_monitors();
                                }
                            }
                        });
                    });

                    // Capture mode row
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Mod:")
                                .size(12.0)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                        ui.add_enabled_ui(can_edit_pipeline, |ui| {
                            if ui
                                .selectable_label(!settings.region_mode, "Tam Ekran")
                                .clicked()
                            {
                                if let Ok(mut st) = self.core.lock() {
                                    st.settings.region_mode = false;
                                    st.persist();
                                    st.set_status("Mod: Tam Ekran");
                                }
                            }
                            if ui
                                .selectable_label(settings.region_mode, "Bölge Seç")
                                .clicked()
                            {
                                if let Ok(mut st) = self.core.lock() {
                                    st.settings.region_mode = true;
                                    st.persist();
                                    st.set_status(
                                        "Mod: Bölge Seç (kayıt/ekran görüntüsü başlatınca alan seçersiniz)",
                                    );
                                }
                            }
                        });
                    });

                    // FPS & Bitrate row
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Kalite:")
                                .size(12.0)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                        ui.add_enabled_ui(can_edit_pipeline, |ui| {
                            for fps_opt in [60u32, 30u32] {
                                if ui
                                    .selectable_label(settings.fps == fps_opt, format!("{fps_opt} FPS"))
                                    .clicked()
                                {
                                    if let Ok(mut st) = self.core.lock() {
                                        st.settings.fps = fps_opt;
                                        st.persist();
                                        st.restart_replay_if_active();
                                    }
                                }
                            }
                            ui.separator();
                            for br in [8u32, 12u32, 20u32] {
                                if ui
                                    .selectable_label(settings.bitrate_mbps == br, format!("{br} Mbps"))
                                    .clicked()
                                {
                                    if let Ok(mut st) = self.core.lock() {
                                        st.settings.bitrate_mbps = br;
                                        st.persist();
                                        st.restart_replay_if_active();
                                    }
                                }
                            }
                        });
                    });

                    // Audio & Cursor checkboxes
                    ui.horizontal(|ui| {
                        let mut aud = settings.capture_audio;
                        ui.add_enabled_ui(can_edit_pipeline, |ui| {
                            if ui
                                .checkbox(&mut aud, "Sistem Sesini Kaydet (WASAPI)")
                                .changed()
                            {
                                if let Ok(mut st) = self.core.lock() {
                                    st.settings.capture_audio = aud;
                                    st.persist();
                                    st.restart_replay_if_active();
                                    st.set_status(if aud {
                                        "Sistem sesi kaydı açıldı."
                                    } else {
                                        "Sistem sesi kaydı kapatıldı."
                                    });
                                }
                            }
                        });

                        let mut cur = settings.capture_cursor;
                        if ui.checkbox(&mut cur, "İmleci Kaydet").changed() {
                            if let Ok(mut st) = self.core.lock() {
                                st.settings.capture_cursor = cur;
                                st.engine.set_capture_cursor(cur);
                                st.persist();
                                st.set_status(if cur {
                                    "Fare imleci kaydı açıldı."
                                } else {
                                    "Fare imleci kaydı kapatıldı."
                                });
                            }
                        }
                    });

                    // Windows startup checkbox
                    ui.horizontal(|ui| {
                        let mut start_win = startup_enabled;
                        if ui.checkbox(&mut start_win, "Windows ile Başlat").changed() {
                            if let Ok(mut st) = self.core.lock() {
                                match set_run_at_startup(start_win) {
                                    Ok(()) => {
                                        st.startup_enabled = start_win;
                                        st.set_status(if start_win {
                                            "Windows ile otomatik başlatma açıldı."
                                        } else {
                                            "Windows ile otomatik başlatma kapatıldı."
                                        });
                                    }
                                    Err(e) => st.set_status(e),
                                }
                            }
                        }
                    });

                    // Output directory row
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Klasör:")
                                .size(12.0)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                        ui.label(
                            RichText::new(&settings.output_dir)
                                .size(11.5)
                                .color(Color32::from_rgb(203, 213, 225)),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("Aç").clicked() {
                                let p = settings.output_path();
                                let _ = std::fs::create_dir_all(&p);
                                open_folder_in_explorer(&p);
                            }
                            if ui.small_button("Seç").clicked() {
                                if let Some(chosen) = rfd::FileDialog::new()
                                    .set_directory(settings.output_path())
                                    .pick_folder()
                                {
                                    if let Ok(mut st) = self.core.lock() {
                                        let dir_str = chosen.to_string_lossy().into_owned();
                                        st.settings.output_dir = dir_str.clone();
                                        st.persist();
                                        st.set_status(format!("Kayıt klasörü: {dir_str}"));
                                    }
                                }
                            }
                        });
                    });
                });

                // --- 5. Footer ---
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&status_message)
                                .size(11.5)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Çıkış").clicked() {
                                if let Ok(mut st) = self.core.lock() {
                                    st.perform_shutdown();
                                }
                            }
                            if self.has_tray && ui.button("Tepsiye Küçült").clicked() {
                                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                                if let Ok(mut st) = self.core.lock() {
                                    st.window_visible = false;
                                }
                            }
                        });
                    });
                });
            });
    }
}

impl QuickClipEguiApp {
    fn hotkey_badge_ui(&mut self, ui: &mut egui::Ui, slot: EditingHotkeySlot, current: &str) {
        let is_editing = self.editing_hotkey == Some(slot);
        let btn_lbl = if is_editing { "Tuşa basın..." } else { "Değiştir" };
        let edit_btn = egui::Button::new(RichText::new(btn_lbl).size(11.0))
            .selected(is_editing)
            .corner_radius(CornerRadius::same(4));
        if ui.add(edit_btn).clicked() {
            if is_editing {
                self.editing_hotkey = None;
            } else {
                self.editing_hotkey = Some(slot);
                if let Ok(mut st) = self.core.lock() {
                    st.set_status("Yeni kısayol tuşuna basın (Esc: İptal)...");
                }
            }
        }

        Frame::NONE
            .fill(Color32::from_rgb(37, 43, 56))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(58, 68, 89)))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(8, 3))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(current)
                        .monospace()
                        .strong()
                        .size(11.5)
                        .color(Color32::from_rgb(226, 232, 240)),
                );
            });
    }

    fn poll_hotkey_capture(&mut self, ctx: &egui::Context, slot: EditingHotkeySlot) {
        let mut pressed_hotkey: Option<String> = None;
        let mut cancelled = false;

        ctx.input(|i| {
            if i.key_pressed(Key::Escape) {
                cancelled = true;
                return;
            }
            for ev in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = ev
                {
                    if let Some(key_name) = egui_key_to_name(*key) {
                        let mut parts: Vec<String> = Vec::new();
                        if modifiers.ctrl {
                            parts.push("Ctrl".into());
                        }
                        if modifiers.alt {
                            parts.push("Alt".into());
                        }
                        if modifiers.shift {
                            parts.push("Shift".into());
                        }
                        parts.push(key_name.to_string());
                        let candidate = parts.join("+");
                        if let Ok(canon) = canonicalize_hotkey(&candidate) {
                            pressed_hotkey = Some(canon);
                            break;
                        }
                    }
                }
            }
        });

        if cancelled {
            self.editing_hotkey = None;
            if let Ok(mut st) = self.core.lock() {
                st.set_status("Kısayol değişikliği iptal edildi.");
            }
            return;
        }

        if let Some(new_hk) = pressed_hotkey {
            self.editing_hotkey = None;
            if let Ok(mut st) = self.core.lock() {
                let mut next = HotkeyBindings {
                    record: st.settings.record_hotkey.clone(),
                    replay: st.settings.replay_hotkey.clone(),
                    screenshot: st.settings.screenshot_hotkey.clone(),
                };
                match slot {
                    EditingHotkeySlot::Record => next.record = new_hk.clone(),
                    EditingHotkeySlot::Replay => next.replay = new_hk.clone(),
                    EditingHotkeySlot::Screenshot => next.screenshot = new_hk.clone(),
                }
                match st.apply_hotkeys(next) {
                    Ok(()) => st.set_status(format!("Kısayol güncellendi: {new_hk}")),
                    Err(e) => st.set_status(e),
                }
            }
        }
    }
}

fn card_frame() -> Frame {
    Frame::NONE
        .fill(Color32::from_rgb(25, 29, 38))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(40, 47, 62)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 10))
}

fn format_mmss(seconds: f64) -> String {
    let total_tenths = (seconds.max(0.0) * 10.0) as u64;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}.{tenths}")
}

fn egui_key_to_name(key: Key) -> Option<&'static str> {
    match key {
        Key::F1 => Some("F1"),
        Key::F2 => Some("F2"),
        Key::F3 => Some("F3"),
        Key::F4 => Some("F4"),
        Key::F5 => Some("F5"),
        Key::F6 => Some("F6"),
        Key::F7 => Some("F7"),
        Key::F8 => Some("F8"),
        Key::F9 => Some("F9"),
        Key::F10 => Some("F10"),
        Key::F11 => Some("F11"),
        Key::F12 => Some("F12"),
        Key::F13 => Some("F13"),
        Key::F14 => Some("F14"),
        Key::F15 => Some("F15"),
        Key::F16 => Some("F16"),
        Key::F17 => Some("F17"),
        Key::F18 => Some("F18"),
        Key::F19 => Some("F19"),
        Key::F20 => Some("F20"),
        Key::A => Some("A"),
        Key::B => Some("B"),
        Key::C => Some("C"),
        Key::D => Some("D"),
        Key::E => Some("E"),
        Key::F => Some("F"),
        Key::G => Some("G"),
        Key::H => Some("H"),
        Key::I => Some("I"),
        Key::J => Some("J"),
        Key::K => Some("K"),
        Key::L => Some("L"),
        Key::M => Some("M"),
        Key::N => Some("N"),
        Key::O => Some("O"),
        Key::P => Some("P"),
        Key::Q => Some("Q"),
        Key::R => Some("R"),
        Key::S => Some("S"),
        Key::T => Some("T"),
        Key::U => Some("U"),
        Key::V => Some("V"),
        Key::W => Some("W"),
        Key::X => Some("X"),
        Key::Y => Some("Y"),
        Key::Z => Some("Z"),
        Key::Num0 => Some("0"),
        Key::Num1 => Some("1"),
        Key::Num2 => Some("2"),
        Key::Num3 => Some("3"),
        Key::Num4 => Some("4"),
        Key::Num5 => Some("5"),
        Key::Num6 => Some("6"),
        Key::Num7 => Some("7"),
        Key::Num8 => Some("8"),
        Key::Num9 => Some("9"),
        Key::Space => Some("Space"),
        Key::Insert => Some("Insert"),
        Key::Delete => Some("Delete"),
        Key::Home => Some("Home"),
        Key::End => Some("End"),
        Key::PageUp => Some("PageUp"),
        Key::PageDown => Some("PageDown"),
        Key::ArrowUp => Some("Up"),
        Key::ArrowDown => Some("Down"),
        Key::ArrowLeft => Some("Left"),
        Key::ArrowRight => Some("Right"),
        Key::Enter => Some("Enter"),
        _ => None,
    }
}

fn configure_fonts_and_style(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
        fonts
            .font_data
            .insert("segoe_ui".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe_ui".into());
    }
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\consola.ttf") {
        fonts
            .font_data
            .insert("consolas".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "consolas".into());
    }
    ctx.set_fonts(fonts);

    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = Color32::from_rgb(18, 20, 26);
    visuals.panel_fill = Color32::from_rgb(18, 20, 26);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(35, 41, 54);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(47, 56, 74);
    visuals.selection.bg_fill = Color32::from_rgb(37, 99, 235);
    ctx.set_visuals(visuals);
}

fn decode_embedded_png() -> Option<(Vec<u8>, u32, u32)> {
    let decoder = png::Decoder::new(std::io::Cursor::new(TRAY_ICON_PNG));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => bytes
            .chunks_exact(3)
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        _ => return None,
    };
    Some((rgba, info.width, info.height))
}

fn load_eframe_icon() -> Option<egui::IconData> {
    let (rgba, width, height) = decode_embedded_png()?;
    Some(egui::IconData {
        rgba,
        width,
        height,
    })
}

fn create_tray_icon() -> (Option<TrayIcon>, Option<TrayMenuIds>) {
    let Some((rgba, width, height)) = decode_embedded_png() else {
        return (None, None);
    };
    let Ok(icon) = TrayIconImg::from_rgba(rgba, width, height) else {
        return (None, None);
    };

    let menu = Menu::new();
    let show_item = MenuItem::new("Pencereyi Göster", true, None);
    let save_rep_item = MenuItem::new("Son Anları Kaydet (Replay)", true, None);
    let toggle_rep_item = MenuItem::new("Anlık Tekrarı Aç / Kapat", true, None);
    let toggle_rec_item = MenuItem::new("Kaydı Başlat / Durdur", true, None);
    let shot_item = MenuItem::new("Ekran Görüntüsü (PNG)", true, None);
    let quit_item = MenuItem::new("Çıkış", true, None);

    let ids = TrayMenuIds {
        show: show_item.id().clone(),
        save_replay: save_rep_item.id().clone(),
        toggle_replay: toggle_rep_item.id().clone(),
        toggle_record: toggle_rec_item.id().clone(),
        screenshot: shot_item.id().clone(),
        quit: quit_item.id().clone(),
    };

    let _ = menu.append(&show_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&save_rep_item);
    let _ = menu.append(&toggle_rep_item);
    let _ = menu.append(&toggle_rec_item);
    let _ = menu.append(&shot_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit_item);

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("QuickClip — Zero-Copy GPU Recorder")
        .with_icon(icon)
        .build()
        .ok();

    (tray, Some(ids))
}

fn win32_restore_and_focus(hwnd_raw: usize) {
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        if IsWindow(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_SHOW);
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

unsafe extern "system" fn enum_thread_hwnd_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut buf = [0u16; 256];
    let len = GetWindowTextW(hwnd, &mut buf);
    if len > 0 {
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        if title.starts_with("QuickClip") {
            let out_ptr = lparam.0 as *mut usize;
            if !out_ptr.is_null() {
                *out_ptr = hwnd.0 as usize;
            }
            return BOOL(0);
        }
    }
    BOOL(1)
}

fn find_current_thread_main_hwnd() -> usize {
    let mut found: usize = 0;
    unsafe {
        let _ = EnumThreadWindows(
            GetCurrentThreadId(),
            Some(enum_thread_hwnd_cb),
            LPARAM(&mut found as *mut usize as isize),
        );
    }
    found
}

fn open_folder_in_explorer(path: &std::path::Path) {
    unsafe {
        let op = HSTRING::from("open");
        let file = HSTRING::from(path.to_string_lossy().as_ref());
        let _ = ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}
