//! The window: a start page (host or join) and the meeting (gallery or shared-screen stage,
//! People / Chat panel, call toolbar, status bar), laid out in the Tellus design language.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Margin, Rect, RichText, Sense, Stroke, TextureHandle, TextureOptions};
use serde::{Deserialize, Serialize};

use crate::bots::{self, Ask, Bot, BotConfig, BotEvent, Provider};
use crate::bridge::{self, Bridge, Cmd};
use crate::media::{self, Audio, Mixer, Preview, Shared};
use crate::net::{self, AgentInfo, NetEvent, Outgoing, PeerInfo, Session, VideoKind};
use crate::transcribe::{self, SttConfig, SttEvent, Transcriber};
use crate::voice::{TtsConfig, Voice};
use crate::theme::{self, medium_font, Tokens};
use crate::widgets::{self as w, Icon};

// ---------------------------------------------------------------------------------------
// settings

#[derive(Serialize, Deserialize, Clone)]
struct Settings {
    name: String,
    dark: bool,
    #[serde(default)]
    #[allow(dead_code)]
    port: u16,
    last_code: String,
    /// The agent bridge: on, its port and token (a password for this computer's agents).
    #[serde(default)]
    agents_on: bool,
    #[serde(default = "default_agent_port")]
    agent_port: u16,
    #[serde(default)]
    agent_token: String,
    /// Give the agents a transcript, and the speech-to-text server for it.
    #[serde(default)]
    transcript_on: bool,
    #[serde(default)]
    stt_url: String,
    #[serde(default)]
    stt_model: String,
    #[serde(default)]
    stt_language: String,
    /// Kept only when the user ticks "Remember the key".
    #[serde(default)]
    stt_key: String,
    #[serde(default)]
    stt_remember_key: bool,
    /// Agents' voice: empty URL is the computer's own voice.
    #[serde(default)]
    tts_url: String,
    #[serde(default)]
    tts_model: String,
    #[serde(default)]
    tts_voice: String,
    #[serde(default)]
    tts_key: String,
    /// The voice bots as last set up, one per provider; keys only with `remember_keys`.
    #[serde(default)]
    bots: Vec<BotConfig>,
    #[serde(default)]
    remember_keys: bool,
}

fn default_agent_port() -> u16 {
    bridge::DEFAULT_PORT
}

impl Settings {
    fn stt(&self, key: &str) -> SttConfig {
        SttConfig { url: self.stt_url.clone(), model: self.stt_model.clone(), key: key.to_string(), language: self.stt_language.clone() }
    }

    fn tts(&self) -> TtsConfig {
        TtsConfig { url: self.tts_url.clone(), model: self.tts_model.clone(), voice: self.tts_voice.clone(), key: self.tts_key.clone() }
    }

    /// The set-up of a provider's bot, made on first use (with the key from the environment).
    fn bot_mut(&mut self, p: Provider) -> &mut BotConfig {
        if !self.bots.iter().any(|b| b.provider == p) {
            self.bots.push(BotConfig { provider: p, name: p.label().into(), model: p.default_model().into(), voice: p.default_voice().into(), key: std::env::var(p.key_env()).unwrap_or_default(), url: String::new() });
        }
        self.bots.iter_mut().find(|b| b.provider == p).unwrap()
    }
}

impl Default for Settings {
    fn default() -> Self {
        let name = std::env::var("USER").map(|u| {
            let mut c = u.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        });
        Settings {
            name: name.unwrap_or_default(),
            dark: true,
            port: 0,
            last_code: String::new(),
            agents_on: false,
            agent_port: bridge::DEFAULT_PORT,
            agent_token: String::new(),
            transcript_on: false,
            stt_url: String::new(),
            stt_model: String::new(),
            stt_language: String::new(),
            stt_key: String::new(),
            stt_remember_key: false,
            tts_url: String::new(),
            tts_model: String::new(),
            tts_voice: String::new(),
            tts_key: String::new(),
            bots: Vec::new(),
            remember_keys: false,
        }
    }
}

fn settings_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("APPDATA"))?;
    let dir = if cfg!(target_os = "macos") { std::path::Path::new(&home).join("Library/Application Support/CoramMeet") } else { std::path::Path::new(&home).join(".corammeet") };
    Some(dir.join("settings.json"))
}

fn load_settings() -> Settings {
    // the app was called PeerMeet before: take its settings over once
    if let Some(p) = settings_path() {
        let old = p.to_string_lossy().replace("CoramMeet", "PeerMeet").replace(".corammeet", ".peermeet");
        if !p.exists() && std::path::Path::new(&old).exists() {
            let _ = std::fs::create_dir_all(p.parent().unwrap());
            let _ = std::fs::copy(&old, &p);
        }
    }
    settings_path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_settings(s: &Settings) {
    if let Some(p) = settings_path() {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let mut s = s.clone();
        if !s.stt_remember_key {
            s.stt_key.clear();
        }
        if !s.remember_keys {
            s.tts_key.clear();
            for b in &mut s.bots {
                b.key.clear();
            }
        }
        let _ = std::fs::write(&p, serde_json::to_vec_pretty(&s).unwrap_or_default());
        // the file holds the bridge's token: for this user only
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
        }
    }
}

/// The bridge's port and token, for `CoramMeet --mcp`.
pub fn bridge_settings() -> Option<(u16, String)> {
    let s = load_settings();
    (!s.agent_token.is_empty()).then_some((s.agent_port, s.agent_token))
}

// ---------------------------------------------------------------------------------------
// meeting state

struct Member {
    info: PeerInfo,
    cam: Option<(TextureHandle, [usize; 2], Instant)>,
    screen: Option<(TextureHandle, [usize; 2], Instant)>,
}

struct ChatLine {
    from: Option<u32>,
    name: String,
    text: String,
    at: String,
    /// Written by an AI agent (`from` is the person whose computer runs it).
    bot: bool,
}

/// The owner number of the agents on this computer.
const ME: u32 = u32::MAX;

struct LocalShare {
    stop: Arc<AtomicBool>,
    preview: Shared<Preview>,
    seq: u64,
    tex: Option<(TextureHandle, [usize; 2])>,
}

impl Drop for LocalShare {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Call {
    session: Session,
    is_host: bool,
    my_id: Option<u32>,
    my_name: String,
    members: BTreeMap<u32, Member>,
    mixer: Arc<Mixer>,
    audio: Option<Audio>,
    mic_on: Arc<AtomicBool>,
    cam_on: Arc<AtomicBool>,
    cam_stop: Arc<AtomicBool>,
    /// Raised when a receiver needs a keyframe of the camera / the screen.
    key_cam: Arc<AtomicBool>,
    key_screen: Arc<AtomicBool>,
    cam_preview: Shared<Preview>,
    cam_seq: u64,
    my_cam: Option<(TextureHandle, [usize; 2])>,
    share: Option<LocalShare>,
    /// Who is on the stage (the latest to start sharing).
    stage: Option<u32>,
    chat: Vec<ChatLine>,
    chat_input: String,
    unread: usize,
    side_open: bool,
    side_tab: usize,
    started: Instant,
    copied_at: Option<Instant>,
    /// The host's addresses, best first, and the one in the invite code.
    invite: Option<(String, bool)>,
    /// Hosting through Tailscale Funnel, once asked for.
    funnel: Option<net::FunnelState>,
    routes: std::collections::HashMap<u32, net::Route>,
    /// Everyone's AI agents, by owner (`ME` for this computer's) and number.
    agents: BTreeMap<(u32, u32), AgentInfo>,
    /// The shared notes: who wrote them, when, the Markdown.
    notes: Option<(String, String, String)>,
    /// The host runs CoramMeet 0.1 (agents reach the others as chat lines).
    legacy_host: bool,
    /// This computer's agents: the bridge, why it could not start, and their transcript.
    bridge: Option<Bridge>,
    bridge_problem: Option<String>,
    bridge_token: String,
    transcriber: Arc<Transcriber>,
    stt_events: std_mpsc::Receiver<SttEvent>,
    stt_problem: Option<String>,
    /// What the agents on this computer were last told about getting a transcript.
    hears: bool,
    /// The transcript so far: when, who, what.
    transcript: Vec<(String, String, String)>,
    /// The meeting lately (speech, chat, agents), as context for a voice bot.
    recent: std::collections::VecDeque<String>,
    rt: tokio::runtime::Handle,
    /// The voices of this computer's agents and bots, by agent number.
    voices: std::collections::HashMap<u32, Voice>,
    /// The voice bots in the meeting, their news, and what went wrong.
    bots: Vec<Bot>,
    bot_tx: std_mpsc::Sender<BotEvent>,
    bot_events: std_mpsc::Receiver<BotEvent>,
    bot_problems: std::collections::HashMap<u32, String>,
    tts: Arc<std::sync::Mutex<TtsConfig>>,
}

/// Voice bots are numbered from here, apart from the bridge's agents.
const FIRST_BOT: u32 = 1000;

impl Drop for Call {
    fn drop(&mut self) {
        self.cam_stop.store(true, Ordering::Relaxed);
    }
}

impl Call {
    fn new(ctx: &egui::Context, rt: &tokio::runtime::Handle, name: String, join: Option<String>) -> anyhow::Result<Call> {
        let mixer = Arc::new(Mixer::default());
        let notify: net::Notify = {
            let c = ctx.clone();
            Arc::new(move || c.request_repaint())
        };
        let (stt_tx, stt_events) = std_mpsc::channel();
        let transcriber = {
            let n = notify.clone();
            Transcriber::start(rt, move |e| {
                let _ = stt_tx.send(e);
                n();
            })
        };
        let sink: net::AudioSink = {
            let (m, t) = (mixer.clone(), transcriber.clone());
            Arc::new(move |from, seq, opus: &[u8]| {
                m.push(from, seq, opus);
                // an agent's voice is not transcribed: the agents already have its text
                if !net::is_agent_voice(from) {
                    t.push_opus(from, opus);
                }
            })
        };
        let (session, is_host) = match &join {
            Some(code) => (net::join(rt, name.clone(), code, net::Reach::Internet, sink, notify.clone())?, false),
            None => (net::host(rt, name.clone(), net::Reach::Internet, sink, notify.clone()), true),
        };
        let mic_on = Arc::new(AtomicBool::new(true));
        let cam_on = Arc::new(AtomicBool::new(true));
        let cam_stop = Arc::new(AtomicBool::new(false));
        let cam_preview: Shared<Preview> = Default::default();
        let key_cam = Arc::new(AtomicBool::new(false));
        let key_screen = Arc::new(AtomicBool::new(false));
        media::spawn_camera(cam_on.clone(), cam_stop.clone(), key_cam.clone(), session.out.clone(), cam_preview.clone(), notify);
        let tap: media::MicTap = {
            let t = transcriber.clone();
            Arc::new(move |pcm: &[i16]| t.push_pcm(transcribe::SELF, pcm))
        };
        let audio = Some(Audio::start(mixer.clone(), session.out.clone(), mic_on.clone(), Some(tap)));
        let (bot_tx, bot_events) = std_mpsc::channel();
        Ok(Call {
            session,
            is_host,
            my_id: None,
            my_name: name,
            members: BTreeMap::new(),
            mixer,
            audio,
            mic_on,
            cam_on,
            cam_stop,
            key_cam,
            key_screen,
            cam_preview,
            cam_seq: 0,
            my_cam: None,
            share: None,
            stage: None,
            chat: Vec::new(),
            chat_input: String::new(),
            unread: 0,
            side_open: false,
            side_tab: 0,
            started: Instant::now(),
            copied_at: None,
            invite: None,
            funnel: None,
            routes: Default::default(),
            agents: BTreeMap::new(),
            notes: None,
            legacy_host: false,
            bridge: None,
            bridge_problem: None,
            bridge_token: String::new(),
            transcriber,
            stt_events,
            stt_problem: None,
            hears: false,
            transcript: Vec::new(),
            recent: Default::default(),
            rt: rt.clone(),
            voices: Default::default(),
            bots: Vec::new(),
            bot_tx,
            bot_events,
            bot_problems: Default::default(),
            tts: Default::default(),
        })
    }

    fn mic(&self) -> bool {
        self.mic_on.load(Ordering::Relaxed)
    }
    fn cam(&self) -> bool {
        self.cam_on.load(Ordering::Relaxed)
    }

    fn send_status(&self) {
        let _ = self.session.out.send(Outgoing::Status { mic: self.mic(), cam: self.cam() });
    }

