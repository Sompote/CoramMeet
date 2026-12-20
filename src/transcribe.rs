//! Speech to text for the meeting's AI agents. Each speaker's voice (the guests' Opus packets
//! and this computer's microphone) is decoded, cut into utterances at pauses and sent to a
//! transcription server that speaks OpenAI's `POST /audio/transcriptions` API: a local
//! whisper server (speaches, LocalAI, whisper.cpp's server) or a cloud one (OpenAI, Groq).
//! Nothing runs unless the agents' transcript is turned on, and nothing is kept but the text.
//!
//! The app stays pure Rust: the audio goes out as a WAV file over HTTPS (reqwest + rustls).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::mpsc;

/// The speaker number of this computer's own microphone.
pub const SELF: u32 = u32::MAX - 1;
/// Whisper's rate.
const RATE: usize = 16_000;
/// 20 ms at 16 kHz.
const FRAME: usize = 320;
/// Speech shorter than this (in frames of 20 ms) is dropped as a cough or a click.
const MIN_VOICED: usize = 15;
/// A pause this long (frames) ends an utterance.
const END_PAUSE: usize = 40;
/// An utterance is cut at this length (frames): 25 s.
const MAX_FRAMES: usize = 1250;
/// Audio kept from before the speech started (frames).
const PRE_ROLL: usize = 10;
/// Utterances waiting for the server before new ones are skipped.
const MAX_PENDING: usize = 24;

/// Where the transcription server is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SttConfig {
    /// Base URL of an OpenAI-compatible API, such as `http://127.0.0.1:8000/v1`.
    pub url: String,
    pub model: String,
    /// Sent as a bearer token when not empty.
    pub key: String,
    /// ISO 639-1 code such as `en` or `th`; empty lets the server detect it.
    pub language: String,
}

impl SttConfig {
    pub fn ready(&self) -> bool {
        !self.url.trim().is_empty() && !self.model.trim().is_empty()
    }
}

/// What the transcriber tells the app.
#[derive(Debug)]
pub enum SttEvent {
    /// Someone said `text`, starting at `at`.
    /// `pcm` is the utterance (16 kHz mono), for a voice bot that is asked by name.
    Line { speaker: u32, text: String, at: SystemTime, pcm: Arc<Vec<i16>> },
    /// The server answered: any earlier problem is over.
    Working,
    Problem(String),
}

/// One speaker's decoder and utterance cutter.
struct Speaker {
    dec: Option<ropus::Decoder>,
    cut: Cutter,
    heard: Instant,
}

struct Job {
    speaker: u32,
    pcm: Vec<i16>,
    at: SystemTime,
}

pub struct Transcriber {
    /// Transcribing at all (the agents' transcript is on and an agent is here).
    on: AtomicBool,
    speakers: Mutex<HashMap<u32, Speaker>>,
    config: Mutex<SttConfig>,
    jobs: mpsc::UnboundedSender<Job>,
    pending: AtomicUsize,
    /// How many of this computer's agents are speaking: the microphone is not transcribed
    /// meanwhile, so an agent's voice from the loudspeaker is not taken for the user's.
    pub speaking: Arc<AtomicUsize>,
}

