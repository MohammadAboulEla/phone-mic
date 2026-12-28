use anyhow::{Context, Result};
use clap::Parser;
use phone_mic::{is_virtual_device_name, list_output_devices, platform, Config, Event, PhoneMic};
use std::path::Path;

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

    /// Seconds of silence before stopping the phone mic (0 disables)
    #[arg(long, default_value_t = 300)]
    idle_timeout: u64,
}

impl From<&Cli> for Config {
    fn from(cli: &Cli) -> Self {
        Self {
            device: cli.device.clone(),
            port: cli.port,
            http: cli.http,
            usb: cli.usb,
            gain: cli.gain,
            buffer_ms: cli.buffer_ms,
            idle_timeout_secs: cli.idle_timeout,
        }
    }
}

fn has_device_matching(needle: &str) -> bool {
    let needle = needle.to_lowercase();
    list_output_devices()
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

fn warn_audio_routing() {
    if let Ok(playback) = platform::windows::default_playback_device_name() {
        if playback.to_lowercase().contains("cable input") {
            println!(
                "Warning: default Windows playback device is '{playback}'. Switch it back to your speakers/headphones to avoid audio loopback."
            );
        }
    }
    if let Ok(capture) = platform::windows::default_capture_device_name() {
        if !capture.to_lowercase().contains("cable output") {
            println!(
                "Warning: default Windows recording device is '{capture}' (apps won't hear phone mic unless set to 'CABLE Output' or via --setup)."
            );
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.list {
        let devices = list_output_devices()?;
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

    let config = Config::from(&cli);
    let engine = PhoneMic::start(config).await?;
    let stats = engine.stats();

    println!(
        "Chosen output device: {} ({} Hz, {} ch, gain {:.2}x, buffer {} ms)",
        engine.device_name(),
        stats.sample_rate,
        engine.channels(),
        cli.gain,
        cli.buffer_ms
    );
    if cli.device.is_none() && !is_virtual_device_name(engine.device_name()) {
        println!(
            "Warning: no virtual audio cable found; fell back to default output device '{}'.",
            engine.device_name()
        );
    } else if engine.device_name().to_lowercase().contains("cable input") {
        warn_audio_routing();
    }

    let url = engine.url();
    if cli.usb {
        println!("USB tunnel active: open {url} on your phone");
    } else if cli.http {
        println!("Listening on {url}");
        println!("Note: mobile browsers require HTTPS for mic access unless using localhost/USB.");
    } else {
        println!("Listening on {url}");
        println!("Scan QR on your phone (accept the self-signed certificate once):");
        let _ = qr2term::print_qr(&url);
    }

    if cli.idle_timeout > 0 {
        println!("Idle auto-stop: {}s", cli.idle_timeout);
    }

    let mut events = engine.events();
    let device_rate = stats.sample_rate;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                break;
            }
            res = events.recv() => {
                match res {
                    Ok(Event::PhoneConnected) => {
                        let s = engine.stats();
                        let mode = if s.client_sample_rate == device_rate {
                            "passthrough, resampling inactive"
                        } else {
                            "resampling active"
                        };
                        println!(
                            "[MIC ON] Phone connected ({} Hz -> {} Hz, {mode})",
                            s.client_sample_rate, device_rate
                        );
                    }
                    Ok(Event::PhoneDisconnected) => {
                        println!("[MIC OFF] Phone disconnected");
                    }
                    Ok(Event::IdleStopped) => {
                        println!(
                            "\x07[MIC OFF] Mic stopped on phone after {}s of silence (tap Start Mic on phone to resume).",
                            cli.idle_timeout
                        );
                    }
                    Ok(Event::PhoneStoppedByPc) => {
                        println!("[MIC OFF] Phone mic stopped by PC");
                    }
                    Ok(Event::Error(msg)) => {
                        eprintln!("Error: {msg}");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        eprintln!("Warning: missed {n} engine events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    engine.stop().await;
    Ok(())
}
