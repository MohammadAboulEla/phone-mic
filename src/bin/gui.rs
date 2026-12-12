#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use phone_mic::{
    is_virtual_device_name, list_output_devices, platform, Config, Event, PhoneMic, Stats,
};
use qrcode::{Color as QrColor, EcLevel, QrCode};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    WifiHttps,
    Usb,
    Http,
}

enum StatusKind {
    Idle,
    Waiting,
    Live,
    Error,
}

struct PhoneMicApp {
    rt: tokio::runtime::Runtime,
    config: Config,
    mode: Mode,
    devices: Vec<String>,
    selected_device: Option<String>,
    engine: Option<PhoneMic>,
    events: Option<broadcast::Receiver<Event>>,
    qr_texture: Option<egui::TextureHandle>,
    status_kind: StatusKind,
    status_msg: String,
    routing_warnings: Vec<String>,
    setup_rx: Option<mpsc::Receiver<String>>,
}

impl PhoneMicApp {
    fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
        let devices = list_output_devices().unwrap_or_default();
        let routing_warnings = check_routing_warnings();

        Self {
            rt,
            config: Config::default(),
            mode: Mode::WifiHttps,
            devices,
            selected_device: None,
            engine: None,
            events: None,
            qr_texture: None,
            status_kind: StatusKind::Idle,
            status_msg: "Ready".to_string(),
            routing_warnings,
            setup_rx: None,
        }
    }

    fn refresh_devices_and_warnings(&mut self) {
        self.devices = list_output_devices().unwrap_or_default();
        self.routing_warnings = check_routing_warnings();
    }

    fn start_engine(&mut self, ctx: &egui::Context) {
        let mut cfg = self.config.clone();
        cfg.device = self.selected_device.clone();
        cfg.usb = self.mode == Mode::Usb;
        cfg.http = self.mode == Mode::Http;

        match self.rt.block_on(PhoneMic::start(cfg)) {
            Ok(engine) => {
                let events = engine.events();
                let url = engine.url();
                let dev_name = engine.device_name().to_string();
                self.qr_texture = if self.mode == Mode::WifiHttps {
                    build_qr_texture(ctx, &url)
                } else {
                    None
                };
                self.status_kind = StatusKind::Waiting;
                self.status_msg =
                    if self.selected_device.is_none() && !is_virtual_device_name(&dev_name) {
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
        let mut idle_stopped = false;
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
                Event::IdleStopped => {
                    self.status_kind = StatusKind::Waiting;
                    self.status_msg = "Mic stopped on phone after silence".to_string();
                    idle_stopped = true;
                }
                Event::Error(msg) => {
                    self.status_kind = StatusKind::Error;
                    self.status_msg = format!("Error: {msg}");
                }
            }
        }
        if idle_stopped {
            // Engine stays running so the user can tap Start Mic again on the phone.
            self.status_kind = StatusKind::Waiting;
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
}

impl eframe::App for PhoneMicApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events();
        self.poll_setup();

        if self.engine.is_some() || self.setup_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }

        let running = self.engine.is_some();
        let stats: Option<Stats> = self.engine.as_ref().map(PhoneMic::stats);

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Phone Mic");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (label, color) = match self.status_kind {
                        StatusKind::Idle => ("Idle", egui::Color32::from_rgb(148, 163, 184)),
                        StatusKind::Waiting => ("Waiting", egui::Color32::from_rgb(245, 158, 11)),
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
                ui.add_space(10.0);
                draw_vu_meter(ui, st.input_level);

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
                    egui::Slider::new(&mut self.config.gain, 0.5..=5.0)
                        .step_by(0.1)
                        .suffix("x"),
                );
                if resp.changed() {
                    if let Some(engine) = self.engine.as_ref() {
                        engine.set_gain(self.config.gain);
                    }
                }
            });

            ui.add_enabled_ui(!running, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Device");
                    let current = self
                        .selected_device
                        .as_deref()
                        .unwrap_or("Auto (Virtual Cable)");
                    egui::ComboBox::from_id_salt("device_combo")
                        .selected_text(current)
                        .width(230.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.selected_device,
                                None,
                                "Auto (Virtual Cable)",
                            );
                            for dev in &self.devices {
                                ui.selectable_value(
                                    &mut self.selected_device,
                                    Some(dev.clone()),
                                    dev,
                                );
                            }
                        });
                    if ui.button("Refresh").clicked() {
                        self.refresh_devices_and_warnings();
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Mode");
                    ui.radio_value(&mut self.mode, Mode::WifiHttps, "Wi-Fi (HTTPS)");
                    ui.radio_value(&mut self.mode, Mode::Usb, "USB (adb)");
                    ui.radio_value(&mut self.mode, Mode::Http, "HTTP");
                });

                ui.horizontal(|ui| {
                    ui.label("Port");
                    ui.add(egui::DragValue::new(&mut self.config.port).range(1..=65535));
                    ui.separator();
                    ui.label("Buffer");
                    ui.add(
                        egui::DragValue::new(&mut self.config.buffer_ms)
                            .range(20..=250)
                            .suffix(" ms"),
                    );
                    ui.separator();
                    ui.label("Idle");
                    ui.add(
                        egui::DragValue::new(&mut self.config.idle_timeout_secs)
                            .range(0..=3600)
                            .suffix(" s"),
                    );
                });
            });

            ui.add_space(8.0);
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
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_engine();
    }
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

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([400.0, 560.0])
            .with_min_inner_size([360.0, 440.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Phone Mic",
        options,
        Box::new(|cc| Ok(Box::new(PhoneMicApp::new(cc)))),
    )
}