impl Transcriber {
    /// Starts the worker that talks to the server on `rt`. `out` gets the lines.
    pub fn start(rt: &tokio::runtime::Handle, out: impl Fn(SttEvent) + Send + Sync + 'static) -> Arc<Transcriber> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
        let t = Arc::new(Transcriber { on: AtomicBool::new(false), speakers: Default::default(), config: Default::default(), jobs: tx, pending: AtomicUsize::new(0), speaking: Default::default() });
        let weak: Weak<Transcriber> = Arc::downgrade(&t);
        let out = Arc::new(out);
        rt.spawn(async move {
            let client = http_client();
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    job = rx.recv() => {
                        let Some(job) = job else { break };
                        let Some(t) = weak.upgrade() else { break };
                        t.pending.fetch_sub(1, Ordering::Relaxed);
                        let config = t.config.lock().unwrap().clone();
                        drop(t);
                        if !config.ready() {
                            continue;
                        }
                        match &client {
                            Ok(client) => match transcribe(client, &config, &job.pcm).await {
                                Ok(text) => {
                                    out(SttEvent::Working);
                                    if let Some(text) = clean(&text, job.pcm.len()) {
                                        out(SttEvent::Line { speaker: job.speaker, text, at: job.at, pcm: Arc::new(job.pcm) });
                                    }
                                }
                                Err(e) => out(SttEvent::Problem(format!("Speech to text: {e:#}"))),
                            },
                            Err(e) => out(SttEvent::Problem(format!("Speech to text: {e:#}"))),
                        }
                    }
                    _ = tick.tick() => {
                        // a speaker who went quiet (muted, or the packets stopped) ends their utterance
                        let Some(t) = weak.upgrade() else { break };
                        t.flush_quiet(Duration::from_millis(800));
                    }
                }
            }
        });
        t
    }

    pub fn set_on(&self, on: bool) {
        if !on {
            self.speakers.lock().unwrap().clear();
        }
        self.on.store(on, Ordering::Relaxed);
    }

    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    pub fn set_config(&self, c: SttConfig) {
        *self.config.lock().unwrap() = c;
    }

    /// An Opus packet (20 ms, 48 kHz mono) from participant `id`.
    pub fn push_opus(&self, id: u32, opus: &[u8]) {
        if !self.is_on() {
            return;
        }
        let mut sp = self.speakers.lock().unwrap();
        let s = sp.entry(id).or_insert_with(Speaker::new);
        let Some(dec) = s.dec.as_mut() else { return };
        let mut pcm = [0i16; 5760];
        let Ok(n) = dec.decode(opus, &mut pcm, ropus::DecodeMode::Normal) else { return };
        s.heard = Instant::now();
        let done = s.cut.push_48k(&pcm[..n]);
        drop(sp);
        self.send(id, done);
    }

    /// 48 kHz mono samples of participant `id` (this computer's microphone: `SELF`).
    pub fn push_pcm(&self, id: u32, pcm: &[i16]) {
        if !self.is_on() || (id == SELF && self.speaking.load(Ordering::Relaxed) > 0) {
            return;
        }
        let mut sp = self.speakers.lock().unwrap();
        let s = sp.entry(id).or_insert_with(Speaker::new);
        s.heard = Instant::now();
        let done = s.cut.push_48k(pcm);
        drop(sp);
        self.send(id, done);
    }

    pub fn forget(&self, id: u32) {
        self.speakers.lock().unwrap().remove(&id);
    }

    fn flush_quiet(&self, after: Duration) {
        let mut done = Vec::new();
        for (id, s) in self.speakers.lock().unwrap().iter_mut() {
            if s.heard.elapsed() > after {
                if let Some(u) = s.cut.finish() {
                    done.push((*id, u));
                }
            }
        }
        for (id, u) in done {
            self.send(id, vec![u]);
        }
    }

    fn send(&self, speaker: u32, done: Vec<Utterance>) {
        for u in done {
            if self.pending.load(Ordering::Relaxed) >= MAX_PENDING {
                continue;
            }
            self.pending.fetch_add(1, Ordering::Relaxed);
            let _ = self.jobs.send(Job { speaker, pcm: u.pcm, at: u.at });
        }
    }
}

impl Speaker {
    fn new() -> Self {
        Speaker { dec: ropus::Decoder::new(48_000, ropus::Channels::Mono).ok(), cut: Cutter::default(), heard: Instant::now() }
    }
}

// ---------------------------------------------------------------------------------------
// cutting speech into utterances

pub struct Utterance {
    pub pcm: Vec<i16>,
    pub at: SystemTime,
}

/// 48 kHz in, 16 kHz utterances out: a frame of 20 ms is speech when it is clearly louder than
/// the speaker's background, and an utterance ends at a pause of 0.8 s or after 25 s.
#[derive(Default)]
pub struct Cutter {
    /// Leftover 48 kHz samples (fewer than 3) and the 16 kHz frame being filled.
    rest: Vec<i16>,
    frame: Vec<i16>,
    /// The frames before speech starts, for the onset.
    pre: std::collections::VecDeque<Vec<i16>>,
    /// The utterance so far, in frames.
    cur: Vec<Vec<i16>>,
    started: Option<SystemTime>,
    voiced: usize,
    pause: usize,
    /// The background level (RMS, 0..1).
    floor: f32,
}

impl Cutter {
    pub fn push_48k(&mut self, pcm: &[i16]) -> Vec<Utterance> {
        let mut out = Vec::new();
        self.rest.extend_from_slice(pcm);
        let whole = self.rest.len() / 3 * 3;
        let samples: Vec<i16> = self.rest[..whole].chunks_exact(3).map(|c| ((c[0] as i32 + c[1] as i32 + c[2] as i32) / 3) as i16).collect();
        self.rest.drain(..whole);
        for s in samples {
            self.frame.push(s);
            if self.frame.len() == FRAME {
                let f = std::mem::replace(&mut self.frame, Vec::with_capacity(FRAME));
                if let Some(u) = self.frame_in(f) {
                    out.push(u);
                }
            }
        }
        out
    }

