//! An AI agent's voice in the meeting: text to speech, and speech (from TTS or a voice bot)
//! played into the meeting as the agent's own audio stream.
//!
//! Text to speech is either the computer's own voice (`say` on macOS, Windows' System.Speech,
//! `espeak-ng` on Linux: nothing to set up, nothing leaves the computer) or a server with
//! OpenAI's `POST /audio/speech` API (OpenAI, or a local one such as speaches or LocalAI).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use tokio::sync::mpsc;

use crate::net::Outgoing;

/// How agents' text becomes speech.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TtsConfig {
    /// Empty: the computer's own voice. Else the base URL of an OpenAI-compatible API.
    pub url: String,
    pub model: String,
    pub voice: String,
    pub key: String,
}

/// Speech: mono 16-bit samples and their rate.
pub struct Pcm {
    pub samples: Vec<i16>,
    pub rate: u32,
}

/// Turns `text` into speech.
pub async fn speak(client: &reqwest::Client, c: &TtsConfig, text: &str) -> Result<Pcm> {
    let text: String = text.chars().filter(|ch| !matches!(ch, '*' | '#' | '`' | '_')).take(4000).collect();
    if c.url.trim().is_empty() {
        let text = text.clone();
        return tokio::task::spawn_blocking(move || system_voice(&text)).await?;
    }
    let url = format!("{}/audio/speech", c.url.trim().trim_end_matches('/'));
    let body = serde_json::json!({
        "model": if c.model.trim().is_empty() { "gpt-4o-mini-tts" } else { c.model.trim() },
        "voice": if c.voice.trim().is_empty() { "alloy" } else { c.voice.trim() },
        "input": text,
        "response_format": "wav",
    });
    let mut req = client.post(&url).json(&body);
    if !c.key.trim().is_empty() {
        req = req.bearer_auth(c.key.trim());
    }
    let resp = req.send().await.map_err(|e| anyhow!("could not reach {url} ({e})"))?;
    let status = resp.status();
    let bytes = resp.bytes().await?;
    if !status.is_success() {
        bail!("the speech server answered {status}: {}", String::from_utf8_lossy(&bytes).chars().take(200).collect::<String>());
    }
    parse_wav(&bytes)
}

/// The computer's own voice, into a WAV file and back.
fn system_voice(text: &str) -> Result<Pcm> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let path = std::env::temp_dir().join(format!("corammeet-tts-{}-{}.wav", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)));
    let p = path.to_string_lossy().to_string();
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("say");
        c.args(["-o", &p, "--file-format=WAVE", "--data-format=LEI16@24000", "-f", "-"]);
        c
    } else if cfg!(windows) {
        let mut c = Command::new("powershell");
        let script = format!("Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.SetOutputToWaveFile('{}'); $s.Speak([Console]::In.ReadToEnd()); $s.Dispose()", p.replace('\'', "''"));
        c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000); // no console window
        }
        c
    } else {
        let exe = if Command::new("espeak-ng").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() { "espeak-ng" } else { "espeak" };
        let mut c = Command::new(exe);
        c.args(["-w", &p, "--stdin"]);
        c
    };
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|e| {
        anyhow!(
            "the computer's voice is not available ({e}){}",
            if cfg!(target_os = "linux") { ". Install espeak-ng, or pick a speech server" } else { "" }
        )
    })?;
    child.stdin.take().unwrap().write_all(text.as_bytes())?;
    let out = child.wait_with_output()?;
    let bytes = std::fs::read(&path);
    let _ = std::fs::remove_file(&path);
    if !out.status.success() {
        bail!("the computer's voice failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    parse_wav(&bytes.context("the computer's voice wrote no sound")?)
}

/// 16-bit PCM WAV (mono or stereo, any rate) to mono samples.
pub fn parse_wav(b: &[u8]) -> Result<Pcm> {
    if b.len() < 12 || &b[..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        bail!("the speech is not a WAV file");
    }
    let (mut channels, mut rate, mut bits) = (1u16, 0u32, 16u16);
    let mut i = 12;
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let size = u32::from_le_bytes(b[i + 4..i + 8].try_into()?) as usize;
        let body = i + 8;
        if id == b"fmt " && body + 16 <= b.len() {
            channels = u16::from_le_bytes(b[body + 2..body + 4].try_into()?);
            rate = u32::from_le_bytes(b[body + 4..body + 8].try_into()?);
            bits = u16::from_le_bytes(b[body + 14..body + 16].try_into()?);
        } else if id == b"data" {
            if bits != 16 || rate == 0 || channels == 0 {
                bail!("the speech is {bits}-bit, {channels} channels at {rate} Hz; 16-bit PCM is needed");
            }
            // a streamed WAV can say 0 or 0xFFFFFFFF here: take what is there
            let end = if size == 0 || body + size > b.len() { b.len() } else { body + size };
            let ch = channels as usize;
            let all: Vec<i16> = b[body..end].chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]])).collect();
            let samples = all.chunks_exact(ch).map(|f| (f.iter().map(|&x| x as i32).sum::<i32>() / ch as i32) as i16).collect();
            return Ok(Pcm { samples, rate });
        }
        i = body + size + (size & 1);
    }
    bail!("the WAV file has no sound")
}