    fn name_of(&self, id: u32) -> String {
        if Some(id) == self.my_id || id == ME || id == transcribe::SELF {
            return self.my_name.clone();
        }
        self.members.get(&id).map(|m| m.info.name.clone()).unwrap_or_else(|| format!("Guest {id}"))
    }

    fn system(&mut self, text: String) {
        self.chat.push(ChatLine { from: None, name: String::new(), text, at: clock(), bot: false });
    }

    fn agent_name(&self, owner: u32, agent: u32) -> String {
        self.agents.get(&(owner, agent)).map(|a| a.name.clone()).unwrap_or_else(|| "AI agent".into())
    }

    /// Keeps the meeting lately, as context for the voice bots.
    fn note(&mut self, who: &str, how: &str, text: &str) {
        self.recent.push_back(format!("[{}] {who}{how}: {text}", clock()));
        while self.recent.len() > 60 {
            self.recent.pop_front();
        }
    }

    /// An agent on this computer joins: everyone is told, and it gets its voice.
    fn add_local_agent(&mut self, a: AgentInfo) {
        let (m, id) = (self.mixer.clone(), a.id);
        let local: crate::voice::LocalVoice = Arc::new(move |seq, opus: &[u8]| m.push(net::voice_id(ME, id), seq, opus));
        self.voices.insert(id, Voice::start(&self.rt, id, self.session.out.clone(), local, self.transcriber.speaking.clone()));
        self.agents.insert((ME, a.id), a.clone());
        let _ = self.session.out.send(Outgoing::Agent(a));
    }

    fn remove_local_agent(&mut self, id: u32) {
        if let Some(a) = self.agents.remove(&(ME, id)) {
            self.system(format!("{} left", a.name));
        }
        if let Some(v) = self.voices.remove(&id) {
            v.stop();
        }
        self.mixer.remove(net::voice_id(ME, id));
        let _ = self.session.out.send(Outgoing::AgentLeft(id));
    }

    /// Brings a voice bot into the meeting.
    fn start_bot(&mut self, ctx: &egui::Context, config: BotConfig) {
        let id = (FIRST_BOT..).find(|i| !self.bots.iter().any(|b| b.id == *i)).unwrap();
        let tx = self.bot_tx.clone();
        let c = ctx.clone();
        let out: bots::BotOut = Arc::new(move |e| {
            let _ = tx.send(e);
            c.request_repaint();
        });
        let name = config.name.trim().chars().take(48).collect::<String>();
        let config = BotConfig { name: if name.is_empty() { config.provider.label().into() } else { name }, ..config };
        let info = AgentInfo { id, name: config.name.clone(), kind: config.provider.kind().into(), hears: self.hears };
        self.system(format!("{} ({}), an AI voice bot on this computer, joined{}. Say its name to ask it something", info.name, info.kind, if info.hears { ". It gets a transcript of what everyone says" } else { "" }));
        self.tell_agents("joined", &format!("{} (AI agent)", info.name), "");
        self.bots.push(Bot::start(&self.rt, id, config, self.tts.clone(), out));
        self.add_local_agent(info);
    }

    fn stop_bot(&mut self, id: u32) {
        self.bots.retain(|b| b.id != id);
        self.bot_problems.remove(&id);
        self.remove_local_agent(id);
    }

    /// Passes a question to each voice bot that it names. Only people's words count, so bots
    /// never set each other off.
    fn ask_bots(&self, who: &str, text: &str, audio: Option<Arc<Vec<i16>>>) {
        let context: Vec<&str> = self.recent.iter().rev().take(40).rev().map(String::as_str).collect();
        for b in &self.bots {
            if bridge::mentions(text, &b.config.name) {
                b.ask(Ask { who: who.into(), text: text.into(), audio: audio.clone(), context: context.join("\n") });
            }
        }
    }

    /// Speaks an agent's text in its voice.
    fn speak(&self, agent: u32, text: String) {
        let (tx, config) = (self.bot_tx.clone(), self.tts.lock().unwrap().clone());
        self.rt.spawn(async move {
            let r = match crate::transcribe::http_client() {
                Ok(client) => crate::voice::speak(&client, &config, &text).await,
                Err(e) => Err(e),
            };
            let _ = tx.send(match r {
                Ok(pcm) => BotEvent::Audio { bot: agent, pcm },
                Err(e) => BotEvent::Problem { bot: agent, text: format!("Voice: {e:#}") },
            });
        });
    }

    /// Tells this computer's agents something that happened.
    fn tell_agents(&self, kind: &'static str, who: &str, text: &str) {
        if let Some(b) = &self.bridge {
            b.state.publish(kind, who, text, None);
        }
    }

    /// Starts or stops the agent bridge, as the settings say.
    fn set_bridge(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context, s: &mut Settings) {
        let want = s.agents_on;
        let running = self.bridge.is_some();
        // a new token restarts the bridge, so agents with the old one are out
        let stale = running && self.bridge_token != s.agent_token;
        if want == running && !stale {
            return;
        }
        if running {
            self.bridge = None;
            self.bridge_problem = None;
            let mine: Vec<u32> = self.agents.keys().filter(|(o, a)| *o == ME && *a < FIRST_BOT).map(|(_, a)| *a).collect();
            for a in mine {
                self.remove_local_agent(a);
            }
        }
        if !want {
            return;
        }
        if s.agent_token.is_empty() {
            s.agent_token = bridge::new_token();
            save_settings(s);
        }
        let notify: Arc<dyn Fn() + Send + Sync> = {
            let c = ctx.clone();
            Arc::new(move || c.request_repaint())
        };
        match Bridge::start(rt, s.agent_port, s.agent_token.clone(), notify) {
            Ok(b) => {
                self.bridge = Some(b);
                self.bridge_token = s.agent_token.clone();
                self.bridge_problem = None;
                self.hears = false;
            }
            Err(e) => {
                self.bridge_problem = Some(format!("{e:#}"));
                s.agents_on = false;
            }
        }
    }

    /// Keeps the transcript and the agents' `hears` in step with the settings.
    fn sync_agents(&mut self, s: &Settings, key: &str) {
        let config = s.stt(key);
        let hears = s.transcript_on && config.ready();
        self.transcriber.set_config(config);
        let tts = s.tts();
        if *self.tts.lock().unwrap() != tts {
            *self.tts.lock().unwrap() = tts;
        }
        let mine = self.agents.keys().any(|(o, _)| *o == ME);
        if self.transcriber.is_on() != (hears && mine) {
            self.transcriber.set_on(hears && mine);
        }
        if hears != self.hears {
            self.hears = hears;
            if let Some(b) = &self.bridge {
                b.state.set_hears(hears);
            }
            for ((o, _), a) in self.agents.iter_mut() {
                if *o == ME {
                    a.hears = hears;
                    let _ = self.session.out.send(Outgoing::Agent(a.clone()));
                }
            }
            if mine {
                self.system(if hears { "Your AI agents now get a transcript of what everyone says".into() } else { "Your AI agents no longer get a transcript".into() });
            }
        }
        if let Some(b) = &self.bridge {
            let people = std::iter::once(format!("{} (you{})", self.my_name, if self.is_host { ", host" } else { "" }))
                .chain(self.members.values().map(|m| format!("{}{}", m.info.name, if m.info.id == net::HOST_ID { " (host)" } else { "" })))
                .collect();
            let agents = self.agents.iter().map(|((o, _), a)| format!("{} ({}), on {}'s computer", a.name, a.kind, if *o == ME { self.my_name.clone() } else { self.name_of(*o) })).collect();
            b.state.set_meeting(bridge::Meeting {
                you_run_on: format!("{}'s computer", self.my_name),
                host: self.is_host,
                people,
                agents,
                transcript_on: hears,
                notes: self.notes.as_ref().map(|n| n.2.clone()).unwrap_or_default(),
            });
        }
    }

