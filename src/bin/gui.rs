#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use phone_mic::{
    is_virtual_device_name, list_output_devices, platform, Config, ControlHandle, Event, PhoneMic,
    Stats,
};
use qrcode::{Color as QrColor, EcLevel, QrCode};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Mode {
    WifiHttps,
    Usb,
    Http,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct GuiPrefs {
    device: Option<String>,
    mode: Mode,
    port: u16,
    gain: f32,
    buffer_ms: u32,
    idle_auto_stop: bool,
    idle_timeout_secs: u64,
    auto_start_server: bool,
    minimize_to_tray: bool,
    start_minimized: bool,
}

impl Default for GuiPrefs {
    fn default() -> Self {
        let cfg = Config::default();
        Self {
            device: cfg.device,
            mode: Mode::WifiHttps,
            port: cfg.port,
            gain: cfg.gain,
            buffer_ms: cfg.buffer_ms,
            idle_auto_stop: cfg.idle_timeout_secs > 0,
            idle_timeout_secs: cfg.idle_timeout_secs.max(10),
            auto_start_server: false,
            minimize_to_tray: false,
            start_minimized: false,
        }
    }
}

impl GuiPrefs {
    fn path() -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA").map(|base| {
            PathBuf::from(base)
                .join("phone-mic")
                .join("gui-settings.json")
        })
    }

    fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        let mut prefs: Self = fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if prefs.idle_timeout_secs == 0 {
            prefs.idle_auto_stop = false;
            prefs.idle_timeout_secs = 300;
        }
        prefs
    }

    fn save(&self) {
        let Some(path) = Self::path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
        }
    }

    fn to_config(&self) -> Config {
        Config {
            device: self.device.clone(),
            port: self.port,
            http: self.mode == Mode::Http,
            usb: self.mode == Mode::Usb,
            gain: self.gain,
            buffer_ms: self.buffer_ms,
            idle_timeout_secs: if self.idle_auto_stop {
                self.idle_timeout_secs.max(10)
            } else {
                0
            },
        }
    }
}

enum StatusKind {
    Idle,
    Waiting,
    Live,
    Error,
}

struct PhoneMicApp {
    rt: tokio::runtime::Runtime,
    prefs: GuiPrefs,
    devices: Vec<String>,
    engine: Option<PhoneMic>,
    events: Option<broadcast::Receiver<Event>>,
    qr_texture: Option<egui::TextureHandle>,
    status_kind: StatusKind,
    status_msg: String,
    routing_warnings: Vec<String>,
    setup_rx: Option<mpsc::Receiver<String>>,
    quitting: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    tray_label_muted: Arc<AtomicBool>,
    engine_control: Arc<Mutex<Option<ControlHandle>>>,
    last_muted_ui: bool,
    was_minimized: bool,
    pending_start_minimized: u8,
    #[cfg(windows)]
    hwnd: Option<isize>,
    #[cfg(windows)]
    _tray: Option<tray_icon::TrayIcon>,
    #[cfg(windows)]
    tray_mute_item: Option<tray_icon::menu::MenuItem>,
}

impl PhoneMicApp {
    fn new(cc: &eframe::CreationContext<'_>, prefs: GuiPrefs) -> Self {
        let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
        let devices = list_output_devices().unwrap_or_default();
        let routing_warnings = check_routing_warnings();
        let quitting = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let tray_label_muted = Arc::new(AtomicBool::new(false));
        let engine_control = Arc::new(Mutex::new(None));
        #[cfg(windows)]
        let hwnd = extract_hwnd(cc);
        #[cfg(windows)]
        let (tray, tray_mute_item) = match setup_tray(
            &cc.egui_ctx,
            hwnd,
            &quitting,
            &muted,
            &tray_label_muted,
            &engine_control,
        ) {
            Some((t, m)) => (Some(t), Some(m)),
            None => (None, None),
        };
        #[cfg(not(windows))]
        let _ = cc;

        let auto_start = prefs.auto_start_server;
        let pending_start_minimized = if prefs.start_minimized { 2 } else { 0 };
        let mut app = Self {
            rt,
            prefs,
            devices,
            engine: None,
            events: None,
            qr_texture: None,
            status_kind: StatusKind::Idle,
            status_msg: "Ready".to_string(),
            routing_warnings,
            setup_rx: None,
            quitting,
            muted,
            tray_label_muted,
            engine_control,
            last_muted_ui: false,
            was_minimized: false,
            pending_start_minimized,
            #[cfg(windows)]
            hwnd,
            #[cfg(windows)]
            _tray: tray,
            #[cfg(windows)]
            tray_mute_item,
        };
        if auto_start {
            app.start_engine(&cc.egui_ctx);
        }
        app
    }

