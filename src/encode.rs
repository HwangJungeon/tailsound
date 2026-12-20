//! Encoders. Lossy path: resample to 48 kHz stereo, cut 20 ms frames, encode
//! per quality preset (Opus for the live page, MP3 for the compatibility mode).
//! Lossless path: device rate, 16-bit, FLAC frames of FLAC_BLOCK samples,
//! no resampling. Encoders run only while someone listens to them.

use crate::capture::Chunk;
use crate::{log, Shared};
use bytes::Bytes;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use flacenc::source::{Fill, FrameBuf};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

pub const RATE: u32 = 48_000;
pub const FRAME: usize = 960; // 20 ms at 48 kHz
pub const FLAC_BLOCK: usize = 1152; // ~24-26 ms

#[derive(Clone, Copy)]
pub struct Preset {
    pub key: &'static str,
    pub channels: usize,
    pub opus_bps: i32,
    pub mp3: mp3lame_encoder::Bitrate,
}

pub const PRESETS: [Preset; 3] = [
    Preset { key: "low", channels: 1, opus_bps: 24_000, mp3: mp3lame_encoder::Bitrate::Kbps48 },
    Preset { key: "mid", channels: 2, opus_bps: 48_000, mp3: mp3lame_encoder::Bitrate::Kbps96 },
    Preset { key: "high", channels: 2, opus_bps: 96_000, mp3: mp3lame_encoder::Bitrate::Kbps160 },
];

pub fn preset_index(q: Option<&str>) -> usize {
    PRESETS.iter().position(|p| Some(p.key) == q).unwrap_or(1)
}

pub struct Hub {
    pub opus: Vec<broadcast::Sender<Bytes>>,
    pub mp3: Vec<broadcast::Sender<Bytes>>,
    /// FLAC stream: a "fLaC" header message (sent again when the rate changes), then frames.
    pub flac: broadcast::Sender<Bytes>,
    pub flac_header: Mutex<Option<Bytes>>,
}

impl Hub {
    pub fn new() -> Self {
        Hub {
            opus: PRESETS.iter().map(|_| broadcast::channel(100).0).collect(),
            mp3: PRESETS.iter().map(|_| broadcast::channel(100).0).collect(),
            flac: broadcast::channel(100).0,
            flac_header: Mutex::new(None),
        }
    }
    pub fn listeners(&self) -> usize {
        self.opus.iter().chain(self.mp3.iter()).map(|t| t.receiver_count()).sum::<usize>() + self.flac.receiver_count()
    }
}

/// Linear resampler to 48 kHz, stereo interleaved.
struct Resampler {
    rate: u32,
    pos: f64,
    prev: [f32; 2],
}

impl Resampler {
    fn process(&mut self, rate: u32, input: &[f32], out: &mut VecDeque<f32>) {
        if rate == RATE {
            out.extend(input.iter().copied());
            return;
        }
        if rate != self.rate {
            self.rate = rate;
            self.pos = 0.0;
            self.prev = [0.0; 2];
        }
        let n = input.len() / 2;
        if n == 0 {
            return;
        }
        let step = rate as f64 / RATE as f64;
        let prev = self.prev;
        let get = |i: isize, c: usize| if i < 0 { prev[c] } else { input[i as usize * 2 + c] };
        while self.pos < n as f64 - 1.0 {
            let fl = self.pos.floor();
            let fr = (self.pos - fl) as f32;
            let i = fl as isize;
            for c in 0..2 {
                let a = get(i, c);
                out.push_back(a + (get(i + 1, c) - a) * fr);
            }
            self.pos += step;
        }
        self.pos -= n as f64;
        self.prev = [input[(n - 1) * 2], input[(n - 1) * 2 + 1]];
    }
}

fn new_opus(p: &Preset) -> anyhow::Result<opus::Encoder> {
    let ch = if p.channels == 1 { opus::Channels::Mono } else { opus::Channels::Stereo };
    let mut e = opus::Encoder::new(RATE, ch, opus::Application::Audio)?;
    e.set_bitrate(opus::Bitrate::Bits(p.opus_bps))?;
    Ok(e)
}

