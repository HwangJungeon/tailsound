//! Loopback capture of the session's default output device.
//! During an RDP session that device is "Remote Audio", so we get exactly
//! what the session plays. The device disappears/changes when the RDP client
//! disconnects or reconnects, so the stream is reopened on error or change.

use crate::{log, Status};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;

/// Stereo interleaved f32 at the device rate.
pub struct Chunk {
    pub rate: u32,
    pub data: Vec<f32>,
}

fn to_stereo<T: Copy>(d: &[T], ch: usize, conv: impl Fn(T) -> f32) -> Vec<f32> {
    let frames = d.len() / ch;
    let mut out = Vec::with_capacity(frames * 2);
    for f in 0..frames {
        let l = conv(d[f * ch]);
        let r = if ch > 1 { conv(d[f * ch + 1]) } else { l };
        out.push(l);
        out.push(r);
    }
    out
}

fn default_name() -> Option<String> {
    cpal::default_host().default_output_device().and_then(|d| d.name().ok())
}

fn open(tx: &SyncSender<Chunk>, failed: &Arc<AtomicBool>) -> anyhow::Result<(cpal::Stream, String, u32)> {
    let dev = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("no output device (no RDP session with audio?)"))?;
    let name = dev.name()?;
    let sc = dev.default_output_config()?;
    let rate = sc.sample_rate().0;
    let ch = sc.channels() as usize;
    let cfg = sc.config();
    let f = failed.clone();
    let err = move |e| {
        log(&format!("capture stream error: {e}"));
        f.store(true, Ordering::SeqCst);
    };
    let stream = match sc.sample_format() {
        SampleFormat::F32 => {
            let tx = tx.clone();
            dev.build_input_stream(
                &cfg,
                move |d: &[f32], _| {
                    let _ = tx.try_send(Chunk { rate, data: to_stereo(d, ch, |s| s) });
                },
                err,
                None,
            )?
        }
        SampleFormat::I16 => {
            let tx = tx.clone();
            dev.build_input_stream(
                &cfg,
                move |d: &[i16], _| {
                    let _ = tx.try_send(Chunk { rate, data: to_stereo(d, ch, |s| s as f32 / 32768.0) });
                },
                err,
                None,
            )?
        }
        other => anyhow::bail!("unsupported sample format {other:?}"),
    };
    stream.play()?;
    Ok((stream, name, rate))
}

/// TAILSOUND_TEST_TONE=1: a 440 Hz beep (0.3 s on, 0.7 s off) instead of capture, for testing players.
fn test_tone(tx: SyncSender<Chunk>, status: Arc<Mutex<Status>>) {
    log("test tone mode");
    {
        let mut s = status.lock().unwrap();
        s.device = Some("test tone".into());
        s.rate = 44_100;
    }
    let rate = 44_100u32;
    let start = std::time::Instant::now();
    let mut sent = 0u64;
    loop {
        sleep(Duration::from_millis(10));
        let due = (start.elapsed().as_secs_f64() * rate as f64) as u64;
        let mut data = Vec::with_capacity(((due - sent) * 2) as usize);
        for n in sent..due {
            let t = n as f64 / rate as f64;
            let v = if t.fract() < 0.3 { (t * 440.0 * std::f64::consts::TAU).sin() as f32 * 0.3 } else { 0.0 };
            data.push(v);
            data.push(v);
        }
        sent = due;
        let _ = tx.try_send(Chunk { rate, data });
    }
}

pub fn run(tx: SyncSender<Chunk>, status: Arc<Mutex<Status>>) {
    if std::env::var_os("TAILSOUND_TEST_TONE").is_some() {
        return test_tone(tx, status);
    }
    let mut last_err = String::new();
    loop {
        let failed = Arc::new(AtomicBool::new(false));
        match open(&tx, &failed) {
            Ok((stream, name, rate)) => {
                log(&format!("capturing '{name}' at {rate} Hz"));
                last_err.clear();
                {
                    let mut s = status.lock().unwrap();
                    s.device = Some(name.clone());
                    s.rate = rate;
                }
                loop {
                    sleep(Duration::from_secs(2));
                    if failed.load(Ordering::SeqCst) {
                        break;
                    }
                    if default_name().as_deref() != Some(name.as_str()) {
                        log("default output device changed");
                        break;
                    }
                }
                drop(stream);
            }
            Err(e) => {
                let msg = e.to_string();
                if msg != last_err {
                    log(&format!("capture unavailable: {msg}"));
                    last_err = msg;
                }
                status.lock().unwrap().device = None;
                sleep(Duration::from_secs(2));
            }
        }
    }
}
