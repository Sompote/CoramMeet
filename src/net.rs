//! Peer-to-peer meeting transport on iroh: QUIC connections dialled by public key, with NAT
//! hole punching built in (the way Tailscale connects machines, inside the app).
//!
//! Topology: the host's machine is the meeting. Everyone else opens one connection to the
//! host, and the host relays each participant's media to the others (a star, as Zoom's
//! servers do, run on the host's own computer).
//!
//! Reaching the host: the invite code is the host's endpoint id (its public key). iroh finds
//! the host's current addresses through n0's public address lookup, tries every direct path
//! (LAN, public address, hole punching) and meanwhile carries the traffic over a public relay
//! server, so a meeting connects behind any router or CGNAT. Once a direct path works the
//! traffic moves to it (about 9 networks in 10); otherwise it stays on the relay. Either way
//! it is end-to-end encrypted (TLS 1.3, keys bound to the endpoint ids), so a relay only sees
//! ciphertext. Without internet the code also lists the host's LAN addresses.
//!
//! Wire format
//! - Control: one bidirectional stream per client, frames of `u32 length LE + bincode(Ctrl)`.
//!   ALPN `corammeet/3` adds AI agents (`Agent`, `AgentLeft`, `AgentChat`, `Notes`) after the
//!   `corammeet/2` messages. Both are offered and accepted: a peer on `/2` (CoramMeet 0.1) never
//!   gets an agent message, and sees agents' joins and words as chat lines instead.
//! - Audio: QUIC datagrams `[1u8][sender u32 LE][seq u16 LE][Opus]`, 20 ms of 48 kHz mono.
//!   An AI agent's voice (`corammeet/3`): `[2u8][sender u32 LE][agent u32 LE][seq u16 LE][Opus]`,
//!   played as its own voice (`voice_id`).
//! - Video: VP9, one unidirectional stream per frame `[sender u32 LE][kind u8][flags u8]
//!   [seq u32 LE][VP9]`, kind 0 = camera, 1 = shared screen, flags bit 0 = keyframe. A frame
//!   that cannot be sent at once is dropped, and so are the deltas after it to that receiver
//!   until the next keyframe (they could not be decoded); receivers ask for a keyframe after
//!   a gap (`KeyframeRequest`, at most 2/s per stream at the host). This follows videocall-rs.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use iroh::endpoint::{presets, ConnectOptions, Connection, QuicTransportConfig, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, TransportAddr};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Semaphore};

pub const ALPN: &[u8] = b"corammeet/3";
/// The protocol before agents (CoramMeet 0.1), still offered and accepted.
pub const ALPN_V2: &[u8] = b"corammeet/2";
/// Longest agent chat message and shared notes the host passes on.
pub const MAX_AGENT_TEXT: usize = 8_000;
pub const MAX_NOTES: usize = 100_000;
pub const HOST_ID: u32 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoKind {
    Camera = 0,
    Screen = 1,
}

impl VideoKind {
    fn from_u8(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Camera),
            1 => Some(Self::Screen),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerInfo {
    pub id: u32,
    pub name: String,
    pub mic: bool,
    pub cam: bool,
    pub sharing: bool,
}

/// An AI agent in the meeting. It runs on one participant's computer (its owner) and joined
/// through that computer's agent bridge; it speaks in the chat and can keep the shared notes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// Its number on the owner's computer.
    pub id: u32,
    pub name: String,
    /// What it is, as it says itself, such as "Claude Code".
    pub kind: String,
    /// It gets a transcript of what everyone says.
    pub hears: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Ctrl {
    Hello { name: String },
    Welcome { your_id: u32, peers: Vec<PeerInfo> },
    Joined { info: PeerInfo },
    Left { id: u32 },
    Chat { from: u32, text: String },
    Status { from: u32, mic: bool, cam: bool },
    Share { from: u32, on: bool },
    /// `target`'s stream of `kind` needs a keyframe.
    KeyframeRequest { target: u32, kind: VideoKind },
    // corammeet/3 from here on: never sent on a /2 connection
    /// An agent of participant `from` joined or changed.
    Agent { from: u32, agent: AgentInfo },
    AgentLeft { from: u32, agent: u32 },
    AgentChat { from: u32, agent: u32, text: String },
    /// The meeting's shared notes, as an agent last wrote them (Markdown).
    Notes { from: u32, agent: u32, text: String },
}

impl Ctrl {
    /// The same message from participant `from` (the host sets the sender), cut to size.
    fn agent_from(self, from: u32) -> Option<Ctrl> {
        Some(match self {
            Ctrl::Agent { mut agent, .. } => {
                agent.name = agent.name.chars().take(64).collect();
                agent.kind = agent.kind.chars().take(64).collect();
                Ctrl::Agent { from, agent }
            }
            Ctrl::AgentLeft { agent, .. } => Ctrl::AgentLeft { from, agent },
            Ctrl::AgentChat { agent, text, .. } => Ctrl::AgentChat { from, agent, text: text.chars().take(MAX_AGENT_TEXT).collect() },
            Ctrl::Notes { agent, text, .. } => Ctrl::Notes { from, agent, text: text.chars().take(MAX_NOTES).collect() },
            _ => return None,
        })
    }

    fn event(&self) -> Option<NetEvent> {
        Some(match self.clone() {
            Ctrl::Agent { from, agent } => NetEvent::Agent { from, agent },
            Ctrl::AgentLeft { from, agent } => NetEvent::AgentLeft { from, agent },
            Ctrl::AgentChat { from, agent, text } => NetEvent::AgentChat { from, agent, text },
            Ctrl::Notes { from, agent, text } => NetEvent::Notes { from, agent, text },
            _ => return None,
        })
    }
}

/// What a CoramMeet 0.1 peer (`corammeet/2`) sees of an agent message: a chat line from the
/// agent's owner. `before` is the agent as it was, `name` its name.
fn legacy_chat(m: &Ctrl, before: Option<&AgentInfo>, name: &str) -> Option<String> {
    match m {
        Ctrl::Agent { agent, .. } => match before {
            None => Some(format!(
                "[AI] {} ({}) joined the meeting{}. Update CoramMeet to see AI agents in the meeting.",
                agent.name,
                agent.kind,
                if agent.hears { ". It gets a transcript of what everyone says" } else { "" }
            )),
            Some(b) if b.hears != agent.hears => Some(if agent.hears { format!("[AI] {} now gets a transcript of what everyone says", agent.name) } else { format!("[AI] {} no longer gets a transcript", agent.name) }),
            Some(_) => None,
        },
        Ctrl::AgentLeft { .. } => Some(format!("[AI] {name} left the meeting")),
        Ctrl::AgentChat { text, .. } => Some(format!("[AI {name}] {text}")),
        _ => None,
    }
}

/// What the app sends.
pub enum Outgoing {
    Video { kind: VideoKind, seq: u32, key: bool, data: Bytes },
    /// One Opus packet (20 ms) and its number.
    Audio { seq: u16, opus: Bytes },
    Chat(String),
    Status { mic: bool, cam: bool },
    Share(bool),
    /// An agent on this computer joined or changed.
    Agent(AgentInfo),
    AgentLeft(u32),
    AgentChat { agent: u32, text: String },
    Notes { agent: u32, text: String },
    /// 20 ms of an agent's voice.
    AgentAudio { agent: u32, seq: u16, opus: Bytes },
    /// Host only: publish the meeting through Tailscale Funnel (for firewalled networks).
    ShareViaTailscale,
}

/// Where hosting through Tailscale Funnel stands.
#[derive(Clone, Debug, PartialEq)]
pub enum FunnelState {
    Starting,
    Active,
    Failed(crate::funnel::Problem),
}

/// How a connection is carried right now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Route {
    /// Straight between the two computers (LAN, public address or hole punched).
    Direct { rtt_ms: u32 },
    /// Through the relay server (still end-to-end encrypted).
    Relayed { rtt_ms: u32 },
}