    fn refresh_devices_and_warnings(&mut self) {
        self.devices = list_output_devices().unwrap_or_default();
        self.routing_warnings = check_routing_warnings();
    }

    fn start_engine(&mut self, ctx: &egui::Context) {
        let cfg = self.prefs.to_config();
        match self.rt.block_on(PhoneMic::start(cfg)) {
            Ok(engine) => {
                engine.set_muted(self.muted.load(Ordering::Relaxed));
                if let Ok(mut guard) = self.engine_control.lock() {
                    *guard = Some(engine.control_handle());
                }
                let events = engine.events();
                let url = engine.url();
                let dev_name = engine.device_name().to_string();
                self.qr_texture = if self.prefs.mode == Mode::WifiHttps {
                    build_qr_texture(ctx, &url)
                } else {
                    None
                };
                self.status_kind = StatusKind::Waiting;
                self.status_msg =
                    if self.prefs.device.is_none() && !is_virtual_device_name(&dev_name) {
                        format!("Listening on {url} (warning: fell back to '{dev_name}')")
                    } else {
                        format!("Listening on {url} -> {dev_name}")
                    };
                self.events = Some(events);
                self.engine = Some(engine);
                self.routing_warnings = check_routing_warnings();
            }
            Err(err) => {
                self.status_kind = StatusKind::Error;
                self.status_msg = format!("Start failed: {err}");
            }
        }
    }

    fn stop_engine(&mut self) {
        if let Ok(mut guard) = self.engine_control.lock() {
            *guard = None;
        }
        if let Some(engine) = self.engine.take() {
            self.rt.block_on(engine.stop());
        }
        self.events = None;
        self.qr_texture = None;
        self.status_kind = StatusKind::Idle;
        self.status_msg = "Stopped".to_string();
    }

