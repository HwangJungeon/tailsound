#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! tailsound: plays this PC's session audio to a phone browser over Tailscale.
//! Data dir: %LOCALAPPDATA%\tailsound (key.txt, url.txt, settings.json, tailsound.log).
//! The server listens on 127.0.0.1 only; phones reach it through `tailscale serve` (HTTPS, tailnet only).

mod capture;
mod encode;
mod tray;
mod web;

use rand::Rng;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

pub const PORT: u16 = 8765;

#[derive(Default)]
pub struct Status {
    pub device: Option<String>,
    pub rate: u32,
    pub last_sound: Option<Instant>,
}

/// State shared by the capture, encoder, web server and tray.
pub struct Shared {
    pub status: Arc<Mutex<Status>>,
    pub hub: Arc<encode::Hub>,
    pub key: RwLock<String>,
    /// MagicDNS host, for the phone URL.
    pub host: String,
    /// Tray "소리 보내기" off: streams keep running but carry silence.
    pub paused: AtomicBool,
    /// Tray "무손실 허용".
    pub lossless: AtomicBool,
    /// `tailscale serve` forwards https://<host>:PORT to us.
    pub https_ok: AtomicBool,
}

impl Shared {
    pub fn key(&self) -> String {
        self.key.read().unwrap().clone()
    }
    pub fn phone_url(&self) -> String {
        format!("https://{}:{PORT}/?k={}", self.host, self.key())
    }
    pub fn save_settings(&self) {
        let v = serde_json::json!({
            "paused": self.paused.load(Ordering::Relaxed),
            "lossless": self.lossless.load(Ordering::Relaxed),
        });
        let _ = std::fs::write(dir().join("settings.json"), v.to_string());
    }
}

static DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn dir() -> &'static PathBuf {
    DIR.get_or_init(|| {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        let d = base.join("tailsound");
        let _ = std::fs::create_dir_all(&d);
        d
    })
}

pub fn log(msg: &str) {
    let line = format!("{} {msg}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    let path = dir().join("tailsound.log");
    // keep the log small
    if std::fs::metadata(&path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        let _ = std::fs::rename(&path, dir().join("tailsound.old.log"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
    if cfg!(debug_assertions) {
        eprint!("{line}");
    }
}

pub fn new_key() -> String {
    const CS: &[u8] = b"abcdefghijkmnpqrstuvwxyzACDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    (0..24).map(|_| CS[rng.gen_range(0..CS.len())] as char).collect()
}

fn load_key() -> String {
    let path = dir().join("key.txt");
    if let Ok(k) = std::fs::read_to_string(&path) {
        let k = k.trim().to_string();
        if k.len() >= 16 {
            return k;
        }
    }
    let k = new_key();
    let _ = std::fs::write(&path, &k);
    k
}

/// MagicDNS name of this PC (e.g. desktop.tailnet.ts.net). `tailscale serve`
/// terminates HTTPS on this port and proxies to 127.0.0.1, so that is the URL to use.
fn tailscale_dns() -> Option<String> {
    let out = hidden_cmd("tailscale").args(["status", "--self", "--json"]).output().ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let name = v["Self"]["DNSName"].as_str()?.trim_end_matches('.').to_string();
    (!name.is_empty()).then_some(name)
}

/// Make sure `tailscale serve` publishes https://<this-pc>:PORT (tailnet only) to 127.0.0.1:PORT.
fn ensure_tailscale_serve() -> bool {
    let target = format!("127.0.0.1:{PORT}");
    let configured = || {
        hidden_cmd("tailscale")
            .args(["serve", "status", "--json"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&target))
            .unwrap_or(false)
    };
    if configured() {
        return true;
    }
    let r = hidden_cmd("tailscale")
        .args(["serve", "--bg", &format!("--https={PORT}"), &format!("http://{target}")])
        .output();
    match r {
        Ok(o) if o.status.success() && configured() => {
            log("tailscale serve configured");
            true
        }
        Ok(o) => {
            log(&format!("tailscale serve failed: {}", String::from_utf8_lossy(&o.stderr).trim()));
            false
        }
        Err(e) => {
            log(&format!("tailscale not found: {e}"));
            false
        }
    }
}

/// A Command that does not flash a console window.
pub fn hidden_cmd(program: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut c = std::process::Command::new(program);
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    c
}

fn main() {
    // One instance only: the port is the lock.
    let listener = match std::net::TcpListener::bind(("127.0.0.1", PORT)) {
        Ok(l) => l,
        Err(e) => {
            log(&format!("bind failed (already running?): {e}"));
            return;
        }
    };
    listener.set_nonblocking(true).expect("nonblocking");

    let settings: serde_json::Value = std::fs::read_to_string(dir().join("settings.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let shared = Arc::new(Shared {
        status: Arc::new(Mutex::new(Status::default())),
        hub: Arc::new(encode::Hub::new()),
        key: RwLock::new(load_key()),
        host: tailscale_dns().unwrap_or_else(|| "<tailscale-name>".into()),
        paused: AtomicBool::new(settings["paused"].as_bool().unwrap_or(false)),
        lossless: AtomicBool::new(settings["lossless"].as_bool().unwrap_or(true)),
        https_ok: AtomicBool::new(false),
    });
    let _ = std::fs::write(dir().join("url.txt"), shared.phone_url());
    log(&format!("start, listening on 127.0.0.1:{PORT}"));
    {
        let shared = shared.clone();
        std::thread::spawn(move || shared.https_ok.store(ensure_tailscale_serve(), Ordering::Relaxed));
    }

    let (tx, rx) = mpsc::sync_channel::<capture::Chunk>(256);
    {
        let status = shared.status.clone();
        std::thread::spawn(move || capture::run(tx, status));
    }
    {
        let shared = shared.clone();
        std::thread::spawn(move || encode::run(rx, shared));
    }
    {
        let shared = shared.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("tokio");
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
                if let Err(e) = axum::serve(listener, web::router(shared)).await {
                    log(&format!("server error: {e}"));
                }
            });
        });
    }

    // The tray needs the main thread (Win32 message loop). Without it, just wait.
    if std::env::var_os("TAILSOUND_NO_TRAY").is_some() {
        loop {
            std::thread::park();
        }
    }
    tray::run(shared);
}
