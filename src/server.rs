use crate::audio::{LinearResampler, Meters};
use crate::Event;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::header;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::Router;
use ringbuf::traits::Observer;
use ringbuf::HeapProd;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const INDEX_HTML: &str = include_str!("../web/index.html");
/// RMS threshold above which audio counts as speech (ignoring room/fan noise).
const IDLE_RMS_THRESHOLD: f32 = 0.015;
/// Active frames (~50 ms at 10 ms/frame) required to reset the idle timer.
const IDLE_VOICE_FRAMES: u32 = 5;
/// Silence gap tolerated between active frames before resetting the frame counter.
const IDLE_VOICE_GAP_MS: u64 = 150;

/// Control command sent from the PC engine to the active phone WebSocket session.
#[derive(Debug, Clone, Copy)]
pub enum ControlCmd {
    Stop(&'static str),
    Mute(bool),
}

/// Shared server state passed to HTTP and WebSocket handlers.
#[derive(Clone)]
pub struct AppState {
    pub producer: Arc<Mutex<HeapProd<f32>>>,
    pub device_sample_rate: u32,
    pub max_buffered_samples: usize,
    pub active_session: Arc<AtomicU64>,
    pub meters: Arc<Meters>,
    pub events: broadcast::Sender<Event>,
    pub idle_timeout_secs: Arc<AtomicU64>,
    pub control_tx: broadcast::Sender<ControlCmd>,
}

#[derive(Serialize)]
struct ServerStopMsg {
    #[serde(rename = "type")]
    msg_type: &'static str,
    reason: &'static str,
}

#[derive(Serialize)]
struct ServerMuteMsg {
    #[serde(rename = "type")]
    msg_type: &'static str,
    muted: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerConfigMsg {
    #[serde(rename = "type")]
    msg_type: &'static str,
    sample_rate: u32,
    muted: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientInitMsg {
    #[serde(rename = "type")]
    msg_type: String,
    sample_rate: u32,
}

/// Builds the Axum router serving the embedded mobile UI and `/ws` audio stream.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/ws", get(ws_handler))
        .with_state(state)
}

async fn index_handler() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Html(INDEX_HTML))
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let session_id = state.active_session.fetch_add(1, Ordering::SeqCst) + 1;

    let cfg = ServerConfigMsg {
        msg_type: "config",
        sample_rate: state.device_sample_rate,
        muted: state.meters.muted.load(Ordering::Relaxed),
    };
    if let Ok(json) = serde_json::to_string(&cfg) {
        if socket.send(Message::Text(json)).await.is_err() {
            return;
        }
    }

    let mut resampler = LinearResampler::new(state.device_sample_rate, state.device_sample_rate);
    let mut pcm_buf: Vec<f32> = Vec::with_capacity(1024);
    let mut initialized = false;
    let mut remote_stopped = false;
    let mut last_voice = Instant::now();
    let mut voice_frames: u32 = 0;
    let mut last_loud_frame: Option<Instant> = None;
    let mut prev_timeout = state.idle_timeout_secs.load(Ordering::Relaxed);
    let mut idle_tick = tokio::time::interval(Duration::from_secs(1));
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ping_tick = tokio::time::interval(Duration::from_secs(20));
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut control_rx = state.control_tx.subscribe();