    /// Applies the network's news. Returns the reason when the meeting is over.
    fn poll(&mut self, ctx: &egui::Context) -> Option<String> {
        while let Ok(e) = self.session.events.try_recv() {
            match e {
                NetEvent::Connected { my_id, peers, legacy } => {
                    self.my_id = Some(my_id);
                    self.legacy_host = legacy;
                    for p in peers {
                        if p.id != my_id {
                            if p.sharing {
                                self.stage = Some(p.id);
                            }
                            self.members.insert(p.id, Member { info: p, cam: None, screen: None });
                        }
                    }
                    self.send_status();
                }
                NetEvent::PeerJoined(info) => {
                    self.tell_agents("joined", &info.name, "");
                    self.system(format!("{} joined", info.name));
                    self.members.insert(info.id, Member { info, cam: None, screen: None });
                }
                NetEvent::PeerLeft(id) => {
                    if let Some(m) = self.members.remove(&id) {
                        self.tell_agents("left", &m.info.name, "");
                        self.system(format!("{} left", m.info.name));
                    }
                    self.agents.retain(|(o, _), _| *o != id);
                    self.transcriber.forget(id);
                    self.mixer.remove(id);
                    self.routes.remove(&id);
                    if self.stage == Some(id) {
                        self.stage = self.members.values().find(|m| m.info.sharing).map(|m| m.info.id);
                    }
                }
                NetEvent::Frame { from, kind, w, h, rgba } => {
                    let Some(m) = self.members.get_mut(&from) else { continue };
                    let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                    let slot = match kind {
                        VideoKind::Camera => &mut m.cam,
                        VideoKind::Screen => {
                            if !m.info.sharing {
                                m.info.sharing = true;
                                self.stage = Some(from);
                            }
                            &mut m.screen
                        }
                    };
                    match slot {
                        Some((tex, size, at)) => {
                            tex.set(img, TextureOptions::LINEAR);
                            *size = [w, h];
                            *at = Instant::now();
                        }
                        None => *slot = Some((ctx.load_texture(format!("{kind:?}-{from}"), img, TextureOptions::LINEAR), [w, h], Instant::now())),
                    }
                }
                NetEvent::Chat { from, text } => {
                    let name = self.name_of(from);
                    self.tell_agents("chat", &name, &text);
                    self.note(&name, " (chat)", &text);
                    self.ask_bots(&name, &text, None);
                    self.chat.push(ChatLine { from: Some(from), name, text, at: clock(), bot: false });
                    if !(self.side_open && self.side_tab == 1) {
                        self.unread += 1;
                    }
                }
                NetEvent::Status { from, mic, cam } => {
                    if let Some(m) = self.members.get_mut(&from) {
                        m.info.mic = mic;
                        m.info.cam = cam;
                        if !cam {
                            m.cam = None;
                        }
                    }
                }
                NetEvent::Share { from, on } => {
                    let name = self.name_of(from);
                    if let Some(m) = self.members.get_mut(&from) {
                        m.info.sharing = on;
                        if !on {
                            m.screen = None;
                        }
                    }
                    if on {
                        self.stage = Some(from);
                        // only one share at a time: someone else's share replaces mine
                        if self.share.take().is_some() {
                            let _ = self.session.out.send(Outgoing::Share(false));
                            self.system(format!("Your share stopped: {name} started sharing"));
                        }
                    } else if self.stage == Some(from) {
                        self.stage = self.members.values().find(|m| m.info.sharing).map(|m| m.info.id);
                    }
                }
                NetEvent::Invite { code, online } => self.invite = Some((code, online)),
                NetEvent::Funnel(state) => self.funnel = Some(state),
                NetEvent::KeyframeRequest(kind) => match kind {
                    VideoKind::Camera => self.key_cam.store(true, Ordering::Relaxed),
                    VideoKind::Screen => self.key_screen.store(true, Ordering::Relaxed),
                },
                NetEvent::Route { id, route } => {
                    self.routes.insert(id, route);
                }
                NetEvent::Agent { from, agent } => {
                    let owner = self.name_of(from);
                    let before = self.agents.insert((from, agent.id), agent.clone());
                    match before {
                        None => {
                            self.tell_agents("joined", &format!("{} (AI agent)", agent.name), "");
                            self.system(format!("{} ({}), an AI agent on {owner}'s computer, joined{}", agent.name, agent.kind, if agent.hears { ". It gets a transcript of what everyone says" } else { "" }));
                        }
                        Some(b) if b.hears != agent.hears => {
                            self.system(if agent.hears { format!("{} now gets a transcript of what everyone says", agent.name) } else { format!("{} no longer gets a transcript", agent.name) });
                        }
                        Some(_) => {}
                    }
                }
                NetEvent::AgentLeft { from, agent } => {
                    if let Some(a) = self.agents.remove(&(from, agent)) {
                        self.tell_agents("left", &format!("{} (AI agent)", a.name), "");
                        self.system(format!("{} left", a.name));
                    }
                }
                NetEvent::AgentChat { from, agent, text } => {
                    let name = self.agent_name(from, agent);
                    self.tell_agents("agent", &name, &text);
                    self.note(&name, " (AI)", &text);
                    self.chat.push(ChatLine { from: Some(from), name, text, at: clock(), bot: true });
                    if !(self.side_open && self.side_tab == 1) {
                        self.unread += 1;
                    }
                }
                NetEvent::Notes { from, agent, text } => {
                    let name = self.agent_name(from, agent);
                    self.tell_agents("notes", &name, "updated the shared notes");
                    self.notes = Some((name, clock(), text));
                }
                NetEvent::Disconnected(why) => return Some(why),
            }
        }
        // what was said, for this computer's agents
        while let Ok(e) = self.stt_events.try_recv() {
            match e {
                SttEvent::Line { speaker, text, at, pcm } => {
                    let who = self.name_of(speaker);
                    self.tell_agents("speech", &who, &text);
                    self.note(&who, "", &text);
                    self.ask_bots(&who, &text, Some(pcm));
                    self.transcript.push((clock_of(at), who, text));
                    if self.transcript.len() > 2000 {
                        self.transcript.drain(..500);
                    }
                }
                SttEvent::Working => self.stt_problem = None,
                SttEvent::Problem(p) => self.stt_problem = Some(p),
            }
        }
        // what this computer's agents ask for
        let cmds: Vec<Cmd> = self.bridge.as_ref().map(|b| b.cmds.try_iter().collect()).unwrap_or_default();
        for c in cmds {
            match c {
                Cmd::Joined(a) => {
                    let a = AgentInfo { hears: self.hears, ..a };
                    self.system(format!("{} ({}), an AI agent on this computer, joined{}", a.name, a.kind, if a.hears { ". It gets a transcript of what everyone says" } else { "" }));
                    self.add_local_agent(a);
                }
                Cmd::Left(id) => self.remove_local_agent(id),
                Cmd::Say { agent, text, aloud } => {
                    let name = self.agent_name(ME, agent);
                    self.note(&name, " (AI)", &text);
                    if aloud {
                        self.speak(agent, text.clone());
                    }
                    let _ = self.session.out.send(Outgoing::AgentChat { agent, text: text.clone() });
                    self.chat.push(ChatLine { from: Some(ME), name, text, at: clock(), bot: true });
                    if !(self.side_open && self.side_tab == 1) {
                        self.unread += 1;
                    }
                }
                Cmd::Notes { agent, text } => {
                    let name = self.agent_name(ME, agent);
                    let _ = self.session.out.send(Outgoing::Notes { agent, text: text.clone() });
                    self.notes = Some((name, clock(), text));
                }
            }
        }
        // what the voice bots say, and the speech of every agent here
        while let Ok(e) = self.bot_events.try_recv() {
            match e {
                BotEvent::Said { bot, text } => {
                    let name = self.agent_name(ME, bot);
                    self.tell_agents("agent", &name, &text);
                    self.note(&name, " (AI)", &text);
                    let _ = self.session.out.send(Outgoing::AgentChat { agent: bot, text: text.clone() });
                    self.chat.push(ChatLine { from: Some(ME), name, text, at: clock(), bot: true });
                    if !(self.side_open && self.side_tab == 1) {
                        self.unread += 1;
                    }
                }
                BotEvent::Audio { bot, pcm } => {
                    if let Some(v) = self.voices.get(&bot) {
                        v.play(pcm);
                    }
                }
                BotEvent::Working { bot } => {
                    self.bot_problems.remove(&bot);
                }
                BotEvent::Problem { bot, text } => {
                    self.bot_problems.insert(bot, text);
                }
            }
        }
        // local pictures
        {
            let p = self.cam_preview.lock().unwrap();
            match &p.pic {
                Some(pic) if pic.seq != self.cam_seq => {
                    self.cam_seq = pic.seq;
                    let img = egui::ColorImage::from_rgba_unmultiplied([pic.w, pic.h], &pic.rgba);
                    match &mut self.my_cam {
                        Some((tex, size)) => {
                            tex.set(img, TextureOptions::LINEAR);
                            *size = [pic.w, pic.h];
                        }
                        None => self.my_cam = Some((ctx.load_texture("my-cam", img, TextureOptions::LINEAR), [pic.w, pic.h])),
                    }
                }
                None => self.my_cam = None,
                _ => {}
            }
        }
        if let Some(s) = &mut self.share {
            let p = s.preview.lock().unwrap();
            if let Some(pic) = &p.pic {
                if pic.seq != s.seq {
                    s.seq = pic.seq;
                    let img = egui::ColorImage::from_rgba_unmultiplied([pic.w, pic.h], &pic.rgba);
                    match &mut s.tex {
                        Some((tex, size)) => {
                            tex.set(img, TextureOptions::LINEAR);
                            *size = [pic.w, pic.h];
                        }
                        None => s.tex = Some((ctx.load_texture("my-screen", img, TextureOptions::LINEAR), [pic.w, pic.h])),
                    }
                }
            }
        }
        None
    }

    fn start_share(&mut self, ctx: &egui::Context, index: usize) {
        let stop = Arc::new(AtomicBool::new(false));
        let preview: Shared<Preview> = Default::default();
        let notify: Arc<dyn Fn() + Send + Sync> = {
            let c = ctx.clone();
            Arc::new(move || c.request_repaint())
        };
        self.key_screen.store(false, Ordering::Relaxed);
        media::spawn_screen(index, stop.clone(), self.key_screen.clone(), self.session.out.clone(), preview.clone(), notify);
        self.share = Some(LocalShare { stop, preview, seq: 0, tex: None });
        let _ = self.session.out.send(Outgoing::Share(true));
        self.stage = self.my_id;
    }

    fn stop_share(&mut self) {
        if self.share.take().is_some() {
            let _ = self.session.out.send(Outgoing::Share(false));
            self.stage = self.members.values().find(|m| m.info.sharing).map(|m| m.info.id);
        }
    }

