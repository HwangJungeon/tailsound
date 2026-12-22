//! HTTP server: the player page, Opus or FLAC over WebSocket (live, sync
//! control), an MP3 HTTP stream (compatibility mode) and a QR page for moving
//! the URL to the phone. Every route but the static decoder scripts needs the
//! access key (?k=).

use crate::encode::{preset_index, PRESETS, RATE};
use crate::Shared;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use bytes::Bytes;
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

const INDEX: &str = include_str!("../web/index.html");
const OPUS_DECODER: &str = include_str!("../web/opus-decoder.min.js");
const FLAC_DECODER: &str = include_str!("../web/flac-decoder.min.js");

type App = Arc<Shared>;

#[derive(Deserialize)]
pub struct Params {
    k: Option<String>,
    q: Option<String>,
}

fn ok(app: &App, p: &Params) -> bool {
    p.k.as_deref() == Some(app.key().as_str())
}

fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, Html("<meta charset=utf-8><p>접근 키가 없거나 틀렸습니다.</p>")).into_response()
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/opus-decoder.min.js", get(|| async { script(OPUS_DECODER) }))
        .route("/flac-decoder.min.js", get(|| async { script(FLAC_DECODER) }))
        .route("/ws", get(ws))
        .route("/mp3", get(mp3))
        .route("/status", get(status))
        .route("/qr", get(qr))
        .with_state(app)
}

fn script(js: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "max-age=86400")], js)
        .into_response()
}

async fn index(State(app): State<App>, Query(p): Query<Params>) -> Response {
    if !ok(&app, &p) {
        return forbidden();
    }
    ([(header::CACHE_CONTROL, "no-store")], Html(INDEX)).into_response()
}

async fn status(State(app): State<App>, Query(p): Query<Params>) -> Response {
    if !ok(&app, &p) {
        return forbidden();
    }
    let (device, rate, sound) = {
        let s = app.status.lock().unwrap();
        (s.device.clone(), s.rate, s.last_sound.map(|t| t.elapsed() < Duration::from_secs(2)).unwrap_or(false))
    };
    Json(serde_json::json!({
        "device": device,
        "rate": rate,
        "sound": sound,
        "listeners": app.hub.listeners(),
        "paused": app.paused.load(Ordering::Relaxed),
        "lossless": app.lossless.load(Ordering::Relaxed),
    }))
    .into_response()
}

/// QR code of the phone URL, opened on the PC from the tray.
async fn qr(State(app): State<App>, Query(p): Query<Params>) -> Response {
    if !ok(&app, &p) {
        return forbidden();
    }
    let url = app.phone_url().unwrap_or_default();
    let svg = qrcode::QrCode::new(url.as_bytes())
        .map(|c| c.render::<qrcode::render::svg::Color>().min_dimensions(280, 280).quiet_zone(true).build())
        .unwrap_or_default();
    let html = format!(
        r#"<!DOCTYPE html><html lang="ko"><meta charset="utf-8"><title>PC 소리 - 폰으로 주소 옮기기</title>
<style>body{{margin:0;background:#f6f1e8;color:#3c3c3c;font:16px/1.5 "Malgun Gothic",sans-serif;display:flex;justify-content:center}}
main{{max-width:520px;padding:32px 16px;text-align:center}}.qr{{background:#fff;border:1px solid #e6dfd2;border-radius:14px;padding:16px;display:inline-block}}
code{{display:block;word-break:break-all;background:#fff;border:1px solid #e6dfd2;border-radius:10px;padding:10px;margin-top:14px;font-size:14px}}p{{color:#7a7468;font-size:14px}}</style>
<main><h2>폰 카메라로 찍으세요</h2><div class="qr">{svg}</div><code>{url}</code>
<p>폰에서 Tailscale이 켜져 있어야 열립니다. 이 주소에는 접근 키가 들어 있으니 남에게 보이지 마세요.</p></main></html>"#
    );
    ([(header::CACHE_CONTROL, "no-store")], Html(html)).into_response()
}

async fn ws(State(app): State<App>, Query(p): Query<Params>, up: WebSocketUpgrade) -> Response {
    if !ok(&app, &p) {
        return forbidden();
    }
    let q = p.q.clone();
    up.on_upgrade(move |sock| live(sock, app, q))
}

async fn live(mut sock: WebSocket, app: App, q: Option<String>) {
    let want_lossless = q.as_deref() == Some("lossless");
    let lossless = want_lossless && app.lossless.load(Ordering::Relaxed);
    let note = if want_lossless && !lossless { "PC에서 무손실이 꺼져 있어 고음질로 보냅니다." } else { "" };

    if lossless {
        let mut rx = app.hub.flac.subscribe();
        let hello = serde_json::json!({ "codec": "flac", "q": "lossless", "note": note });
        if sock.send(Message::Text(hello.to_string())).await.is_err() {
            return;
        }
        let cached = app.hub.flac_header.lock().unwrap().clone();
        if let Some(h) = cached {
            if sock.send(Message::Binary(h.to_vec())).await.is_err() {
                return;
            }
        }
        forward(sock, &mut rx).await;
    } else {
        let idx = if want_lossless { 2 } else { preset_index(q.as_deref()) };
        let preset = PRESETS[idx];
        let mut rx = app.hub.opus[idx].subscribe();
        let hello = serde_json::json!({
            "codec": "opus", "channels": preset.channels, "rate": RATE, "q": preset.key, "bps": preset.opus_bps, "note": note,
        });
        if sock.send(Message::Text(hello.to_string())).await.is_err() {
            return;
        }
        forward(sock, &mut rx).await;
    }
}

async fn forward(mut sock: WebSocket, rx: &mut tokio::sync::broadcast::Receiver<Bytes>) {
    loop {
        tokio::select! {
            r = rx.recv() => match r {
                Ok(b) => if sock.send(Message::Binary(b.to_vec())).await.is_err() { break },
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
            m = sock.recv() => match m {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
        }
    }
}

async fn mp3(State(app): State<App>, Query(p): Query<Params>) -> Response {
    if !ok(&app, &p) {
        return forbidden();
    }
    let idx = if p.q.as_deref() == Some("lossless") { 2 } else { preset_index(p.q.as_deref()) };
    let stream = BroadcastStream::new(app.hub.mp3[idx].subscribe())
        .filter_map(|r: Result<Bytes, _>| r.ok().map(Ok::<Bytes, Infallible>));
    Response::builder()
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .unwrap()
}
