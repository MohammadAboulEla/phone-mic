mod audio;
mod server;
mod tls;

use anyhow::{Context, Result};
use clap::Parser;
use std::net::SocketAddr;
use std::process::Command;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    name = "phone-mic",
    about = "Stream phone microphone audio to a Windows virtual mic"
)]
struct Cli {
    /// List available output audio devices and exit
    #[arg(short, long)]
    list: bool,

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

    let device = audio::select_output_device(cli.device.as_deref())?;
    let output = audio::AudioOutput::start(device, cli.gain, cli.buffer_ms)?;

    println!(
        "Audio output: {} ({} Hz, {} ch, gain {:.2}x, buffer {} ms)",
        output.device_name, output.sample_rate, output.channels, cli.gain, cli.buffer_ms
    );

    let use_http = cli.http || cli.usb;
    if cli.usb {
        let port_arg = format!("tcp:{}", cli.port);
        let status = Command::new("adb")
            .args(["reverse", &port_arg, &port_arg])
            .status()
            .context("failed to execute `adb reverse` (is adb installed and phone connected?)")?;
        if !status.success() {
            anyhow::bail!("`adb reverse {port_arg} {port_arg}` exited with {status}");
        }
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

    if use_http {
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
        axum_server::bind(addr)
            .serve(app.into_make_service())
            .await
            .context("HTTP server failed")?;
    } else {
        let tls_config = tls::load_or_generate_tls(lan_ip).await?;
        let host = lan_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let url = format!("https://{host}:{}", cli.port);
        println!("Listening on {url}");
        println!("Scan QR on your phone (accept the self-signed certificate once):");
        let _ = qr2term::print_qr(&url);

        axum_server::bind_rustls(addr, tls_config)
            .serve(app.into_make_service())
            .await
            .context("HTTPS server failed")?;
    }

    Ok(())
}