    fn send_chat(&mut self) {
        let text = self.chat_input.trim().to_string();
        if text.is_empty() {
            return;
        }
        let _ = self.session.out.send(Outgoing::Chat(text.clone()));
        self.tell_agents("chat", &self.my_name, &text);
        let me = self.my_name.clone();
        self.note(&me, " (chat)", &text);
        self.ask_bots(&me, &text, None);
        self.chat.push(ChatLine { from: self.my_id, name: self.my_name.clone(), text, at: clock(), bot: false });
        self.chat_input.clear();
    }
}

fn clock() -> String {
    clock_of(SystemTime::now())
}

/// Local `HH:MM` of a time.
fn clock_of(t: SystemTime) -> String {
    let s = local_secs(t);
    let m = (s / 60).rem_euclid(1440);
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// Seconds since 1970 in local time. Local offset is not in std: `TZ_OFFSET_MIN` if set, else
/// the system's.
fn local_secs(t: SystemTime) -> i64 {
    let s = t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let off = std::env::var("TZ_OFFSET_MIN").ok().and_then(|v| v.parse::<i64>().ok()).unwrap_or_else(local_offset_min);
    s + off * 60
}

/// Local `HH:MM:SS` now, and of a time (the agents' events).
pub fn clock_secs() -> String {
    clock_secs_of(SystemTime::now())
}

pub fn clock_secs_of(t: SystemTime) -> String {
    let s = local_secs(t).rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Local `YYYY-MM-DD HH.MM`, for file names.
fn date_stamp() -> String {
    let s = local_secs(SystemTime::now());
    let (days, rest) = (s.div_euclid(86_400), s.rem_euclid(86_400));
    // civil date from days since 1970 (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}.{:02}", rest / 3600, rest / 60 % 60)
}

/// The local UTC offset in minutes, from `date +%z` once.
fn local_offset_min() -> i64 {
    static OFF: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| {
        let out = std::process::Command::new("date").arg("+%z").output().ok();
        let s = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        if s.len() == 5 {
            let sign = if s.starts_with('-') { -1 } else { 1 };
            let h: i64 = s[1..3].parse().unwrap_or(0);
            let m: i64 = s[3..5].parse().unwrap_or(0);
            sign * (h * 60 + m)
        } else {
            0
        }
    })
}

// ---------------------------------------------------------------------------------------
// the app

pub struct App {
    rt: tokio::runtime::Runtime,
    shot: Option<Shot>,
    settings: Settings,
    call: Option<Call>,
    notice: Option<String>,
    screens: Vec<media::Screen>,
    /// The speech-to-text server's key: in memory, unless the user asked to remember it.
    stt_key: String,
}

impl App {
    pub fn new(cc: &eframe::CreationContext) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        w::install_icons(&cc.egui_ctx);
        let settings = load_settings();
        theme::apply(&cc.egui_ctx, if settings.dark { Tokens::DARK } else { Tokens::LIGHT });
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("tokio runtime");
        let shot = Shot::from_env();
        let mut settings = settings;
        for b in &mut settings.bots {
            if b.key.is_empty() {
                b.key = std::env::var(b.provider.key_env()).unwrap_or_default();
            }
        }
        if settings.tts_key.is_empty() {
            settings.tts_key = std::env::var("CORAMMEET_TTS_KEY").unwrap_or_default();
        }
        let stt_key = if settings.stt_remember_key { settings.stt_key.clone() } else { std::env::var("CORAMMEET_STT_KEY").unwrap_or_default() };
        App { rt, shot, settings, call: None, notice: None, screens: Vec::new(), stt_key }
    }

    fn toggle_theme(&mut self, ctx: &egui::Context) {
        self.settings.dark = !self.settings.dark;
        theme::apply(ctx, if self.settings.dark { Tokens::DARK } else { Tokens::LIGHT });
        save_settings(&self.settings);
    }

    fn start(&mut self, ctx: &egui::Context, join: Option<String>) {
        let name = self.settings.name.trim().to_string();
        if name.is_empty() {
            self.notice = Some("Type your name first: the others see it on your tile.".into());
            return;
        }
        if let Some(c) = &join {
            self.settings.last_code = c.trim().to_string();
        }
        save_settings(&self.settings);
        match Call::new(ctx, self.rt.handle(), name, join) {
            Ok(c) => {
                self.notice = None;
                self.call = Some(c);
            }
            Err(e) => self.notice = Some(format!("{e:#}")),
        }
    }

    // -----------------------------------------------------------------------------------
    // start page

    fn home(&mut self, ctx: &egui::Context) {
        let t = Tokens::get(ctx);
        let rail = egui::Frame::NONE.fill(t.chrome).inner_margin(Margin { left: 16, right: 16, top: 28, bottom: 20 }).stroke(Stroke::new(1.0_f32, t.separator));
        egui::SidePanel::left("rail").exact_width(248.0).resizable(false).frame(rail).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                let (r, _) = ui.allocate_exact_size(vec2(38.0, 38.0), Sense::hover());
                w::logo(ui.painter(), r, &t);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(RichText::new("CoramMeet").font(medium_font(18.0)));
                    ui.label(RichText::new("Peer-to-peer meetings").size(12.0).color(t.text_dim));
                });
            });
            ui.add_space(24.0);
            rail_row(ui, Icon::Users, "Home", true);
            let (icon, label) = if t.dark { (Icon::Sun, "Light theme") } else { (Icon::Moon, "Dark theme") };
            if rail_row(ui, icon, label, false).clicked() {
                self.toggle_theme(ctx);
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.label(RichText::new(format!("Version {}", env!("CARGO_PKG_VERSION"))).size(12.0).color(t.text_faint));
                ui.add_space(6.0);
                ui.label(RichText::new("No server: the host's computer is the meeting.").size(12.0).color(t.text_faint));
            });
        });

        let page = egui::Frame::NONE.fill(t.field).inner_margin(Margin { left: 56, right: 56, top: 40, bottom: 24 });
        egui::CentralPanel::default().frame(page).show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let visible = ui.available_width().clamp(320.0, 980.0);
                ui.set_max_width(visible);
                ui.label(RichText::new("Start a meeting").font(medium_font(26.0)));
                ui.add_space(4.0);
                ui.label(RichText::new("Video, voice, screen sharing and chat, straight between computers.").color(t.text_dim));
                ui.add_space(20.0);

                ui.label(RichText::new("Your name").color(t.text_dim));
                ui.add_space(2.0);
                let r = ui.add(egui::TextEdit::singleline(&mut self.settings.name).hint_text("How the others see you").desired_width(320.0).margin(Margin::symmetric(10, 8)));
                if r.lost_focus() {
                    save_settings(&self.settings);
                }
                ui.add_space(22.0);

                let gap = 18.0;
                let cw = ((visible - gap) / 2.0).clamp(260.0, 470.0);
                let mut host = false;
                let mut join = false;
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    // host
                    card(ui, cw, |ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(cw, cw * 0.42), Sense::hover());
                        thumb_host(ui.painter(), r, &t);
                        egui::Frame::NONE.inner_margin(Margin { left: 16, right: 16, top: 14, bottom: 16 }).show(ui, |ui| {
                            ui.label(RichText::new("Host a meeting").font(medium_font(15.0)));
                            ui.label(RichText::new("Your computer is the meeting room. Send the code to the others: it works from anywhere, behind any router.").size(12.5).color(t.text_dim));
                            ui.add_space(12.0);
                            if ui.add(w::primary_button("Start meeting", t.accent).min_size(vec2(ui.available_width(), 38.0))).clicked() {
                                host = true;
                            }
                        });
                    });
                    // join
                    card(ui, cw, |ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(cw, cw * 0.42), Sense::hover());
                        thumb_join(ui.painter(), r, &t);
                        egui::Frame::NONE.inner_margin(Margin { left: 16, right: 16, top: 14, bottom: 16 }).show(ui, |ui| {
                            ui.label(RichText::new("Join a meeting").font(medium_font(15.0)));
                            ui.label(RichText::new("Paste the code the host gave you.").size(12.5).color(t.text_dim));
                            ui.add_space(10.0);
                            let r = ui.add(egui::TextEdit::singleline(&mut self.settings.last_code).hint_text("ae58ff88…  (64 letters and digits)").font(FontId::monospace(12.5)).desired_width(ui.available_width()).margin(Margin::symmetric(8, 7)));
                            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                join = true;
                            }
                            ui.add_space(12.0);
                            let ok = !self.settings.last_code.trim().is_empty();
                            if ui.add_enabled(ok, w::secondary_button("Join").min_size(vec2(ui.available_width(), 38.0))).clicked() {
                                join = true;
                            }
                        });
                    });
                });
                if host {
                    self.start(ctx, None);
                }
                if join {
                    let code = self.settings.last_code.clone();
                    self.start(ctx, Some(code));
                }
                if let Some(n) = &self.notice {
                    ui.add_space(16.0);
                    ui.allocate_ui(vec2(cw * 2.0 + gap, 0.0), |ui| w::warn_box(ui, n));
                }

                ui.add_space(30.0);
                w::section_help(
                    ui,
                    "How it works",
                    "Video is VP9 and voice is Opus with WebRTC's NetEq jitter buffer (the media pipeline of videocall-rs). The meeting code is the host's public key. The app finds the host on the internet by that key, punches through both routers and connects straight to it, the way Tailscale does, built in. Where no direct path exists (some company and campus networks), the traffic goes through a public relay instead, still encrypted end to end, so the relay cannot see or hear the meeting. The host passes each person's video, voice and screen on to the others. Nothing is recorded and no account is needed.",
                );
                ui.add_space(6.0);
                for (k, v) in [
                    ("Anywhere", "Same Wi-Fi or across the world: send the code, nothing to set up."),
                    ("Connection", "Direct when the networks allow it, else relayed: People shows which."),
                    ("Size", "Best for up to about 8 people: the host's upload carries everyone's video."),
                    ("Sound", "Use headphones: there is no echo cancellation."),
                ] {
                    ui.horizontal(|ui| {
                        ui.add_sized([140.0, 20.0], egui::Label::new(RichText::new(k).color(t.text_dim)));
                        ui.label(v);
                    });
                }
            });
        });
    }

    // -----------------------------------------------------------------------------------
    // meeting

    fn meeting(&mut self, ctx: &egui::Context) {
        let t = Tokens::get(ctx);
        let rt = self.rt.handle().clone();
        let Some(call) = self.call.as_mut() else { return };
        call.set_bridge(&rt, ctx, &mut self.settings);
        call.sync_agents(&self.settings, &self.stt_key);
        if let Some(why) = call.poll(ctx) {
            self.call = None;
            self.notice = Some(if why.is_empty() { "The meeting ended.".into() } else { why });
            return;
        }
        let mut leave = false;
        let mut toggle_theme = false;

        // top bar
        egui::TopBottomPanel::top("top").exact_height(52.0).frame(w::dock_frame(ctx)).show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                w::logo(ui.painter(), r, &t);
                ui.label(RichText::new("CoramMeet").font(medium_font(15.0)));
                ui.add_space(6.0);
                if call.is_host {
                    w::chip(ui, "Host", t.accent_text);
                } else {
                    w::chip(ui, "Guest", t.tools.water);
                }
                let e = call.started.elapsed().as_secs();
                ui.label(RichText::new(format!("{:02}:{:02}", e / 60, e % 60)).font(FontId::monospace(12.0)).color(t.text_dim));
                if !call.agents.is_empty() {
                    // everyone sees when an AI agent is in the meeting, and when one hears it
                    let hears = call.agents.values().any(|a| a.hears);
                    let list: Vec<String> = call.agents.iter().map(|((o, _), a)| format!("• {} ({}), on {}'s computer{}", a.name, a.kind, call.name_of(*o), if a.hears { ": gets a transcript" } else { "" })).collect();
                    let tip = format!("{}\n\n{}", if hears { "An AI agent in this meeting gets a transcript of what everyone says." } else { "AI agents in this meeting read the chat." }, list.join("\n"));
                    if w::chip(ui, if hears { "AI listening" } else { "AI agent" }, if hears { t.warn } else { t.tools.water }).on_hover_text(tip).clicked() {
                        call.side_open = true;
                        call.side_tab = 2;
                    }
                }
                if call.is_host {
                    ui.add_space(16.0);
                    ui.label(RichText::new("Invite code").color(t.text_dim));
                }
                if let (true, Some((code, online))) = (call.is_host, call.invite.clone()) {
                    let short = if code.len() > 24 { format!("{}…{}", &code[..12], &code[code.len() - 6..]) } else { code.clone() };
                    w::status_cell(ui, &short).on_hover_text(format!("{code}\n\nSend this to the people you want in the meeting."));
                    let mut share_via_tailscale = false;
                    match (&call.funnel, online) {
                        (Some(net::FunnelState::Active), _) => {
                            w::chip(ui, "Works anywhere · via Tailscale", t.ok);
                            w::help_button(ui, "Via Tailscale Funnel", "This network blocks CoramMeet's public relays, so the meeting runs its own relay on this computer and Tailscale Funnel publishes it on the internet. Guests join with the code as usual and install nothing; only this computer needs Tailscale.\n\nThe meeting stays end-to-end encrypted: Tailscale and the relay carry only ciphertext. Funnel has a bandwidth limit, so with many cameras on the picture may drop in quality; where the networks allow it, guests switch to a direct connection on their own (People shows Direct or Relayed).");
                        }
                        (_, true) => {
                            w::chip(ui, "Works anywhere", t.ok);
                        }
                        (Some(net::FunnelState::Starting), false) => {
                            ui.spinner();
                            ui.label(RichText::new("Opening Tailscale Funnel…").size(12.0).color(t.text_dim));
                        }
                        (state, false) => {
                            w::chip(ui, "Same network only", t.warn);
                            w::help_button(ui, "Same network only", "CoramMeet could not reach its relay servers, so this code carries your computer's own addresses: people on the same network can join, people elsewhere cannot.\n\nThe usual cause is a firewall that inspects encrypted traffic (common on campus and company networks). Two ways out:\n• Share through Tailscale: this computer publishes the meeting with Tailscale Funnel; guests install nothing (only you need Tailscale, with Funnel turned on for your tailnet).\n• Ask IT to exempt *.iroh.link from TLS inspection, or for their inspection certificate to install on this computer.");
                            match state {
                                Some(net::FunnelState::Failed(crate::funnel::Problem::NeedsEnable(url))) => {
                                    ui.label(RichText::new("Funnel is off for your tailnet").size(12.0).color(t.warn));
                                    if ui.add(w::secondary_button("Turn on Funnel").min_size(vec2(0.0, 28.0))).on_hover_text("Opens the Tailscale admin page that allows Funnel (one time)").clicked() {
                                        open_url(url);
                                    }
                                    if ui.add(w::secondary_button("Try again").min_size(vec2(0.0, 28.0))).clicked() {
                                        share_via_tailscale = true;
                                    }
                                }
                                Some(net::FunnelState::Failed(crate::funnel::Problem::NotInstalled)) => {
                                    ui.label(RichText::new("Tailscale is not installed").size(12.0).color(t.warn));
                                    if ui.add(w::secondary_button("Get Tailscale").min_size(vec2(0.0, 28.0))).on_hover_text("Only the host needs it").clicked() {
                                        open_url("https://tailscale.com/download");
                                    }
                                    if ui.add(w::secondary_button("Try again").min_size(vec2(0.0, 28.0))).clicked() {
                                        share_via_tailscale = true;
                                    }
                                }
                                Some(net::FunnelState::Failed(crate::funnel::Problem::Other(msg))) => {
                                    ui.label(RichText::new("Tailscale: could not start").size(12.0).color(t.warn)).on_hover_text(msg);
                                    if ui.add(w::secondary_button("Try again").min_size(vec2(0.0, 28.0))).on_hover_text(msg.clone()).clicked() {
                                        share_via_tailscale = true;
                                    }
                                }
                                _ => {
                                    if ui.add(w::secondary_button("Share through Tailscale").min_size(vec2(0.0, 28.0))).on_hover_text("Lets people outside this network join: this computer publishes the meeting with Tailscale Funnel. Guests install nothing.").clicked() {
                                        share_via_tailscale = true;
                                    }
                                }
                            }
                        }
                    }
                    if share_via_tailscale {
                        let _ = call.session.out.send(Outgoing::ShareViaTailscale);
                    }
                    let copied = call.copied_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                    if w::icon_button(ui, Icon::Copy, "Copy the invite code", copied).clicked() {
                        ctx.copy_text(code);
                        call.copied_at = Some(Instant::now());
                    }
                    if copied {
                        ui.label(RichText::new("Copied").size(12.0).color(t.ok));
                    }
                } else if call.is_host {
                    ui.spinner();
                    ui.label(RichText::new("Getting your code…").size(12.0).color(t.text_dim));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (icon, tip) = if t.dark { (Icon::Sun, "Light theme") } else { (Icon::Moon, "Dark theme") };
                    if w::icon_button(ui, icon, tip, false).clicked() {
                        toggle_theme = true;
                    }
                });
            });
        });

        // status bar
        egui::TopBottomPanel::bottom("status").exact_height(28.0).frame(egui::Frame::NONE.fill(t.dock).inner_margin(Margin::symmetric(12, 4)).stroke(Stroke::new(1.0_f32, t.separator))).show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                match call.my_id {
                    Some(_) if call.is_host => w::status_dot(ui, t.ok, "Hosting · end-to-end encrypted"),
                    Some(_) => match call.routes.get(&net::HOST_ID) {
                        Some(net::Route::Direct { rtt_ms }) => w::status_dot(ui, t.ok, format!("Connected direct to the host · {rtt_ms} ms · encrypted")),
                        Some(net::Route::Relayed { rtt_ms }) => w::status_dot(ui, t.warn, format!("Connected through the relay · {rtt_ms} ms · encrypted (looking for a direct path)")),
                        None => w::status_dot(ui, t.ok, "Connected to the host · encrypted"),
                    },
                    None => w::status_dot(ui, t.warn, "Connecting…"),
                }
                ui.add_space(10.0);
                let n = call.members.len() + 1;
                ui.label(RichText::new(format!("{n} in the meeting")).size(12.0).color(t.text_dim));
                if let Some(a) = &call.audio {
                    ui.add_space(10.0);
                    ui.label(RichText::new(format!("Mic: {}  ·  Speaker: {}", a.input_name, a.output_name)).size(12.0).color(t.text_faint));
                    for p in &a.problems {
                        ui.label(RichText::new(p).size(12.0).color(t.warn));
                    }
                }
                let note = call.cam_preview.lock().unwrap().note.clone();
                if !note.is_empty() {
                    ui.label(RichText::new(note).size(12.0).color(t.warn));
                }
                if let Some(s) = &call.share {
                    let note = s.preview.lock().unwrap().note.clone();
                    if !note.is_empty() {
                        ui.label(RichText::new(note).size(12.0).color(t.warn));
                    }
                }
            });
        });

        // side panel: People | Chat
        if call.side_open {
            egui::SidePanel::right("side").exact_width(352.0).resizable(false).frame(w::panel_frame(ctx, 16)).show(ctx, |ui| {
                let labels = [format!("People  {}", call.members.len() + 1), if call.unread > 0 { format!("Chat  {}", call.unread) } else { "Chat".into() }, if call.agents.is_empty() { "Agents".into() } else { format!("Agents  {}", call.agents.len()) }];
                w::segmented(ui, &[labels[0].as_str(), labels[1].as_str(), labels[2].as_str()], &mut call.side_tab);
                if call.side_tab == 1 {
                    call.unread = 0;
                }
                ui.add_space(10.0);
                match call.side_tab {
                    0 => people(ui, call, &t),
                    1 => chat(ui, call, &t),
                    _ => agents_panel(ui, call, &mut self.settings, &mut self.stt_key, &t),
                }
            });
        }

        // stage / gallery
        let speaking = call.mixer.speaking();
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.canvas).inner_margin(16)).show(ctx, |ui| {
            let area = ui.available_rect_before_wrap();
            let toolbar_room = 84.0;
            let view = Rect::from_min_max(area.min, pos2(area.right(), area.bottom() - toolbar_room));
            let tiles = tile_list(call);
            if let Some(sharer) = call.stage {
                let strip_w = (view.width() * 0.2).clamp(180.0, 260.0);
                let stage = Rect::from_min_max(view.min, pos2(view.right() - strip_w - 12.0, view.bottom()));
                stage_view(ui, call, sharer, stage, &t);
                let strip = Rect::from_min_max(pos2(stage.right() + 12.0, view.top()), view.max);
                let th = (strip.width() * 9.0 / 16.0).min((strip.height() - 10.0 * (tiles.len().saturating_sub(1)) as f32) / tiles.len().max(1) as f32);
                for (i, tile) in tiles.iter().enumerate() {
                    let r = Rect::from_min_size(pos2(strip.left(), strip.top() + i as f32 * (th + 10.0)), vec2(strip.width(), th));
                    if r.bottom() > strip.bottom() + 1.0 {
                        break;
                    }
                    video_tile(ui, r, tile, speaking.contains(&tile.id), &t);
                }
            } else {
                for (tile, r) in tiles.iter().zip(grid(view, tiles.len(), 12.0)) {
                    video_tile(ui, r, tile, speaking.contains(&tile.id), &t);
                }
            }
        });

        // the call toolbar, floating at the bottom centre
        egui::Area::new(egui::Id::new("call_toolbar")).anchor(Align2::CENTER_BOTTOM, vec2(-if call.side_open { 176.0 } else { 0.0 }, -40.0)).show(ctx, |ui| {
            w::float_frame(ctx).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let mic = call.mic();
                    let lvl = call.audio.as_ref().map(|a| f32::from_bits(a.mic_level.load(Ordering::Relaxed))).unwrap_or(0.0);
                    let r = w::call_button(ui, if mic { Icon::Mic } else { Icon::MicOff }, if mic { "Mute" } else { "Unmute" }, !mic, false, 0);
                    if mic {
                        // a level bar under the mic icon
                        let bar = Rect::from_min_size(pos2(r.rect.center().x - 12.0, r.rect.top() + 33.0), vec2(24.0 * (lvl * 3.0).min(1.0), 2.0));
                        ui.painter().rect_filled(bar, 1.0, t.ok);
                    }
                    if r.clicked() || (ui.input(|i| i.key_pressed(egui::Key::M) && i.modifiers.command && i.modifiers.shift)) {
                        call.mic_on.store(!mic, Ordering::Relaxed);
                        call.send_status();
                    }
                    let r = r.on_hover_text(format!("{} the microphone ({}Shift+M)", if mic { "Mute" } else { "Unmute" }, if cfg!(target_os = "macos") { "⌘" } else { "Ctrl+" }));
                    let _ = r;
                    let cam = call.cam();
                    if w::call_button(ui, if cam { Icon::Video } else { Icon::VideoOff }, if cam { "Stop video" } else { "Start video" }, !cam, false, 0).clicked() {
                        call.cam_on.store(!cam, Ordering::Relaxed);
                        call.send_status();
                    }
                    w::strip_divider(ui, 54.0);
                    let sharing = call.share.is_some();
                    let r = w::call_button(ui, Icon::Share, if sharing { "Stop share" } else { "Share screen" }, false, sharing, 0);
                    let popup = egui::Id::new("screen_picker");
                    if r.clicked() {
                        if sharing {
                            call.stop_share();
                        } else {
                            self.screens = media::screens();
                            if self.screens.len() == 1 {
                                call.start_share(ctx, 0);
                            } else {
                                ui.memory_mut(|m| m.toggle_popup(popup));
                            }
                        }
                    }
                    let mut pick = None;
                    egui::popup::popup_above_or_below_widget(ui, popup, &r, egui::AboveOrBelow::Above, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
                        ui.set_min_width(280.0);
                        ui.label(RichText::new("Share a screen").font(medium_font(13.0)));
                        ui.add_space(4.0);
                        if self.screens.is_empty() {
                            ui.label(RichText::new("No screen found. On macOS, allow Screen Recording for this app in System Settings › Privacy & Security, then restart it.").color(t.warn));
                        }
                        for s in &self.screens {
                            if ui.add(egui::Button::new(&s.label).min_size(vec2(ui.available_width(), 32.0))).clicked() {
                                pick = Some(s.index);
                                ui.memory_mut(|m| m.close_popup());
                            }
                        }
                    });
                    if let Some(i) = pick {
                        call.start_share(ctx, i);
                    }
                    w::strip_divider(ui, 54.0);
                    let people_on = call.side_open && call.side_tab == 0;
                    if w::call_button(ui, Icon::Users, "People", false, people_on, 0).clicked() {
                        call.side_open = !people_on;
                        call.side_tab = 0;
                    }
                    let chat_on = call.side_open && call.side_tab == 1;
                    if w::call_button(ui, Icon::Chat, "Chat", false, chat_on, call.unread).clicked() {
                        call.side_open = !chat_on;
                        call.side_tab = 1;
                        call.unread = 0;
                    }
                    w::strip_divider(ui, 54.0);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.add_space(7.0);
                        if w::leave_button(ui, if call.is_host { "End meeting" } else { "Leave" }).on_hover_text(if call.is_host { "Ends the meeting for everyone: it runs on your computer" } else { "Leave the meeting" }).clicked() {
                            leave = true;
                        }
                    });
                    ui.add_space(4.0);
                });
            });
        });

        // the speaking indicator and frame timeouts need a steady redraw
        ctx.request_repaint_after(Duration::from_millis(150));
        if toggle_theme {
            self.toggle_theme(ctx);
        }
        if leave {
            self.call = None;
            self.notice = None;
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.shot.is_some() {
            self.shot_step(ctx);
        }
        if self.call.is_some() {
            self.meeting(ctx);
        } else {
            self.home(ctx);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // leave cleanly so the others see us go at once
        self.call = None;
        std::thread::sleep(Duration::from_millis(150));
    }
}