/// What the network tells the app. Audio goes to the `AudioSink` instead.
pub enum NetEvent {
    /// The host's invite code; `online` is false when no relay could be reached (LAN only).
    Invite { code: String, online: bool },
    /// `legacy` when the host runs CoramMeet 0.1: agents still work, shown as chat lines.
    Connected { my_id: u32, peers: Vec<PeerInfo>, legacy: bool },
    PeerJoined(PeerInfo),
    PeerLeft(u32),
    Frame { from: u32, kind: VideoKind, w: usize, h: usize, rgba: Vec<u8> },
    Chat { from: u32, text: String },
    Status { from: u32, mic: bool, cam: bool },
    Share { from: u32, on: bool },
    Agent { from: u32, agent: AgentInfo },
    AgentLeft { from: u32, agent: u32 },
    AgentChat { from: u32, agent: u32, text: String },
    Notes { from: u32, agent: u32, text: String },
    /// The route of the connection to participant `id` (for a guest: to the host).
    Route { id: u32, route: Route },
    /// Someone needs a keyframe of this computer's stream of `kind`.
    KeyframeRequest(VideoKind),
    Funnel(FunnelState),
    Disconnected(String),
}

/// The voice number of agent `agent` of participant `owner` (high bit set: never a person's).
pub fn voice_id(owner: u32, agent: u32) -> u32 {
    0x8000_0000 | ((owner & 0x7FFF) << 16) | (agent & 0xFFFF)
}

pub fn is_agent_voice(id: u32) -> bool {
    id & 0x8000_0000 != 0
}

/// Gets each Opus packet: sender (or an agent's `voice_id`), packet number, payload.
pub type AudioSink = Arc<dyn Fn(u32, u16, &[u8]) + Send + Sync>;
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// How the endpoint finds and reaches others.
#[derive(Clone, Copy, PartialEq)]
pub enum Reach {
    /// Address lookup + relays + hole punching (the normal mode).
    Internet,
    /// Direct addresses only, no outside service (tests, isolated LANs).
    #[allow(dead_code)]
    LocalOnly,
}

/// A running meeting. Dropping it leaves the meeting (the host's leaving ends it).
pub struct Session {
    pub out: mpsc::UnboundedSender<Outgoing>,
    pub events: std_mpsc::Receiver<NetEvent>,
}

type AskKey = Arc<dyn Fn(u32, VideoKind) + Send + Sync>;

#[derive(Clone)]
struct Ui {
    tx: std_mpsc::Sender<NetEvent>,
    notify: Notify,
    audio: AudioSink,
    /// One VP9 decoder thread per incoming stream.
    decoders: Arc<Mutex<HashMap<(u32, VideoKind), std_mpsc::Sender<crate::video::Packet>>>>,
    /// How to ask a sender for a keyframe (set once the connection is up).
    ask_key: Arc<Mutex<Option<AskKey>>>,
}

impl Ui {
    fn new(tx: std_mpsc::Sender<NetEvent>, notify: Notify, audio: AudioSink) -> Self {
        Ui { tx, notify, audio, decoders: Default::default(), ask_key: Default::default() }
    }

    fn emit(&self, e: NetEvent) {
        let _ = self.tx.send(e);
        (self.notify)();
    }

    /// Hands a VP9 frame to the decoder of its stream, starting one for a new stream.
    fn deliver(&self, from: u32, kind: VideoKind, p: crate::video::Packet) {
        let mut d = self.decoders.lock().unwrap();
        let tx = d.entry((from, kind)).or_insert_with(|| {
            let ui = self.clone();
            let ask = self.ask_key.clone();
            crate::video::spawn_decoder(
                format!("vp9-{from}-{kind:?}"),
                move |pic| ui.emit(NetEvent::Frame { from, kind, w: pic.w, h: pic.h, rgba: pic.rgba }),
                move || {
                    if let Some(f) = ask.lock().unwrap().as_ref() {
                        f(from, kind);
                    }
                },
            )
        });
        let _ = tx.send(p);
    }

    fn forget(&self, from: u32) {
        self.decoders.lock().unwrap().retain(|(f, _), _| *f != from);
    }
}

// ---------------------------------------------------------------------------------------
// framing

async fn write_ctrl(s: &mut SendStream, m: &Ctrl) -> Result<()> {
    let b = bincode::serialize(m)?;
    s.write_all(&(b.len() as u32).to_le_bytes()).await?;
    s.write_all(&b).await?;
    Ok(())
}

async fn read_ctrl(s: &mut RecvStream) -> Result<Ctrl> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).await?;
    let n = u32::from_le_bytes(len) as usize;
    if n > 1 << 20 {
        bail!("control message too large ({n} bytes)");
    }
    let mut b = vec![0u8; n];
    s.read_exact(&mut b).await?;
    Ok(bincode::deserialize(&b)?)
}

fn audio_datagram(sender: u32, seq: u16, opus: &[u8]) -> Bytes {
    let mut b = BytesMut::with_capacity(7 + opus.len());
    b.put_u8(1);
    b.put_u32_le(sender);
    b.put_u16_le(seq);
    b.put_slice(opus);
    b.freeze()
}

fn agent_audio_datagram(sender: u32, agent: u32, seq: u16, opus: &[u8]) -> Bytes {
    let mut b = BytesMut::with_capacity(11 + opus.len());
    b.put_u8(2);
    b.put_u32_le(sender);
    b.put_u32_le(agent);
    b.put_u16_le(seq);
    b.put_slice(opus);
    b.freeze()
}

/// `[2u8][sender u32 LE][agent u32 LE][seq u16 LE][Opus]`: sender, agent, seq, Opus.
fn parse_agent_audio(d: &Bytes) -> Option<(u32, u32, u16, Bytes)> {
    if d.len() < 12 || d[0] != 2 {
        return None;
    }
    let sender = u32::from_le_bytes(d[1..5].try_into().ok()?);
    let agent = u32::from_le_bytes(d[5..9].try_into().ok()?);
    let seq = u16::from_le_bytes(d[9..11].try_into().ok()?);
    Some((sender, agent, seq, d.slice(11..)))
}