    fn frame_in(&mut self, f: Vec<i16>) -> Option<Utterance> {
        let rms = (f.iter().map(|&s| (s as f32 / 32768.0).powi(2)).sum::<f32>() / f.len() as f32).sqrt();
        if self.floor == 0.0 {
            self.floor = 0.003;
        }
        let speech = rms > (self.floor * 3.0).max(0.012);
        // the background follows quiet frames quickly, the rest slowly, speech hardly at all
        let k = if rms < self.floor { 0.2 } else if speech { 0.0002 } else { 0.02 };
        self.floor += k * (rms - self.floor);
        if self.started.is_none() {
            if speech {
                let back = Duration::from_millis(20 * self.pre.len() as u64);
                self.started = Some(SystemTime::now() - back);
                self.cur.extend(self.pre.drain(..));
                self.cur.push(f);
                self.voiced = 1;
                self.pause = 0;
            } else {
                self.pre.push_back(f);
                if self.pre.len() > PRE_ROLL {
                    self.pre.pop_front();
                }
            }
            return None;
        }
        self.cur.push(f);
        if speech {
            self.voiced += 1;
            self.pause = 0;
        } else {
            self.pause += 1;
        }
        if self.pause >= END_PAUSE || self.cur.len() >= MAX_FRAMES {
            return self.finish();
        }
        None
    }

    /// Ends the utterance in progress, if it holds enough speech.
    pub fn finish(&mut self) -> Option<Utterance> {
        let at = self.started.take()?;
        let frames = std::mem::take(&mut self.cur);
        let voiced = std::mem::replace(&mut self.voiced, 0);
        // keep a little of the trailing pause, drop the rest
        let keep = frames.len().saturating_sub(self.pause.saturating_sub(10));
        self.pause = 0;
        if voiced < MIN_VOICED {
            return None;
        }
        Some(Utterance { pcm: frames[..keep].concat(), at })
    }
}

// ---------------------------------------------------------------------------------------
// the server

/// A WAV file of 16 kHz mono 16-bit samples.
pub fn wav(pcm: &[i16]) -> Vec<u8> {
    let data = (pcm.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + data as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&1u16.to_le_bytes()); // mono
    b.extend_from_slice(&(RATE as u32).to_le_bytes());
    b.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data.to_le_bytes());
    for s in pcm {
        b.extend_from_slice(&s.to_le_bytes());
    }
    b
}

/// An HTTPS client that trusts the operating system's certificates, as the rest of the app.
pub fn http_client() -> anyhow::Result<reqwest::Client> {
    // the TLS crypto iroh uses (ring), for reqwest's rustls
    let _ = iroh_relay::tls::default_provider().as_ref().clone().install_default();
    Ok(reqwest::Client::builder().timeout(Duration::from_secs(90)).build()?)
}

async fn transcribe(client: &reqwest::Client, c: &SttConfig, pcm: &[i16]) -> anyhow::Result<String> {
    let boundary = format!("corammeet{:016x}", SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1));
    let mut body = Vec::new();
    let mut field = |name: &str, value: &str| {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    };
    field("model", c.model.trim());
    field("response_format", "json");
    if !c.language.trim().is_empty() {
        field("language", c.language.trim());
    }
    body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes());
    body.extend_from_slice(&wav(pcm));
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let url = format!("{}/audio/transcriptions", c.url.trim().trim_end_matches('/'));
    let mut req = client.post(&url).header("Content-Type", format!("multipart/form-data; boundary={boundary}")).body(body);
    if !c.key.trim().is_empty() {
        req = req.bearer_auth(c.key.trim());
    }
    let resp = req.send().await.map_err(|e| anyhow::anyhow!("could not reach {url} ({e})"))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        let msg = serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|v| v["error"]["message"].as_str().or(v["error"].as_str()).or(v["detail"].as_str()).map(str::to_string)).unwrap_or_else(|| text.chars().take(200).collect());
        anyhow::bail!("the server answered {status}: {msg}");
    }
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|_| anyhow::anyhow!("the server's answer is not JSON: {}", text.chars().take(120).collect::<String>()))?;
    Ok(v["text"].as_str().unwrap_or_default().to_string())
}