// ---------------------------------------------------------------------------------------
// pieces of the meeting view

struct Tile<'a> {
    id: u32,
    name: String,
    me: bool,
    mic: bool,
    tex: Option<(&'a TextureHandle, [usize; 2])>,
}

fn tile_list(call: &Call) -> Vec<Tile<'_>> {
    let mut v = Vec::new();
    let my_id = call.my_id.unwrap_or(u32::MAX);
    v.push(Tile { id: my_id, name: call.my_name.clone(), me: true, mic: call.mic(), tex: if call.cam() { call.my_cam.as_ref().map(|(t, s)| (t, *s)) } else { None } });
    for m in call.members.values() {
        let fresh = m.cam.as_ref().filter(|(_, _, at)| m.info.cam && at.elapsed() < Duration::from_secs(3));
        v.push(Tile { id: m.info.id, name: m.info.name.clone(), me: false, mic: m.info.mic, tex: fresh.map(|(t, s, _)| (t, *s)) });
    }
    v
}

/// Tile rects of aspect 16:9 for `n` tiles, as large as fit, centred in `area`.
fn grid(area: Rect, n: usize, gap: f32) -> Vec<Rect> {
    if n == 0 {
        return Vec::new();
    }
    let mut best = (0.0f32, 1usize);
    for cols in 1..=n {
        let rows = n.div_ceil(cols);
        let tw = ((area.width() - gap * (cols - 1) as f32) / cols as f32).min((area.height() - gap * (rows - 1) as f32) / rows as f32 * 16.0 / 9.0);
        if tw > best.0 {
            best = (tw, cols);
        }
    }
    let (tw, cols) = best;
    let th = tw * 9.0 / 16.0;
    let rows = n.div_ceil(cols);
    let total_h = rows as f32 * th + (rows - 1) as f32 * gap;
    let mut out = Vec::new();
    for r in 0..rows {
        let in_row = if r == rows - 1 { n - r * cols } else { cols };
        let row_w = in_row as f32 * tw + (in_row - 1) as f32 * gap;
        let x0 = area.center().x - row_w / 2.0;
        let y = area.center().y - total_h / 2.0 + r as f32 * (th + gap);
        for c in 0..in_row {
            out.push(Rect::from_min_size(pos2(x0 + c as f32 * (tw + gap), y), vec2(tw, th)));
        }
    }
    out
}

fn video_tile(ui: &egui::Ui, r: Rect, tile: &Tile, speaking: bool, t: &Tokens) {
    let p = ui.painter_at(r.expand(3.0));
    let dark_bg = if t.dark { Color32::from_rgb(38, 40, 46) } else { Color32::from_rgb(52, 56, 64) };
    p.rect_filled(r, 10.0, dark_bg);
    match tile.tex {
        Some((tex, [iw, ih])) => {
            let uv = w::cover_uv(r, iw as f32, ih as f32);
            p.add(egui::epaint::RectShape::filled(r, 10.0, Color32::WHITE).with_texture(tex.id(), uv));
        }
        None => {
            let rad = (r.height() * 0.2).clamp(16.0, 56.0);
            w::avatar(&p, r.center() - vec2(0.0, 6.0), rad, tile.id, &tile.name);
        }
    }
    // name pill, bottom-left
    let label = if tile.me { format!("{} (you)", tile.name) } else { tile.name.clone() };
    let font = FontId::proportional(12.0);
    let tw = ui.fonts(|f| f.layout_no_wrap(label.clone(), font.clone(), Color32::WHITE).size().x);
    let mic_w = if tile.mic { 0.0 } else { 18.0 };
    let pill = Rect::from_min_size(pos2(r.left() + 8.0, r.bottom() - 30.0), vec2((tw + 16.0 + mic_w).min(r.width() - 16.0), 22.0));
    p.rect_filled(pill, 6.0, Color32::from_black_alpha(150));
    if !tile.mic {
        w::paint_icon(ui, Icon::MicOff, Rect::from_center_size(pos2(pill.left() + 13.0, pill.center().y), egui::Vec2::splat(13.0)), Color32::from_rgb(240, 138, 126));
    }
    p.with_clip_rect(pill.shrink(2.0)).text(pos2(pill.left() + 8.0 + mic_w, pill.center().y), Align2::LEFT_CENTER, label, font, Color32::WHITE);
    if speaking {
        p.rect_stroke(r, 10.0, Stroke::new(3.0_f32, t.ok), egui::StrokeKind::Inside);
    }
}

