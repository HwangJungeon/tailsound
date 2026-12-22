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
    /// MagicDNS host, for the phone URL. Empty until Tailscale answers.
    pub host: RwLock<String>,
    /// Why the phone URL is not usable yet (empty = fine). Shown in the tray.
    pub ts_problem: RwLock<String>,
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
    pub fn host(&self) -> String {
        self.host.read().unwrap().clone()
    }
    /// None while the Tailscale name is unknown.
    pub fn phone_url(&self) -> Option<String> {
        let h = self.host();
        (!h.is_empty()).then(|| format!("https://{h}:{PORT}/?k={}", self.key()))
    }
    pub fn ts_problem(&self) -> String {
        self.ts_problem.read().unwrap().clone()
    }
    pub fn write_url_file(&self) {
        let _ = std::fs::write(dir().join("url.txt"), self.phone_url().unwrap_or_default());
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

/// tailscale.exe: the installer's fixed path first (PATH can be stale for apps
/// started before Tailscale was installed, or by the task scheduler), then PATH.
/// `TAILSOUND_TAILSCALE` overrides the path (non-standard installs, tests).
fn tailscale_cmd() -> std::process::Command {
    if let Some(p) = std::env::var_os("TAILSOUND_TAILSCALE") {
        return hidden_cmd(&p.to_string_lossy());
    }
    let fixed = std::env::var_os("ProgramFiles")
        .map(|p| PathBuf::from(p).join("Tailscale").join("tailscale.exe"))
        .filter(|p| p.exists());
    match fixed {
        Some(p) => hidden_cmd(&p.to_string_lossy()),
        None => hidden_cmd("tailscale"),
    }
}

/// MagicDNS name of this PC (e.g. desktop.tailnet.ts.net), or why there is none.
fn tailscale_dns() -> Result<String, String> {
    let out = tailscale_cmd()
        .args(["status", "--self", "--json"])
        .output()
        .map_err(|_| "Tailscale이 설치되어 있지 않음".to_string())?;
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|_| "Tailscale이 실행 중이 아님".to_string())?;
    if v["BackendState"].as_str() != Some("Running") {
        return Err("Tailscale 로그인·연결 필요".into());
    }
    let name = v["Self"]["DNSName"].as_str().unwrap_or("").trim_end_matches('.').to_string();
    if name.is_empty() {
        return Err("Tailscale MagicDNS 꺼짐".into());
    }
    Ok(name)
}

/// Make sure `tailscale serve` publishes https://<this-pc>:PORT (tailnet only) to 127.0.0.1:PORT.
fn ensure_tailscale_serve() -> Result<(), String> {
    let target = format!("127.0.0.1:{PORT}");
    let configured = || {
        tailscale_cmd()
            .args(["serve", "status", "--json"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&target))
            .unwrap_or(false)
    };
    if configured() {
        return Ok(());
    }
    let o = tailscale_cmd()
        .args(["serve", "--bg", &format!("--https={PORT}"), &format!("http://{target}")])
        .output()
        .map_err(|e| format!("tailscale 실행 실패: {e}"))?;
    if o.status.success() && configured() {
        log("tailscale serve configured");
        return Ok(());
    }
    log(&format!("tailscale serve failed: {}", cmd_output(&o)));
    Err("Tailscale HTTPS 설정 안 됨 (관리 페이지에서 HTTPS Certificates 켜기)".into())
}

/// Keep the Tailscale name and `tailscale serve` up to date: Tailscale may start
/// after us (logon), be logged in later, or be installed while we run.
fn tailscale_watch(shared: Arc<Shared>) {
    let mut last_problem = String::from("?");
    loop {
        let problem = match tailscale_dns() {
            Ok(name) => {
                if shared.host() != name {
                    *shared.host.write().unwrap() = name.clone();
                    shared.write_url_file();
                    log(&format!("tailscale name: {name}"));
                }
                let r = if shared.https_ok.load(Ordering::Relaxed) { Ok(()) } else { ensure_tailscale_serve() };
                shared.https_ok.store(r.is_ok(), Ordering::Relaxed);
                r.err().unwrap_or_default()
            }
            Err(e) => {
                shared.https_ok.store(false, Ordering::Relaxed);
                e
            }
        };
        if problem != last_problem {
            if !problem.is_empty() {
                log(&format!("tailscale: {problem}"));
            }
            *shared.ts_problem.write().unwrap() = problem.clone();
            last_problem = problem;
        }
        let wait = if last_problem.is_empty() { 60 } else { 5 };
        std::thread::sleep(std::time::Duration::from_secs(wait));
    }
}

/// Text of a child process's stderr (or stdout if stderr is empty). Windows tools
/// such as schtasks write in the console code page (CP949 on Korean Windows), not UTF-8.
pub fn cmd_output(o: &std::process::Output) -> String {
    let bytes = if o.stderr.iter().any(|b| !b.is_ascii_whitespace()) { &o.stderr } else { &o.stdout };
    decode_console(bytes).trim().to_string()
}

pub fn decode_console(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP};
    unsafe {
        let n = MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), bytes.len() as i32, std::ptr::null_mut(), 0);
        if n <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut w = vec![0u16; n as usize];
        MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), bytes.len() as i32, w.as_mut_ptr(), n);
        String::from_utf16_lossy(&w)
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
        host: RwLock::new(String::new()),
        ts_problem: RwLock::new("Tailscale 확인 중".into()),
        paused: AtomicBool::new(settings["paused"].as_bool().unwrap_or(false)),
        lossless: AtomicBool::new(settings["lossless"].as_bool().unwrap_or(true)),
        https_ok: AtomicBool::new(false),
    });
    log(&format!("start {}, listening on 127.0.0.1:{PORT}", env!("CARGO_PKG_VERSION")));
    shared.write_url_file(); // empty until Tailscale answers
    {
        let shared = shared.clone();
        std::thread::spawn(move || tailscale_watch(shared));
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

#[cfg(test)]
mod tests {
    #[test]
    fn schtasks_error_is_readable() {
        let o = crate::hidden_cmd("schtasks")
            .args(["/Change", "/TN", "tailsound-no-such-task", "/ENABLE"])
            .output()
            .unwrap();
        assert!(!o.status.success());
        let text = crate::cmd_output(&o);
        println!("{text}");
        assert!(text.contains("tailsound-no-such-task"));
        assert!(!text.contains('\u{FFFD}'), "garbled: {text}");
    }
}