    fn poll_events(&mut self) {
        let Some(rx) = self.events.as_mut() else {
            return;
        };
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Event::PhoneConnected => {
                    self.status_kind = StatusKind::Live;
                    self.status_msg = "Phone connected — streaming".to_string();
                }
                Event::PhoneDisconnected => {
                    self.status_kind = StatusKind::Waiting;
                    self.status_msg = "Phone disconnected — waiting for connection".to_string();
                }
                Event::IdleMuted => {
                    self.muted.store(true, Ordering::Relaxed);
                    self.status_msg = "Mic auto-muted after silence (click Unmute to resume)".to_string();
                }
                Event::PhoneStoppedByPc => {
                    self.status_kind = StatusKind::Waiting;
                    self.status_msg = "Phone mic stopped from PC".to_string();
                }
                Event::Error(msg) => {
                    self.status_kind = StatusKind::Error;
                    self.status_msg = format!("Error: {msg}");
                }
            }
        }
    }

    fn poll_setup(&mut self) {
        let Some(rx) = self.setup_rx.as_ref() else {
            return;
        };
        if let Ok(msg) = rx.try_recv() {
            self.setup_rx = None;
            self.status_msg = msg;
            self.refresh_devices_and_warnings();
        }
    }

    fn trigger_setup(&mut self) {
        if self.setup_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.setup_rx = Some(rx);
        self.status_msg = "Running VB-CABLE setup...".to_string();
        std::thread::spawn(move || {
            let msg = run_vb_cable_setup();
            let _ = tx.send(msg);
        });
    }

    fn apply_pending_start_minimized(&mut self, ctx: &egui::Context) {
        if self.pending_start_minimized == 0 {
            return;
        }
        self.pending_start_minimized -= 1;
        if self.pending_start_minimized > 0 {
            // Wait one frame so eframe finishes its initial post-paint show before hiding/minimizing.
            ctx.request_repaint();
            return;
        }

        if self.prefs.minimize_to_tray {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            #[cfg(windows)]
            if let Some(h) = self.hwnd {
                use windows::Win32::Foundation::HWND;
                use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
                unsafe {
                    let _ = ShowWindow(HWND(h), SW_HIDE);
                }
            }
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            #[cfg(windows)]
            if let Some(h) = self.hwnd {
                use windows::Win32::Foundation::HWND;
                use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_MINIMIZE};
                unsafe {
                    let _ = ShowWindow(HWND(h), SW_MINIMIZE);
                }
            }
        }
    }

    fn handle_tray_window_state(&mut self, ctx: &egui::Context) {
        if !self.prefs.minimize_to_tray {
            self.was_minimized = false;
            return;
        }
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested && !self.quitting.load(Ordering::SeqCst) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            #[cfg(windows)]
            if let Some(h) = self.hwnd {
                use windows::Win32::Foundation::HWND;
                use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
                unsafe {
                    let _ = ShowWindow(HWND(h), SW_HIDE);
                }
            }
        }

        #[cfg(windows)]
        let is_minimized = self.hwnd.is_some_and(|h| {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::IsIconic;
            unsafe { IsIconic(HWND(h)).as_bool() }
        });
        #[cfg(not(windows))]
        let is_minimized = ctx.input(|i| i.viewport().minimized == Some(true));

        if is_minimized && !self.was_minimized {
            #[cfg(windows)]
            if let Some(h) = self.hwnd {
                use windows::Win32::Foundation::HWND;
                use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
                unsafe {
                    let _ = ShowWindow(HWND(h), SW_HIDE);
                }
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        self.was_minimized = is_minimized;
    }
}

