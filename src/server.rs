use crate::audio::{LinearResampler, Meters};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::Router;
use ringbuf::HeapProd;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const INDEX_HTML: &str = include_str!("../web/index.html");

/// Shared server state passed to HTTP and WebSocket handlers.
#[derive(Clone)]
pub struct AppState {
    pub producer: Arc<Mutex<HeapProd<f32>>>,
    pub device_sample_rate: u32,
    pub max_buffered_samples: usize,
    pub active_session: Arc<AtomicU64>,
    pub meters: Arc<Meters>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerConfigMsg {
    #[serde(rename = "type")]
    msg_type: &'static str,
    sample_rate: u32,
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

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let session_id = state.active_session.fetch_add(1, Ordering::SeqCst) + 1;
    println!("Phone connected (session #{session_id})");

    let cfg = ServerConfigMsg {
        msg_type: "config",
        sample_rate: state.device_sample_rate,
    };
    if let Ok(json) = serde_json::to_string(&cfg) {
        if socket.send(Message::Text(json)).await.is_err() {
            return;
        }
    }

    let mut resampler = LinearResampler::new(state.device_sample_rate, state.device_sample_rate);
    let mut pcm_buf: Vec<f32> = Vec::with_capacity(1024);

    while let Some(Ok(msg)) = socket.recv().await {
        if state.active_session.load(Ordering::SeqCst) != session_id {
            println!("Session #{session_id} superseded by newer connection");
            break;
        }

        match msg {
            Message::Text(text) => {
                if let Ok(init) = serde_json::from_str::<ClientInitMsg>(&text) {
                    if init.msg_type == "init" && init.sample_rate > 0 {
                        resampler =
                            LinearResampler::new(init.sample_rate, state.device_sample_rate);
                        println!(
                            "Session #{session_id} stream: {} Hz -> {} Hz ({})",
                            init.sample_rate,
                            state.device_sample_rate,
                            if resampler.is_passthrough() {
                                "passthrough, resampling inactive"
                            } else {
                                "resampling active"
                            }
                        );
                    }
                }
            }
            Message::Binary(bytes) => {
                pcm_buf.clear();
                for chunk in bytes.as_chunks::<2>().0 {
                    let sample = i16::from_le_bytes(*chunk) as f32 / 32768.0;
                    pcm_buf.push(sample);
                }
                if let Ok(mut prod) = state.producer.lock() {
                    let dropped =
                        resampler.push_resampled(&pcm_buf, &mut prod, state.max_buffered_samples);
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

    println!("Phone disconnected (session #{session_id})");
}