fn stage_view(ui: &egui::Ui, call: &Call, sharer: u32, r: Rect, t: &Tokens) {
    let p = ui.painter_at(r);
    p.rect_filled(r, 10.0, if t.dark { Color32::from_rgb(20, 21, 24) } else { Color32::from_rgb(40, 43, 50) });
    let mine = Some(sharer) == call.my_id;
    let tex = if mine { call.share.as_ref().and_then(|s| s.tex.as_ref().map(|(t, s)| (t, *s))) } else { call.members.get(&sharer).and_then(|m| m.screen.as_ref().map(|(t, s, _)| (t, *s))) };
    match tex {
        Some((tex, [iw, ih])) => {
            let ir = w::contain(r.shrink(4.0), iw as f32, ih as f32);
            p.image(tex.id(), ir, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
        None => {
            p.text(r.center(), Align2::CENTER_CENTER, "Waiting for the first picture of the screen…", FontId::proportional(14.0), Color32::from_gray(190));
        }
    }
    // who is sharing, top centre (the design language's status pill)
    let text = if mine { "You are sharing your screen".to_string() } else { format!("{} is sharing their screen", call.name_of(sharer)) };
    let font = medium_font(12.5);
    let tw = ui.fonts(|f| f.layout_no_wrap(text.clone(), font.clone(), Color32::WHITE).size().x);
    let pill = Rect::from_center_size(pos2(r.center().x, r.top() + 22.0), vec2(tw + 36.0, 28.0));
    p.rect_filled(pill, 14.0, if mine { t.ok.gamma_multiply(0.9) } else { Color32::from_black_alpha(170) });
    p.circle_filled(pos2(pill.left() + 14.0, pill.center().y), 4.0, if mine { Color32::WHITE } else { t.ok });
    p.text(pos2(pill.left() + 24.0, pill.center().y), Align2::LEFT_CENTER, text, font, Color32::WHITE);
}

fn people(ui: &mut egui::Ui, call: &Call, t: &Tokens) {
    let mut rows: Vec<(u32, String, bool, bool, bool, bool)> = Vec::new();
    let my_id = call.my_id.unwrap_or(u32::MAX);
    rows.push((my_id, call.my_name.clone(), call.mic(), call.cam(), call.share.is_some(), true));
    for m in call.members.values() {
        rows.push((m.info.id, m.info.name.clone(), m.info.mic, m.info.cam, m.info.sharing, false));
    }
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        for (id, name, mic, cam, sharing, me) in rows {
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
            let p = ui.painter();
            if resp.hovered() {
                p.rect_filled(r, 7.0, t.hover);
            }
            w::avatar(p, pos2(r.left() + 20.0, r.center().y), 14.0, id, &name);
            let mut title = name.clone();
            if me {
                title.push_str(" (you)");
            }
            // the route this computer has to that person (the host sees each guest's; a guest the host's)
            let route = if me { None } else { call.routes.get(&id).copied() };
            let ty = if route.is_some() { r.center().y - 8.0 } else { r.center().y };
            let tr = p.text(pos2(r.left() + 44.0, ty), Align2::LEFT_CENTER, &title, medium_font(13.0), t.text);
            let role = if id == net::HOST_ID { "Host" } else { "" };
            if !role.is_empty() {
                p.text(pos2(tr.right() + 8.0, ty), Align2::LEFT_CENTER, role, FontId::proportional(11.5), t.accent_text);
            }
            if let Some(route) = route {
                let (text, col) = match route {
                    net::Route::Direct { rtt_ms } => (format!("Direct · {rtt_ms} ms"), t.ok),
                    net::Route::Relayed { rtt_ms } => (format!("Relayed · {rtt_ms} ms"), t.warn),
                };
                p.text(pos2(r.left() + 44.0, r.center().y + 9.0), Align2::LEFT_CENTER, text, FontId::proportional(11.5), col);
            }
            let mut x = r.right() - 16.0;
            for (on, icon_on, icon_off) in [(cam, Icon::Video, Icon::VideoOff), (mic, Icon::Mic, Icon::MicOff)] {
                let c = pos2(x, r.center().y);
                w::paint_icon(ui, if on { icon_on } else { icon_off }, Rect::from_center_size(c, egui::Vec2::splat(16.0)), if on { t.text_dim } else { t.error });
                x -= 26.0;
            }
            if sharing {
                w::paint_icon(ui, Icon::Share, Rect::from_center_size(pos2(x, r.center().y), egui::Vec2::splat(16.0)), t.ok);
            }
        }
        // the AI agents, each under the person whose computer runs it
        for ((owner, _), a) in &call.agents {
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
            let p = ui.painter();
            p.circle_filled(pos2(r.left() + 20.0, r.center().y), 14.0, t.tools.water.gamma_multiply(0.25));
            w::paint_icon(ui, Icon::Bot, Rect::from_center_size(pos2(r.left() + 20.0, r.center().y), egui::Vec2::splat(16.0)), t.tools.water);
            let tr = p.text(pos2(r.left() + 44.0, r.center().y - 8.0), Align2::LEFT_CENTER, &a.name, medium_font(13.0), t.text);
            p.text(pos2(tr.right() + 8.0, r.center().y - 8.0), Align2::LEFT_CENTER, "AI", FontId::proportional(11.5), t.tools.water);
            let via = if *owner == ME { "on your computer".to_string() } else { format!("on {}'s computer", call.name_of(*owner)) };
            let sub = format!("{} · {via}{}", a.kind, if a.hears { " · hears the meeting" } else { "" });
            p.with_clip_rect(r).text(pos2(r.left() + 44.0, r.center().y + 9.0), Align2::LEFT_CENTER, sub, FontId::proportional(11.5), if a.hears { t.warn } else { t.text_dim });
        }
    });
}

fn chat(ui: &mut egui::Ui, call: &mut Call, t: &Tokens) {
    let input_h = 48.0;
    let list_h = (ui.available_height() - input_h).max(60.0);
    egui::ScrollArea::vertical().max_height(list_h).auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
        if call.chat.is_empty() {
            ui.add_space(8.0);
            ui.label(RichText::new("Messages go to everyone in the meeting. Mention an AI agent by name, such as @Claude, to ask it something.").color(t.text_faint));
        }
        let mut last: Option<(Option<u32>, bool, &str)> = None;
        for line in &call.chat {
            match line.from {
                None => {
                    ui.add_space(4.0);
                    ui.label(RichText::new(format!("{}  ·  {}", line.text, line.at)).size(11.5).color(t.text_faint));
                    last = None;
                }
                Some(from) => {
                    let mine = Some(from) == call.my_id && !line.bot;
                    let key = (Some(from), line.bot, line.name.as_str());
                    if last != Some(key) {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if line.bot {
                                let (r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                                w::paint_icon(ui, Icon::Bot, r, t.tools.water);
                                ui.label(RichText::new(&line.name).font(medium_font(12.5)).color(t.tools.water));
                                let via = if from == ME { "your AI agent".to_string() } else { format!("AI agent · {}", call.name_of(from)) };
                                ui.label(RichText::new(via).size(11.0).color(t.text_faint));
                            } else {
                                ui.label(RichText::new(if mine { "You".to_string() } else { line.name.clone() }).font(medium_font(12.5)).color(if mine { t.accent_text } else { w::person_colour(from) }));
                            }
                            ui.label(RichText::new(&line.at).font(FontId::monospace(11.0)).color(t.text_faint));
                        });
                    }
                    let fill = if mine { t.accent_soft } else if line.bot { t.tools.water.gamma_multiply(if t.dark { 0.14 } else { 0.1 }) } else { t.card };
                    egui::Frame::NONE.fill(fill).corner_radius(8).inner_margin(Margin::symmetric(10, 6)).show(ui, |ui| {
                        ui.set_max_width(ui.available_width() - 20.0);
                        ui.add(egui::Label::new(RichText::new(&line.text)).wrap());
                    });
                    last = Some(key);
                }
            }
        }
    });
    ui.add_space(8.0);
    w::hairline(ui);
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let r = ui.add(egui::TextEdit::singleline(&mut call.chat_input).hint_text("Message everyone").desired_width(ui.available_width() - 40.0).margin(Margin::symmetric(10, 7)));
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if w::icon_button(ui, Icon::Send, "Send", false).clicked() || enter {
            call.send_chat();
            r.request_focus();
        }
    });
}

/// Speech-to-text servers to start from: label, base URL, model.
const STT_PRESETS: [(&str, &str, &str); 3] = [
    ("Local: speaches (faster-whisper)", "http://127.0.0.1:8000/v1", "Systran/faster-whisper-small"),
    ("OpenAI", "https://api.openai.com/v1", "whisper-1"),
    ("Groq", "https://api.groq.com/openai/v1", "whisper-large-v3-turbo"),
];

/// The prompt to give an agent after connecting it.
fn agent_prompt() -> String {
    "Join the CoramMeet meeting that is open on this computer, using the corammeet tools, as our note taker. Use the name Claude (or your own name). \
Keep following the meeting with read_events until I say stop. Answer in the chat when someone mentions you, and speak up on your own only when it clearly helps. \
Keep the shared notes current with update_notes: summary, decisions, action items with owners, open questions."
        .into()
}

fn copy_row(ui: &mut egui::Ui, t: &Tokens, label: &str, hint: &str, text: String) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(RichText::new(label).font(medium_font(12.5)));
            ui.label(RichText::new(hint).size(11.0).color(t.text_faint));
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let id = ui.make_persistent_id(("copied", label));
            let at: Option<f64> = ui.data(|d| d.get_temp(id));
            let now = ui.input(|i| i.time);
            let fresh = at.is_some_and(|a| now - a < 2.0);
            if ui.add(w::secondary_button(if fresh { "Copied" } else { "Copy" }).min_size(vec2(64.0, 26.0))).on_hover_text(&text).clicked() {
                ui.ctx().copy_text(text.clone());
                ui.data_mut(|d| d.insert_temp(id, now));
            }
        });
    });
    ui.add_space(4.0);
}