fn new_mp3(p: &Preset) -> anyhow::Result<mp3lame_encoder::Encoder> {
    let mut b = mp3lame_encoder::Builder::new().ok_or_else(|| anyhow::anyhow!("lame init"))?;
    b.set_num_channels(p.channels as u8).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    b.set_sample_rate(RATE).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    b.set_brate(p.mp3).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    b.set_quality(mp3lame_encoder::Quality::Good).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    b.build().map_err(|e| anyhow::anyhow!("{e:?}"))
}

fn encode_mp3(enc: &mut mp3lame_encoder::Encoder, pcm: &[i16], channels: usize) -> Option<Bytes> {
    let mut out: Vec<u8> = Vec::with_capacity(mp3lame_encoder::max_required_buffer_size(pcm.len() / channels));
    let res = if channels == 1 {
        enc.encode_to_vec(mp3lame_encoder::MonoPcm(pcm), &mut out)
    } else {
        enc.encode_to_vec(mp3lame_encoder::InterleavedPcm(pcm), &mut out)
    };
    match res {
        Ok(_) if !out.is_empty() => Some(Bytes::from(out)),
        Ok(_) => None,
        Err(e) => {
            log(&format!("mp3 encode error: {e:?}"));
            None
        }
    }
}

fn flac_bytes<T: BitRepr>(x: &T) -> Vec<u8> {
    let mut sink = flacenc::bitsink::ByteSink::new();
    match x.write(&mut sink) {
        Ok(()) => sink.into_inner(),
        Err(e) => {
            log(&format!("flac write: {e:?}"));
            Vec::new()
        }
    }
}

/// Streaming FLAC encoder at the device rate, 16-bit stereo.
struct Flac {
    rate: u32,
    config: flacenc::error::Verified<flacenc::config::Encoder>,
    info: flacenc::component::StreamInfo,
    fb: FrameBuf,
    frame_no: usize,
    fifo: VecDeque<i32>,
}

impl Flac {
    fn new(rate: u32) -> anyhow::Result<(Self, Bytes)> {
        let mut cfg = flacenc::config::Encoder::default();
        cfg.block_size = FLAC_BLOCK;
        let config = cfg.into_verified().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let stream = flacenc::component::Stream::new(rate as usize, 2, 16).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let header = Bytes::from(flac_bytes(&stream));
        let info = stream.stream_info().clone();
        let fb = FrameBuf::with_size(2, FLAC_BLOCK).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        Ok((Flac { rate, config, info, fb, frame_no: 0, fifo: VecDeque::new() }, header))
    }
    fn push(&mut self, stereo: &[f32]) {
        self.fifo.extend(stereo.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i32));
    }
    fn frames(&mut self, out: &broadcast::Sender<Bytes>) {
        let mut block = vec![0i32; FLAC_BLOCK * 2];
        while self.fifo.len() >= FLAC_BLOCK * 2 {
            for (d, s) in block.iter_mut().zip(self.fifo.drain(..FLAC_BLOCK * 2)) {
                *d = s;
            }
            if let Err(e) = self.fb.fill_interleaved(&block) {
                log(&format!("flac fill: {e:?}"));
                continue;
            }
            match flacenc::encode_fixed_size_frame(&self.config, &self.fb, self.frame_no, &self.info) {
                Ok(f) => {
                    self.frame_no = (self.frame_no + 1) % (1 << 31);
                    let _ = out.send(Bytes::from(flac_bytes(&f)));
                }
                Err(e) => log(&format!("flac encode: {e:?}")),
            }
        }
    }
}