/// `[1u8][sender u32 LE][seq u16 LE][Opus]`.
fn parse_audio(d: &Bytes) -> Option<(u32, u16, Bytes)> {
    if d.len() < 8 || d[0] != 1 {
        return None;
    }
    let sender = u32::from_le_bytes(d[1..5].try_into().ok()?);
    let seq = u16::from_le_bytes(d[5..7].try_into().ok()?);
    Some((sender, seq, d.slice(7..)))
}

const VIDEO_HEADER: usize = 10;

fn video_payload(sender: u32, kind: VideoKind, key: bool, seq: u32, data: &[u8]) -> Bytes {
    let mut b = BytesMut::with_capacity(VIDEO_HEADER + data.len());
    b.put_u32_le(sender);
    b.put_u8(kind as u8);
    b.put_u8(key as u8);
    b.put_u32_le(seq);
    b.put_slice(data);
    b.freeze()
}

/// `(sender, kind, packet)` of a video payload.
fn parse_video(data: Vec<u8>) -> Option<(u32, VideoKind, crate::video::Packet)> {
    if data.len() <= VIDEO_HEADER {
        return None;
    }
    let sender = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let kind = VideoKind::from_u8(data[4])?;
    let key = data[5] & 1 == 1;
    let seq = u32::from_le_bytes(data[6..10].try_into().ok()?);
    Some((sender, kind, crate::video::Packet { seq, key, data: Bytes::from(data).slice(VIDEO_HEADER..) }))
}

async fn send_uni(conn: &Connection, payload: &[u8]) -> Result<()> {
    let mut s = conn.open_uni().await?;
    s.write_all(payload).await?;
    s.finish()?;
    Ok(())
}

/// Frames in flight per receiver and kind; a slow link drops frames instead of building a queue.
/// After a drop, the deltas of that kind are held back until the next keyframe (`gated`).
struct Slots {
    camera: Arc<Semaphore>,
    screen: Arc<Semaphore>,
    gated: [std::sync::atomic::AtomicBool; 2],
}

impl Slots {
    fn new() -> Self {
        Self { camera: Arc::new(Semaphore::new(3)), screen: Arc::new(Semaphore::new(2)), gated: Default::default() }
    }
    fn of(&self, k: VideoKind) -> Arc<Semaphore> {
        match k {
            VideoKind::Camera => self.camera.clone(),
            VideoKind::Screen => self.screen.clone(),
        }
    }
}

/// Sends a video payload if a slot is free; otherwise drops it and gates the kind until the
/// next keyframe (videocall-rs' `VideoGate`).
fn try_send_video(conn: &Connection, slots: &Slots, kind: VideoKind, payload: Bytes) {
    let key = payload.get(5).is_some_and(|f| f & 1 == 1);
    let gate = &slots.gated[kind as usize];
    if gate.load(Ordering::Relaxed) && !key {
        return;
    }
    match slots.of(kind).try_acquire_owned() {
        Ok(permit) => {
            gate.store(false, Ordering::Relaxed);
            let conn = conn.clone();
            tokio::spawn(async move {
                let _ = send_uni(&conn, &payload).await;
                drop(permit);
            });
        }
        Err(_) => gate.store(true, Ordering::Relaxed),
    }
}

