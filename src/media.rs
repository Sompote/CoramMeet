//! Local media: camera and screen capture (JPEG frames), microphone capture and the
//! loudspeaker mixer. Audio is Opus (48 kHz mono, 20 ms frames, in-band FEC) and is played
//! out through one WebRTC NetEq per participant (adaptive jitter buffer, loss concealment,
//! time stretching), the pipeline of videocall-rs (github.com/security-union/videocall-rs).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tokio::sync::mpsc::UnboundedSender;

use crate::net::{Outgoing, VideoKind};

/// Opus and NetEq run at 48 kHz.
pub const RATE: u32 = 48_000;
/// 20 ms at 48 kHz: one Opus packet.
pub const FRAME: usize = 960;
/// 10 ms: one NetEq pull.
const PULL: usize = 480;
const OPUS_PT: u8 = 111;
/// Opus bit rate for voice.
const OPUS_BPS: u32 = 32_000;

/// A decoded picture for the UI, with a counter so the UI uploads each one once.
#[derive(Clone, Default)]
pub struct Picture {
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
    pub seq: u64,
}

/// The newest picture of a local source and a line about the source's state.
#[derive(Default)]
pub struct Preview {
    pub pic: Option<Picture>,
    pub note: String,
}

pub type Shared<T> = Arc<Mutex<T>>;

fn send_vp9(out: &UnboundedSender<Outgoing>, kind: VideoKind, f: crate::video::Encoded) {
    let _ = out.send(Outgoing::Video { kind, seq: f.seq, key: f.key, data: f.data });
}

fn rgba_of(rgb: &image::RgbImage) -> Vec<u8> {
    let mut v = Vec::with_capacity(rgb.len() / 3 * 4);
    for p in rgb.pixels() {
        v.extend_from_slice(&[p[0], p[1], p[2], 255]);
    }
    v
}

fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let s = (max_w as f32 / w as f32).min(max_h as f32 / h as f32).min(1.0);
    (((w as f32 * s) as u32).max(2) & !1, ((h as f32 * s) as u32).max(2) & !1)
}

// ---------------------------------------------------------------------------------------
// camera

/// Runs the camera on its own thread until `stop`: 384 × 216 (or the camera's aspect) at about
/// 12 frames a second. The camera is closed while `on` is false, so its light goes off.
pub fn spawn_camera(on: Arc<AtomicBool>, stop: Arc<AtomicBool>, want_key: Arc<AtomicBool>, out: UnboundedSender<Outgoing>, preview: Shared<Preview>, notify: Arc<dyn Fn() + Send + Sync>) {
    std::thread::Builder::new()
        .name("camera".into())
        .spawn(move || camera_loop(on, stop, want_key, out, preview, notify))
        .expect("camera thread");
}

