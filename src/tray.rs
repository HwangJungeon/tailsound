//! System tray icon and menu. Runs the Win32 message loop on the main thread.
//!
//! Icon colour: grey = no sound device (no RDP session), potato = ready,
//! potato with a green dot = someone is listening, dark = paused.

use crate::{cmd_output, dir, hidden_cmd, log, new_key, Shared};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MessageBoxW, PeekMessageW, TranslateMessage, IDYES, MB_ICONINFORMATION, MB_ICONWARNING,
    MB_OK, MB_YESNO, MSG, PM_REMOVE,
};

const TASK: &str = "tailsound";
/// Logon + RDP/console connect, restart on failure, runs in the user's session
/// (it has to: it captures that session's audio). {USER} and {EXE} are filled in.
const TASK_XML: &str = r#"<?xml version="1.0"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>tailsound: PC audio to your phone over Tailscale</Description></RegistrationInfo>
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled><UserId>{USER}</UserId></LogonTrigger>
    <SessionStateChangeTrigger><Enabled>true</Enabled><StateChange>RemoteConnect</StateChange><UserId>{USER}</UserId></SessionStateChangeTrigger>
    <SessionStateChangeTrigger><Enabled>true</Enabled><StateChange>ConsoleConnect</StateChange><UserId>{USER}</UserId></SessionStateChangeTrigger>
  </Triggers>
  <Principals><Principal id="Author"><UserId>{USER}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author"><Exec><Command>{EXE}</Command></Exec></Actions>
</Task>"#;

#[derive(Clone, Copy, PartialEq)]
enum Look {
    NoDevice,
    Ready,
    Listening,
    Paused,
}

fn icon(look: Look) -> Icon {
    const N: usize = 32;
    let (bg, dot) = match look {
        Look::NoDevice => ([0x9a, 0x94, 0x88], false),
        Look::Ready => ([0xd2, 0x96, 0x41], false),
        Look::Listening => ([0xd2, 0x96, 0x41], true),
        Look::Paused => ([0x3c, 0x3c, 0x3c], false),
    };
    let mut px = vec![0u8; N * N * 4];
    let mut put = |x: usize, y: usize, c: [u8; 3]| {
        let i = (y * N + x) * 4;
        px[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
    };
    let c = (N as f32 - 1.0) / 2.0;
    for y in 0..N {
        for x in 0..N {
            let (dx, dy) = (x as f32 - c, y as f32 - c);
            if dx * dx + dy * dy <= 15.5 * 15.5 {
                put(x, y, bg);
            }
        }
    }
    // white bars: equalizer, or two pause bars
    let bars: &[(usize, usize, usize)] = if look == Look::Paused {
        &[(10, 9, 23), (18, 9, 23)]
    } else {
        &[(8, 13, 23), (14, 8, 23), (20, 11, 23)]
    };
    for &(x0, y0, y1) in bars {
        for y in y0..y1 {
            for x in x0..x0 + 4 {
                put(x, y, [255, 255, 255]);
            }
        }
    }
    if dot {
        for y in 0..N {
            for x in 0..N {
                let (dx, dy) = (x as f32 - 25.0, y as f32 - 25.0);
                let d = dx * dx + dy * dy;
                if d <= 6.5 * 6.5 {
                    put(x, y, if d <= 5.0 * 5.0 { [0x3f, 0x8f, 0x5a] } else { [255, 255, 255] });
                }
            }
        }
    }
    Icon::from_rgba(px, N as u32, N as u32).expect("icon")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn message(text: &str, flags: u32) -> i32 {
    let (t, c) = (wide(text), wide("PC 소리"));
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), flags) }
}

// ---- autostart = the scheduled task (logon + RDP connect, restart on failure) ----