impl eframe::App for PhoneMicApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.apply_pending_start_minimized(ctx);
        self.handle_tray_window_state(ctx);
        self.poll_events();
        self.poll_setup();

        let is_muted = if let Some(engine) = self.engine.as_ref() {
            let live_muted = engine.is_muted();
            self.muted.store(live_muted, Ordering::Relaxed);
            live_muted
        } else {
            self.muted.load(Ordering::Relaxed)
        };
        if is_muted != self.last_muted_ui {
            self.last_muted_ui = is_muted;
            self.tray_label_muted.store(is_muted, Ordering::Relaxed);
            #[cfg(windows)]
            if let Some(item) = self.tray_mute_item.as_ref() {
                item.set_text(if is_muted { "Unmute Mic" } else { "Mute Mic" });
            }
        }

        if self.engine.is_some() || self.setup_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }

        let running = self.engine.is_some();
        let stats: Option<Stats> = self.engine.as_ref().map(PhoneMic::stats);
        let mut prefs_changed = false;

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Phone Mic");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (label, color) = match self.status_kind {
                        StatusKind::Idle => ("Idle", egui::Color32::from_rgb(148, 163, 184)),
                        StatusKind::Waiting => ("Waiting", egui::Color32::from_rgb(245, 158, 11)),
                        StatusKind::Live if is_muted => {
                            ("Muted", egui::Color32::from_rgb(245, 158, 11))
                        }
                        StatusKind::Live => ("Live", egui::Color32::from_rgb(34, 197, 94)),
                        StatusKind::Error => ("Error", egui::Color32::from_rgb(239, 68, 68)),
                    };
                    ui.colored_label(color, egui::RichText::new(label).strong());
                });
            });
            ui.add_space(6.0);

            let btn_text = if running {
                "Stop Server"
            } else {
                "Start Server"
            };
            let btn = egui::Button::new(egui::RichText::new(btn_text).size(16.0).strong())
                .min_size(egui::vec2(ui.available_width(), 36.0));
            if ui.add(btn).clicked() {
                if running {
                    self.stop_engine();
                } else {
                    self.start_engine(ctx);
                }
            }

            if let (Some(engine), Some(st)) = (self.engine.as_ref(), stats) {
                ui.add_space(6.0);
                let half_w = (ui.available_width() - 8.0).max(80.0) / 2.0;
                ui.horizontal(|ui| {
                    let mute_label = if is_muted { "Unmute Mic" } else { "Mute Mic" };
                    let mut mute_btn = egui::Button::new(egui::RichText::new(mute_label).strong())
                        .min_size(egui::vec2(half_w, 30.0));
                    if is_muted {
                        mute_btn = mute_btn.fill(egui::Color32::from_rgb(180, 83, 9));
                    }
                    if ui.add(mute_btn).clicked() {
                        let next = !is_muted;
                        self.muted.store(next, Ordering::Relaxed);
                        engine.set_muted(next);
                        self.last_muted_ui = next;
                        self.tray_label_muted.store(next, Ordering::Relaxed);
                        #[cfg(windows)]
                        if let Some(item) = self.tray_mute_item.as_ref() {
                            item.set_text(if next { "Unmute Mic" } else { "Mute Mic" });
                        }
                    }

                    let stop_phone_btn = egui::Button::new("Stop Phone Mic")
                        .min_size(egui::vec2(half_w, 30.0));
                    if ui.add_enabled(st.connected, stop_phone_btn).clicked() {
                        engine.stop_phone();
                    }
                });

                ui.add_space(10.0);
                draw_vu_meter(ui, if is_muted { 0.0 } else { st.input_level });

                ui.add_space(6.0);
                let url = engine.url();
                ui.horizontal(|ui| {
                    ui.label("URL:");
                    ui.monospace(&url);
                    if ui.button("Copy").clicked() {
                        ctx.copy_text(url.clone());
                    }
                });

                if let Some(tex) = self.qr_texture.as_ref() {
                    ui.add_space(6.0);
                    ui.vertical_centered(|ui| {
                        ui.image((tex.id(), egui::vec2(170.0, 170.0)));
                    });
                }

                ui.add_space(4.0);
                let rate_str = if st.connected && st.client_sample_rate > 0 {
                    format!("{} -> {} Hz", st.client_sample_rate, st.sample_rate)
                } else {
                    format!("{} Hz", st.sample_rate)
                };
                ui.label(
                    egui::RichText::new(format!(
                        "{} | {rate_str} | Buf {:.0}% | Underruns {} | Dropped {}",
                        engine.device_name(),
                        st.buffer_fill_percent,
                        st.underruns,
                        st.dropped_samples
                    ))
                    .small()
                    .weak(),
                );
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label("Gain");
                let resp = ui.add(
                    egui::Slider::new(&mut self.prefs.gain, 0.5..=5.0)
                        .step_by(0.1)
                        .suffix("x"),
                );
                if resp.changed() {
                    prefs_changed = true;
                    if let Some(engine) = self.engine.as_ref() {
                        engine.set_gain(self.prefs.gain);
                    }
                }
            });

            ui.add_enabled_ui(!running, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Device");
                    let current = self
                        .prefs
                        .device
                        .as_deref()
                        .unwrap_or("Auto (Virtual Cable)");
                    egui::ComboBox::from_id_salt("device_combo")
                        .selected_text(current)
                        .width(230.0)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(
                                    &mut self.prefs.device,
                                    None,
                                    "Auto (Virtual Cable)",
                                )
                                .changed()
                            {
                                prefs_changed = true;
                            }
                            for dev in &self.devices {
                                if ui
                                    .selectable_value(
                                        &mut self.prefs.device,
                                        Some(dev.clone()),
                                        dev,
                                    )
                                    .changed()
                                {
                                    prefs_changed = true;
                                }
                            }
                        });
                    if ui.button("Refresh").clicked() {
                        self.refresh_devices_and_warnings();
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Mode");
                    prefs_changed |= ui
                        .radio_value(&mut self.prefs.mode, Mode::WifiHttps, "Wi-Fi (HTTPS)")
                        .changed();
                    prefs_changed |= ui
                        .radio_value(&mut self.prefs.mode, Mode::Usb, "USB (adb)")
                        .changed();
                    prefs_changed |= ui
                        .radio_value(&mut self.prefs.mode, Mode::Http, "HTTP")
                        .changed();
                });

                ui.horizontal(|ui| {
                    ui.label("Port");
                    prefs_changed |= ui
                        .add(egui::DragValue::new(&mut self.prefs.port).range(1..=65535))
                        .changed();
                    ui.separator();
                    ui.label("Buffer");
                    prefs_changed |= ui
                        .add(
                            egui::DragValue::new(&mut self.prefs.buffer_ms)
                                .range(20..=250)
                                .suffix(" ms"),
                        )
                        .changed();
                });
            });

            ui.horizontal(|ui| {
                let mut idle_changed = ui
                    .checkbox(&mut self.prefs.idle_auto_stop, "Idle auto-mute")
                    .changed();
                idle_changed |= ui
                    .add_enabled(
                        self.prefs.idle_auto_stop,
                        egui::DragValue::new(&mut self.prefs.idle_timeout_secs)
                            .range(10..=3600)
                            .suffix(" s"),
                    )
                    .changed();
                if idle_changed {
                    prefs_changed = true;
                    if let Some(engine) = self.engine.as_ref() {
                        let secs = if self.prefs.idle_auto_stop {
                            self.prefs.idle_timeout_secs.max(10)
                        } else {
                            0
                        };
                        engine.set_idle_timeout_secs(secs);
                    }
                }
            });

            ui.horizontal(|ui| {
                prefs_changed |= ui
                    .checkbox(&mut self.prefs.auto_start_server, "Auto-start server")
                    .changed();
                prefs_changed |= ui
                    .checkbox(&mut self.prefs.minimize_to_tray, "Minimize to tray")
                    .changed();
                prefs_changed |= ui
                    .checkbox(&mut self.prefs.start_minimized, "Start minimized")
                    .changed();
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(self.setup_rx.is_none(), egui::Button::new("Setup VB-CABLE"))
                    .clicked()
                {
                    self.trigger_setup();
                }
                if self.routing_warnings.is_empty() {
                    ui.colored_label(egui::Color32::from_rgb(34, 197, 94), "Audio routing OK");
                }
            });
            for w in &self.routing_warnings {
                ui.colored_label(egui::Color32::from_rgb(245, 158, 11), w);
            }

            ui.add_space(6.0);
            ui.separator();
            ui.label(egui::RichText::new(&self.status_msg).small());
        });

        if prefs_changed {
            self.prefs.save();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.prefs.save();
        self.stop_engine();
    }
}