fn camera_loop(on: Arc<AtomicBool>, stop: Arc<AtomicBool>, want_key: Arc<AtomicBool>, out: UnboundedSender<Outgoing>, preview: Shared<Preview>, notify: Arc<dyn Fn() + Send + Sync>) {
    use nokhwa::pixel_format::RgbFormat;
    use nokhwa::utils::{CameraIndex, RequestedFormat, RequestedFormatType};

    let set_note = |s: &str| {
        preview.lock().unwrap().note = s.to_string();
        notify();
    };
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        nokhwa::nokhwa_initialize(move |ok| {
            let _ = tx.send(ok);
        });
        if !rx.recv_timeout(Duration::from_secs(60)).unwrap_or(false) {
            set_note("Camera permission denied (System Settings › Privacy › Camera)");
            return;
        }
    }
    let mut cam = None;
    for kind in [RequestedFormatType::AbsoluteHighestFrameRate, RequestedFormatType::None] {
        match nokhwa::Camera::new(CameraIndex::Index(0), RequestedFormat::new::<RgbFormat>(kind)) {
            Ok(c) => {
                cam = Some(c);
                break;
            }
            Err(e) => set_note(&format!("No camera: {e}")),
        }
    }
    let Some(mut cam) = cam else { return };
    set_note("");
    let mut open = false;
    let mut seq = 0u64;
    let mut enc = crate::video::VideoEncoder::new(crate::video::CAMERA, want_key);
    let period = Duration::from_millis(1000 / crate::video::CAMERA.fps as u64);
    while !stop.load(Ordering::Relaxed) {
        if !on.load(Ordering::Relaxed) {
            if open {
                let _ = cam.stop_stream();
                open = false;
                preview.lock().unwrap().pic = None;
                notify();
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        if !open {
            if let Err(e) = cam.open_stream() {
                set_note(&format!("Camera did not start: {e}"));
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            open = true;
        }
        let t0 = Instant::now();
        let img = match cam.frame().and_then(|f| f.decode_image::<RgbFormat>()) {
            Ok(img) => img,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
        };
        let (w, h) = (img.width(), img.height());
        let Some(rgb) = image::RgbImage::from_raw(w, h, img.into_raw()) else { continue };
        let (tw, th) = fit(w, h, 640, 360);
        // sent as it is; only the self view is mirrored, as Zoom does
        let small = image::imageops::thumbnail(&rgb, tw, th);
        if let Some(f) = enc.encode_rgb(small.as_raw(), tw as usize, th as usize) {
            send_vp9(&out, VideoKind::Camera, f);
        }
        let mirrored = image::imageops::flip_horizontal(&small);
        seq += 1;
        preview.lock().unwrap().pic = Some(Picture { w: tw as usize, h: th as usize, rgba: rgba_of(&mirrored), seq });
        notify();
        if let Some(rest) = period.checked_sub(t0.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    if open {
        let _ = cam.stop_stream();
    }
}

// ---------------------------------------------------------------------------------------
// screen

/// A screen that can be shared.
#[derive(Clone)]
pub struct Screen {
    pub index: usize,
    pub label: String,
}

pub fn screens() -> Vec<Screen> {
    let Ok(all) = xcap::Monitor::all() else { return Vec::new() };
    all.iter()
        .enumerate()
        .map(|(i, m)| {
            let name = m.name().unwrap_or_else(|_| format!("Screen {}", i + 1));
            let (w, h) = (m.width().unwrap_or(0), m.height().unwrap_or(0));
            let primary = m.is_primary().unwrap_or(false);
            Screen { index: i, label: format!("{name} · {w} × {h}{}", if primary { " · main" } else { "" }) }
        })
        .collect()
}

/// Shares screen `index` until `stop`: VP9 up to 1920 px wide at about 5 frames a second. A
/// frame is encoded only when the picture changed or a receiver asked for a keyframe (a late
/// joiner), so a still screen costs nothing.
pub fn spawn_screen(index: usize, stop: Arc<AtomicBool>, want_key: Arc<AtomicBool>, out: UnboundedSender<Outgoing>, preview: Shared<Preview>, notify: Arc<dyn Fn() + Send + Sync>) {
    std::thread::Builder::new()
        .name("screen".into())
        .spawn(move || {
            let monitor = match xcap::Monitor::all().ok().and_then(|v| v.into_iter().nth(index)) {
                Some(m) => m,
                None => {
                    preview.lock().unwrap().note = "That screen is gone".into();
                    notify();
                    return;
                }
            };
            let mut seq = 0u64;
            let mut last_hash = 0u64;
            let mut enc = crate::video::VideoEncoder::new(crate::video::SCREEN, want_key.clone());
            let period = Duration::from_millis(1000 / crate::video::SCREEN.fps as u64);
            while !stop.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                match monitor.capture_image() {
                    Ok(img) => {
                        let (w, h) = (img.width(), img.height());
                        let raw = img.into_raw();
                        let hash = sample_hash(&raw);
                        if hash != last_hash || want_key.load(Ordering::Relaxed) {
                            last_hash = hash;
                            let mut rgb = image::RgbImage::new(w, h);
                            for (d, s) in rgb.as_mut().chunks_exact_mut(3).zip(raw.chunks_exact(4)) {
                                d.copy_from_slice(&s[..3]);
                            }
                            let (tw, th) = fit(w, h, 1920, 1200);
                            let small = if (tw, th) == (w, h) { rgb } else { image::imageops::thumbnail(&rgb, tw, th) };
                            if let Some(f) = enc.encode_rgb(small.as_raw(), tw as usize, th as usize) {
                                send_vp9(&out, VideoKind::Screen, f);
                            }
                            seq += 1;
                            let mut p = preview.lock().unwrap();
                            p.pic = Some(Picture { w: tw as usize, h: th as usize, rgba: rgba_of(&small), seq });
                            p.note.clear();
                            drop(p);
                            notify();
                        }
                    }
                    Err(e) => {
                        preview.lock().unwrap().note = format!("Screen capture failed: {e}. On macOS allow Screen Recording for this app (System Settings › Privacy & Security).");
                        notify();
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
                if let Some(rest) = period.checked_sub(t0.elapsed()) {
                    std::thread::sleep(rest);
                }
            }
            let mut p = preview.lock().unwrap();
            p.pic = None;
            p.note.clear();
        })
        .expect("screen thread");
}

/// A cheap fingerprint of a frame: every 97th pixel.
fn sample_hash(raw: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for px in raw.chunks_exact(4).step_by(97) {
        for b in &px[..3] {
            h = (h ^ *b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

// ---------------------------------------------------------------------------------------
// audio

/// One participant's voice: NetEq and how loud the last 10 ms were.
struct Voice {
    neteq: Box<neteq::NetEq>,
    heard: Instant,
}

fn new_neteq() -> Box<neteq::NetEq> {
    let config = neteq::Config { sample_rate_hz: RATE as i32, enable_muted_state: true, ..neteq::Config::default() };
    let mut n = neteq::NetEq::builder(config).build();
    n.register_payload_type(OPUS_PT as i32, &neteq::SdpAudioFormat::new("opus", RATE as i32, 2));
    n.create_decoder(OPUS_PT as i32);
    Box::new(n)
}

struct MixState {
    voices: HashMap<u32, Voice>,
    frame: neteq::AudioFrame,
    /// 48 kHz mix waiting to be played, and the resampler's position in it.
    mix: Vec<f32>,
    pos: f64,
    epoch: Instant,
}

/// The loudspeaker side: Opus packets in, one 48 kHz mix out.
pub struct Mixer {
    st: Mutex<MixState>,
}

impl Default for Mixer {
    fn default() -> Self {
        Mixer { st: Mutex::new(MixState { voices: HashMap::new(), frame: neteq::AudioFrame::new(), mix: Vec::new(), pos: 0.0, epoch: Instant::now() }) }
    }
}

impl Mixer {
    /// An Opus packet from participant `id`, number `seq` (20 ms each).
    pub fn push(&self, id: u32, seq: u16, opus: &[u8]) {
        let mut st = self.st.lock().unwrap();
        let now_us = st.epoch.elapsed().as_micros() as i64;
        let v = st.voices.entry(id).or_insert_with(|| Voice { neteq: new_neteq(), heard: Instant::now() - Duration::from_secs(10) });
        let header = neteq::RtpHeader { marker_bit: false, payload_type: OPUS_PT, sequence_number: seq, timestamp: (seq as u32).wrapping_mul(FRAME as u32), ssrc: id };
        let info = neteq::RtpPacketInfo::new(&header, Some(now_us));
        let _ = v.neteq.insert_packet(&header, opus, info);
    }

    pub fn remove(&self, id: u32) {
        self.st.lock().unwrap().voices.remove(&id);
    }

    /// Who spoke in the last 0.6 s (the active-speaker frame).
    pub fn speaking(&self) -> Vec<u32> {
        let st = self.st.lock().unwrap();
        st.voices.iter().filter(|(_, v)| v.heard.elapsed() < Duration::from_millis(600)).map(|(id, _)| *id).collect()
    }

    /// Pulls 10 ms from every NetEq and appends their sum to the mix.
    fn pull(st: &mut MixState) {
        let mut sum = [0f32; PULL];
        let MixState { voices, frame, .. } = st;
        for v in voices.values_mut() {
            let Ok(r) = v.neteq.get_audio(frame, None) else { continue };
            if r.muted {
                continue;
            }
            let data = frame.data();
            let ch = (data.len() / PULL).max(1);
            let mut e = 0f32;
            for (i, s) in sum.iter_mut().enumerate() {
                let x = data.get(i * ch).copied().unwrap_or(0) as f32 / 32768.0;
                e += x * x;
                *s += x;
            }
            if (e / PULL as f32).sqrt() > 0.02 {
                v.heard = Instant::now();
            }
        }
        st.mix.extend(sum.iter().map(|x| x.clamp(-1.0, 1.0)));
    }

    /// Fills `out` (mono, at the device rate) from the 48 kHz mix, linear interpolation.
    fn fill(&self, out: &mut [f32], device_rate: u32) {
        let step = RATE as f64 / device_rate as f64;
        let mut st = self.st.lock().unwrap();
        for o in out.iter_mut() {
            while st.pos as usize + 1 >= st.mix.len() {
                Self::pull(&mut st);
            }
            let i = st.pos as usize;
            let f = (st.pos - i as f64) as f32;
            *o = st.mix[i] + (st.mix[i + 1] - st.mix[i]) * f;
            st.pos += step;
        }
        // keep one sample of history for the interpolation
        let used = (st.pos as usize).saturating_sub(1);
        if used > 0 {
            st.mix.drain(..used);
            st.pos -= used as f64;
        }
    }
}

/// Microphone → 48 kHz → Opus → network, and the mixer → loudspeaker.
pub struct Audio {
    _input: Option<cpal::Stream>,
    _output: Option<cpal::Stream>,
    pub input_name: String,
    pub output_name: String,
    pub problems: Vec<String>,
    /// The microphone's level, 0..1 as f32 bits (for the meter on the mic button).
    pub mic_level: Arc<AtomicU32>,
}

impl Audio {
    /// `tap` also gets the microphone's 20 ms frames (48 kHz) while it is on: the agents'
    /// transcript.
    pub fn start(mixer: Arc<Mixer>, out: UnboundedSender<Outgoing>, mic_on: Arc<AtomicBool>, tap: Option<MicTap>) -> Audio {
        let host = cpal::default_host();
        let mut problems = Vec::new();
        let mic_level = Arc::new(AtomicU32::new(0));
        let (input, input_name) = match host.default_input_device() {
            Some(d) => {
                let name = d.name().unwrap_or_else(|_| "Microphone".into());
                match build_input(&d, out, mic_on, mic_level.clone(), tap) {
                    Ok(s) => (Some(s), name),
                    Err(e) => {
                        problems.push(format!("Microphone: {e}"));
                        (None, name)
                    }
                }
            }
            None => {
                problems.push("No microphone".into());
                (None, String::new())
            }
        };
        let (output, output_name) = match host.default_output_device() {
            Some(d) => {
                let name = d.name().unwrap_or_else(|_| "Speaker".into());
                match build_output(&d, mixer) {
                    Ok(s) => (Some(s), name),
                    Err(e) => {
                        problems.push(format!("Speaker: {e}"));
                        (None, name)
                    }
                }
            }
            None => {
                problems.push("No speaker".into());
                (None, String::new())
            }
        };
        Audio { _input: input, _output: output, input_name, output_name, problems, mic_level }
    }
}

/// Mono, resampled to 48 kHz (low-passed first when the device rate is higher), cut into
/// 20 ms frames.
struct Down {
    step: f64,
    t: f64,
    prev: f32,
    lp: f32,
    a: f32,
    buf: Vec<i16>,
    peak: f32,
}

impl Down {
    fn new(in_rate: u32) -> Self {
        let a = if in_rate > RATE { 1.0 - (-2.0 * std::f32::consts::PI * 20_000.0 / in_rate as f32).exp() } else { 1.0 };
        Down { step: in_rate as f64 / RATE as f64, t: 0.0, prev: 0.0, lp: 0.0, a, buf: Vec::with_capacity(FRAME), peak: 0.0 }
    }

    fn push(&mut self, x: f32, emit: &mut impl FnMut(Vec<i16>, f32)) {
        self.lp += self.a * (x - self.lp);
        let x = self.lp;
        while self.t <= 1.0 {
            let y = self.prev + (x - self.prev) * self.t as f32;
            self.peak = self.peak.max(y.abs());
            self.buf.push((y.clamp(-1.0, 1.0) * 32767.0) as i16);
            if self.buf.len() == FRAME {
                emit(std::mem::replace(&mut self.buf, Vec::with_capacity(FRAME)), self.peak);
                self.peak = 0.0;
            }
            self.t += self.step;
        }
        self.t -= 1.0;
        self.prev = x;
    }
}

pub fn opus_encoder() -> anyhow::Result<ropus::Encoder> {
    ropus::Encoder::builder(RATE, ropus::Channels::Mono, ropus::Application::Voip)
        .bitrate(ropus::Bitrate::Bits(OPUS_BPS))
        .inband_fec(ropus::InbandFec::Enabled)
        .packet_loss_perc(10)
        .complexity(8)
        .build()
        .map_err(|e| anyhow::anyhow!("Opus encoder: {e:?}"))
}

/// Gets the microphone's frames.
pub type MicTap = Arc<dyn Fn(&[i16]) + Send + Sync>;

fn build_input(d: &cpal::Device, out: UnboundedSender<Outgoing>, on: Arc<AtomicBool>, level: Arc<AtomicU32>, tap: Option<MicTap>) -> anyhow::Result<cpal::Stream> {
    let cfg = d.default_input_config()?;
    let fmt = cfg.sample_format();
    let cfg: cpal::StreamConfig = cfg.into();
    let ch = cfg.channels as usize;
    let mut down = Down::new(cfg.sample_rate.0);
    let mut enc = opus_encoder()?;
    let mut packet = vec![0u8; 1500];
    let mut seq: u16 = 0;
    let mut emit = move |frame: Vec<i16>, peak: f32| {
        level.store(peak.to_bits(), Ordering::Relaxed);
        if on.load(Ordering::Relaxed) {
            if let Some(t) = &tap {
                t(&frame);
            }
            if let Ok(n) = enc.encode(&frame, &mut packet) {
                let _ = out.send(Outgoing::Audio { seq, opus: Bytes::copy_from_slice(&packet[..n]) });
                seq = seq.wrapping_add(1);
            }
        }
    };
    let err = |e| eprintln!("microphone: {e}");
    macro_rules! stream {
        ($t:ty) => {
            d.build_input_stream(
                &cfg,
                move |data: &[$t], _: &cpal::InputCallbackInfo| {
                    for f in data.chunks(ch) {
                        let x = f.iter().map(|s| <f32 as cpal::FromSample<$t>>::from_sample_(*s)).sum::<f32>() / ch as f32;
                        down.push(x, &mut emit);
                    }
                },
                err,
                None,
            )?
        };
    }
    let s = match fmt {
        cpal::SampleFormat::F32 => stream!(f32),
        cpal::SampleFormat::I16 => stream!(i16),
        cpal::SampleFormat::U16 => stream!(u16),
        cpal::SampleFormat::I32 => stream!(i32),
        other => anyhow::bail!("sample format {other:?} not supported"),
    };
    s.play()?;
    Ok(s)
}

fn build_output(d: &cpal::Device, mixer: Arc<Mixer>) -> anyhow::Result<cpal::Stream> {
    let cfg = d.default_output_config()?;
    let fmt = cfg.sample_format();
    let cfg: cpal::StreamConfig = cfg.into();
    let ch = cfg.channels as usize;
    let rate = cfg.sample_rate.0;
    let mut mono: Vec<f32> = Vec::new();
    let err = |e| eprintln!("speaker: {e}");
    macro_rules! stream {
        ($t:ty) => {
            d.build_output_stream(
                &cfg,
                move |data: &mut [$t], _: &cpal::OutputCallbackInfo| {
                    let n = data.len() / ch;
                    mono.resize(n, 0.0);
                    mixer.fill(&mut mono, rate);
                    for (f, x) in data.chunks_mut(ch).zip(mono.iter()) {
                        for s in f {
                            *s = <$t as cpal::FromSample<f32>>::from_sample_(*x);
                        }
                    }
                },
                err,
                None,
            )?
        };
    }
    let s = match fmt {
        cpal::SampleFormat::F32 => stream!(f32),
        cpal::SampleFormat::I16 => stream!(i16),
        cpal::SampleFormat::U16 => stream!(u16),
        cpal::SampleFormat::I32 => stream!(i32),
        other => anyhow::bail!("sample format {other:?} not supported"),
    };
    s.play()?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_makes_20ms_frames_at_48k() {
        for rate in [44_100, 48_000, 96_000] {
            let mut d = Down::new(rate);
            let mut frames = 0;
            for i in 0..rate {
                d.push((i as f32 * 0.01).sin() * 0.5, &mut |f, _| {
                    assert_eq!(f.len(), FRAME);
                    frames += 1;
                });
            }
            assert!((49..=50).contains(&frames), "{frames} frames from 1 s at {rate} Hz");
        }
    }

    /// A 440 Hz tone through Opus and NetEq comes out as a 440 Hz tone, with 10 % of the
    /// packets lost and the rest out of order in pairs.
    #[test]
    fn opus_through_neteq_survives_loss_and_reordering() {
        let mut enc = opus_encoder().unwrap();
        let mixer = Mixer::default();
        let mut buf = vec![0u8; 1500];
        let mut packets = Vec::new();
        let mut bytes = 0;
        for k in 0..150u16 {
            let pcm: Vec<i16> = (0..FRAME).map(|i| (((k as usize * FRAME + i) as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 12_000.0) as i16).collect();
            let n = enc.encode(&pcm, &mut buf).unwrap();
            bytes += n;
            packets.push((k, buf[..n].to_vec()));
        }
        let kbps = bytes as f32 * 8.0 / 3.0 / 1000.0;
        assert!(kbps < 45.0, "{kbps} kbit/s");
        // play it out in real time steps: 20 ms of packets, then 20 ms of audio pulled
        let mut out = Vec::new();
        let mut chunk = vec![0f32; 960];
        for pair in packets.chunks(2) {
            for (k, p) in pair.iter().rev() {
                if k % 10 != 7 {
                    mixer.push(1, *k, p);
                }
            }
            for _ in 0..2 {
                mixer.fill(&mut chunk, RATE);
                out.extend_from_slice(&chunk);
            }
        }
        let tail = &out[out.len() / 2..];
        let rms = (tail.iter().map(|x| x * x).sum::<f32>() / tail.len() as f32).sqrt();
        assert!(rms > 0.15, "rms {rms}: the tone did not come through");
        let crossings = tail.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        let hz = crossings as f32 / (tail.len() as f32 / RATE as f32);
        assert!((hz - 440.0).abs() < 25.0, "{hz} Hz");
        assert!(mixer.speaking().contains(&1));
        eprintln!("Opus {kbps:.1} kbit/s; tone out {hz:.0} Hz, rms {rms:.2}");
    }
}