/// Agents: who is in the meeting, connecting the agents on this computer, their transcript
/// and the shared notes.
fn agents_panel(ui: &mut egui::Ui, call: &mut Call, s: &mut Settings, key: &mut String, t: &Tokens) {
    let mut changed = false;
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        w::section_help(
            ui,
            "AI agents in this meeting",
            "AI agents join through the computer of someone in the meeting: Claude Code, Codex, Gemini CLI, a local model or a script. They read the chat, speak in it, and can keep shared notes. One that gets a transcript hears what everyone says, and the top bar then shows AI listening to everyone.",
        );
        ui.add_space(4.0);
        if call.agents.is_empty() {
            ui.label(RichText::new("None yet.").color(t.text_faint));
        }
        let mut remove = None;
        for ((owner, id), a) in &call.agents {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                w::paint_icon(ui, Icon::Bot, r, t.tools.water);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if *owner == ME {
                        ui.set_max_width(ui.available_width() - 84.0);
                    }
                    ui.label(RichText::new(&a.name).font(medium_font(13.0)));
                    let via = if *owner == ME { "on your computer".to_string() } else { format!("on {}'s computer", call.name_of(*owner)) };
                    ui.label(RichText::new(format!("{} · {via}", a.kind)).size(11.5).color(t.text_dim));
                    if a.hears {
                        ui.label(RichText::new("Gets a transcript of what everyone says").size(11.5).color(t.warn));
                    }
                    if *owner == ME {
                        if let Some(p) = call.bot_problems.get(id) {
                            ui.label(RichText::new(p).size(11.5).color(t.error));
                        }
                    }
                });
                if *owner == ME {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(w::secondary_button("Remove").min_size(vec2(0.0, 26.0))).on_hover_text("Takes this agent out of the meeting").clicked() {
                            remove = Some(*id);
                        }
                    });
                }
            });
            ui.add_space(4.0);
        }
        if let Some(id) = remove {
            if id >= FIRST_BOT {
                call.stop_bot(id);
            } else if let Some(b) = &call.bridge {
                b.state.remove(id);
            }
        }

        ui.add_space(8.0);
        w::hairline(ui);
        ui.add_space(10.0);
        w::section_help(
            ui,
            "Voice bots",
            "ChatGPT, Grok and Claude can join as voice participants, run by this computer with your own API key (the key stays on this computer: the others in the meeting never get it, and each answer is billed to your account). Ask one by saying its name, such as \"ChatGPT, what's the weather in Bangkok?\" (that needs the transcript below), or by typing @ChatGPT in the chat. It answers out loud and in the chat. The ChatGPT and Claude apps themselves cannot join other apps' meetings, so the bots use the same models through their makers' APIs.",
        );
        ui.add_space(4.0);
        let pid = egui::Id::new("bot_provider");
        let mut sel: usize = ui.data(|d| d.get_temp(pid)).unwrap_or(0);
        w::segmented(ui, &["ChatGPT", "Grok", "Claude"], &mut sel);
        ui.data_mut(|d| d.insert_temp(pid, sel));
        let p = Provider::ALL[sel.min(2)];
        ui.add_space(4.0);
        ui.label(
            RichText::new(match p {
                Provider::ChatGpt => "OpenAI's Realtime API: the voice model behind ChatGPT's voice mode. It hears the spoken question itself.",
                Provider::Grok => "xAI's Grok Voice Agent API, with Grok's own web search. It hears the spoken question itself.",
                Provider::Claude => "Anthropic's Messages API, with web search. It reads the transcript and speaks with the agents' voice (below).",
            })
            .size(11.5)
            .color(t.text_dim),
        );
        let in_meeting = call.bots.iter().find(|b| b.config.provider == p).map(|b| b.id);
        let cfg = s.bot_mut(p);
        let text_field = |ui: &mut egui::Ui, label: &str, v: &mut String, hint: &str, password: bool| -> bool {
            ui.label(RichText::new(label).size(12.0).color(t.text_dim));
            ui.add(egui::TextEdit::singleline(v).hint_text(hint).password(password).desired_width(ui.available_width()).margin(Margin::symmetric(8, 5))).changed()
        };
        changed |= text_field(ui, "Name (what people say to call it)", &mut cfg.name, p.label(), false);
        changed |= text_field(ui, "API key", &mut cfg.key, p.key_hint(), true);
        changed |= text_field(ui, "Model", &mut cfg.model, p.default_model(), false);
        if p != Provider::Claude {
            changed |= text_field(ui, "Voice", &mut cfg.voice, p.default_voice(), false);
        }
        let cfg = cfg.clone();
        ui.add_space(6.0);
        match in_meeting {
            Some(id) => {
                if ui.add(w::secondary_button(&format!("Remove {} from the meeting", cfg.name)).min_size(vec2(ui.available_width(), 32.0))).clicked() {
                    call.stop_bot(id);
                }
            }
            None => {
                let ok = !cfg.key.trim().is_empty();
                let label = format!("Add {} to the meeting", if cfg.name.trim().is_empty() { p.label() } else { cfg.name.trim() });
                if ui.add_enabled(ok, w::primary_button(&label, t.accent).min_size(vec2(ui.available_width(), 32.0))).on_disabled_hover_text(format!("Paste your {}, or set {} before starting CoramMeet", p.key_hint(), p.key_env())).clicked() {
                    call.start_bot(ui.ctx(), cfg.clone());
                }
            }
        }
        if ui.checkbox(&mut s.remember_keys, "Remember API keys on this computer").on_hover_text("Saved unencrypted in CoramMeet's settings file, readable only by your user account. Otherwise keys last until CoramMeet closes.").changed() {
            changed = true;
        }

        ui.add_space(8.0);
        w::hairline(ui);
        ui.add_space(10.0);
        w::section_help(
            ui,
            "Agents on this computer",
            "Turn this on to let AI agents running on this computer join the meeting. CoramMeet then listens on 127.0.0.1 only, so programs on other computers cannot connect, and every agent needs this computer's token, which the setup below includes. Agents connect with MCP (the Model Context Protocol), or with plain HTTP for scripts. Each agent shows in the meeting as soon as it joins.",
        );
        if ui.checkbox(&mut s.agents_on, "Let AI agents on this computer join").changed() {
            changed = true;
        }
        if let Some(p) = &call.bridge_problem {
            w::warn_box(ui, p);
        }
        if call.legacy_host && call.bridge.is_some() {
            ui.label(RichText::new("The host runs an older CoramMeet: your agents' messages reach the others as chat lines, and the shared notes stay with you.").size(11.5).color(t.warn));
        }
        if let Some(b) = &call.bridge {
            let port = b.addr.port();
            ui.horizontal(|ui| w::status_dot(ui, t.ok, format!("Open to agents on this computer · 127.0.0.1:{port}")));
            ui.add_space(6.0);
            let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "CoramMeet".into());
            let exe_json = serde_json::to_string(&exe).unwrap_or_default();
            let token = s.agent_token.clone();
            ui.label(RichText::new("1. Connect an agent once (Copy, then paste in a terminal or its settings):").size(12.0).color(t.text_dim));
            ui.add_space(2.0);
            copy_row(ui, t, "Claude Code", "A terminal command", format!("claude mcp add --transport http corammeet http://127.0.0.1:{port}/mcp --header \"Authorization: Bearer {token}\""));
            copy_row(ui, t, "Codex CLI", "A terminal command", format!("codex mcp add corammeet -- {exe_json} --mcp"));
            copy_row(ui, t, "Gemini CLI and other MCP apps", "For mcpServers in its settings JSON", format!("\"corammeet\": {{ \"command\": {exe_json}, \"args\": [\"--mcp\"] }}"));
            copy_row(ui, t, "Scripts and local models", "HTTP: see docs/agents.md", format!("curl -s -H \"Authorization: Bearer {token}\" -d '{{\"name\":\"Llama\",\"kind\":\"Ollama\"}}' http://127.0.0.1:{port}/v1/join"));
            ui.label(RichText::new("2. Ask the agent to join:").size(12.0).color(t.text_dim));
            ui.add_space(2.0);
            copy_row(ui, t, "A prompt for the agent", "Paste it into the agent", agent_prompt());
            ui.label(RichText::new("The token in the setup is a password to this meeting's transcript: keep it to yourself.").size(11.0).color(t.text_faint));
            if ui.add(w::secondary_button("New token").min_size(vec2(0.0, 26.0))).on_hover_text("Makes a new token and disconnects every agent: connect them again with the new setup").clicked() {
                s.agent_token = bridge::new_token();
                changed = true;
            }
        }

        ui.add_space(10.0);
        w::hairline(ui);
        ui.add_space(10.0);
        w::section_help(
            ui,
            "Transcript for the agents",
            "Your agents and voice bots can follow what people say, not only the chat. CoramMeet cuts each person's voice into sentences and sends them to a speech-to-text server that speaks OpenAI's audio API: a server on this computer (such as speaches or LocalAI, so no audio leaves it) or a cloud service (OpenAI, Groq) with its key. Only the text is kept. It runs only while one of your agents is in the meeting, and everyone sees AI listening in the top bar.",
        );
        if ui.checkbox(&mut s.transcript_on, "Give my agents and bots a transcript of what people say").changed() {
            changed = true;
        }
        ui.add_space(4.0);
        let field = |ui: &mut egui::Ui, label: &str, v: &mut String, hint: &str, password: bool| -> bool {
            ui.label(RichText::new(label).size(12.0).color(t.text_dim));
            ui.add(egui::TextEdit::singleline(v).hint_text(hint).password(password).desired_width(ui.available_width()).margin(Margin::symmetric(8, 5))).changed()
        };
        egui::ComboBox::from_id_salt("stt_preset").selected_text("Speech-to-text server…").width(ui.available_width() - 4.0).show_ui(ui, |ui| {
            for (label, url, model) in STT_PRESETS {
                if ui.selectable_label(s.stt_url == url, label).clicked() {
                    s.stt_url = url.into();
                    s.stt_model = model.into();
                    changed = true;
                }
            }
        });
        changed |= field(ui, "Server address", &mut s.stt_url, "http://127.0.0.1:8000/v1", false);
        changed |= field(ui, "Model", &mut s.stt_model, "whisper-1", false);
        changed |= field(ui, "Language (blank: detect)", &mut s.stt_language, "en, th, …", false);
        changed |= field(ui, "Key (cloud services only)", key, "sk-…", true);
        if ui.checkbox(&mut s.stt_remember_key, "Remember the key on this computer").on_hover_text("Saved unencrypted in CoramMeet's settings file, readable only by your user account").changed() {
            changed = true;
        }
        ui.add_space(4.0);
        if s.transcript_on {
            if !s.stt(key).ready() {
                ui.label(RichText::new("Pick a speech-to-text server to start the transcript.").size(11.5).color(t.warn));
            } else if let Some(p) = &call.stt_problem {
                ui.label(RichText::new(p).size(11.5).color(t.warn));
            } else if call.transcriber.is_on() {
                ui.horizontal(|ui| w::status_dot(ui, t.ok, format!("Transcribing · {} lines", call.transcript.len())));
            } else {
                ui.label(RichText::new("Starts when one of your agents or bots joins.").size(11.5).color(t.text_faint));
            }
        }
        if !call.transcript.is_empty() {
            egui::CollapsingHeader::new(format!("Transcript ({} lines)", call.transcript.len())).id_salt("transcript").show(ui, |ui| {
                for (at, who, text) in call.transcript.iter().rev().take(200).rev() {
                    ui.label(RichText::new(format!("{at}  {who}: {text}")).size(12.0));
                }
            });
        }

        ui.add_space(10.0);
        w::hairline(ui);
        ui.add_space(10.0);
        w::section_help(
            ui,
            "Voice for agents",
            "How your agents' spoken answers sound: Claude's, and any agent that asks to speak aloud. This computer's own voice needs nothing set up and sends nothing anywhere (on Linux it needs espeak-ng). A speech server with OpenAI's audio API sounds more natural: OpenAI with your key, or one on this computer. ChatGPT and Grok use their own voices.",
        );
        let mut server = !s.tts_url.is_empty();
        ui.horizontal(|ui| {
            if ui.radio_value(&mut server, false, "This computer's voice").changed() {
                s.tts_url.clear();
                changed = true;
            }
            if ui.radio_value(&mut server, true, "A speech server").changed() {
                s.tts_url = "https://api.openai.com/v1".into();
                s.tts_model = "gpt-4o-mini-tts".into();
                s.tts_voice = "alloy".into();
                changed = true;
            }
        });
        if server {
            changed |= field(ui, "Server address", &mut s.tts_url, "https://api.openai.com/v1", false);
            changed |= field(ui, "Model", &mut s.tts_model, "gpt-4o-mini-tts", false);
            changed |= field(ui, "Voice", &mut s.tts_voice, "alloy", false);
            changed |= field(ui, "Key", &mut s.tts_key, "sk-…", true);
        }

        ui.add_space(10.0);
        w::hairline(ui);
        ui.add_space(10.0);
        w::section_help(ui, "Shared notes", "An AI agent can keep notes of the meeting here, and everyone in the meeting sees the latest version. Save them before the meeting ends: nothing is kept after it.");
        match &call.notes {
            None => {
                ui.label(RichText::new("No notes yet. Ask an agent to take notes.").color(t.text_faint));
            }
            Some((by, at, text)) => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("By {by} at {at}")).size(11.5).color(t.text_faint));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(w::secondary_button("Save").min_size(vec2(0.0, 26.0))).on_hover_text("Saves them as a Markdown file in Documents").clicked() {
                            let msg = match save_notes(text) {
                                Ok(p) => format!("Notes saved to {p}"),
                                Err(e) => format!("Could not save the notes: {e}"),
                            };
                            ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("notes_saved"), msg));
                        }
                        if ui.add(w::secondary_button("Copy").min_size(vec2(0.0, 26.0))).clicked() {
                            ui.ctx().copy_text(text.clone());
                        }
                    });
                });
                if let Some(msg) = ui.ctx().data(|d| d.get_temp::<String>(egui::Id::new("notes_saved"))) {
                    ui.label(RichText::new(msg).size(11.5).color(t.text_dim));
                }
                egui::Frame::NONE.fill(t.card).corner_radius(8).inner_margin(Margin::symmetric(10, 8)).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add(egui::Label::new(RichText::new(text).size(12.5)).wrap().selectable(true));
                });
            }
        }
    });
    if changed {
        save_settings(s);
    }
}

/// Writes the notes to Documents (else the home folder) and returns the path.
fn save_notes(text: &str) -> std::io::Result<String> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(std::path::PathBuf::from).unwrap_or_else(|| ".".into());
    let docs = home.join("Documents");
    let dir = if docs.is_dir() { docs } else { home };
    let path = dir.join(format!("CoramMeet notes {}.md", date_stamp()));
    std::fs::write(&path, text)?;
    Ok(path.display().to_string())
}

// ---------------------------------------------------------------------------------------
// start page pieces

fn rail_row(ui: &mut egui::Ui, icon: Icon, label: &str, on: bool) -> egui::Response {
    let t = w::tokens(ui);
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
    let fill = if on { t.accent_soft } else if resp.hovered() { t.hover } else { Color32::TRANSPARENT };
    ui.painter().rect_filled(r, 7.0, fill);
    w::paint_icon(ui, icon, Rect::from_center_size(pos2(r.left() + 20.0, r.center().y), egui::Vec2::splat(16.0)), if on { t.accent_text } else { t.text_dim });
    ui.painter().text(pos2(r.left() + 40.0, r.center().y), Align2::LEFT_CENTER, label, if on { medium_font(13.0) } else { FontId::proportional(13.0) }, if on { t.text } else { t.text_dim });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A start-page card (Tellus template card: picture on top, then the text).
fn card(ui: &mut egui::Ui, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    let t = w::tokens(ui);
    egui::Frame::NONE.fill(t.card).stroke(Stroke::new(1.0_f32, t.separator)).corner_radius(10).show(ui, |ui| {
        ui.set_width(width);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            add(ui);
        });
    });
}

