/// Configuration for the [`crate::PhoneMic`] engine.
#[derive(Debug, Clone)]
pub struct Config {
    /// Output device name substring (auto-detects virtual cable if `None`).
    pub device: Option<String>,
    /// Port to listen on.
    pub port: u16,
    /// Use plain HTTP instead of HTTPS.
    pub http: bool,
    /// Run `adb reverse` and start in HTTP mode for USB tethering.
    pub usb: bool,
    /// Gain multiplier applied to incoming microphone audio.
    pub gain: f32,
    /// Target jitter buffer size in milliseconds.
    pub buffer_ms: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device: None,
            port: 8443,
            http: false,
            usb: false,
            gain: 1.0,
            buffer_ms: 60,
        }
    }
}