#[cfg(windows)]
fn extract_hwnd(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = cc.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(windows)]
thread_local! {
    static TRAY_MUTE_ITEM: RefCell<Option<tray_icon::menu::MenuItem>> = const { RefCell::new(None) };
}

#[cfg(windows)]
fn set_tray_mute_label(muted: bool) {
    TRAY_MUTE_ITEM.with(|cell| {
        if let Ok(guard) = cell.try_borrow() {
            if let Some(item) = guard.as_ref() {
                item.set_text(if muted { "Unmute Mic" } else { "Mute Mic" });
            }
        }
    });
}

#[cfg(windows)]
fn setup_tray(
    ctx: &egui::Context,
    hwnd: Option<isize>,
    quitting: &Arc<AtomicBool>,
    muted: &Arc<AtomicBool>,
    tray_label_muted: &Arc<AtomicBool>,
    engine_control: &Arc<Mutex<Option<ControlHandle>>>,
) -> Option<(tray_icon::TrayIcon, tray_icon::menu::MenuItem)> {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, ShowWindow, SW_SHOW, WM_CLOSE};

    let menu = Menu::new();
    let show_item = MenuItem::new("Show", true, None);
    let mute_item = MenuItem::new("Mute Mic", true, None);
    let stop_phone_item = MenuItem::new("Stop Phone Mic", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    let show_id = show_item.id().clone();
    let mute_id = mute_item.id().clone();
    let stop_phone_id = stop_phone_item.id().clone();
    let quit_id = quit_item.id().clone();
    let _ = menu.append(&show_item);
    let _ = menu.append(&mute_item);
    let _ = menu.append(&stop_phone_item);
    let _ = menu.append(&quit_item);

    TRAY_MUTE_ITEM.with(|cell| {
        *cell.borrow_mut() = Some(mute_item.clone());
    });

    let icon = Icon::from_rgba(build_app_icon_rgba(32), 32, 32).ok()?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Phone Mic")
        .with_icon(icon)
        .build()
        .ok()?;

    let click_ctx = ctx.clone();
    let tray_mute_flag = muted.clone();
    let tray_ctrl_ref = engine_control.clone();
    let tray_label_for_icon = tray_label_muted.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        // Sync the tray label outside muda's WM_COMMAND borrow_mut() so it never panics.
        let live_muted = tray_ctrl_ref
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(ControlHandle::is_muted))
            .unwrap_or_else(|| tray_mute_flag.load(Ordering::Relaxed));
        if tray_label_for_icon.swap(live_muted, Ordering::Relaxed) != live_muted {
            tray_mute_flag.store(live_muted, Ordering::Relaxed);
            set_tray_mute_label(live_muted);
        }

        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
        | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } = event
        {
            restore_window(&click_ctx, hwnd);
        }
    }));

    let menu_ctx = ctx.clone();
    let quit_flag = quitting.clone();
    let mute_flag = muted.clone();
    let ctrl_ref = engine_control.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if event.id == show_id {
            restore_window(&menu_ctx, hwnd);
        } else if event.id == mute_id {
            let next = if let Ok(guard) = ctrl_ref.lock() {
                if let Some(ctrl) = guard.as_ref() {
                    let next = !ctrl.is_muted();
                    ctrl.set_muted(next);
                    next
                } else {
                    !mute_flag.load(Ordering::Relaxed)
                }
            } else {
                !mute_flag.load(Ordering::Relaxed)
            };
            mute_flag.store(next, Ordering::Relaxed);
            // Do not call set_text() inside MenuEvent: muda holds item.borrow_mut() during WM_COMMAND.
            // The next TrayIconEvent or update() frame syncs the label safely.
            menu_ctx.request_repaint();
        } else if event.id == stop_phone_id {
            if let Ok(guard) = ctrl_ref.lock() {
                if let Some(ctrl) = guard.as_ref() {
                    ctrl.stop_phone();
                }
            }
            menu_ctx.request_repaint();
        } else if event.id == quit_id {
            quit_flag.store(true, Ordering::SeqCst);
            if let Some(h) = hwnd {
                unsafe {
                    let _ = ShowWindow(HWND(h), SW_SHOW);
                    let _ = PostMessageW(HWND(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            menu_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            menu_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            menu_ctx.request_repaint();
        }
    }));

    Some((tray, mute_item))
}

