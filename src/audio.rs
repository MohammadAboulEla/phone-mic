use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

/// Playback speed-up applied while draining an over-full jitter buffer (5% faster).
const CATCH_UP_SPEEDUP: f64 = 1.05;
/// Fade length used when audio stops (underrun) or resumes.
const FADE_MS: u32 = 5;
/// Soft limiter threshold; samples below it pass through unchanged.
const LIMITER_KNEE: f32 = 0.9;

const VIRTUAL_KEYWORDS: &[&str] = &["cable input", "audiorelay"];

/// Returns true if the device name matches one of the preferred virtual audio keywords.
pub fn is_virtual_device_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    VIRTUAL_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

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
        anyhow::bail!(
            "no output audio device matching '{q}' (run with --list to see available devices)"
        );
    }

    if let Ok(devices) = host.output_devices() {
        let mut named_devices: Vec<(String, Device)> = Vec::new();
        for device in devices {
            if let Ok(name) = device.name() {
                named_devices.push((name.to_lowercase(), device));
            }
        }
        for kw in VIRTUAL_KEYWORDS {
            if let Some(pos) = named_devices
                .iter()
                .position(|(lower, _)| lower.contains(kw))
            {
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

    host.default_output_device().context(
        "no output audio devices found on this system (check Windows Sound settings or run --list)",
    )
}

/// Stateful mono linear resampler converting `client_rate` to `device_rate`.
///
/// Also bounds latency: while the ring buffer is above `max_buffered_samples` it plays
/// slightly faster (by skipping interpolated positions) until the fill drops back to
/// `max_buffered_samples / 2` (the target), instead of dropping whole frames.
pub struct LinearResampler {
    client_rate: u32,
    device_rate: u32,
    step: f64,
    pos: f64,
    last_sample: f32,
    initialized: bool,
    catching_up: bool,
    skipped_acc: f64,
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
            catching_up: false,
            skipped_acc: 0.0,
        }
    }

    /// Returns true when client and device rates match (no rate conversion).
    pub fn is_passthrough(&self) -> bool {
        self.client_rate == self.device_rate
    }

    /// Resamples mono `f32` samples into the ring buffer and returns the number of input
    /// samples dropped (skipped during catch-up or lost because the ring was full).
    pub fn push_resampled(
        &mut self,
        input: &[f32],
        prod: &mut HeapProd<f32>,
        max_buffered_samples: usize,
    ) -> u64 {
        let Some(&last_input) = input.last() else {
            return 0;
        };

        // Hysteresis: start catching up above the ceiling, stop once back at the target.
        let occupied = prod.occupied_len();
        if occupied > max_buffered_samples {
            self.catching_up = true;
        } else if occupied <= max_buffered_samples / 2 {
            self.catching_up = false;
        }

        if self.is_passthrough() && !self.catching_up {
            let pushed = prod.push_slice(input);
            self.last_sample = last_input;
            self.initialized = true;
            self.pos = 0.0;
            return (input.len() - pushed) as u64;
        }

        let step = if self.catching_up {
            self.step * CATCH_UP_SPEEDUP
        } else {
            self.step
        };

        if !self.initialized {
            self.last_sample = input[0];
            self.pos = 0.0;
            self.initialized = true;
        }

        let len = input.len() as f64;
        let mut produced = 0u64;
        let mut dropped = 0u64;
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
                // Ring full: discard the rest of this frame but keep only the fractional
                // phase, so the next frame starts cleanly instead of replaying stale positions.
                dropped += (len - self.pos).ceil() as u64;
                self.pos = self.pos.fract();
                break;
            }
            produced += 1;
            self.pos += step;
        }
        if self.pos >= len {
            self.pos -= len;
        }

        // Account for input skipped by the catch-up speed-up.
        self.skipped_acc += produced as f64 * (step - self.step);
        let skipped = self.skipped_acc.floor();
        self.skipped_acc -= skipped;

        self.last_sample = last_input;
        dropped + skipped as u64
    }
}