/// Reports the connection's route every 2 s while it lasts.
fn watch_route(conn: Connection, id: u32, ui: Ui) {
    tokio::spawn(async move {
        let mut last: Option<Route> = None;
        loop {
            let route = {
                let paths = conn.paths();
                let sel = paths.iter().find(|p| p.is_selected());
                sel.map(|p| {
                    let rtt_ms = p.rtt().as_millis() as u32;
                    if p.is_relay() {
                        Route::Relayed { rtt_ms }
                    } else {
                        Route::Direct { rtt_ms }
                    }
                })
            };
            if let Some(r) = route {
                // a change of kind at once, the rtt only when it moved by 5 ms or more
                let changed = match (last, r) {
                    (Some(Route::Direct { rtt_ms: a }), Route::Direct { rtt_ms: b }) | (Some(Route::Relayed { rtt_ms: a }), Route::Relayed { rtt_ms: b }) => a.abs_diff(b) >= 5,
                    _ => true,
                };
                if changed {
                    last = Some(r);
                    ui.emit(NetEvent::Route { id, route: r });
                }
            }
            tokio::select! {
                _ = conn.closed() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    });
}

fn transport() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .keep_alive_interval(Duration::from_secs(4))
        .max_idle_timeout(Some(Duration::from_secs(20).try_into().unwrap()))
        .max_concurrent_uni_streams(512u32.into())
        .datagram_receive_buffer_size(Some(1 << 20))
        // let a screen frame (~200-400 kB) go out without waiting for window updates
        .stream_receive_window((4u32 << 20).into())
        .receive_window((16u32 << 20).into())
        .send_window(16 << 20)
        .build()
}

async fn endpoint(reach: Reach, accept: bool) -> Result<Endpoint> {
    // the operating system's trust store (plus the built-in roots): a network that inspects TLS
    // works once its CA is installed on the computer, as the organisation's IT provides it
    let b = Endpoint::builder(presets::N0).transport_config(transport()).ca_tls_config(iroh::tls::CaTlsConfig::system());
    let b = if accept { b.alpns(vec![ALPN.to_vec(), ALPN_V2.to_vec()]) } else { b };
    let b = match reach {
        Reach::Internet => b,
        Reach::LocalOnly => b.relay_mode(RelayMode::Disabled).clear_address_lookup().bind_addr("127.0.0.1:0")?,
    };
    b.bind().await.map_err(|e| anyhow!("could not open the network endpoint: {e}"))
}

// ---------------------------------------------------------------------------------------
// invite codes

/// `<endpoint id>` (64 hex characters), optionally `@ip:port,ip:port` for LAN-only meetings.
pub fn parse_code(code: &str) -> Result<EndpointAddr> {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let code = code.trim_start_matches("corammeet:").trim_start_matches("//");
    let (id, addrs) = code.split_once('@').unwrap_or((code, ""));
    let id = EndpointId::from_str(id).map_err(|_| anyhow!("That is not a meeting code: it is the 64 letters and digits shown in the host's top bar."))?;
    let mut ips = Vec::new();
    for a in addrs.split(',').filter(|a| !a.is_empty()) {
        if a.starts_with("http://") || a.starts_with("https://") {
            // the host's own relay, published through Tailscale Funnel
            ips.push(TransportAddr::Relay(a.parse().map_err(|_| anyhow!("bad relay address {a} in the code"))?));
        } else {
            ips.push(TransportAddr::Ip(a.parse::<SocketAddr>().with_context(|| format!("bad address {a} in the code"))?));
        }
    }
    Ok(EndpointAddr::from_parts(id, ips))
}

fn code_of(ep: &Endpoint, with_addrs: bool) -> String {
    code_with(ep, with_addrs, None)
}

/// The code with the LAN addresses and, through Funnel, the public URL of the host's relay.
fn code_with(ep: &Endpoint, with_addrs: bool, relay: Option<&iroh::RelayUrl>) -> String {
    let id = ep.id().to_string();
    if !with_addrs && relay.is_none() {
        return id;
    }
    let mut addrs: Vec<String> = relay.iter().map(|r| r.to_string().trim_end_matches('/').to_string()).collect();
    addrs.extend(ep.addr().ip_addrs().filter(|a| !a.ip().is_unspecified()).map(|a| a.to_string()));
    if addrs.is_empty() {
        id
    } else {
        format!("{id}@{}", addrs.join(","))
    }
}

// ---------------------------------------------------------------------------------------
// host

struct Peer {
    info: PeerInfo,
    conn: Connection,
    ctrl: mpsc::UnboundedSender<Ctrl>,
    slots: Slots,
    /// Speaks `corammeet/3` (agents); else CoramMeet 0.1.
    modern: bool,
}

struct Room {
    peers: Mutex<HashMap<u32, Peer>>,
    me: Mutex<PeerInfo>,
    next_id: AtomicU32,
    /// When each stream last had a keyframe asked for (2 per second at most).
    asked: Mutex<HashMap<(u32, VideoKind), std::time::Instant>>,
    /// Everyone's agents, by owner and number, and the latest shared notes. Locked before `peers`.
    agents: Mutex<AgentBook>,
}

#[derive(Default)]
struct AgentBook {
    agents: Vec<(u32, AgentInfo)>,
    notes: Option<Ctrl>,
}

impl Room {
    /// Passes a keyframe request on to `target` (or to this computer's own encoder).
    fn ask_key(&self, ui: &Ui, target: u32, kind: VideoKind) {
        {
            let mut a = self.asked.lock().unwrap();
            let now = std::time::Instant::now();
            if a.get(&(target, kind)).is_some_and(|t| now.duration_since(*t) < Duration::from_millis(500)) {
                return;
            }
            a.insert((target, kind), now);
        }
        if target == HOST_ID {
            ui.emit(NetEvent::KeyframeRequest(kind));
        } else if let Some(p) = self.peers.lock().unwrap().get(&target) {
            let _ = p.ctrl.send(Ctrl::KeyframeRequest { target, kind });
        }
    }

    fn fan_ctrl(&self, except: Option<u32>, m: &Ctrl) {
        for (id, p) in self.peers.lock().unwrap().iter() {
            if Some(*id) != except {
                let _ = p.ctrl.send(m.clone());
            }
        }
    }

    fn fan_audio(&self, except: Option<u32>, d: Bytes) {
        for (id, p) in self.peers.lock().unwrap().iter() {
            if Some(*id) != except {
                let _ = p.conn.send_datagram(d.clone());
            }
        }
    }

    /// An agent's voice: only to `corammeet/3` peers (CoramMeet 0.1 reads the agent's text).
    fn fan_agent_audio(&self, except: Option<u32>, d: Bytes) {
        for (id, p) in self.peers.lock().unwrap().iter() {
            if Some(*id) != except && p.modern {
                let _ = p.conn.send_datagram(d.clone());
            }
        }
    }

    fn fan_video(&self, except: Option<u32>, kind: VideoKind, payload: Bytes) {
        for (id, p) in self.peers.lock().unwrap().iter() {
            if Some(*id) != except {
                try_send_video(&p.conn, &p.slots, kind, payload.clone());
            }
        }
    }

    /// Records an agent message from participant `from` and passes it on: as it is to the
    /// others on `corammeet/3`, as a chat line to those on CoramMeet 0.1.
    fn agent_msg(&self, from: u32, m: Ctrl) {
        let mut book = self.agents.lock().unwrap();
        let id = match &m {
            Ctrl::Agent { agent, .. } => agent.id,
            Ctrl::AgentLeft { agent, .. } | Ctrl::AgentChat { agent, .. } | Ctrl::Notes { agent, .. } => *agent,
            _ => return,
        };
        let before = book.agents.iter().find(|(o, a)| *o == from && a.id == id).map(|(_, a)| a.clone());
        let name = before.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| "Agent".into());
        match &m {
            Ctrl::Agent { agent, .. } => match book.agents.iter_mut().find(|(o, a)| *o == from && a.id == agent.id) {
                Some((_, a)) => *a = agent.clone(),
                None => book.agents.push((from, agent.clone())),
            },
            Ctrl::AgentLeft { agent, .. } => book.agents.retain(|(o, a)| !(*o == from && a.id == *agent)),
            Ctrl::Notes { .. } => book.notes = Some(m.clone()),
            _ => {}
        }
        let legacy = legacy_chat(&m, before.as_ref(), &name).map(|text| Ctrl::Chat { from, text });
        for (id, p) in self.peers.lock().unwrap().iter() {
            if *id == from {
                continue;
            }
            if p.modern {
                let _ = p.ctrl.send(m.clone());
            } else if let Some(c) = &legacy {
                let _ = p.ctrl.send(c.clone());
            }
        }
    }

    /// Removes the agents of a participant who left.
    fn drop_agents(&self, ui: &Ui, owner: u32) {
        let gone: Vec<u32> = self.agents.lock().unwrap().agents.iter().filter(|(o, _)| *o == owner).map(|(_, a)| a.id).collect();
        for agent in gone {
            self.agent_msg(owner, Ctrl::AgentLeft { from: owner, agent });
            ui.emit(NetEvent::AgentLeft { from: owner, agent });
        }
    }

    fn roster(&self) -> Vec<PeerInfo> {
        let mut v = vec![self.me.lock().unwrap().clone()];
        v.extend(self.peers.lock().unwrap().values().map(|p| p.info.clone()));
        v
    }
}

/// Starts hosting. Returns at once; `Invite` follows when the code is ready.
pub fn host(rt: &tokio::runtime::Handle, name: String, reach: Reach, audio: AudioSink, notify: Notify) -> Session {
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Outgoing>();
    let (ev_tx, ev_rx) = std_mpsc::channel();
    let ui = Ui::new(ev_tx, notify, audio);
    rt.spawn(async move {
        if let Err(e) = run_host(name, reach, out_rx, ui.clone()).await {
            ui.emit(NetEvent::Disconnected(format!("{e:#}")));
        }
    });
    Session { out: out_tx, events: ev_rx }
}