/// Linear resampling of mono 16-bit audio.
pub fn resample(x: &[i16], from: u32, to: u32) -> Vec<i16> {
    if from == to || x.is_empty() {
        return x.to_vec();
    }
    let n = (x.len() as u64 * to as u64 / from as u64) as usize;
    let step = from as f64 / to as f64;
    (0..n)
        .map(|i| {
            let t = i as f64 * step;
            let j = t as usize;
            let f = t - j as f64;
            let a = x[j.min(x.len() - 1)] as f64;
            let b = x[(j + 1).min(x.len() - 1)] as f64;
            (a + (b - a) * f) as i16
        })
        .collect()
}

/// One agent's voice in the meeting: speech goes in at any rate, and comes out as 20 ms Opus
/// packets in real time, to the meeting and to this computer's loudspeaker.
pub struct Voice {
    tx: mpsc::UnboundedSender<Pcm>,
    /// Samples (48 kHz) waiting to be played.
    queued: Arc<AtomicUsize>,
    stop_now: Arc<AtomicBool>,
}

/// Where an agent's voice goes on this computer: the loudspeaker mixer (`id`, `seq`, Opus).
pub type LocalVoice = Arc<dyn Fn(u16, &[u8]) + Send + Sync>;

impl Voice {
    pub fn start(rt: &tokio::runtime::Handle, agent: u32, out: tokio::sync::mpsc::UnboundedSender<Outgoing>, local: LocalVoice, speaking: Arc<AtomicUsize>) -> Voice {
        let (tx, mut rx) = mpsc::unbounded_channel::<Pcm>();
        let queued = Arc::new(AtomicUsize::new(0));
        let stop_now = Arc::new(AtomicBool::new(false));
        let (q, stop) = (queued.clone(), stop_now.clone());
        rt.spawn(async move {
            let Ok(mut enc) = crate::media::opus_encoder() else { return };
            let mut buf: std::collections::VecDeque<i16> = Default::default();
            let mut seq: u16 = 0;
            let mut packet = vec![0u8; 1500];
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut talking = false;
            loop {
                if buf.is_empty() {
                    if talking {
                        talking = false;
                        speaking.fetch_sub(1, Ordering::Relaxed);
                    }
                    match rx.recv().await {
                        Some(p) => buf.extend(resample(&p.samples, p.rate, 48_000)),
                        None => break,
                    }
                    tick.reset();
                }
                while let Ok(p) = rx.try_recv() {
                    buf.extend(resample(&p.samples, p.rate, 48_000));
                }
                if stop.swap(false, Ordering::Relaxed) {
                    buf.clear();
                    q.store(0, Ordering::Relaxed);
                    continue;
                }
                if !talking {
                    talking = true;
                    speaking.fetch_add(1, Ordering::Relaxed);
                }
                tick.tick().await;
                let mut frame: Vec<i16> = buf.drain(..buf.len().min(960)).collect();
                frame.resize(960, 0);
                q.store(buf.len(), Ordering::Relaxed);
                if let Ok(n) = enc.encode(&frame, &mut packet) {
                    let opus = Bytes::copy_from_slice(&packet[..n]);
                    local(seq, &opus);
                    let _ = out.send(Outgoing::AgentAudio { agent, seq, opus });
                    seq = seq.wrapping_add(1);
                }
            }
            if talking {
                speaking.fetch_sub(1, Ordering::Relaxed);
            }
        });
        Voice { tx, queued, stop_now }
    }

    pub fn play(&self, p: Pcm) {
        self.queued.fetch_add(p.samples.len() * 48_000 / p.rate.max(1) as usize, Ordering::Relaxed);
        let _ = self.tx.send(p);
    }

    /// Drops what is still to be said.
    pub fn stop(&self) {
        self.stop_now.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_round_trip_and_stereo_to_mono() {
        let w = crate::transcribe::wav(&[100, -100, 300]);
        let p = parse_wav(&w).unwrap();
        assert_eq!((p.samples, p.rate), (vec![100, -100, 300], 16_000));
        // stereo, 8 kHz
        let mut s = w.clone();
        s[22] = 2;
        s[24..28].copy_from_slice(&8000u32.to_le_bytes());
        let p = parse_wav(&s).unwrap();
        assert_eq!(p.rate, 8000);
        assert_eq!(p.samples, vec![0]); // (100 - 100) / 2; the odd sample is dropped
    }

    #[test]
    fn resampling_keeps_length_and_shape() {
        let x: Vec<i16> = (0..2400).map(|i| ((i as f32 * 0.05).sin() * 1000.0) as i16).collect();
        let y = resample(&x, 24_000, 48_000);
        assert_eq!(y.len(), 4800);
        assert!((y[2000] - x[1000]).abs() < 5);
    }

    /// Speech played through a voice comes out as 20 ms Opus packets of the agent, in real time.
    #[test]
    fn voice_plays_in_real_time() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let heard = Arc::new(AtomicUsize::new(0));
        let h = heard.clone();
        let speaking = Arc::new(AtomicUsize::new(0));
        let v = Voice::start(rt.handle(), 3, tx, Arc::new(move |_, _| { h.fetch_add(1, Ordering::Relaxed); }), speaking.clone());
        let t0 = std::time::Instant::now();
        v.play(Pcm { samples: vec![1000; 24_000 / 5], rate: 24_000 }); // 200 ms
        let mut n = 0;
        rt.block_on(async {
            while n < 10 {
                match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap() {
                    Outgoing::AgentAudio { agent: 3, .. } => n += 1,
                    _ => panic!("not agent audio"),
                }
            }
        });
        assert!(t0.elapsed() >= Duration::from_millis(170), "{:?}", t0.elapsed());
        assert_eq!(heard.load(Ordering::Relaxed), 10);
    }
}