    loop {
        tokio::select! {
            maybe_msg = socket.recv() => {
                let Some(Ok(msg)) = maybe_msg else {
                    break;
                };
                if state.active_session.load(Ordering::SeqCst) != session_id {
                    break;
                }

                match msg {
                    Message::Text(text) => {
                        if let Ok(init) = serde_json::from_str::<ClientInitMsg>(&text) {
                            if init.msg_type == "init" && init.sample_rate > 0 {
                                resampler =
                                    LinearResampler::new(init.sample_rate, state.device_sample_rate);
                                state
                                    .meters
                                    .client_sample_rate
                                    .store(init.sample_rate, Ordering::Relaxed);
                                state.meters.connected.store(true, Ordering::Relaxed);
                                last_voice = Instant::now();
                                voice_frames = 0;
                                last_loud_frame = None;
                                initialized = true;
                                let _ = state.events.send(Event::PhoneConnected);
                            }
                        }
                    }
                    Message::Binary(bytes) => {
                        pcm_buf.clear();
                        let mut sum_sq = 0.0f32;
                        for chunk in bytes.as_chunks::<2>().0 {
                            let sample = i16::from_le_bytes(*chunk) as f32 / 32768.0;
                            sum_sq += sample * sample;
                            pcm_buf.push(sample);
                        }
                        let rms = if pcm_buf.is_empty() {
                            0.0
                        } else {
                            (sum_sq / pcm_buf.len() as f32).sqrt()
                        };
                        let now = Instant::now();
                        if rms >= IDLE_RMS_THRESHOLD {
                            voice_frames = voice_frames.saturating_add(1);
                            last_loud_frame = Some(now);
                            if voice_frames >= IDLE_VOICE_FRAMES {
                                last_voice = now;
                                voice_frames = 0;
                            }
                        } else if last_loud_frame.is_some_and(|t| {
                            now.duration_since(t) >= Duration::from_millis(IDLE_VOICE_GAP_MS)
                        }) {
                            voice_frames = 0;
                            last_loud_frame = None;
                        }
                        state
                            .meters
                            .input_level_bits
                            .store(rms.to_bits(), Ordering::Relaxed);

                        if let Ok(mut prod) = state.producer.lock() {
                            let dropped = resampler.push_resampled(
                                &pcm_buf,
                                &mut prod,
                                state.max_buffered_samples,
                            );
                            state
                                .meters
                                .buffered_samples
                                .store(prod.occupied_len(), Ordering::Relaxed);
                            if dropped > 0 {
                                state
                                    .meters
                                    .dropped_samples
                                    .fetch_add(dropped, Ordering::Relaxed);
                            }
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            _ = idle_tick.tick(), if initialized => {
                if state.meters.muted.load(Ordering::Relaxed) {
                    last_voice = Instant::now();
                    continue;
                }
                let timeout = state.idle_timeout_secs.load(Ordering::Relaxed);
                if timeout > 0 && prev_timeout == 0 {
                    last_voice = Instant::now();
                }
                prev_timeout = timeout;
                if timeout > 0 && last_voice.elapsed() >= Duration::from_secs(timeout) {
                    if let Ok(json) = serde_json::to_string(&ServerStopMsg {
                        msg_type: "stop",
                        reason: "idle",
                    }) {
                        let _ = socket.send(Message::Text(json)).await;
                    }
                    let _ = socket
                        .send(Message::Close(Some(CloseFrame {
                            code: 4000,
                            reason: Cow::Borrowed("idle"),
                        })))
                        .await;
                    remote_stopped = true;
                    let _ = state.events.send(Event::IdleStopped);
                    break;
                }
            }
            _ = ping_tick.tick(), if initialized => {
                if socket.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
            }
            Ok(cmd) = control_rx.recv() => {
                match cmd {
                    ControlCmd::Mute(muted) => {
                        if muted {
                            state.meters.input_level_bits.store(0, Ordering::Relaxed);
                        } else {
                            last_voice = Instant::now();
                        }
                        if let Ok(json) = serde_json::to_string(&ServerMuteMsg {
                            msg_type: "mute",
                            muted,
                        }) {
                            if socket.send(Message::Text(json)).await.is_err() {
                                break;
                            }
                        }
                    }
                    ControlCmd::Stop(reason) => {
                        if let Ok(json) = serde_json::to_string(&ServerStopMsg {
                            msg_type: "stop",
                            reason,
                        }) {
                            let _ = socket.send(Message::Text(json)).await;
                        }
                        let close_code = if reason == "shutdown" { 4002 } else { 4001 };
                        let _ = socket
                            .send(Message::Close(Some(CloseFrame {
                                code: close_code,
                                reason: Cow::Borrowed(reason),
                            })))
                            .await;
                        remote_stopped = true;
                        if reason != "shutdown" {
                            let _ = state.events.send(Event::PhoneStoppedByPc);
                        }
                        break;
                    }
                }
            }
        }
    }

    if state.active_session.load(Ordering::SeqCst) == session_id {
        state.meters.connected.store(false, Ordering::Relaxed);
        state.meters.input_level_bits.store(0, Ordering::Relaxed);
        state.meters.client_sample_rate.store(0, Ordering::Relaxed);
        if initialized && !remote_stopped {
            let _ = state.events.send(Event::PhoneDisconnected);
        }
    }
}