fn thumb_bg(p: &egui::Painter, r: Rect, t: &Tokens) {
    p.rect_filled(r, egui::CornerRadius { nw: 10, ne: 10, sw: 0, se: 0 }, if t.dark { Color32::from_rgb(27, 28, 31) } else { Color32::from_rgb(241, 242, 244) });
    // the dot grid of the Tellus canvas
    let step = 16.0;
    let mut y = r.top() + step / 2.0;
    while y < r.bottom() {
        let mut x = r.left() + step / 2.0;
        while x < r.right() {
            p.circle_filled(pos2(x, y), 0.9, t.canvas_dot);
            x += step;
        }
        y += step;
    }
}

/// A star: the host in the middle, guests around it, media flowing along the spokes.
fn thumb_host(p: &egui::Painter, r: Rect, t: &Tokens) {
    thumb_bg(p, r, t);
    let c = r.center();
    let s = r.height();
    let n = 5;
    for i in 0..n {
        let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::TAU / n as f32;
        let q = c + vec2(a.cos() * s * 0.62, a.sin() * s * 0.34);
        p.line_segment([c, q], Stroke::new(2.0_f32, t.accent.gamma_multiply(0.6)));
        w::avatar(p, q, s * 0.075, i as u32 + 1, ["A", "B", "C", "D", "E"][i]);
    }
    p.circle_filled(c, s * 0.16, t.accent);
    p.text(c, Align2::CENTER_CENTER, "Host", medium_font(s * 0.085), Color32::WHITE);
}

/// A guest's line to the host's meeting.
fn thumb_join(p: &egui::Painter, r: Rect, t: &Tokens) {
    thumb_bg(p, r, t);
    let s = r.height();
    let a = r.center() - vec2(s * 0.7, 0.0);
    let b = r.center() + vec2(s * 0.7, 0.0);
    let n = 9;
    for i in 0..n {
        let x0 = a.x + s * 0.14 + i as f32 * (b.x - a.x - s * 0.36) / n as f32;
        p.line_segment([pos2(x0, a.y), pos2(x0 + s * 0.05, a.y)], Stroke::new(2.5_f32, t.tools.water));
    }
    let tip = pos2(b.x - s * 0.18, a.y);
    p.add(egui::Shape::convex_polygon(vec![tip, tip + vec2(-s * 0.06, -s * 0.045), tip + vec2(-s * 0.06, s * 0.045)], t.tools.water, Stroke::NONE));
    w::avatar(p, a, s * 0.11, 2, "You");
    p.circle_filled(b, s * 0.16, t.accent);
    p.text(b, Align2::CENTER_CENTER, "Host", medium_font(s * 0.085), Color32::WHITE);
    p.text(pos2(r.center().x, a.y - s * 0.16), Align2::CENTER_CENTER, "meeting code = host's key", FontId::monospace(s * 0.065), t.text_dim);
}

// ---------------------------------------------------------------------------------------
// screenshots of the app's own frames (CORAMMEET_SHOT=out.png [CORAMMEET_SCENE=home|call|share|agents|agents-chat]
// [CORAMMEET_LIGHT=1]); the call scenes add made-up participants to a real hosted meeting.

struct Shot {
    path: String,
    scene: String,
    frame: u32,
    asked: bool,
}

impl Shot {
    fn from_env() -> Option<Shot> {
        let path = std::env::var("CORAMMEET_SHOT").ok()?;
        Some(Shot { path, scene: std::env::var("CORAMMEET_SCENE").unwrap_or_else(|_| "home".into()), frame: 0, asked: false })
    }
}

fn demo_picture(w: usize, h: usize, seed: u32, screen: bool) -> egui::ColorImage {
    let mut img = egui::ColorImage::new([w, h], Color32::BLACK);
    let base = w::person_colour(seed);
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            img.pixels[y * w + x] = if screen {
                // a slide: title bar, text lines and a bar chart
                if fy < 0.12 {
                    Color32::from_rgb(47, 116, 208)
                } else if (0.2..0.24).contains(&fy) && fx > 0.06 && fx < 0.55 || (0.3..0.33).contains(&fy) && fx > 0.06 && fx < 0.45 || (0.38..0.41).contains(&fy) && fx > 0.06 && fx < 0.5 {
                    Color32::from_gray(70)
                } else if fx > 0.6 && fx < 0.94 && fy > 0.25 && fy < 0.85 && {
                    let bar = ((fx - 0.6) / 0.068) as usize;
                    let top = 0.85 - [0.25, 0.4, 0.33, 0.52, 0.45][bar.min(4)];
                    fy > top && ((fx - 0.6) / 0.068).fract() < 0.7
                } {
                    Color32::from_rgb(46, 158, 75)
                } else {
                    Color32::from_gray(246)
                }
            } else {
                // a soft "person" silhouette on a coloured backdrop
                let dx = fx - 0.5;
                let head = (dx * dx * 3.2 + (fy - 0.42) * (fy - 0.42)).sqrt() < 0.17;
                let body = fy > 0.66 && (dx * dx * 1.2 + (fy - 1.0) * (fy - 1.0)).sqrt() < 0.36;
                if head || body {
                    Color32::from_rgb(222, 196, 170)
                } else {
                    let k = 0.55 + 0.35 * fy;
                    Color32::from_rgb((base.r() as f32 * k) as u8, (base.g() as f32 * k) as u8, (base.b() as f32 * k) as u8)
                }
            };
        }
    }
    img
}

impl App {
    fn shot_step(&mut self, ctx: &egui::Context) {
        let Some(mut shot) = self.shot.take() else { return };
        shot.frame += 1;
        if shot.frame == 1 {
            // pictures are dark unless CORAMMEET_LIGHT is set (the saved theme is not changed)
            let light = std::env::var_os("CORAMMEET_LIGHT").is_some();
            theme::apply(ctx, if light { Tokens::LIGHT } else { Tokens::DARK });
            // a neutral demo name (not the account's), never saved
            self.settings.name = std::env::var("CORAMMEET_NAME").unwrap_or_else(|_| "Alex Kim".into());
            if shot.scene != "home" {
                if let Ok(mut c) = Call::new(ctx, self.rt.handle(), self.settings.name.clone(), None) {
                    c.cam_stop.store(true, Ordering::Relaxed);
                    c.my_cam = Some((ctx.load_texture("my-cam", demo_picture(384, 216, 0, false), TextureOptions::LINEAR), [384, 216]));
                    for (id, name, mic) in [(1, "Alice Chen", true), (2, "Bram de Vries", false), (3, "Kanya S.", true)] {
                        let info = PeerInfo { id, name: name.into(), mic, cam: id != 3, sharing: false };
                        let cam = (id != 3).then(|| (ctx.load_texture(format!("c{id}"), demo_picture(384, 216, id, false), TextureOptions::LINEAR), [384, 216], Instant::now() + Duration::from_secs(3600)));
                        c.members.insert(id, Member { info, cam, screen: None });
                    }
                    c.chat.push(ChatLine { from: None, name: String::new(), text: "Alice Chen joined".into(), at: "10:02".into(), bot: false });
                    c.chat.push(ChatLine { from: Some(1), name: "Alice Chen".into(), text: "Hi all, I'll share the site plan.".into(), at: "10:03".into(), bot: false });
                    c.chat.push(ChatLine { from: Some(2), name: "Bram de Vries".into(), text: "Sounds good. Can you zoom into section B?".into(), at: "10:04".into(), bot: false });
                    c.invite = Some(("ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6".into(), true));
                    c.routes.insert(1, net::Route::Direct { rtt_ms: 14 });
                    c.routes.insert(2, net::Route::Relayed { rtt_ms: 86 });
                    c.routes.insert(3, net::Route::Direct { rtt_ms: 3 });
                    if shot.scene == "firewall" {
                        c.invite = Some(("ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6@192.168.1.20:50001".into(), false));
                    }
                    if shot.scene == "funnel" {
                        c.funnel = Some(net::FunnelState::Active);
                    }
                    if shot.scene == "people" {
                        c.side_open = true;
                        c.side_tab = 0;
                    }
                    if shot.scene.starts_with("agents") {
                        // an agent on this computer that hears the meeting, and a guest's
                        self.settings.agents_on = true;
                        self.settings.agent_port = 0;
                        self.settings.agent_token = "3f9c51d2a07e64b8c1e2f0a9d4b7c6e5a1b2c3d4e5f6a7b8".into();
                        self.settings.transcript_on = true;
                        self.settings.stt_url = STT_PRESETS[0].1.into();
                        self.settings.stt_model = STT_PRESETS[0].2.into();
                        c.agents.insert((ME, 1), AgentInfo { id: 1, name: "Claude".into(), kind: "Claude Code".into(), hears: true });
                        c.agents.insert((2, 1), AgentInfo { id: 1, name: "Codex".into(), kind: "Codex CLI".into(), hears: false });
                        c.hears = true;
                        c.chat.push(ChatLine { from: None, name: String::new(), text: "Claude (Claude Code), an AI agent on this computer, joined. It gets a transcript of what everyone says".into(), at: "10:05".into(), bot: false });
                        c.chat.push(ChatLine { from: Some(1), name: "Alice Chen".into(), text: "@Claude what did we decide about section B last week?".into(), at: "10:06".into(), bot: false });
                        c.chat.push(ChatLine { from: Some(ME), name: "Claude".into(), text: "Last week's notes say: widen the access road in section B to 6 m, pending the soil report. Bram owns the report.".into(), at: "10:06".into(), bot: true });
                        c.chat.push(ChatLine { from: Some(3), name: "Kanya S.".into(), text: "ChatGPT, what's the weather at the site in Chiang Mai tomorrow?".into(), at: "10:08".into(), bot: false });
                        c.chat.push(ChatLine { from: Some(ME), name: "ChatGPT".into(), text: "Chiang Mai tomorrow: 19 to 31 °C, mostly sunny, 10 % chance of rain. Good for the site visit.".into(), at: "10:08".into(), bot: true });
                        c.notes = Some(("Claude".into(), "10:07".into(), "## Site plan review\n\n**Decisions**\n- Widen the section B access road to 6 m\n\n**Action items**\n- Bram: soil report for section B, by Friday\n- Alice: updated site plan to the team\n\n**Open questions**\n- Drainage along the east boundary".into()));
                        c.transcript = vec![("10:05".into(), "Alice Chen".into(), "Let's start with section B.".into()), ("10:06".into(), "Bram de Vries".into(), "The soil report is due Friday.".into())];
                        c.side_open = true;
                        c.side_tab = if shot.scene == "agents-chat" { 1 } else { 2 };
                    }
                    if shot.scene == "share" {
                        let m = c.members.get_mut(&1).unwrap();
                        m.info.sharing = true;
                        m.screen = Some((ctx.load_texture("s1", demo_picture(1600, 1000, 9, true), TextureOptions::LINEAR), [1600, 1000], Instant::now()));
                        c.stage = Some(1);
                        c.side_open = true;
                        c.side_tab = 1;
                    }
                    self.call = Some(c);
                }
            }
        }
        // the demo's cameras stay "fresh"; no device warnings in the pictures
        if let Some(c) = &mut self.call {
            c.chat.retain(|l| !l.text.starts_with("Your AI agents"));
            c.cam_preview.lock().unwrap().note.clear();
            if let Some(a) = &mut c.audio {
                a.problems.clear();
            }
            for m in c.members.values_mut() {
                if let Some((_, _, at)) = &mut m.cam {
                    *at = Instant::now();
                }
            }
        }
        if shot.frame == 20 && !shot.asked {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            shot.asked = true;
        }
        let img = ctx.input(|i| i.raw.events.iter().find_map(|e| if let egui::Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None }));
        if let Some(img) = img {
            let [w, h] = img.size;
            let raw: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
            if let Some(buf) = image::RgbaImage::from_raw(w as u32, h as u32, raw) {
                let _ = buf.save(&shot.path);
            }
            self.call = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
        self.shot = Some(shot);
    }
}

/// Opens a web page in the default browser.
fn open_url(url: &str) {
    let program = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(program).arg(url).spawn();
}