/// Some(enabled) if the task exists.
fn autostart_state() -> Option<bool> {
    let out = hidden_cmd("schtasks").args(["/Query", "/TN", TASK, "/XML"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let xml = String::from_utf8_lossy(&out.stdout);
    let settings = xml.split("<Settings>").nth(1)?.split("</Settings>").next()?;
    Some(!settings.contains("<Enabled>false</Enabled>"))
}

fn set_autostart(on: bool) -> Result<(), String> {
    let run = |args: &[&str]| -> Result<(), String> {
        let out = hidden_cmd("schtasks").args(args).output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            let e = cmd_output(&out);
            log(&format!("schtasks {} failed ({}): {e}", args[0], out.status));
            Err(if e.is_empty() { format!("schtasks 오류 ({})", out.status) } else { e })
        }
    };
    match (autostart_state(), on) {
        (None, false) => Ok(()),
        (None, true) => {
            // recreate the task, pointing at this exe
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let user = format!(
                "{}\\{}",
                std::env::var("USERDOMAIN").unwrap_or_default(),
                std::env::var("USERNAME").unwrap_or_default()
            );
            let xml = TASK_XML.replace("{USER}", &user).replace("{EXE}", &exe.to_string_lossy());
            let path = std::env::temp_dir().join("tailsound-task.xml");
            let mut bytes = vec![0xFF, 0xFE];
            bytes.extend(xml.encode_utf16().flat_map(|u| u.to_le_bytes()));
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            let r = run(&["/Create", "/TN", TASK, "/XML", &path.to_string_lossy(), "/F"]);
            let _ = std::fs::remove_file(path);
            r
        }
        (Some(_), on) => run(&["/Change", "/TN", TASK, if on { "/ENABLE" } else { "/DISABLE" }]),
    }
}

fn open(target: &str) {
    let _ = hidden_cmd("rundll32").args(["url.dll,FileProtocolHandler", target]).spawn();
}

pub fn run(shared: Arc<Shared>) {
    let status_item = MenuItem::new("상태 확인 중", false, None);
    let qr_item = MenuItem::new("폰으로 주소 옮기기 (QR 코드)", true, None);
    let copy_item = MenuItem::new("주소 복사", true, None);
    let auto_item = CheckMenuItem::new("Windows 시작 시 실행", true, autostart_state().unwrap_or(false), None);
    let send_item = CheckMenuItem::new("소리 보내기", true, !shared.paused.load(Ordering::Relaxed), None);
    let lossless_item = CheckMenuItem::new("무손실 허용 (데이터 많이 씀)", true, shared.lossless.load(Ordering::Relaxed), None);
    let key_item = MenuItem::new("접근 키 새로 만들기…", true, None);
    let log_item = MenuItem::new("로그 폴더 열기", true, None);
    let quit_item = MenuItem::new("종료", true, None);

    let menu = Menu::new();
    let sep = PredefinedMenuItem::separator;
    for r in [
        menu.append(&status_item),
        menu.append(&sep()),
        menu.append(&qr_item),
        menu.append(&copy_item),
        menu.append(&sep()),
        menu.append(&auto_item),
        menu.append(&send_item),
        menu.append(&lossless_item),
        menu.append(&sep()),
        menu.append(&key_item),
        menu.append(&log_item),
        menu.append(&quit_item),
    ] {
        if let Err(e) = r {
            log(&format!("menu: {e}"));
        }
    }

    let mut look = Look::NoDevice;
    let tray = match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(true)
        .with_tooltip("PC 소리")
        .with_icon(icon(look))
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            // e.g. no shell yet; keep serving without a tray
            log(&format!("tray: {e}"));
            loop {
                std::thread::park();
            }
        }
    };

    let mut last_tip = String::new();
    let mut next_refresh = Instant::now();
    loop {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            let id = ev.id();
            if (id == qr_item.id() || id == copy_item.id()) && shared.phone_url().is_none() {
                message(
                    &format!(
                        "아직 폰 주소를 만들 수 없습니다: {}\n\nTailscale을 설치하고 로그인한 뒤 잠시 기다리면 자동으로 잡힙니다.",
                        shared.ts_problem()
                    ),
                    MB_OK | MB_ICONWARNING,
                );
            } else if id == qr_item.id() {
                open(&format!("http://127.0.0.1:{}/qr?k={}", crate::PORT, shared.key()));
            } else if id == copy_item.id() {
                let url = shared.phone_url().unwrap_or_default();
                if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(url)) {
                    message(&format!("복사하지 못했습니다: {e}"), MB_OK | MB_ICONWARNING);
                }
            } else if id == auto_item.id() {
                let want = auto_item.is_checked();
                if let Err(e) = set_autostart(want) {
                    message(&format!("시작 프로그램 설정을 바꾸지 못했습니다.\n{e}"), MB_OK | MB_ICONWARNING);
                }
                auto_item.set_checked(autostart_state().unwrap_or(false));
            } else if id == send_item.id() {
                shared.paused.store(!send_item.is_checked(), Ordering::Relaxed);
                shared.save_settings();
                next_refresh = Instant::now();
            } else if id == lossless_item.id() {
                shared.lossless.store(lossless_item.is_checked(), Ordering::Relaxed);
                shared.save_settings();
            } else if id == key_item.id() {
                let ans = message(
                    "접근 키를 새로 만들면 지금 쓰는 폰 주소는 더 이상 열리지 않습니다.\n새 주소는 QR 코드로 다시 옮겨야 합니다. 계속할까요?",
                    MB_YESNO | MB_ICONWARNING,
                );
                if ans == IDYES {
                    let k = new_key();
                    let _ = std::fs::write(dir().join("key.txt"), &k);
                    *shared.key.write().unwrap() = k;
                    shared.write_url_file();
                    log("access key rotated");
                    message("새 접근 키를 만들었습니다. \"폰으로 주소 옮기기\"로 새 주소를 여세요.", MB_OK | MB_ICONINFORMATION);
                }
            } else if id == log_item.id() {
                let _ = hidden_cmd("explorer.exe").arg(dir()).spawn();
            } else if id == quit_item.id() {
                log("quit from tray");
                std::process::exit(0);
            }
        }

        if Instant::now() >= next_refresh {
            next_refresh = Instant::now() + Duration::from_secs(1);
            let (device, sound) = {
                let s = shared.status.lock().unwrap();
                (s.device.clone(), s.last_sound.map(|t| t.elapsed() < Duration::from_secs(2)).unwrap_or(false))
            };
            let listeners = shared.hub.listeners();
            let paused = shared.paused.load(Ordering::Relaxed);
            let new_look = match (&device, paused, listeners) {
                (None, _, _) => Look::NoDevice,
                (_, true, _) => Look::Paused,
                (_, false, 0) => Look::Ready,
                _ => Look::Listening,
            };
            let tip = match &device {
                _ if !shared.https_ok.load(Ordering::Relaxed) => format!("PC 소리 · {}", shared.ts_problem()),
                None => "PC 소리 · 소리 장치 없음 (RDP 접속 필요)".to_string(),
                Some(d) => format!(
                    "PC 소리 · {d}{}{}",
                    if paused { " · 일시정지" } else if sound { " · 소리 나는 중" } else { "" },
                    if listeners > 0 { format!(" · 듣는 중 {listeners}") } else { String::new() }
                ),
            };
            if new_look != look {
                look = new_look;
                let _ = tray.set_icon(Some(icon(look)));
            }
            if tip != last_tip {
                let _ = tray.set_tooltip(Some(&tip));
                status_item.set_text(tip.trim_start_matches("PC 소리 · "));
                last_tip = tip;
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}