/// Cheap soft limiter: linear below `LIMITER_KNEE`, tanh-shaped above it, never exceeds 1.0.
pub fn soft_limit(x: f32) -> f32 {
    let magnitude = x.abs();
    if magnitude <= LIMITER_KNEE {
        return x;
    }
    let headroom = 1.0 - LIMITER_KNEE;
    let over = (magnitude - LIMITER_KNEE) / headroom;
    (LIMITER_KNEE + headroom * over.tanh()).copysign(x)
}

/// Output-side jitter buffer state: prefill gating plus fade-out/fade-in around underruns.
pub struct Playback {
    prefill: usize,
    primed: bool,
    envelope: f32,
    fade_step: f32,
    held: f32,
}

impl Playback {
    /// Creates a playback state that waits for `prefill` buffered samples before playing.
    pub fn new(sample_rate: u32, prefill: usize) -> Self {
        let fade_samples = (sample_rate * FADE_MS / 1000).max(1);
        Self {
            prefill: prefill.max(1),
            primed: false,
            envelope: 0.0,
            fade_step: 1.0 / fade_samples as f32,
            held: 0.0,
        }
    }

    /// Called once per device callback with the current ring fill; arms playback once prefilled.
    pub fn begin_block(&mut self, available: usize) {
        if !self.primed && available >= self.prefill {
            self.primed = true;
        }
    }

    /// True while samples should be pulled from the ring buffer.
    pub fn is_primed(&self) -> bool {
        self.primed
    }

    /// Produces the next output sample. Returns `(sample, underrun_started)`.
    pub fn next(&mut self, input: Option<f32>) -> (f32, bool) {
        match input {
            Some(sample) => {
                self.envelope = (self.envelope + self.fade_step).min(1.0);
                self.held = sample;
                (sample * self.envelope, false)
            }
            None => {
                // Ramp the last real sample to zero instead of jumping, then wait for prefill again.
                let underrun_started = self.primed;
                self.primed = false;
                self.envelope = (self.envelope - self.fade_step).max(0.0);
                (self.held * self.envelope, underrun_started)
            }
        }
    }
}

/// Lock-free counters shared between the audio callback, the server and the caller.
#[derive(Default)]
pub struct Meters {
    pub underruns: AtomicU64,
    pub dropped_samples: AtomicU64,
    pub input_level_bits: AtomicU32,
    pub buffered_samples: AtomicUsize,
    pub connected: AtomicBool,
    pub muted: AtomicBool,
    pub client_sample_rate: AtomicU32,
}