#[cfg(windows)]
fn restore_window(ctx: &egui::Context, hwnd: Option<isize>) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };

    if let Some(h) = hwnd {
        unsafe {
            if IsIconic(HWND(h)).as_bool() {
                let _ = ShowWindow(HWND(h), SW_RESTORE);
            } else {
                let _ = ShowWindow(HWND(h), SW_SHOW);
            }
            let _ = BringWindowToTop(HWND(h));
            let _ = SetForegroundWindow(HWND(h));
        }
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

fn build_app_icon_rgba(size: usize) -> Vec<u8> {
    // Supersampled 4x4 rendering matching android/res/drawable/ic_mic.xml (48x48 viewBox).
    let mut rgba = vec![0u8; size * size * 4];
    let bg = [15.0f32, 23.0, 42.0];
    let fg = [34.0f32, 197.0, 94.0];

    let in_rounded_square = |x: f32, y: f32| -> bool {
        let r = 10.0f32;
        let cx = (x - 24.0).abs() - (24.0 - r);
        let cy = (y - 24.0).abs() - (24.0 - r);
        if cx <= 0.0 || cy <= 0.0 {
            x >= 0.0 && x <= 48.0 && y >= 0.0 && y <= 48.0
        } else {
            cx * cx + cy * cy <= r * r
        }
    };

    let in_mic_glyph = |x: f32, y: f32| -> bool {
        // Capsule: x in [19, 29], y in [10, 30] with semicircular caps of radius 5.
        let cap_dx = x - 24.0;
        let cap_y = y.clamp(15.0, 25.0);
        let cap_dy = y - cap_y;
        if cap_dx * cap_dx + cap_dy * cap_dy <= 25.0 {
            return true;
        }
        // Lower cradle arc: center (24, 24), inner r=6.2, outer r=9.0, y >= 24.
        if y >= 24.0 {
            let adx = x - 24.0;
            let ady = y - 24.0;
            let d2 = adx * adx + ady * ady;
            if d2 >= 6.2 * 6.2 && d2 <= 9.0 * 9.0 {
                return true;
            }
        }
        // Rounded arc end caps at (16.4, 24) and (31.6, 24), radius 1.4.
        for end_x in [16.4f32, 31.6f32] {
            let edx = x - end_x;
            let edy = y - 24.0;
            if edx * edx + edy * edy <= 1.4 * 1.4 {
                return true;
            }
        }
        // Stem: x in [22.5, 25.5], y in [31.6, 38.4].
        if (22.5..=25.5).contains(&x) && (31.6..=38.4).contains(&y) {
            return true;
        }
        // Base bar with rounded ends: y=38.4, x in [18.5, 29.5], half-thickness 1.4.
        let bx = x.clamp(18.5, 29.5);
        let bdx = x - bx;
        let bdy = y - 38.4;
        bdx * bdx + bdy * bdy <= 1.4 * 1.4
    };

    let scale = 48.0 / size as f32;
    for py in 0..size {
        for px in 0..size {
            let mut r_sum = 0.0f32;
            let mut g_sum = 0.0f32;
            let mut b_sum = 0.0f32;
            let mut a_sum = 0.0f32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = (px as f32 + (sx as f32 + 0.5) * 0.25) * scale;
                    let y = (py as f32 + (sy as f32 + 0.5) * 0.25) * scale;
                    if in_rounded_square(x, y) {
                        let col = if in_mic_glyph(x, y) { fg } else { bg };
                        r_sum += col[0];
                        g_sum += col[1];
                        b_sum += col[2];
                        a_sum += 255.0;
                    }
                }
            }
            let idx = (py * size + px) * 4;
            if a_sum > 0.0 {
                let cov = a_sum / 255.0;
                rgba[idx] = (r_sum / cov).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = (g_sum / cov).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = (b_sum / cov).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (a_sum / 16.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    rgba
}

fn draw_vu_meter(ui: &mut egui::Ui, rms: f32) {
    let level = (rms * 3.5).clamp(0.0, 1.0);
    let desired = egui::vec2(ui.available_width(), 12.0);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, egui::Color32::from_rgb(15, 23, 42));
    if level > 0.0 {
        let fill_rect =
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * level, rect.height()));
        let color = if level > 0.85 {
            egui::Color32::from_rgb(239, 68, 68)
        } else if level > 0.6 {
            egui::Color32::from_rgb(234, 179, 8)
        } else {
            egui::Color32::from_rgb(34, 197, 94)
        };
        painter.rect_filled(fill_rect, 6.0, color);
    }
}