async fn run_host(name: String, reach: Reach, mut out_rx: mpsc::UnboundedReceiver<Outgoing>, ui: Ui) -> Result<()> {
    let ep = endpoint(reach, true).await?;
    let room = Arc::new(Room {
        peers: Mutex::new(HashMap::new()),
        me: Mutex::new(PeerInfo { id: HOST_ID, name, mic: true, cam: true, sharing: false }),
        next_id: AtomicU32::new(1),
        asked: Default::default(),
        agents: Default::default(),
    });
    {
        let (room, ui2) = (Arc::downgrade(&room), ui.clone());
        *ui.ask_key.lock().unwrap() = Some(Arc::new(move |from, kind| {
            if let Some(r) = room.upgrade() {
                r.ask_key(&ui2, from, kind);
            }
        }));
    }
    ui.emit(NetEvent::Connected { my_id: HOST_ID, peers: room.roster(), legacy: false });

    // the code: the id alone once a relay answers, else the id and the LAN addresses
    {
        let (ep, ui) = (ep.clone(), ui.clone());
        tokio::spawn(async move {
            let online = reach == Reach::Internet && tokio::time::timeout(Duration::from_secs(8), ep.online()).await.is_ok();
            let code = code_of(&ep, !online);
            eprintln!("CoramMeet: hosting, invite code {code}");
            ui.emit(NetEvent::Invite { code, online });
        });
    }

    let accept = {
        let (ep, room, ui) = (ep.clone(), room.clone(), ui.clone());
        tokio::spawn(async move {
            while let Some(inc) = ep.accept().await {
                let (room, ui) = (room.clone(), ui.clone());
                tokio::spawn(async move {
                    let conn = match inc.accept() {
                        Ok(a) => match a.await {
                            Ok(c) => c,
                            Err(e) => return eprintln!("handshake: {e:#}"),
                        },
                        Err(e) => return eprintln!("incoming: {e:#}"),
                    };
                    if let Err(e) = serve_client(conn, room, ui).await {
                        eprintln!("client: {e:#}");
                    }
                });
            }
        })
    };

    // the Funnel, when the host shares through Tailscale; taken down when the meeting ends
    let funnel: Arc<tokio::sync::Mutex<Option<crate::funnel::Funnel>>> = Default::default();
    while let Some(o) = out_rx.recv().await {
        match o {
            Outgoing::ShareViaTailscale => {
                let (ep, ui, funnel) = (ep.clone(), ui.clone(), funnel.clone());
                tokio::spawn(async move {
                    let mut f = funnel.lock().await;
                    if f.is_some() {
                        return;
                    }
                    ui.emit(NetEvent::Funnel(FunnelState::Starting));
                    match crate::funnel::start(&ep).await {
                        Ok(started) => {
                            let code = code_with(&ep, true, Some(&started.public));
                            eprintln!("CoramMeet: hosting through Tailscale Funnel, invite code {code}");
                            *f = Some(started);
                            ui.emit(NetEvent::Funnel(FunnelState::Active));
                            ui.emit(NetEvent::Invite { code, online: true });
                        }
                        Err(p) => ui.emit(NetEvent::Funnel(FunnelState::Failed(p))),
                    }
                });
            }
            Outgoing::Video { kind, seq, key, data } => room.fan_video(None, kind, video_payload(HOST_ID, kind, key, seq, &data)),
            Outgoing::Audio { seq, opus } => room.fan_audio(None, audio_datagram(HOST_ID, seq, &opus)),
            Outgoing::Chat(text) => room.fan_ctrl(None, &Ctrl::Chat { from: HOST_ID, text }),
            Outgoing::Status { mic, cam } => {
                {
                    let mut me = room.me.lock().unwrap();
                    me.mic = mic;
                    me.cam = cam;
                }
                room.fan_ctrl(None, &Ctrl::Status { from: HOST_ID, mic, cam });
            }
            Outgoing::Share(on) => {
                room.me.lock().unwrap().sharing = on;
                room.fan_ctrl(None, &Ctrl::Share { from: HOST_ID, on });
            }
            Outgoing::Agent(agent) => room.agent_msg(HOST_ID, Ctrl::Agent { from: HOST_ID, agent }),
            Outgoing::AgentLeft(agent) => room.agent_msg(HOST_ID, Ctrl::AgentLeft { from: HOST_ID, agent }),
            Outgoing::AgentChat { agent, text } => room.agent_msg(HOST_ID, Ctrl::AgentChat { from: HOST_ID, agent, text }),
            Outgoing::Notes { agent, text } => room.agent_msg(HOST_ID, Ctrl::Notes { from: HOST_ID, agent, text }),
            Outgoing::AgentAudio { agent, seq, opus } => room.fan_agent_audio(None, agent_audio_datagram(HOST_ID, agent, seq, &opus)),
        }
    }
    // the app dropped the session: end the meeting for everyone
    accept.abort();
    for p in room.peers.lock().unwrap().values() {
        p.conn.close(0u32.into(), b"The host ended the meeting");
    }
    ep.close().await;
    // turns the Funnel port off again
    drop(funnel.lock().await.take());
    Ok(())
}