pub fn run(rx: Receiver<Chunk>, shared: Arc<Shared>) {
    let hub = shared.hub.clone();
    let mut rs = Resampler { rate: RATE, pos: 0.0, prev: [0.0; 2] };
    let mut fifo: VecDeque<f32> = VecDeque::with_capacity(RATE as usize);
    let mut opus_enc: Vec<Option<opus::Encoder>> = PRESETS.iter().map(|_| None).collect();
    let mut mp3_enc: Vec<Option<mp3lame_encoder::Encoder>> = PRESETS.iter().map(|_| None).collect();
    let mut flac: Option<Flac> = None;
    let mut device_rate = RATE;
    let mut last_data = Instant::now();
    let mut packet = vec![0u8; 4000];
    // wall-clock silence fill while the capture is idle
    let mut idle: Option<(Instant, usize)> = None;

    loop {
        // input for this round, at `rate`
        let (rate, mut input): (u32, Vec<f32>) = match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(c) => {
                if c.data.iter().any(|s| s.abs() > 1e-4) {
                    shared.status.lock().unwrap().last_sound = Some(Instant::now());
                }
                last_data = Instant::now();
                idle = None;
                device_rate = c.rate;
                (c.rate, c.data)
            }
            // Loopback delivers nothing while the session plays nothing: keep the
            // streams running with silence so players keep a steady clock.
            Err(RecvTimeoutError::Timeout) => {
                if last_data.elapsed() <= Duration::from_millis(60) {
                    continue;
                }
                let (since, produced) = idle.get_or_insert((Instant::now(), 0));
                let due = (since.elapsed().as_secs_f64() * device_rate as f64) as usize;
                if due <= *produced {
                    continue;
                }
                let n = due - *produced;
                *produced = due;
                (device_rate, vec![0f32; n * 2])
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if shared.paused.load(Ordering::Relaxed) {
            input.iter_mut().for_each(|s| *s = 0.0);
        }

        // ---- lossless ----
        if hub.flac.receiver_count() > 0 {
            if flac.as_ref().map(|f| f.rate) != Some(rate) {
                match Flac::new(rate) {
                    Ok((f, header)) => {
                        *hub.flac_header.lock().unwrap() = Some(header.clone());
                        let _ = hub.flac.send(header);
                        flac = Some(f);
                    }
                    Err(e) => log(&format!("flac init: {e}")),
                }
            }
            if let Some(f) = flac.as_mut() {
                f.push(&input);
                let max = rate as usize * 2 * 3 / 10;
                if f.fifo.len() > max {
                    let extra = (f.fifo.len() - max) / 2 * 2;
                    f.fifo.drain(..extra);
                }
                f.frames(&hub.flac);
            }
        } else {
            flac = None;
        }

        // ---- lossy ----
        let lossy_wanted = hub.opus.iter().chain(hub.mp3.iter()).any(|t| t.receiver_count() > 0);
        if !lossy_wanted {
            fifo.clear();
            opus_enc.iter_mut().for_each(|e| *e = None);
            mp3_enc.iter_mut().for_each(|e| *e = None);
            continue;
        }
        rs.process(rate, &input, &mut fifo);
        // Never let the queue grow past 300 ms (bursty capture after a stall).
        let max = (RATE as usize * 2) * 3 / 10;
        if fifo.len() > max {
            let extra = (fifo.len() - max) / 2 * 2;
            fifo.drain(..extra);
        }

        while fifo.len() >= FRAME * 2 {
            let frame: Vec<f32> = fifo.drain(..FRAME * 2).collect();
            let mono: Vec<f32> = frame.chunks(2).map(|s| (s[0] + s[1]) * 0.5).collect();
            for (i, p) in PRESETS.iter().enumerate() {
                let pcm: &[f32] = if p.channels == 1 { &mono } else { &frame };

                if hub.opus[i].receiver_count() > 0 {
                    if opus_enc[i].is_none() {
                        opus_enc[i] = new_opus(p).map_err(|e| log(&format!("opus init: {e}"))).ok();
                    }
                    if let Some(e) = opus_enc[i].as_mut() {
                        match e.encode_float(pcm, &mut packet) {
                            Ok(n) => {
                                let _ = hub.opus[i].send(Bytes::copy_from_slice(&packet[..n]));
                            }
                            Err(err) => log(&format!("opus encode: {err}")),
                        }
                    }
                } else {
                    opus_enc[i] = None;
                }

                if hub.mp3[i].receiver_count() > 0 {
                    if mp3_enc[i].is_none() {
                        mp3_enc[i] = new_mp3(p).map_err(|e| log(&format!("mp3 init: {e}"))).ok();
                    }
                    if let Some(e) = mp3_enc[i].as_mut() {
                        let s16: Vec<i16> =
                            pcm.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16).collect();
                        if let Some(b) = encode_mp3(e, &s16, p.channels) {
                            let _ = hub.mp3[i].send(b);
                        }
                    }
                } else {
                    mp3_enc[i] = None;
                }
            }
        }
    }
}