/// Metadata returned when the dedicated audio thread opens the output stream.
pub struct AudioSession {
    pub sample_rate: u32,
    pub channels: u16,
    pub device_name: String,
    pub producer: Arc<Mutex<HeapProd<f32>>>,
    pub target_buffer_samples: usize,
    pub max_buffered_samples: usize,
    pub meters: Arc<Meters>,
    pub gain_bits: Arc<AtomicU32>,
    stop_tx: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl AudioSession {
    /// Updates the output gain at runtime (lock-free).
    pub fn set_gain(&self, gain: f32) {
        self.gain_bits
            .store(sanitize_gain(gain).to_bits(), Ordering::Relaxed);
    }

    /// Signals the audio thread to drop the stream and waits for it to exit.
    pub fn stop(&mut self) {
        let _ = self.stop_tx.send(());
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Opens the output stream on a dedicated thread (since `cpal::Stream` is `!Send`).
pub fn start_audio_thread(
    device_query: Option<String>,
    gain: f32,
    buffer_ms: u32,
    on_error: Arc<dyn Fn(String) + Send + Sync>,
) -> Result<AudioSession> {
    let (init_tx, init_rx) = mpsc::sync_channel::<Result<AudioThreadInit>>(1);
    let (stop_tx, stop_rx) = mpsc::channel::<()>();

    let thread = thread::Builder::new()
        .name("phone-mic-audio".to_string())
        .spawn(move || {
            let init = (|| -> Result<(AudioOutput, AudioThreadInit)> {
                let device = select_output_device(device_query.as_deref())?;
                let output = AudioOutput::start(device, gain, buffer_ms, on_error)?;
                let info = AudioThreadInit {
                    sample_rate: output.sample_rate,
                    channels: output.channels,
                    device_name: output.device_name.clone(),
                    producer: output.producer.clone(),
                    target_buffer_samples: output.target_buffer_samples,
                    max_buffered_samples: output.max_buffered_samples,
                    meters: output.meters.clone(),
                    gain_bits: output.gain_bits.clone(),
                };
                Ok((output, info))
            })();

            match init {
                Ok((_output, info)) => {
                    let _ = init_tx.send(Ok(info));
                    let _ = stop_rx.recv();
                }
                Err(err) => {
                    let _ = init_tx.send(Err(err));
                }
            }
        })
        .context("failed to spawn audio thread")?;

    let info = match init_rx.recv() {
        Ok(Ok(info)) => info,
        Ok(Err(err)) => {
            let _ = thread.join();
            return Err(err);
        }
        Err(_) => {
            let _ = thread.join();
            anyhow::bail!("audio thread terminated before initialization");
        }
    };

    Ok(AudioSession {
        sample_rate: info.sample_rate,
        channels: info.channels,
        device_name: info.device_name,
        producer: info.producer,
        target_buffer_samples: info.target_buffer_samples,
        max_buffered_samples: info.max_buffered_samples,
        meters: info.meters,
        gain_bits: info.gain_bits,
        stop_tx,
        thread: Some(thread),
    })
}

struct AudioThreadInit {
    sample_rate: u32,
    channels: u16,
    device_name: String,
    producer: Arc<Mutex<HeapProd<f32>>>,
    target_buffer_samples: usize,
    max_buffered_samples: usize,
    meters: Arc<Meters>,
    gain_bits: Arc<AtomicU32>,
}

/// Manages the active `cpal` output stream and lock-free mono ring buffer.
pub struct AudioOutput {
    _stream: Stream,
    pub sample_rate: u32,
    pub channels: u16,
    pub device_name: String,
    pub producer: Arc<Mutex<HeapProd<f32>>>,
    pub target_buffer_samples: usize,
    pub max_buffered_samples: usize,
    pub meters: Arc<Meters>,
    gain_bits: Arc<AtomicU32>,
}

impl AudioOutput {
    /// Opens the selected output device and starts playback from a lock-free ring buffer.
    pub fn start(
        device: Device,
        gain: f32,
        buffer_ms: u32,
        on_error: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self> {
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
        let gain_bits = Arc::new(AtomicU32::new(sanitize_gain(gain).to_bits()));
        let meters = Arc::new(Meters::default());
        // Prefill equals the target, so steady-state latency is ~buffer_ms (no hidden extra).
        let playback = Playback::new(sample_rate, target_buffer_samples);

        let ctx = CallbackContext {
            channels: channels as usize,
            cons,
            gain_bits: gain_bits.clone(),
            meters: meters.clone(),
            playback,
            on_error,
        };
        let stream = match sample_format {
            SampleFormat::F32 => build_stream::<f32>(&device, &stream_config, ctx)?,
            SampleFormat::I16 => build_stream::<i16>(&device, &stream_config, ctx)?,
            SampleFormat::U16 => build_stream::<u16>(&device, &stream_config, ctx)?,
            other => anyhow::bail!("unsupported sample format: {other:?}"),
        };
        stream
            .play()
            .context("failed to start audio output stream")?;

        Ok(Self {
            _stream: stream,
            sample_rate,
            channels,
            device_name,
            producer: Arc::new(Mutex::new(prod)),
            target_buffer_samples,
            max_buffered_samples,
            meters,
            gain_bits,
        })
    }
}

fn sanitize_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.max(0.0)
    } else {
        1.0
    }
}

/// State moved into the real-time audio callback.
struct CallbackContext {
    channels: usize,
    cons: HeapCons<f32>,
    gain_bits: Arc<AtomicU32>,
    meters: Arc<Meters>,
    playback: Playback,
    on_error: Arc<dyn Fn(String) + Send + Sync>,
}

fn build_stream<T>(device: &Device, config: &StreamConfig, ctx: CallbackContext) -> Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let CallbackContext {
        channels,
        mut cons,
        gain_bits,
        meters,
        mut playback,
        on_error,
    } = ctx;
    let err_fn = move |err| on_error(format!("audio stream error: {err}"));

    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            let gain = if meters.muted.load(Ordering::Relaxed) {
                0.0
            } else {
                f32::from_bits(gain_bits.load(Ordering::Relaxed))
            };
            let occupied = cons.occupied_len();
            meters.buffered_samples.store(occupied, Ordering::Relaxed);
            playback.begin_block(occupied);
            for frame in data.chunks_mut(channels) {
                let input = if playback.is_primed() {
                    cons.try_pop()
                } else {
                    None
                };
                let (sample, underrun_started) = playback.next(input);
                if underrun_started {
                    meters.underruns.fetch_add(1, Ordering::Relaxed);
                }
                frame.fill(T::from_sample(soft_limit(sample * gain)));
            }
        },
        err_fn,
        None,
    )?;

    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_same_rate_passthrough() {
        let mut r = LinearResampler::new(48_000, 48_000);
        assert!(r.is_passthrough());

        let rb = HeapRb::<f32>::new(4096);
        let (mut prod, mut cons) = rb.split();
        let input: Vec<f32> = (0..480).map(|i| (i as f32 / 480.0) * 0.5).collect();
        let dropped = r.push_resampled(&input, &mut prod, 2048);
        assert_eq!(dropped, 0);

        let out: Vec<f32> = std::iter::from_fn(|| cons.try_pop()).collect();
        assert_eq!(out, input);
    }

    #[test]
    fn resampler_44100_to_48000_length_ratio() {
        let mut r = LinearResampler::new(44_100, 48_000);
        assert!(!r.is_passthrough());

        let rb = HeapRb::<f32>::new(16_384);
        let (mut prod, mut cons) = rb.split();

        let mut total_out = 0usize;
        let chunk: Vec<f32> = (0..441).map(|i| (i as f32 * 0.01).sin()).collect();
        for _ in 0..10 {
            let dropped = r.push_resampled(&chunk, &mut prod, 16_384);
            assert_eq!(dropped, 0);
            while cons.try_pop().is_some() {
                total_out += 1;
            }
        }

        // 4410 samples at 44.1 kHz -> ~4800 samples at 48 kHz.
        assert!(
            (total_out as isize - 4800).abs() <= 2,
            "expected ~4800 samples, got {total_out}"
        );
    }

    #[test]
    fn resampler_overflow_catches_up_smoothly() {
        let mut r = LinearResampler::new(48_000, 48_000);
        let rb = HeapRb::<f32>::new(4096);
        let (mut prod, mut cons) = rb.split();

        let max_buffered = 1000;
        // Prefill above max_buffered to trigger catch-up mode, then push a ramp and drain the prefill.
        let prefill = vec![0.0f32; max_buffered + 10];
        assert_eq!(prod.push_slice(&prefill), prefill.len());
        let input: Vec<f32> = (1..=480).map(|i| i as f32 / 480.0).collect();
        let dropped = r.push_resampled(&input, &mut prod, max_buffered);
        assert!(dropped > 0);

        for _ in 0..prefill.len() {
            assert!(cons.try_pop().is_some());
        }
        let pushed: Vec<f32> = std::iter::from_fn(|| cons.try_pop()).collect();
        // Catch-up plays at 1.05x, so ~480 / 1.05 = 457 samples are pushed.
        assert!(
            pushed.len() > 400 && pushed.len() < 480,
            "pushed={}",
            pushed.len()
        );
        // Ramp stays monotonic and continuous without big jumps.
        for w in pushed.windows(2) {
            assert!(w[1] >= w[0], "non-monotonic: {} -> {}", w[0], w[1]);
            assert!((w[1] - w[0]).abs() < 0.02, "jump: {} -> {}", w[0], w[1]);
        }
    }

    #[test]
    fn resampler_ring_full_preserves_phase_without_negative_drift() {
        let mut r = LinearResampler::new(44_100, 48_000);
        let rb = HeapRb::<f32>::new(100);
        let (mut prod, mut cons) = rb.split();

        let input: Vec<f32> = (0..200).map(|i| i as f32 / 200.0).collect();
        let dropped = r.push_resampled(&input, &mut prod, 1000);
        assert!(dropped > 0);
        assert_eq!(prod.occupied_len(), 100);

        // Drain the ring, then push a smaller frame that fits; pos must stay in [0, 1).
        while cons.try_pop().is_some() {}
        let next_input: Vec<f32> = (0..80).map(|i| i as f32 / 80.0).collect();
        let dropped2 = r.push_resampled(&next_input, &mut prod, 1000);
        assert_eq!(dropped2, 0);
        assert!(prod.occupied_len() >= 85 && prod.occupied_len() <= 89);
    }

    #[test]
    fn soft_limit_properties() {
        for &x in &[-0.9f32, -0.5, 0.0, 0.5, 0.9] {
            assert_eq!(soft_limit(x), x);
        }
        let mut prev = -1.0f32;
        for i in -50..=50 {
            let x = i as f32 * 0.1;
            let y = soft_limit(x);
            assert!(y.abs() <= 1.0, "soft_limit({x}) = {y} exceeded 1.0");
            if x.abs() <= 1.5 {
                assert!(y.abs() < 1.0, "soft_limit({x}) = {y} reached 1.0");
            }
            assert!(y >= prev, "not monotonic at {x}");
            assert!(
                (y + soft_limit(-x)).abs() < 1e-6,
                "not odd-symmetric at {x}"
            );
            prev = y;
        }
    }

    #[test]
    fn playback_prefill_and_fade_on_underrun() {
        let sample_rate = 48_000;
        let prefill = 10;
        let fade_samples = (sample_rate * FADE_MS / 1000) as usize; // 240
        let mut pb = Playback::new(sample_rate, prefill);

        // Silent until prefill is reached.
        pb.begin_block(prefill - 1);
        assert!(!pb.is_primed());
        let (s, underrun) = pb.next(None);
        assert_eq!(s, 0.0);
        assert!(!underrun);

        // Once prefilled, fades in to full level over ~5 ms.
        pb.begin_block(prefill);
        assert!(pb.is_primed());
        let mut last = 0.0f32;
        for _ in 0..fade_samples {
            let (s, underrun) = pb.next(Some(0.8));
            assert!(!underrun);
            assert!(s > last);
            last = s;
        }
        let (full, _) = pb.next(Some(0.8));
        assert!((full - 0.8).abs() < 1e-5);

        // Underrun: triggers once, then ramps held sample down to 0.0.
        let (s1, u1) = pb.next(None);
        assert!(u1);
        assert!(!pb.is_primed());
        assert!(s1 < 0.8 && s1 > 0.0);

        let mut prev = s1;
        for _ in 1..fade_samples {
            let (s, u) = pb.next(None);
            assert!(!u);
            assert!(s <= prev);
            prev = s;
        }
        let (zero, _) = pb.next(None);
        assert_eq!(zero, 0.0);

        // Re-prefills and fades back in.
        pb.begin_block(prefill);
        assert!(pb.is_primed());
        let (resumed, u) = pb.next(Some(0.5));
        assert!(!u);
        assert!(resumed > 0.0 && resumed < 0.5);
    }
}
