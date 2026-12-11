use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

const VIRTUAL_KEYWORDS: &[&str] = &["cable input", "audiorelay", "virtual"];

/// Lists all available output audio device names on the default host.
pub fn list_output_devices() -> Result<Vec<String>> {
    let host = cpal::default_host();
    let devices = host
        .output_devices()
        .context("failed to enumerate output audio devices")?;
    let mut names = Vec::new();
    for device in devices {
        if let Ok(name) = device.name() {
            names.push(name);
        }
    }
    Ok(names)
}

/// Selects an output device by case-insensitive substring match, or auto-prefers a virtual audio device.
pub fn select_output_device(query: Option<&str>) -> Result<Device> {
    let host = cpal::default_host();

    if let Some(q) = query {
        let q_lower = q.to_lowercase();
        let devices = host
            .output_devices()
            .context("failed to enumerate output audio devices")?;
        for device in devices {
            if let Ok(name) = device.name() {
                if name.to_lowercase().contains(&q_lower) {
                    return Ok(device);
                }
            }
        }
        anyhow::bail!("no output audio device matching '{q}'");
    }

    if let Ok(devices) = host.output_devices() {
        let mut named_devices: Vec<(String, Device)> = Vec::new();
        for device in devices {
            if let Ok(name) = device.name() {
                named_devices.push((name.to_lowercase(), device));
            }
        }
        for kw in VIRTUAL_KEYWORDS {
            if let Some(pos) = named_devices.iter().position(|(lower, _)| lower.contains(kw)) {
                return Ok(named_devices.swap_remove(pos).1);
            }
        }
        if let Some(dev) = host.default_output_device() {
            return Ok(dev);
        }
        if let Some((_, dev)) = named_devices.into_iter().next() {
            return Ok(dev);
        }
    }

    host.default_output_device()
        .context("no default output audio device found")
}

/// Stateful mono linear resampler converting `client_rate` to `device_rate`.
pub struct LinearResampler {
    client_rate: u32,
    device_rate: u32,
    step: f64,
    pos: f64,
    last_sample: f32,
    initialized: bool,
}

impl LinearResampler {
    /// Creates a new resampler from `client_rate` to `device_rate`.
    pub fn new(client_rate: u32, device_rate: u32) -> Self {
        let client_rate = client_rate.max(1);
        let device_rate = device_rate.max(1);
        Self {
            client_rate,
            device_rate,
            step: client_rate as f64 / device_rate as f64,
            pos: 0.0,
            last_sample: 0.0,
            initialized: false,
        }
    }

    /// Resamples mono `f32` samples and pushes them into the ring buffer, dropping excess on drift.
    pub fn push_resampled(
        &mut self,
        input: &[f32],
        prod: &mut HeapProd<f32>,
        max_buffered_samples: usize,
    ) {
        if input.is_empty() {
            return;
        }

        if prod.occupied_len() > max_buffered_samples {
            // Drop incoming frame when buffer drifts above target ceiling to keep latency bounded.
            self.last_sample = *input.last().unwrap_or(&0.0);
            return;
        }

        if self.client_rate == self.device_rate {
            for &sample in input {
                let _ = prod.try_push(sample);
            }
            self.last_sample = *input.last().unwrap_or(&0.0);
            self.initialized = true;
            return;
        }

        if !self.initialized {
            self.last_sample = input[0];
            self.pos = 0.0;
            self.initialized = true;
        }

        let len = input.len() as f64;
        while self.pos < len {
            let idx = self.pos.floor() as isize;
            let frac = (self.pos - idx as f64) as f32;
            let s0 = if idx <= 0 {
                self.last_sample
            } else {
                input[(idx - 1) as usize]
            };
            let s1 = input[idx.clamp(0, input.len() as isize - 1) as usize];
            let out = s0 + (s1 - s0) * frac;
            if prod.try_push(out).is_err() {
                break;
            }
            self.pos += self.step;
        }

        self.pos -= len;
        self.last_sample = *input.last().unwrap_or(&0.0);
    }
}

/// Manages the active `cpal` output stream and lock-free mono ring buffer.
pub struct AudioOutput {
    _stream: Stream,
    pub sample_rate: u32,
    pub channels: u16,
    pub device_name: String,
    pub producer: Arc<Mutex<HeapProd<f32>>>,
    pub max_buffered_samples: usize,
}

impl AudioOutput {
    /// Opens the selected output device and starts playback from a lock-free ring buffer.
    pub fn start(device: Device, gain: f32, buffer_ms: u32) -> Result<Self> {
        let device_name = device
            .name()
            .unwrap_or_else(|_| "Unknown Audio Device".to_string());
        let supported = device
            .default_output_config()
            .context("failed to query default output config")?;

        let sample_format = supported.sample_format();
        let sample_rate = supported.sample_rate().0;
        let channels = supported.channels();
        let stream_config: StreamConfig = supported.into();

        let target_buffer_samples =
            ((sample_rate as u64 * buffer_ms as u64) / 1000).max(480) as usize;
        let capacity = (target_buffer_samples * 4).max(4096);
        let max_buffered_samples = target_buffer_samples * 2;

        let rb = HeapRb::<f32>::new(capacity);
        let (prod, cons) = rb.split();
        let gain_bits = Arc::new(AtomicU32::new(gain.to_bits()));

        let stream = build_stream_for_format(
            &device,
            &stream_config,
            sample_format,
            channels as usize,
            cons,
            gain_bits,
        )?;
        stream.play().context("failed to start audio output stream")?;

        Ok(Self {
            _stream: stream,
            sample_rate,
            channels,
            device_name,
            producer: Arc::new(Mutex::new(prod)),
            max_buffered_samples,
        })
    }
}

fn build_stream_for_format(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    channels: usize,
    mut cons: HeapCons<f32>,
    gain_bits: Arc<AtomicU32>,
) -> Result<Stream> {
    let err_fn = |err| eprintln!("audio stream error: {err}");

    let stream = match format {
        SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _| {
                let gain = f32::from_bits(gain_bits.load(Ordering::Relaxed));
                for frame in data.chunks_mut(channels) {
                    let s = (cons.try_pop().unwrap_or(0.0) * gain).clamp(-1.0, 1.0);
                    frame.fill(s);
                }
            },
            err_fn,
            None,
        )?,
        SampleFormat::I16 => device.build_output_stream(
            config,
            move |data: &mut [i16], _| {
                let gain = f32::from_bits(gain_bits.load(Ordering::Relaxed));
                for frame in data.chunks_mut(channels) {
                    let s = (cons.try_pop().unwrap_or(0.0) * gain).clamp(-1.0, 1.0);
                    let v = (s * i16::MAX as f32) as i16;
                    frame.fill(v);
                }
            },
            err_fn,
            None,
        )?,
        SampleFormat::U16 => device.build_output_stream(
            config,
            move |data: &mut [u16], _| {
                let gain = f32::from_bits(gain_bits.load(Ordering::Relaxed));
                for frame in data.chunks_mut(channels) {
                    let s = (cons.try_pop().unwrap_or(0.0) * gain).clamp(-1.0, 1.0);
                    let v = ((s * 0.5 + 0.5) * u16::MAX as f32) as u16;
                    frame.fill(v);
                }
            },
            err_fn,
            None,
        )?,
        other => anyhow::bail!("unsupported sample format: {other:?}"),
    };

    Ok(stream)
}