/// The text worth keeping: not empty, and not one of the phrases Whisper invents for noise.
fn clean(text: &str, samples: usize) -> Option<String> {
    let t = text.trim();
    if !t.chars().any(char::is_alphanumeric) {
        return None;
    }
    let short = samples < RATE * 2;
    let lower = t.to_lowercase();
    let noise = ["thank you.", "thanks for watching!", "thank you for watching.", "you", "bye.", "subtitles by the amara.org community"];
    if short && noise.contains(&lower.as_str()) {
        return None;
    }
    Some(t.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ms` of a 220 Hz tone (speech-like level) or of near silence, at 48 kHz.
    fn sound(ms: usize, loud: bool) -> Vec<i16> {
        let n = 48 * ms;
        (0..n).map(|i| if loud { ((i as f32 * 220.0 * std::f32::consts::TAU / 48_000.0).sin() * 6000.0) as i16 } else { ((i * 7919) % 41) as i16 - 20 }).collect()
    }

    #[test]
    fn cutter_finds_utterances_at_pauses() {
        let mut c = Cutter::default();
        let mut got = Vec::new();
        for (ms, loud) in [(500, false), (1200, true), (1000, false), (100, true), (1000, false), (2000, true), (1000, false)] {
            got.extend(c.push_48k(&sound(ms, loud)));
        }
        // the 100 ms blip is too short to count
        assert_eq!(got.len(), 2, "two utterances");
        let secs: Vec<f32> = got.iter().map(|u| u.pcm.len() as f32 / RATE as f32).collect();
        assert!((1.2..1.9).contains(&secs[0]), "{secs:?}");
        assert!((2.0..2.7).contains(&secs[1]), "{secs:?}");
    }

    #[test]
    fn long_speech_is_cut_at_25_s() {
        let mut c = Cutter::default();
        let got = c.push_48k(&sound(30_000, true));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].pcm.len(), MAX_FRAMES * FRAME);
    }

    #[test]
    fn wav_header() {
        let w = wav(&[0, 1, -1]);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(w.len(), 44 + 6);
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 16_000);
    }

    /// Opus packets of a spoken-length tone go to a stand-in server, and its text comes back
    /// as a line of that speaker.
    #[test]
    fn speech_goes_to_the_server_and_comes_back_as_text() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(async {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                while let Ok((mut s, _)) = l.accept().await {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 65536];
                    // read the head, then as much body as it announces
                    loop {
                        let n = s.read(&mut chunk).await.unwrap();
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                            let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).map(|v| v.trim().parse().unwrap()).unwrap_or(0);
                            if buf.len() >= end + 4 + len {
                                let body = &buf[end + 4..];
                                assert!(head.starts_with("post /v1/audio/transcriptions"));
                                assert!(head.contains("authorization: bearer k123"));
                                assert!(body.windows(4).any(|w| w == b"RIFF"));
                                assert!(String::from_utf8_lossy(body).contains("whisper-test"));
                                break;
                            }
                        }
                    }
                    let reply = r#"{"text":" Let's ship it on Friday. "}"#;
                    let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await;
                }
            });
            addr
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let t = Transcriber::start(rt.handle(), move |e| {
            let _ = tx.send(e);
        });
        t.set_config(SttConfig { url: format!("http://{server}/v1/"), model: "whisper-test".into(), key: "k123".into(), language: String::new() });
        t.set_on(true);
        let mut enc = crate::media::opus_encoder().unwrap();
        let mut buf = vec![0u8; 1500];
        let all = [sound(1500, true), sound(1200, false)].concat();
        for f in all.chunks_exact(960) {
            let n = enc.encode(f, &mut buf).unwrap();
            t.push_opus(7, &buf[..n]);
        }
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            match rx.recv_timeout(end.saturating_duration_since(Instant::now())).expect("no line came back") {
                SttEvent::Line { speaker, text, .. } => {
                    assert_eq!(speaker, 7);
                    assert_eq!(text, "Let's ship it on Friday.");
                    break;
                }
                SttEvent::Problem(p) => panic!("{p}"),
                SttEvent::Working => {}
            }
        }
    }

    #[test]
    fn whisper_noise_is_dropped() {
        assert_eq!(clean("  ... ", 50_000), None);
        assert_eq!(clean("Thank you.", 10_000), None);
        assert_eq!(clean("Thank you.", 80_000).as_deref(), Some("Thank you."));
    }
}