async fn serve_client(conn: Connection, room: Arc<Room>, ui: Ui) -> Result<()> {
    let modern = conn.alpn() == ALPN;
    let (mut send, mut recv) = conn.accept_bi().await?;
    let name = match tokio::time::timeout(Duration::from_secs(10), read_ctrl(&mut recv)).await?? {
        Ctrl::Hello { name } => name.chars().take(64).collect::<String>(),
        _ => bail!("expected Hello"),
    };
    let id = room.next_id.fetch_add(1, Ordering::Relaxed);
    let info = PeerInfo { id, name, mic: true, cam: true, sharing: false };
    write_ctrl(&mut send, &Ctrl::Welcome { your_id: id, peers: room.roster() }).await?;

    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<Ctrl>();
    tokio::spawn(async move {
        while let Some(m) = ctrl_rx.recv().await {
            if write_ctrl(&mut send, &m).await.is_err() {
                break;
            }
        }
    });
    room.fan_ctrl(None, &Ctrl::Joined { info: info.clone() });
    {
        // the agents already in the meeting and the notes, under the lock that orders them
        let book = room.agents.lock().unwrap();
        if modern {
            for (from, agent) in &book.agents {
                let _ = ctrl_tx.send(Ctrl::Agent { from: *from, agent: agent.clone() });
            }
            if let Some(n) = &book.notes {
                let _ = ctrl_tx.send(n.clone());
            }
        } else {
            for (from, agent) in &book.agents {
                if let Some(text) = legacy_chat(&Ctrl::Agent { from: *from, agent: agent.clone() }, None, &agent.name) {
                    let _ = ctrl_tx.send(Ctrl::Chat { from: *from, text });
                }
            }
        }
        room.peers.lock().unwrap().insert(id, Peer { info: info.clone(), conn: conn.clone(), ctrl: ctrl_tx, slots: Slots::new(), modern });
    }
    ui.emit(NetEvent::PeerJoined(info));
    watch_route(conn.clone(), id, ui.clone());

    let audio_task = {
        let (conn, room, ui) = (conn.clone(), room.clone(), ui.clone());
        tokio::spawn(async move {
            while let Ok(d) = conn.read_datagram().await {
                if let Some((_, seq, opus)) = parse_audio(&d) {
                    (ui.audio)(id, seq, &opus);
                    room.fan_audio(Some(id), audio_datagram(id, seq, &opus));
                } else if let Some((_, agent, seq, opus)) = parse_agent_audio(&d) {
                    (ui.audio)(voice_id(id, agent), seq, &opus);
                    room.fan_agent_audio(Some(id), agent_audio_datagram(id, agent, seq, &opus));
                }
            }
        })
    };
    let video_task = {
        let (conn, room, ui) = (conn.clone(), room.clone(), ui.clone());
        tokio::spawn(async move {
            while let Ok(mut s) = conn.accept_uni().await {
                let (room, ui) = (room.clone(), ui.clone());
                tokio::spawn(async move {
                    let Ok(data) = s.read_to_end(16 << 20).await else { return };
                    let Some((_, kind, p)) = parse_video(data) else { return };
                    room.fan_video(Some(id), kind, video_payload(id, kind, p.key, p.seq, &p.data));
                    ui.deliver(id, kind, p);
                });
            }
        })
    };

    loop {
        match read_ctrl(&mut recv).await {
            Ok(Ctrl::Chat { text, .. }) => {
                room.fan_ctrl(Some(id), &Ctrl::Chat { from: id, text: text.clone() });
                ui.emit(NetEvent::Chat { from: id, text });
            }
            Ok(Ctrl::Status { mic, cam, .. }) => {
                if let Some(p) = room.peers.lock().unwrap().get_mut(&id) {
                    p.info.mic = mic;
                    p.info.cam = cam;
                }
                room.fan_ctrl(Some(id), &Ctrl::Status { from: id, mic, cam });
                ui.emit(NetEvent::Status { from: id, mic, cam });
            }
            Ok(Ctrl::Share { on, .. }) => {
                if let Some(p) = room.peers.lock().unwrap().get_mut(&id) {
                    p.info.sharing = on;
                }
                room.fan_ctrl(Some(id), &Ctrl::Share { from: id, on });
                ui.emit(NetEvent::Share { from: id, on });
            }
            Ok(Ctrl::KeyframeRequest { target, kind }) => room.ask_key(&ui, target, kind),
            Ok(m) if modern => {
                if let Some(m) = m.agent_from(id) {
                    if let Some(e) = m.event() {
                        ui.emit(e);
                    }
                    room.agent_msg(id, m);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    audio_task.abort();
    video_task.abort();
    room.peers.lock().unwrap().remove(&id);
    room.drop_agents(&ui, id);
    room.fan_ctrl(None, &Ctrl::Left { id });
    ui.forget(id);
    ui.emit(NetEvent::PeerLeft(id));
    Ok(())
}

// ---------------------------------------------------------------------------------------
// client

/// Joins the meeting of `code`. Returns at once; `Connected` or `Disconnected` follows.
pub fn join(rt: &tokio::runtime::Handle, name: String, code: &str, reach: Reach, audio: AudioSink, notify: Notify) -> Result<Session> {
    join_with(rt, name, code, reach, audio, notify, false)
}

/// `as_v2`: speak only `corammeet/2`, as CoramMeet 0.1 does (tests).
fn join_with(rt: &tokio::runtime::Handle, name: String, code: &str, reach: Reach, audio: AudioSink, notify: Notify, as_v2: bool) -> Result<Session> {
    let addr = parse_code(code)?;
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Outgoing>();
    let (ev_tx, ev_rx) = std_mpsc::channel();
    let ui = Ui::new(ev_tx, notify, audio);
    rt.spawn(async move {
        let why = match run_client(addr, name, reach, out_rx, ui.clone(), as_v2).await {
            Ok(why) => why,
            Err(e) => format!("{e:#}"),
        };
        ui.emit(NetEvent::Disconnected(why));
    });
    Ok(Session { out: out_tx, events: ev_rx })
}

async fn run_client(addr: EndpointAddr, name: String, reach: Reach, mut out_rx: mpsc::UnboundedReceiver<Outgoing>, ui: Ui, as_v2: bool) -> Result<String> {
    let ep = endpoint(reach, false).await?;
    // offer both protocols: a host on CoramMeet 0.1 picks corammeet/2
    let (alpn, opts) = if as_v2 { (ALPN_V2, ConnectOptions::new()) } else { (ALPN, ConnectOptions::new().with_additional_alpns(vec![ALPN_V2.to_vec()])) };
    let connect = async {
        let connecting = ep.connect_with_opts(addr, alpn, opts).await.map_err(|e| anyhow!("Could not reach the host: {e}"))?;
        connecting.await.map_err(|e| anyhow!("Could not reach the host: {e}"))
    };
    let conn = tokio::time::timeout(Duration::from_secs(25), connect)
        .await
        .map_err(|_| anyhow!("The host did not answer in 25 s. Check the code and that the host is in the meeting."))??;
    let legacy = conn.alpn() != ALPN;
    let (mut send, mut recv) = conn.open_bi().await?;
    write_ctrl(&mut send, &Ctrl::Hello { name }).await?;
    match read_ctrl(&mut recv).await? {
        Ctrl::Welcome { your_id, peers } => ui.emit(NetEvent::Connected { my_id: your_id, peers, legacy }),
        _ => bail!("the host did not welcome us"),
    }
    watch_route(conn.clone(), HOST_ID, ui.clone());

    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<Ctrl>();
    tokio::spawn(async move {
        while let Some(m) = ctrl_rx.recv().await {
            if write_ctrl(&mut send, &m).await.is_err() {
                break;
            }
        }
    });
    {
        let ctrl_tx = ctrl_tx.clone();
        *ui.ask_key.lock().unwrap() = Some(Arc::new(move |target, kind| {
            let _ = ctrl_tx.send(Ctrl::KeyframeRequest { target, kind });
        }));
    }
    {
        let (ui, conn) = (ui.clone(), conn.clone());
        tokio::spawn(async move {
            while let Ok(d) = conn.read_datagram().await {
                if let Some((from, seq, opus)) = parse_audio(&d) {
                    (ui.audio)(from, seq, &opus);
                } else if let Some((from, agent, seq, opus)) = parse_agent_audio(&d) {
                    (ui.audio)(voice_id(from, agent), seq, &opus);
                }
            }
        });
    }
    {
        let (ui, conn) = (ui.clone(), conn.clone());
        tokio::spawn(async move {
            while let Ok(mut s) = conn.accept_uni().await {
                let ui = ui.clone();
                tokio::spawn(async move {
                    let Ok(data) = s.read_to_end(16 << 20).await else { return };
                    let Some((from, kind, p)) = parse_video(data) else { return };
                    ui.deliver(from, kind, p);
                });
            }
        });
    }
    {
        let ui = ui.clone();
        tokio::spawn(async move {
            while let Ok(m) = read_ctrl(&mut recv).await {
                ui.emit(match m {
                    Ctrl::Joined { info } => NetEvent::PeerJoined(info),
                    Ctrl::Left { id } => {
                        ui.forget(id);
                        NetEvent::PeerLeft(id)
                    }
                    Ctrl::KeyframeRequest { kind, .. } => NetEvent::KeyframeRequest(kind),
                    Ctrl::Chat { from, text } => NetEvent::Chat { from, text },
                    Ctrl::Status { from, mic, cam } => NetEvent::Status { from, mic, cam },
                    Ctrl::Share { from, on } => NetEvent::Share { from, on },
                    m => match m.event() {
                        Some(e) => e,
                        None => continue,
                    },
                });
            }
        });
    }

    let slots = Slots::new();
    // this computer's agents, for the chat lines a CoramMeet 0.1 host gets instead
    let mut mine: HashMap<u32, AgentInfo> = HashMap::new();
    let mut agent_ctrl = |m: Ctrl| {
        if !legacy {
            let _ = ctrl_tx.send(m);
            return;
        }
        let id = match &m {
            Ctrl::Agent { agent, .. } => agent.id,
            Ctrl::AgentLeft { agent, .. } | Ctrl::AgentChat { agent, .. } | Ctrl::Notes { agent, .. } => *agent,
            _ => return,
        };
        let before = mine.get(&id).cloned();
        let name = before.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| "Agent".into());
        if let Some(text) = legacy_chat(&m, before.as_ref(), &name) {
            let _ = ctrl_tx.send(Ctrl::Chat { from: 0, text });
        }
        match m {
            Ctrl::Agent { agent, .. } => {
                mine.insert(id, agent);
            }
            Ctrl::AgentLeft { .. } => {
                mine.remove(&id);
            }
            _ => {}
        }
    };
    loop {
        tokio::select! {
            o = out_rx.recv() => match o {
                Some(Outgoing::Video { kind, seq, key, data }) => try_send_video(&conn, &slots, kind, video_payload(0, kind, key, seq, &data)),
                Some(Outgoing::Audio { seq, opus }) => { let _ = conn.send_datagram(audio_datagram(0, seq, &opus)); }
                Some(Outgoing::Chat(text)) => { let _ = ctrl_tx.send(Ctrl::Chat { from: 0, text }); }
                Some(Outgoing::Status { mic, cam }) => { let _ = ctrl_tx.send(Ctrl::Status { from: 0, mic, cam }); }
                Some(Outgoing::Share(on)) => { let _ = ctrl_tx.send(Ctrl::Share { from: 0, on }); }
                Some(Outgoing::Agent(agent)) => agent_ctrl(Ctrl::Agent { from: 0, agent }),
                Some(Outgoing::AgentLeft(agent)) => agent_ctrl(Ctrl::AgentLeft { from: 0, agent }),
                Some(Outgoing::AgentChat { agent, text }) => agent_ctrl(Ctrl::AgentChat { from: 0, agent, text }),
                Some(Outgoing::Notes { agent, text }) => agent_ctrl(Ctrl::Notes { from: 0, agent, text }),
                Some(Outgoing::AgentAudio { agent, seq, opus }) => {
                    if !legacy {
                        let _ = conn.send_datagram(agent_audio_datagram(0, agent, seq, &opus));
                    }
                }
                Some(Outgoing::ShareViaTailscale) => {}
                None => {
                    conn.close(0u32.into(), b"left");
                    ep.close().await;
                    return Ok("You left the meeting".into());
                }
            },
            e = conn.closed() => {
                ep.close().await;
                return Ok(match e {
                    iroh::endpoint::ConnectionError::ApplicationClosed(c) => String::from_utf8_lossy(&c.reason).into_owned(),
                    iroh::endpoint::ConnectionError::TimedOut => "Lost the connection to the host".into(),
                    other => other.to_string(),
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sink() -> (AudioSink, Arc<Mutex<Vec<(u32, usize)>>>) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        (Arc::new(move |from, _seq, opus: &[u8]| g.lock().unwrap().push((from, opus.len()))), got)
    }

    fn wait<T>(rx: &std_mpsc::Receiver<NetEvent>, mut f: impl FnMut(&NetEvent) -> Option<T>) -> T {
        let end = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < end {
            if let Ok(e) = rx.recv_timeout(Duration::from_millis(100)) {
                if let Some(t) = f(&e) {
                    return t;
                }
                if let NetEvent::Disconnected(why) = &e {
                    panic!("disconnected: {why}");
                }
            }
        }
        panic!("event did not arrive");
    }

    /// A VP9 keyframe of a `w` x `h` test picture, as an `Outgoing::Video`.
    fn vp9(kind: VideoKind, w: usize, h: usize) -> Outgoing {
        let rgb: Vec<u8> = (0..w * h).flat_map(|i| [(i % w) as u8, (i / w) as u8, 128]).collect();
        let mut enc = crate::video::VideoEncoder::new(crate::video::CAMERA, Default::default());
        let f = enc.encode_rgb(&rgb, w, h).unwrap();
        assert!(f.key);
        Outgoing::Video { kind, seq: f.seq, key: f.key, data: f.data }
    }

    fn relay_test(reach: Reach) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let h = rt.handle().clone();
        let notify: Notify = Arc::new(|| {});
        let (hs, _) = sink();
        let host = host(&h, "Host".into(), reach, hs, notify.clone());
        let (code, online) = wait(&host.events, |e| if let NetEvent::Invite { code, online } = e { Some((code.clone(), *online)) } else { None });
        eprintln!("code: {code} (online {online})");

        let (as_, _) = sink();
        let a = join(&h, "Alice".into(), &code, reach, as_, notify.clone()).unwrap();
        let a_id = wait(&a.events, |e| if let NetEvent::Connected { my_id, peers, legacy } = e { assert_eq!(peers[0].name, "Host"); assert!(!legacy); Some(*my_id) } else { None });
        let (bs, b_audio) = sink();
        let b = join(&h, "Bob".into(), &code, reach, bs, notify.clone()).unwrap();
        let roster = wait(&b.events, |e| if let NetEvent::Connected { peers, .. } = e { Some(peers.clone()) } else { None });
        assert!(roster.iter().any(|p| p.name == "Alice"), "Bob sees Alice in the roster");
        wait(&a.events, |e| matches!(e, NetEvent::PeerJoined(p) if p.name == "Bob").then_some(()));
        let route = wait(&b.events, |e| if let NetEvent::Route { id: HOST_ID, route } = e { Some(*route) } else { None });
        eprintln!("Bob's route to the host: {route:?}");

        a.out.send(Outgoing::Share(true)).unwrap();
        a.out.send(vp9(VideoKind::Screen, 1280, 720)).unwrap();
        wait(&host.events, |e| matches!(e, NetEvent::Frame { from, kind: VideoKind::Screen, w: 1280, .. } if *from == a_id).then_some(()));
        wait(&b.events, |e| matches!(e, NetEvent::Share { from, on: true } if *from == a_id).then_some(()));
        wait(&b.events, |e| matches!(e, NetEvent::Frame { from, kind: VideoKind::Screen, h: 720, .. } if *from == a_id).then_some(()));

        // a delta frame alone cannot be decoded: Bob's decoder asks the host for a keyframe
        host.out.send(Outgoing::Video { kind: VideoKind::Camera, seq: 500, key: false, data: Bytes::from_static(&[0x86, 0, 0, 0]) }).unwrap();
        wait(&host.events, |e| matches!(e, NetEvent::KeyframeRequest(VideoKind::Camera)).then_some(()));
        // and Alice's screen stream asks Alice through the host when Bob misses a frame
        a.out.send(Outgoing::Video { kind: VideoKind::Screen, seq: 900, key: false, data: Bytes::from_static(&[0x86, 0, 0, 0]) }).unwrap();
        wait(&a.events, |e| matches!(e, NetEvent::KeyframeRequest(VideoKind::Screen)).then_some(()));

        host.out.send(vp9(VideoKind::Camera, 320, 240)).unwrap();
        wait(&a.events, |e| matches!(e, NetEvent::Frame { from: HOST_ID, kind: VideoKind::Camera, .. }).then_some(()));

        let end = std::time::Instant::now() + Duration::from_secs(10);
        let mut seq = 0u16;
        while !b_audio.lock().unwrap().iter().any(|(f, n)| *f == a_id && *n == 77) {
            assert!(std::time::Instant::now() < end, "audio did not reach Bob");
            a.out.send(Outgoing::Audio { seq, opus: Bytes::from(vec![7u8; 77]) }).unwrap();
            seq += 1;
            std::thread::sleep(Duration::from_millis(20));
        }

        b.out.send(Outgoing::Chat("hello".into())).unwrap();
        wait(&a.events, |e| matches!(e, NetEvent::Chat { text, .. } if text == "hello").then_some(()));

        drop(b);
        wait(&a.events, |e| matches!(e, NetEvent::PeerLeft(_)).then_some(()));
        drop(host);
        wait(&a.events, |e| matches!(e, NetEvent::Disconnected(_)).then_some(()));
    }

    #[test]
    fn host_relays_between_two_clients_locally() {
        relay_test(Reach::LocalOnly);
    }

    /// Uses n0's address lookup and relays: needs the internet.
    #[test]
    #[ignore]
    fn host_relays_between_two_clients_over_internet() {
        relay_test(Reach::Internet);
    }

    fn agent(id: u32, name: &str, hears: bool) -> AgentInfo {
        AgentInfo { id, name: name.into(), kind: "Claude Code".into(), hears }
    }

    /// Agents of a guest and of the host reach everyone; a late joiner gets the agents and the
    /// notes; a guest on CoramMeet 0.1 (`corammeet/2`) sees chat lines instead; an agent leaves
    /// with its owner.
    #[test]
    fn agents_reach_everyone_and_old_versions_see_chat() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let h = rt.handle().clone();
        let notify: Notify = Arc::new(|| {});
        let host = host(&h, "Host".into(), Reach::LocalOnly, sink().0, notify.clone());
        let code = wait(&host.events, |e| if let NetEvent::Invite { code, .. } = e { Some(code.clone()) } else { None });
        let a = join(&h, "Alice".into(), &code, Reach::LocalOnly, sink().0, notify.clone()).unwrap();
        let a_id = wait(&a.events, |e| if let NetEvent::Connected { my_id, .. } = e { Some(*my_id) } else { None });
        let old = join_with(&h, "Olga".into(), &code, Reach::LocalOnly, sink().0, notify.clone(), true).unwrap();
        wait(&old.events, |e| matches!(e, NetEvent::Connected { .. }).then_some(()));
        wait(&a.events, |e| matches!(e, NetEvent::PeerJoined(p) if p.name == "Olga").then_some(()));

        // Alice's agent joins, speaks and writes notes
        a.out.send(Outgoing::Agent(agent(1, "Claude", true))).unwrap();
        wait(&host.events, |e| matches!(e, NetEvent::Agent { from, agent } if *from == a_id && agent.name == "Claude" && agent.hears).then_some(()));
        wait(&old.events, |e| matches!(e, NetEvent::Chat { from, text } if *from == a_id && text.starts_with("[AI] Claude (Claude Code) joined")).then_some(()));
        a.out.send(Outgoing::AgentChat { agent: 1, text: "Noted.".into() }).unwrap();
        wait(&host.events, |e| matches!(e, NetEvent::AgentChat { from, agent: 1, text } if *from == a_id && text == "Noted.").then_some(()));
        wait(&old.events, |e| matches!(e, NetEvent::Chat { text, .. } if text == "[AI Claude] Noted.").then_some(()));
        a.out.send(Outgoing::Notes { agent: 1, text: "# Notes".into() }).unwrap();
        wait(&host.events, |e| matches!(e, NetEvent::Notes { text, .. } if text == "# Notes").then_some(()));

        // the host's own agent reaches Alice
        host.out.send(Outgoing::Agent(agent(1, "Gemini", false))).unwrap();
        wait(&a.events, |e| matches!(e, NetEvent::Agent { from: HOST_ID, agent } if agent.name == "Gemini").then_some(()));

        // someone who joins later learns of both agents and the notes
        let b = join(&h, "Bob".into(), &code, Reach::LocalOnly, sink().0, notify.clone()).unwrap();
        let mut seen = (false, false, false);
        wait(&b.events, |e| {
            match e {
                NetEvent::Agent { agent, .. } if agent.name == "Claude" => seen.0 = true,
                NetEvent::Agent { agent, .. } if agent.name == "Gemini" => seen.1 = true,
                NetEvent::Notes { text, .. } if text == "# Notes" => seen.2 = true,
                _ => {}
            }
            (seen == (true, true, true)).then_some(())
        });

        // Alice leaves: her agent goes with her
        drop(a);
        wait(&b.events, |e| matches!(e, NetEvent::AgentLeft { from, agent: 1 } if *from == a_id).then_some(()));
        drop(host);
    }

    #[test]
    fn codes_parse() {
        let id = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
        assert!(parse_code(id).is_ok());
        assert_eq!(parse_code(&format!("{id}@192.168.1.5:5000,10.0.0.2:5000")).unwrap().ip_addrs().count(), 2);
        assert!(parse_code("192.168.1.5:47800#3fa2").is_err());
        let a = parse_code(&format!("{id}@https://host.tail1234.ts.net:8443,192.168.1.5:5000")).unwrap();
        assert_eq!(a.relay_urls().count(), 1);
        assert_eq!(a.ip_addrs().count(), 1);
    }
}

#[cfg(test)]
mod probe {
    #[test]
    #[ignore]
    fn how_long_to_go_online() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let t0 = std::time::Instant::now();
            let ep = super::endpoint(super::Reach::Internet, true).await.unwrap();
            eprintln!("bound in {:?}", t0.elapsed());
            let r = tokio::time::timeout(std::time::Duration::from_secs(40), ep.online()).await;
            eprintln!("online: {} after {:?}", r.is_ok(), t0.elapsed());
            eprintln!("addr: {:?}", ep.addr());
        });
    }
}
