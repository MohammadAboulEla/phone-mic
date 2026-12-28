pub mod config;
#[cfg(windows)]
pub mod platform;

mod audio;
mod server;
mod tls;

pub use audio::{is_virtual_device_name, list_output_devices};
pub use config::Config;

use anyhow::{Context, Result};
use audio::{AudioSession, Meters};
use server::ControlCmd;
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

/// Events emitted by [`PhoneMic`] for UI or CLI consumers.
#[derive(Debug, Clone)]
pub enum Event {
    PhoneConnected,
    PhoneDisconnected,
    IdleMuted,
    PhoneStoppedByPc,
    Error(String),
}

/// Lock-free snapshot of engine audio and connection statistics.
#[derive(Debug, Clone, Copy)]
pub struct Stats {
    pub input_level: f32,
    pub buffer_fill_percent: f32,
    pub underruns: u64,
    pub dropped_samples: u64,
    pub connected: bool,
    pub muted: bool,
    pub sample_rate: u32,
    pub client_sample_rate: u32,
}

/// Thread-safe handle for muting audio or stopping the connected phone from background/tray callbacks.
#[derive(Clone)]
pub struct ControlHandle {
    meters: Arc<Meters>,
    control_tx: broadcast::Sender<ControlCmd>,
}

impl ControlHandle {
    pub fn is_muted(&self) -> bool {
        self.meters.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.meters.muted.store(muted, Ordering::Relaxed);
        let _ = self.control_tx.send(ControlCmd::Mute(muted));
    }

    pub fn stop_phone(&self) {
        let _ = self.control_tx.send(ControlCmd::Stop("pc"));
    }
}

/// Embedded phone-mic streaming engine.
///
/// Callers should invoke [`PhoneMic::stop`] for clean async shutdown; [`Drop`] performs a
/// best-effort synchronous fallback.
pub struct PhoneMic {
    url: String,
    usb_tunnel_active: bool,
    port: u16,
    audio: AudioSession,
    meters: Arc<Meters>,
    idle_timeout_secs: Arc<AtomicU64>,
    control_tx: broadcast::Sender<ControlCmd>,
    handle: axum_server::Handle,
    server_task: Option<JoinHandle<()>>,
    events_tx: broadcast::Sender<Event>,
}

const _: () = {
    fn _assert_send_sync<T: Send + Sync>() {}
    fn _check() {
        _assert_send_sync::<PhoneMic>();
    }
};

impl PhoneMic {
    /// Starts the audio output stream, optional USB tunnel, and HTTP/HTTPS server.
    pub async fn start(config: Config) -> Result<Self> {
        let (events_tx, _) = broadcast::channel(32);
        let err_tx = events_tx.clone();
        let on_error: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |msg| {
            let _ = err_tx.send(Event::Error(msg));
        });

        let audio = audio::start_audio_thread(
            config.device.clone(),
            config.gain,
            config.buffer_ms,
            on_error,
        )?;

        let port_arg = format!("tcp:{}", config.port);
        if config.usb {
            run_adb_reverse(&port_arg).await?;
        }

        let idle_timeout_secs = Arc::new(AtomicU64::new(config.idle_timeout_secs));
        let (control_tx, _) = broadcast::channel(8);
        let startup = Self::start_server(
            &config,
            &audio,
            &events_tx,
            &idle_timeout_secs,
            &control_tx,
        )
        .await;
        let (url, handle, server_task) = match startup {
            Ok(v) => v,
            Err(err) => {
                if config.usb {
                    remove_adb_reverse(&port_arg).await;
                }
                return Err(err);
            }
        };