fn build_qr_texture(ctx: &egui::Context, url: &str) -> Option<egui::TextureHandle> {
    let code = QrCode::with_error_correction_level(url.as_bytes(), EcLevel::L).ok()?;
    let width = code.width();
    let quiet = 2usize;
    let total = width + quiet * 2;
    let mut pixels = vec![egui::Color32::WHITE; total * total];
    for y in 0..width {
        for x in 0..width {
            if code[(x, y)] == QrColor::Dark {
                pixels[(y + quiet) * total + (x + quiet)] = egui::Color32::BLACK;
            }
        }
    }
    let image = egui::ColorImage {
        size: [total, total],
        pixels,
    };
    Some(ctx.load_texture("phone-mic-qr", image, egui::TextureOptions::NEAREST))
}

#[cfg(windows)]
fn check_routing_warnings() -> Vec<String> {
    let mut warnings = Vec::new();
    if let Ok(playback) = platform::windows::default_playback_device_name() {
        if playback.to_lowercase().contains("cable input") {
            warnings.push(format!(
                "Playback is '{playback}' — switch back to speakers to avoid loopback."
            ));
        }
    }
    if let Ok(capture) = platform::windows::default_capture_device_name() {
        if !capture.to_lowercase().contains("cable output") {
            warnings.push(format!(
                "Default mic is '{capture}' (run Setup VB-CABLE for CABLE Output)."
            ));
        }
    }
    warnings
}

