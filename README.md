# phone-mic

> [النسخة العربية](README.ar.md)

A lightweight Rust CLI that turns your phone's browser into a wireless (Wi-Fi) or wired (USB) microphone for Windows via WASAPI and a virtual audio cable.

## Prerequisites

1. **Rust toolchain** (`cargo`, `rustc`)
2. **A Windows virtual audio device** so Windows apps can see the incoming audio as a microphone:
   - [VB-CABLE](https://vb-audio.com/Cable/) (plays to `CABLE Input`, appears as mic `CABLE Output`), **or**
   - An existing virtual audio device (such as AudioRelay's virtual speaker/mic)
3. **Optional (for USB mode):** Android `adb` in `PATH` with USB Debugging enabled on your phone.

## Quick Start

### 1. Setup VB-CABLE (one-time)

- Download [VB-CABLE](https://vb-audio.com/Cable/) and extract the installer (`VBCABLE_Setup_x64.exe`) into `./vendor/` (or install it manually).
- Run setup (also runs automatically on first launch if `CABLE Input` is missing):

```powershell
cargo run --release -- --setup
```

- Launches the installer elevated if `CABLE Input` is missing, sets `CABLE Output` as your default Windows recording device, and warns if `CABLE Input` is set as your default playback device.

### 2. List audio output devices

```powershell
cargo run --release -- --list
```

### 3. Run over Wi-Fi (HTTPS + QR Code)

```powershell
cargo run --release
```

- Auto-selects an output device whose name contains `cable input` or `audiorelay` (falls back to the default output device with a warning).
- Prints a URL (e.g. `https://192.168.1.x:8443`) and a QR code in the terminal.
- Scan the QR code on your phone, accept the self-signed certificate warning once, and tap **Start Mic**.

> **Windows Firewall:** If your phone cannot reach the URL, allow `phone-mic.exe` (or port `8443/tcp`) through Windows Defender Firewall on Private networks.

### 4. Run over USB (Android, no HTTPS warning)

```powershell
cargo run --release -- --usb
```

- Runs `adb reverse tcp:8443 tcp:8443` and starts in plain HTTP mode (cleans up the tunnel on Ctrl+C).
- Open `http://localhost:8443` in your phone's browser and tap **Start Mic**.

## CLI Options

| Flag | Default | Description |
| --- | --- | --- |
| `-l, --list` | `false` | List available output audio devices and exit |
| `--setup` | `false` | Check/install VB-CABLE from `./vendor/` and set `CABLE Output` as default mic |
| `-d, --device <NAME>` | Auto-detect | Output device name substring (case-insensitive) |
| `-p, --port <PORT>` | `8443` | Port to listen on |
| `--http` | `false` | Use plain HTTP instead of HTTPS |
| `--usb` | `false` | Run `adb reverse` and start in HTTP mode for USB |
| `-g, --gain <FLOAT>` | `1.0` | Gain multiplier applied to incoming mic audio |
| `-b, --buffer-ms <U32>` | `60` | Target jitter buffer size in milliseconds |

## Examples

```powershell
# Pick a specific output device and boost gain
cargo run --release -- --device "CABLE Input" --gain 1.5

# Lower buffer for less latency on a strong Wi-Fi or USB connection
cargo run --release -- --usb --buffer-ms 30

# Build a standalone release binary (target\release\phone-mic.exe)
cargo build --release
```

## Notes

- Self-signed TLS certificates are cached in `%LOCALAPPDATA%\phone-mic` and automatically regenerated if your PC's LAN IP changes.
- In the phone browser, you can toggle **Noise Suppression**, **Auto Gain**, and **Echo Cancellation** before tapping **Start Mic**, and use **Add to Home Screen** for quick access.