        let meters = audio.meters.clone();
        Ok(Self {
            url,
            usb_tunnel_active: config.usb,
            port: config.port,
            audio,
            meters,
            idle_timeout_secs,
            control_tx,
            handle,
            server_task: Some(server_task),
            events_tx,
        })
    }

    async fn start_server(
        config: &Config,
        audio: &AudioSession,
        events_tx: &broadcast::Sender<Event>,
        idle_timeout_secs: &Arc<AtomicU64>,
        control_tx: &broadcast::Sender<ControlCmd>,
    ) -> Result<(String, axum_server::Handle, JoinHandle<()>)> {
        let bind_ip = if config.usb {
            [127, 0, 0, 1]
        } else {
            [0, 0, 0, 0]
        };
        let addr = SocketAddr::from((bind_ip, config.port));
        let listener = bind_tcp_listener(addr)?;
        let lan_ip = local_ip_address::local_ip().ok();
        let host = lan_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "127.0.0.1".to_string());

        let app = server::router(server::AppState {
            producer: audio.producer.clone(),
            device_sample_rate: audio.sample_rate,
            max_buffered_samples: audio.max_buffered_samples,
            active_session: Arc::new(AtomicU64::new(0)),
            meters: audio.meters.clone(),
            events: events_tx.clone(),
            idle_timeout_secs: idle_timeout_secs.clone(),
            control_tx: control_tx.clone(),
        });

        let handle = axum_server::Handle::new();
        let use_http = config.http || config.usb;
        let err_tx = events_tx.clone();

        if use_http {
            let url = if config.usb {
                format!("http://localhost:{}", config.port)
            } else {
                format!("http://{host}:{}", config.port)
            };
            let srv_handle = handle.clone();
            let task = tokio::spawn(async move {
                if let Err(err) = axum_server::from_tcp(listener)
                    .handle(srv_handle)
                    .serve(app.into_make_service())
                    .await
                {
                    let _ = err_tx.send(Event::Error(format!("HTTP server failed: {err}")));
                }
            });
            Ok((url, handle, task))
        } else {
            let tls_config = tls::load_or_generate_tls(lan_ip).await?;
            let url = format!("https://{host}:{}", config.port);
            let srv_handle = handle.clone();
            let task = tokio::spawn(async move {
                if let Err(err) = axum_server::from_tcp_rustls(listener, tls_config)
                    .handle(srv_handle)
                    .serve(app.into_make_service())
                    .await
                {
                    let _ = err_tx.send(Event::Error(format!("HTTPS server failed: {err}")));
                }
            });
            Ok((url, handle, task))
        }
    }

    /// URL that the phone browser should open.
    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// Updates the output gain at runtime (lock-free).
    pub fn set_gain(&self, gain: f32) {
        self.audio.set_gain(gain);
    }

    /// Mutes or unmutes output audio at runtime without disconnecting the phone (lock-free).
    pub fn set_muted(&self, muted: bool) {
        self.meters.muted.store(muted, Ordering::Relaxed);
        let _ = self.control_tx.send(ControlCmd::Mute(muted));
    }

    /// Returns whether output audio is currently muted.
    pub fn is_muted(&self) -> bool {
        self.meters.muted.load(Ordering::Relaxed)
    }

    /// Tells the connected phone client to stop its microphone while keeping the server running.
    pub fn stop_phone(&self) {
        let _ = self.control_tx.send(ControlCmd::Stop("pc"));
    }

    /// Returns a thread-safe handle for muting or stopping the phone from tray/background callbacks.
    pub fn control_handle(&self) -> ControlHandle {
        ControlHandle {
            meters: self.meters.clone(),
            control_tx: self.control_tx.clone(),
        }
    }

    /// Updates the idle auto-stop timeout in seconds at runtime (`0` disables).
    pub fn set_idle_timeout_secs(&self, secs: u64) {
        self.idle_timeout_secs.store(secs, Ordering::Relaxed);
    }

    /// Name of the active output audio device.
    pub fn device_name(&self) -> &str {
        &self.audio.device_name
    }

    /// Number of channels on the active output audio device.
    pub fn channels(&self) -> u16 {
        self.audio.channels
    }

    /// Reads a lock-free snapshot of current audio and connection stats.
    pub fn stats(&self) -> Stats {
        let target = self.audio.target_buffer_samples.max(1) as f32;
        let buffered = self.meters.buffered_samples.load(Ordering::Relaxed) as f32;
        Stats {
            input_level: f32::from_bits(self.meters.input_level_bits.load(Ordering::Relaxed)),
            buffer_fill_percent: (buffered / target) * 100.0,
            underruns: self.meters.underruns.load(Ordering::Relaxed),
            dropped_samples: self.meters.dropped_samples.load(Ordering::Relaxed),
            connected: self.meters.connected.load(Ordering::Relaxed),
            muted: self.meters.muted.load(Ordering::Relaxed),
            sample_rate: self.audio.sample_rate,
            client_sample_rate: self.meters.client_sample_rate.load(Ordering::Relaxed),
        }
    }

    /// Subscribes to engine lifecycle and error events.
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.events_tx.subscribe()
    }

    /// Gracefully shuts down the server, closes the audio stream, and removes any USB tunnel.
    pub async fn stop(mut self) {
        if self.control_tx.receiver_count() > 0 {
            let _ = self.control_tx.send(ControlCmd::Stop("shutdown"));
            // Give the WebSocket handler a brief window to flush the stop frame to the phone.
            for _ in 0..30 {
                if !self.meters.connected.load(Ordering::Relaxed)
                    && self.control_tx.receiver_count() == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        self.handle.graceful_shutdown(Some(Duration::from_secs(1)));
        if let Some(task) = self.server_task.take() {
            let _ = task.await;
        }
        self.audio.stop();
        if self.usb_tunnel_active {
            self.usb_tunnel_active = false;
            let port_arg = format!("tcp:{}", self.port);
            remove_adb_reverse(&port_arg).await;
        }
    }
}

impl Drop for PhoneMic {
    fn drop(&mut self) {
        self.handle.shutdown();
        self.audio.stop();
        if self.usb_tunnel_active {
            self.usb_tunnel_active = false;
            let port_arg = format!("tcp:{}", self.port);
            let _ = std::process::Command::new("adb")
                .args(["reverse", "--remove", &port_arg])
                .status();
        }
    }
}

async fn run_adb_reverse(port_arg: &str) -> Result<()> {
    let output = match Command::new("adb")
        .args(["reverse", port_arg, port_arg])
        .output()
        .await
    {
        Ok(out) => out,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            anyhow::bail!("adb not found in PATH; install Android Platform-Tools");
        }
        Err(e) => {
            return Err(e).context("failed to execute `adb reverse`");
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lower = stderr.to_lowercase();
        if lower.contains("no devices") || lower.contains("not found") {
            anyhow::bail!(
                "no Android device connected via USB (enable USB Debugging and reconnect)"
            );
        }
        if lower.contains("unauthorized") {
            anyhow::bail!(
                "Android device is unauthorized (accept the USB Debugging prompt on your phone)"
            );
        }
        if lower.contains("more than one") {
            anyhow::bail!(
                "multiple Android devices connected; disconnect extras or set ANDROID_SERIAL"
            );
        }
        anyhow::bail!(
            "`adb reverse {port_arg} {port_arg}` failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }

    Ok(())
}

async fn remove_adb_reverse(port_arg: &str) {
    let _ = Command::new("adb")
        .args(["reverse", "--remove", port_arg])
        .output()
        .await;
}

fn bind_tcp_listener(addr: SocketAddr) -> Result<TcpListener> {
    let listener = match TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            anyhow::bail!(
                "port {} is already in use; pass --port <PORT> to use another port",
                addr.port()
            );
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            anyhow::bail!(
                "permission denied binding port {}; try another port with --port <PORT>",
                addr.port()
            );
        }
        Err(e) => return Err(e).with_context(|| format!("failed to bind {addr}")),
    };
    listener
        .set_nonblocking(true)
        .context("failed to configure non-blocking listener")?;
    Ok(listener)
}