#[cfg(not(windows))]
fn check_routing_warnings() -> Vec<String> {
    Vec::new()
}

fn has_cable_input() -> bool {
    list_output_devices()
        .map(|devs| {
            devs.iter()
                .any(|d| d.to_lowercase().contains("cable input"))
        })
        .unwrap_or(false)
}

#[cfg(windows)]
fn run_vb_cable_setup() -> String {
    if !has_cable_input() {
        let vendor_dir = Path::new("vendor");
        if let Some(installer) = platform::windows::find_vb_cable_installer(vendor_dir) {
            if let Err(err) = platform::windows::run_elevated_and_wait(&installer) {
                return format!("Installer failed: {err}");
            }
            if !has_cable_input() {
                return "CABLE Input still missing — reboot Windows if just installed.".to_string();
            }
        } else {
            return "VB-CABLE missing. Download from https://vb-audio.com/Cable/ into ./vendor/"
                .to_string();
        }
    }

    match platform::windows::set_default_capture_device("CABLE Output") {
        Ok(()) => "VB-CABLE ready; default mic set to CABLE Output.".to_string(),
        Err(err) => format!("CABLE found, but failed to set default mic: {err}"),
    }
}

#[cfg(not(windows))]
fn run_vb_cable_setup() -> String {
    "VB-CABLE setup is only supported on Windows.".to_string()
}

#[cfg(windows)]
struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Ensures only one `phone-mic-gui` runs at a time; focuses the existing window if already open.
#[cfg(windows)]
fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, FindWindowW, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE,
        SW_SHOW,
    };

    let mutex_name: Vec<u16> = "Local\\PhoneMicGuiSingleInstance\0"
        .encode_utf16()
        .collect();
    let handle = unsafe { CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr())).ok()? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let title: Vec<u16> = "Phone Mic\0".encode_utf16().collect();
        unsafe {
            let existing = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr()));
            if existing.0 != 0 {
                if IsIconic(existing).as_bool() {
                    let _ = ShowWindow(existing, SW_RESTORE);
                } else {
                    let _ = ShowWindow(existing, SW_SHOW);
                }
                let _ = BringWindowToTop(existing);
                let _ = SetForegroundWindow(existing);
            }
            let _ = windows::Win32::Foundation::CloseHandle(handle);
        }
        return None;
    }
    Some(SingleInstanceGuard(handle))
}

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    let _single_instance = match acquire_single_instance() {
        Some(guard) => guard,
        None => return Ok(()),
    };

    let prefs = GuiPrefs::load();
    let icon = egui::IconData {
        rgba: build_app_icon_rgba(64),
        width: 64,
        height: 64,
    };

    let mut viewport = egui::ViewportBuilder::default()
        .with_icon(Arc::new(icon))
        .with_inner_size([400.0, 590.0])
        .with_min_inner_size([360.0, 460.0]);
    if prefs.start_minimized && prefs.minimize_to_tray {
        viewport = viewport.with_visible(false);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Phone Mic",
        options,
        Box::new(move |cc| Ok(Box::new(PhoneMicApp::new(cc, prefs)))),
    )
}
