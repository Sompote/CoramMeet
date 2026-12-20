//! VP9 video (pure-Rust encoder and decoder of videocall-codecs, from videocall-rs):
//! colour conversion, an encoder that follows the source size, and a decoder thread per
//! incoming stream with the keyframe discipline of videocall-rs' jitter buffer: frames are
//! put back in order, decoding starts only at a keyframe, and after a gap the stream waits
//! for the next keyframe and asks the sender for one.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use videocall_codecs::encoder::{Encodable, EncoderConfig};
use videocall_codecs::vp9::dec::Vp9Decoder;
use videocall_codecs::vp9::Vp9Encoder;

/// RGB (packed) → I420, BT.601 limited range. `w`, `h` even.
pub fn rgb_to_i420(rgb: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 3 / 2];
    let (y_plane, uv) = out.split_at_mut(w * h);
    let (u_plane, v_plane) = uv.split_at_mut(w * h / 4);
    for j in 0..h {
        for i in 0..w {
            let p = (j * w + i) * 3;
            let (r, g, b) = (rgb[p] as i32, rgb[p + 1] as i32, rgb[p + 2] as i32);
            y_plane[j * w + i] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
        }
    }
    for j in 0..h / 2 {
        for i in 0..w / 2 {
            let mut r = 0;
            let mut g = 0;
            let mut b = 0;
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let p = ((2 * j + dy) * w + 2 * i + dx) * 3;
                r += rgb[p] as i32;
                g += rgb[p + 1] as i32;
                b += rgb[p + 2] as i32;
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            u_plane[j * (w / 2) + i] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            v_plane[j * (w / 2) + i] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
    out
}

/// I420 → RGBA, BT.601 limited range.
pub fn i420_to_rgba(i420: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![255u8; w * h * 4];
    let (y_plane, uv) = i420.split_at(w * h);
    let cw = w.div_ceil(2);
    let (u_plane, v_plane) = uv.split_at(cw * h.div_ceil(2));
    for j in 0..h {
        for i in 0..w {
            let y = (y_plane[j * w + i] as i32 - 16) * 298;
            let c = (j / 2) * cw + i / 2;
            let u = u_plane[c] as i32 - 128;
            let v = v_plane[c] as i32 - 128;
            let p = (j * w + i) * 4;
            out[p] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
            out[p + 1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
            out[p + 2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
        }
    }
    out
}

/// One encoded frame, ready for the wire.
pub struct Encoded {
    pub data: Bytes,
    pub key: bool,
    pub seq: u32,
}

/// Settings of one video source.
#[derive(Clone, Copy)]
pub struct Profile {
    pub fps: u32,
    pub kbps: u32,
    pub keyframe_every: u32,
    pub min_q: u32,
    pub max_q: u32,
    pub cpu_used: u8,
}

/// The camera: 15 fps, 400 kbit/s, a keyframe every 5 s (videocall-rs runs 500 kbit/s at
/// 720p30 by default; this is a smaller picture).
pub const CAMERA: Profile = Profile { fps: 15, kbps: 400, keyframe_every: 75, min_q: 40, max_q: 60, cpu_used: 7 };
/// The screen: 5 fps, 1.2 Mbit/s, finer quantiser so text stays sharp, a keyframe every 5 s
/// (videocall-rs' top screen tier is 1080p15 at 1.5 Mbit/s with a keyframe about every 5 s).
pub const SCREEN: Profile = Profile { fps: 5, kbps: 1200, keyframe_every: 25, min_q: 20, max_q: 52, cpu_used: 7 };

/// A VP9 encoder that is rebuilt when the picture size changes, with frame numbers and a
/// keyframe on request.
pub struct VideoEncoder {
    profile: Profile,
    enc: Option<(Vp9Encoder, usize, usize)>,
    seq: u32,
    pts: i64,
    /// Set from the network when a receiver needs a keyframe.
    pub want_key: Arc<AtomicBool>,
}

impl VideoEncoder {
    pub fn new(profile: Profile, want_key: Arc<AtomicBool>) -> Self {
        VideoEncoder { profile, enc: None, seq: 0, pts: 0, want_key }
    }

    /// Encodes one RGB picture (`w`, `h` even).
    pub fn encode_rgb(&mut self, rgb: &[u8], w: usize, h: usize) -> Option<Encoded> {
        let i420 = rgb_to_i420(rgb, w, h);
        if !matches!(&self.enc, Some((_, ew, eh)) if (*ew, *eh) == (w, h)) {
            let p = self.profile;
            let cfg = EncoderConfig { width: w as u32, height: h as u32, framerate: p.fps, bitrate_kbps: p.kbps, keyframe_interval: p.keyframe_every, min_quantizer: p.min_q, max_quantizer: p.max_q, cpu_used: p.cpu_used };
            self.enc = Some((Vp9Encoder::new(cfg).ok()?, w, h));
        }
        let (enc, _, _) = self.enc.as_mut()?;
        if self.want_key.swap(false, Ordering::Relaxed) {
            enc.force_keyframe();
        }
        self.pts += 1;
        let f = enc.encode(self.pts, &i420).ok()??;
        self.seq = self.seq.wrapping_add(1);
        Some(Encoded { data: Bytes::from(f.data), key: f.is_keyframe, seq: self.seq })
    }
}

/// An incoming encoded frame.
pub struct Packet {
    pub seq: u32,
    pub key: bool,
    pub data: Bytes,
}

/// A decoded picture.
pub struct Picture {
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
}

/// How long a later frame waits for a missing one before the gap is declared.
const REORDER_WAIT: Duration = Duration::from_millis(250);
/// Keyframe requests from one stream at most this often.
const REQUEST_EVERY: Duration = Duration::from_millis(1000);

/// Starts the decoder of one incoming stream on its own thread (the VP9 decoder is not Send).
/// `show` gets each decoded picture; `ask_key` is called when a keyframe is needed. The
/// thread ends when the returned sender is dropped.
pub fn spawn_decoder(name: String, show: impl Fn(Picture) + Send + 'static, ask_key: impl Fn() + Send + 'static) -> mpsc::Sender<Packet> {
    let (tx, rx) = mpsc::channel::<Packet>();
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            let mut dec = Vp9Decoder::new();
            let mut held: BTreeMap<u32, (Packet, Instant)> = BTreeMap::new();
            // the next frame to decode; None = waiting for a keyframe
            let mut next: Option<u32> = None;
            let mut last_ask = Instant::now() - REQUEST_EVERY;
            let mut i420 = Vec::new();
            let ask = |last_ask: &mut Instant| {
                if last_ask.elapsed() >= REQUEST_EVERY {
                    *last_ask = Instant::now();
                    ask_key();
                }
            };
            loop {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(p) => {
                        let stale = next.is_some_and(|n| p.seq.wrapping_sub(n) > u32::MAX / 2);
                        if !stale {
                            held.insert(p.seq, (p, Instant::now()));
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                loop {
                    if next.is_none() {
                        // start (or restart) at the newest keyframe held, dropping what is before it
                        match held.iter().rev().find(|(_, (p, _))| p.key).map(|(s, _)| *s) {
                            Some(k) => {
                                held.retain(|s, _| *s >= k);
                                next = Some(k);
                            }
                            None => {
                                if !held.is_empty() {
                                    ask(&mut last_ask);
                                }
                                held.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(2));
                                break;
                            }
                        }
                    }
                    let n = next.unwrap();
                    if let Some((p, _)) = held.remove(&n) {
                        match dec.decode(&p.data) {
                            Ok(Some(fb)) => {
                                let (w, h) = (fb.crop_width as usize, fb.crop_height as usize);
                                fb.export_i420_into(&mut i420);
                                show(Picture { w, h, rgba: i420_to_rgba(&i420, w, h) });
                                next = Some(n.wrapping_add(1));
                            }
                            Ok(None) => next = Some(n.wrapping_add(1)),
                            Err(_) => {
                                // a broken reference chain: wait for a keyframe
                                next = None;
                                ask(&mut last_ask);
                            }
                        }
                        continue;
                    }
                    // the frame we need is missing: wait a little, then skip to a keyframe
                    let waited = held.values().map(|(_, at)| at.elapsed()).max().unwrap_or_default();
                    if !held.is_empty() && (waited > REORDER_WAIT || held.len() > 30) {
                        next = None;
                        if !held.values().any(|(p, _)| p.key) {
                            ask(&mut last_ask);
                        }
                        continue;
                    }
                    break;
                }
            }
        })
        .expect("decoder thread");
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn scene(w: usize, h: usize, t: usize) -> Vec<u8> {
        let mut v = vec![0u8; w * h * 3];
        for j in 0..h {
            for i in 0..w {
                let p = (j * w + i) * 3;
                v[p] = ((i + t * 3) % 256) as u8;
                v[p + 1] = ((j * 2) % 256) as u8;
                v[p + 2] = if (i / 40 + j / 40 + t / 5) % 2 == 0 { 200 } else { 40 };
            }
        }
        v
    }

    #[test]
    fn colour_round_trip() {
        let (w, h) = (64, 32);
        let rgb = scene(w, h, 0);
        let back = i420_to_rgba(&rgb_to_i420(&rgb, w, h), w, h);
        let err: f64 = rgb.chunks(3).zip(back.chunks(4)).map(|(a, b)| (0..3).map(|k| (a[k] as f64 - b[k] as f64).abs()).sum::<f64>()).sum::<f64>() / (w * h * 3) as f64;
        assert!(err < 12.0, "mean error {err}");
    }

    /// VP9 through the decoder thread: all frames come back in order, a lost frame makes the
    /// receiver ask for a keyframe, and the stream recovers at the next keyframe.
    #[test]
    fn vp9_stream_recovers_from_a_lost_frame() {
        let (w, h) = (640, 360);
        let want_key = Arc::new(AtomicBool::new(false));
        let mut enc = VideoEncoder::new(CAMERA, want_key.clone());
        let shown = Arc::new(Mutex::new(Vec::<(usize, usize)>::new()));
        let asked = Arc::new(AtomicBool::new(false));
        let tx = {
            let (s, a) = (shown.clone(), asked.clone());
            spawn_decoder("test-dec".into(), move |p| s.lock().unwrap().push((p.w, p.h)), move || a.store(true, Ordering::Relaxed))
        };
        let mut bytes = 0;
        let t0 = Instant::now();
        for t in 0..30 {
            let f = enc.encode_rgb(&scene(w, h, t), w, h).expect("a frame");
            bytes += f.data.len();
            assert_eq!(f.key, t == 0, "frame {t}");
            if t != 12 {
                tx.send(Packet { seq: f.seq, key: f.key, data: f.data }).unwrap();
            }
        }
        let ms_per_frame = t0.elapsed().as_secs_f64() * 1000.0 / 30.0;
        std::thread::sleep(Duration::from_millis(600));
        assert!(asked.load(Ordering::Relaxed), "the gap asked for a keyframe");
        let before = shown.lock().unwrap().len();
        assert_eq!(before, 12, "frames 1..12 shown, the rest wait for a keyframe");
        // the sender answers with a keyframe
        want_key.store(true, Ordering::Relaxed);
        for t in 30..35 {
            let f = enc.encode_rgb(&scene(w, h, t), w, h).unwrap();
            assert_eq!(f.key, t == 30);
            tx.send(Packet { seq: f.seq, key: f.key, data: f.data }).unwrap();
        }
        std::thread::sleep(Duration::from_millis(400));
        let after = shown.lock().unwrap().clone();
        assert_eq!(after.len(), 17, "recovered at the keyframe");
        assert_eq!(after[0], (w, h));
        let kbps = bytes as f64 * 8.0 / (30.0 / CAMERA.fps as f64) / 1000.0;
        eprintln!("VP9 640x360: {ms_per_frame:.1} ms/frame to convert+encode, {kbps:.0} kbit/s at {} fps on a moving test scene", CAMERA.fps);
    }
}
