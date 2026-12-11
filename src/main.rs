mod audio;
mod platform;
mod server;
mod tls;

use anyhow::{Context, Result};
use clap::Parser;
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

#[derive(Parser, Debug)]
#[command(
    name = "phone-mic",
    about = "Stream phone microphone audio to a Windows virtual mic"
)]
struct Cli {
    /// List available output audio devices and exit
    #[arg(short, long)]
    list: bool,

    /// Check/install VB-CABLE and configure default Windows recording device
    #[arg(long)]
    setup: bool,

    /// Output device name substring (auto-detects virtual cable if omitted)
    #[arg(short, long)]
    device: Option<String>,

    /// Port to listen on
    #[arg(short, long, default_value_t = 8443)]
    port: u16,

    /// Use plain HTTP instead of HTTPS
    #[arg(long)]
    http: bool,

    /// Run `adb reverse` and start in HTTP mode for USB tethering
    #[arg(long)]
    usb: bool,

    /// Gain multiplier applied to incoming microphone audio
    #[arg(short, long, default_value_t = 1.0)]
    gain: f32,

    /// Target jitter buffer size in milliseconds
    #[arg(short, long, default_value_t = 60)]
    buffer_ms: u32,
}

fn has_device_matching(needle: &str) -> bool {
    let needle = needle.to_lowercase();
    audio::list_output_devices()
        .map(|devs| devs.iter().any(|d| d.to_lowercase().contains(&needle)))
        .unwrap_or(false)
}

async fn run_setup() -> Result<bool> {
    if !has_device_matching("cable input") {
        let vendor_dir = Path::new("vendor");
        if let Some(installer) = platform::windows::find_vb_cable_installer(vendor_dir) {
            println!("Found VB-CABLE installer: {}", installer.display());
            println!("Launching installer (accept UAC prompt)...");
            let installer_for_task = installer.clone();
            let code = tokio::task::spawn_blocking(move || {
                platform::windows::run_elevated_and_wait(&installer_for_task)
            })
            .await
            .context("installer task panicked")??;
            if code != 0 {
                println!("Installer exited with code {code}.");
            }
            if !has_device_matching("cable input") {
                println!(
                    "CABLE Input is still not visible. If VB-CABLE was just installed, reboot Windows and run --setup again."
                );
                return Ok(false);
            }
        } else {
            println!(
                "VB-CABLE (CABLE Input) not found. Download it from https://vb-audio.com/Cable/ and extract the installer into ./vendor/, then run --setup."
            );
            return Ok(false);
        }
    }

    match platform::windows::set_default_capture_device("CABLE Output") {
        Ok(()) => {
            let current = platform::windows::default_capture_device_name()
                .unwrap_or_else(|_| "CABLE Output".to_string());
            println!("Default recording device set to: {current}");
        }
        Err(e) => {
            println!("Warning: could not set default recording device to CABLE Output: {e}");
        }
    }

    if let Ok(playback) = platform::windows::default_playback_device_name() {
        if playback.to_lowercase().contains("cable input") {
            println!(
                "Warning: default Windows playback device is '{playback}'. Switch it back to your speakers/headphones to avoid audio loopback."
            );
        }
    }

    Ok(true)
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

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.list {
        let devices = audio::list_output_devices()?;
        println!("Available output audio devices:");
        for name in devices {
            println!("  - {name}");
        }
        return Ok(());
    }

    if cli.setup {
        if !run_setup().await? {
            anyhow::bail!("VB-CABLE setup is not complete");
        }
        return Ok(());
    }

    if cli.device.is_none() && !has_device_matching("cable input") && !run_setup().await? {
        if has_device_matching("audiorelay") {
            println!("Continuing with AudioRelay virtual audio device.");
        } else {
            anyhow::bail!(
                "VB-CABLE setup is required (or pass --device to choose another output device)"
            );
        }
    }

    let device = audio::select_output_device(cli.device.as_deref())?;
    let output = audio::AudioOutput::start(device, cli.gain, cli.buffer_ms)?;

    println!(
        "Chosen output device: {} ({} Hz, {} ch, gain {:.2}x, buffer {} ms)",
        output.device_name, output.sample_rate, output.channels, cli.gain, cli.buffer_ms
    );
    if cli.device.is_none() && !audio::is_virtual_device_name(&output.device_name) {
        println!(
            "Warning: no virtual audio cable found; fell back to default output device '{}'.",
            output.device_name
        );
    }

    let port_arg = format!("tcp:{}", cli.port);
    let use_http = cli.http || cli.usb;
    if cli.usb {
        run_adb_reverse(&port_arg).await?;
        println!(
            "USB tunnel active: open http://localhost:{} on your phone",
            cli.port
        );
    }

    let lan_ip = local_ip_address::local_ip().ok();
    let app = server::router(server::AppState {
        producer: output.producer.clone(),
        device_sample_rate: output.sample_rate,
        max_buffered_samples: output.max_buffered_samples,
        active_session: Arc::new(AtomicU64::new(0)),
        meters: output.meters.clone(),
    });

    let addr = SocketAddr::from(([0, 0, 0, 0], cli.port));
    let listener = bind_tcp_listener(addr)?;
    let handle = axum_server::Handle::new();

    let shutdown_handle = handle.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            shutdown_handle.graceful_shutdown(Some(Duration::from_secs(1)));
        }
    });

    let serve_result = if use_http {
        if !cli.usb {
            let host = lan_ip
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "127.0.0.1".to_string());
            let url = format!("http://{host}:{}", cli.port);
            println!("Listening on {url}");
            println!(
                "Note: mobile browsers require HTTPS for mic access unless using localhost/USB."
            );
        }
        axum_server::from_tcp(listener)
            .handle(handle)
            .serve(app.into_make_service())
            .await
            .context("HTTP server failed")
    } else {
        let tls_config = tls::load_or_generate_tls(lan_ip).await?;
        let host = lan_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let url = format!("https://{host}:{}", cli.port);
        println!("Listening on {url}");
        println!("Scan QR on your phone (accept the self-signed certificate once):");
        let _ = qr2term::print_qr(&url);

        axum_server::from_tcp_rustls(listener, tls_config)
            .handle(handle)
            .serve(app.into_make_service())
            .await
            .context("HTTPS server failed")
    };

    if cli.usb {
        let _ = Command::new("adb")
            .args(["reverse", "--remove", &port_arg])
            .output()
            .await;
    }

    serve_result
}
