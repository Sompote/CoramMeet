//! The agent bridge: lets the AI agents on this computer (Claude Code, Codex CLI, Gemini CLI,
//! a local model behind a script, any program) join the meeting this app is in.
//!
//! It is an HTTP server on `127.0.0.1` only, off until the user turns it on, and every request
//! needs the bridge's token. It speaks two ways:
//! - **MCP** (Model Context Protocol, Streamable HTTP, JSON responses) at `POST /mcp`: agents
//!   that support MCP get tools to join, follow the transcript and chat, speak and keep the
//!   shared notes. `CoramMeet --mcp` is the same server over stdio, for agents that only start
//!   MCP servers as programs; it reads the port and token from the app's settings.
//! - **Plain JSON** at `/v1/...` for scripts (see `docs/agents.md` and `tools/agent_ollama.py`).
//!
//! An agent can read nothing until it has joined, and joining shows it to everyone in the
//! meeting. The app gives the bridge what happens in the meeting (`publish`) and carries out
//! what the agents ask for (`Cmd`).

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Read, Write};
use std::net::SocketAddr;
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::net::{AgentInfo, MAX_AGENT_TEXT, MAX_NOTES};

pub const DEFAULT_PORT: u16 = 47_860;
/// Events kept for agents to read.
const KEEP: usize = 5_000;
/// The longest a read waits for something to happen.
const MAX_WAIT: u64 = 120;
/// An agent that asks nothing for this long is taken out of the meeting.
const IDLE: Duration = Duration::from_secs(15 * 60);
const MCP_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// What an agent asks the app to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Joined(AgentInfo),
    Left(u32),
    /// `aloud`: also speak it in the meeting, in the agent's voice.
    Say { agent: u32, text: String, aloud: bool },
    Notes { agent: u32, text: String },
}

/// Something that happened in the meeting, as agents read it.
#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub seq: u64,
    /// Local time, `HH:MM:SS`.
    pub at: String,
    /// `speech` (transcript), `chat`, `agent` (an agent's chat message), `joined`, `left`,
    /// `notes` (the shared notes changed) or `meeting` (about the meeting itself).
    pub kind: &'static str,
    pub who: String,
    pub text: String,
    /// The local agent that wrote it, if one did.
    #[serde(skip)]
    pub by_agent: Option<u32>,
}

/// The meeting as the app sees it.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Meeting {
    pub you_run_on: String,
    pub host: bool,
    pub people: Vec<String>,
    /// Every agent in the meeting: `name (kind), via owner`.
    pub agents: Vec<String>,
    /// Whether agents on this computer get a transcript of what people say.
    pub transcript_on: bool,
    pub notes: String,
}

struct Agent {
    info: AgentInfo,
    cursor: u64,
    seen: Instant,
    waiting: u32,
    last_say: Option<Instant>,
}

struct Inner {
    events: VecDeque<Event>,
    next_seq: u64,
    meeting: Meeting,
    agents: HashMap<u32, Agent>,
    next_agent: u32,
    /// MCP sessions and the agent each joined as.
    sessions: HashMap<String, Option<u32>>,
}

pub struct State {
    inner: Mutex<Inner>,
    changed: tokio::sync::Notify,
    cmds: std_mpsc::Sender<Cmd>,
    notify: Arc<dyn Fn() + Send + Sync>,
    token: String,
}

/// A running bridge; dropping it stops it.
pub struct Bridge {
    pub state: Arc<State>,
    pub addr: SocketAddr,
    pub cmds: std_mpsc::Receiver<Cmd>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Bridge {
    /// Listens on `127.0.0.1:port` (0: any free port). `notify` wakes the app for a `Cmd`.
    pub fn start(rt: &tokio::runtime::Handle, port: u16, token: String, notify: Arc<dyn Fn() + Send + Sync>) -> Result<Bridge> {
        let listener = rt.block_on(TcpListener::bind(("127.0.0.1", port))).map_err(|e| anyhow!("could not open 127.0.0.1:{port} for agents ({e}). Another app may use that port."))?;
        let addr = listener.local_addr()?;
        let (tx, rx) = std_mpsc::channel();
        let state = Arc::new(State {
            inner: Mutex::new(Inner { events: VecDeque::new(), next_seq: 1, meeting: Meeting::default(), agents: HashMap::new(), next_agent: 1, sessions: HashMap::new() }),
            changed: tokio::sync::Notify::new(),
            cmds: tx,
            notify,
            token,
        });
        let st = state.clone();
        let task = rt.spawn(async move {
            let sweeper = {
                let st = st.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        st.sweep();
                    }
                })
            };
            while let Ok((sock, peer)) = listener.accept().await {
                if !peer.ip().is_loopback() {
                    continue;
                }
                let st = st.clone();
                tokio::spawn(async move {
                    let _ = serve(sock, st).await;
                });
            }
            sweeper.abort();
        });
        Ok(Bridge { state, addr, cmds: rx, task })
    }
}

impl State {
    /// Records something that happened in the meeting.
    pub fn publish(&self, kind: &'static str, who: &str, text: &str, by_agent: Option<u32>) {
        let mut g = self.inner.lock().unwrap();
        let seq = g.next_seq;
        g.next_seq += 1;
        g.events.push_back(Event { seq, at: clock(), kind, who: who.to_string(), text: text.to_string(), by_agent });
        while g.events.len() > KEEP {
            g.events.pop_front();
        }
        drop(g);
        self.changed.notify_waiters();
    }

    pub fn set_meeting(&self, m: Meeting) {
        self.inner.lock().unwrap().meeting = m;
    }

    /// Sets whether the agents get the transcript (their `hears`), returning them.
    pub fn set_hears(&self, hears: bool) -> Vec<AgentInfo> {
        let mut g = self.inner.lock().unwrap();
        g.meeting.transcript_on = hears;
        for a in g.agents.values_mut() {
            a.info.hears = hears;
        }
        let mut v: Vec<AgentInfo> = g.agents.values().map(|a| a.info.clone()).collect();
        v.sort_by_key(|a| a.id);
        v
    }

    /// Takes an agent out (the user removed it).
    pub fn remove(&self, agent: u32) {
        let had = self.inner.lock().unwrap().agents.remove(&agent).is_some();
        if had {
            self.cmd(Cmd::Left(agent));
            self.changed.notify_waiters();
        }
    }

    fn cmd(&self, c: Cmd) {
        let _ = self.cmds.send(c);
        (self.notify)();
    }

    fn sweep(&self) {
        let gone: Vec<u32> = self.inner.lock().unwrap().agents.iter().filter(|(_, a)| a.waiting == 0 && a.seen.elapsed() > IDLE).map(|(id, _)| *id).collect();
        for id in gone {
            self.remove(id);
        }
    }

    fn touch(&self, agent: u32) -> Result<AgentInfo> {
        let mut g = self.inner.lock().unwrap();
        let a = g.agents.get_mut(&agent).ok_or_else(|| anyhow!("Agent {agent} is not in the meeting: join it first (join_meeting, or POST /v1/join)."))?;
        a.seen = Instant::now();
        Ok(a.info.clone())
    }

    // -----------------------------------------------------------------------------------
    // what agents can do

    pub fn join(&self, name: &str, kind: &str) -> Result<AgentInfo> {
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(48).collect();
        if name.is_empty() {
            bail!("Give the agent a name, such as \"Claude\": people see it in the meeting.");
        }
        let kind: String = kind.trim().chars().filter(|c| !c.is_control()).take(48).collect();
        let mut g = self.inner.lock().unwrap();
        let id = g.next_agent;
        g.next_agent += 1;
        let info = AgentInfo { id, name, kind: if kind.is_empty() { "AI agent".into() } else { kind }, hears: g.meeting.transcript_on };
        let cursor = g.next_seq.saturating_sub(1);
        g.agents.insert(id, Agent { info: info.clone(), cursor, seen: Instant::now(), waiting: 0, last_say: None });
        drop(g);
        self.cmd(Cmd::Joined(info.clone()));
        Ok(info)
    }

    pub fn leave(&self, agent: u32) -> Result<()> {
        self.touch(agent)?;
        self.remove(agent);
        Ok(())
    }

    pub fn meeting(&self, agent: u32) -> Result<Value> {
        let me = self.touch(agent)?;
        let g = self.inner.lock().unwrap();
        let mut v = serde_json::to_value(&g.meeting)?;
        v["you"] = json!({ "agent": me.id, "name": me.name, "gets_transcript": me.hears });
        v["latest_seq"] = json!(g.next_seq - 1);
        Ok(v)
    }

    /// Events after `after` (default: what this agent has not read yet), waiting up to `wait`
    /// seconds for one. Returns them and the number to read on from.
    pub async fn read(&self, agent: u32, after: Option<u64>, wait: u64, limit: usize) -> Result<(Vec<Value>, u64)> {
        let me = self.touch(agent)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(wait.min(MAX_WAIT));
        if let Some(a) = self.inner.lock().unwrap().agents.get_mut(&agent) {
            a.waiting += 1;
        }
        let res = loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut g = self.inner.lock().unwrap();
                let Some(a) = g.agents.get(&agent) else { break Err(anyhow!("You were taken out of the meeting.")) };
                let from = after.unwrap_or(a.cursor);
                let got: Vec<Value> = g.events.iter().filter(|e| e.seq > from).take(limit.clamp(1, 500)).map(|e| event_json(e, &me)).collect();
                if !got.is_empty() || tokio::time::Instant::now() >= deadline {
                    let next = got.last().and_then(|e| e["seq"].as_u64()).unwrap_or(from);
                    if let Some(a) = g.agents.get_mut(&agent) {
                        a.cursor = a.cursor.max(next);
                        a.seen = Instant::now();
                    }
                    break Ok((got, next));
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                continue; // one last look, then return
            }
        };
        if let Some(a) = self.inner.lock().unwrap().agents.get_mut(&agent) {
            a.waiting = a.waiting.saturating_sub(1);
            a.seen = Instant::now();
        }
        res
    }

    /// What was said and written in the last `minutes` (0: everything kept), one line each.
    pub fn transcript(&self, agent: u32, minutes: u64) -> Result<String> {
        self.touch(agent)?;
        let g = self.inner.lock().unwrap();
        let since = if minutes == 0 { None } else { Some(SystemTime::now() - Duration::from_secs(minutes * 60)) };
        let mut out = String::new();
        for e in g.events.iter().filter(|e| matches!(e.kind, "speech" | "chat" | "agent" | "joined" | "left")) {
            if let Some(since) = since {
                if !after_clock(&e.at, since) {
                    continue;
                }
            }
            let how = match e.kind {
                "chat" => " (chat)",
                "agent" => " (AI, chat)",
                _ => "",
            };
            if matches!(e.kind, "joined" | "left") {
                out.push_str(&format!("[{}] {} {}\n", e.at, e.who, e.kind));
            } else {
                out.push_str(&format!("[{}] {}{}: {}\n", e.at, e.who, how, e.text));
            }
        }
        if out.is_empty() {
            out = "Nothing has been said or written yet.".into();
        }
        Ok(out)
    }

    pub fn say(&self, agent: u32, text: &str, aloud: bool) -> Result<()> {
        let me = self.touch(agent)?;
        let text = text.trim();
        if text.is_empty() {
            bail!("Nothing to say.");
        }
        if text.chars().count() > MAX_AGENT_TEXT {
            bail!("That is {} characters; a chat message can have {MAX_AGENT_TEXT}. Keep it short, or put long text in the notes.", text.chars().count());
        }
        {
            let mut g = self.inner.lock().unwrap();
            let a = g.agents.get_mut(&agent).unwrap();
            if a.last_say.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                bail!("Wait 2 seconds between messages.");
            }
            a.last_say = Some(Instant::now());
        }
        self.publish("agent", &me.name, text, Some(agent));
        self.cmd(Cmd::Say { agent, text: text.to_string(), aloud });
        Ok(())
    }

    pub fn notes(&self, agent: u32, text: &str) -> Result<()> {
        let me = self.touch(agent)?;
        if text.chars().count() > MAX_NOTES {
            bail!("The notes can have {MAX_NOTES} characters.");
        }
        self.inner.lock().unwrap().meeting.notes = text.to_string();
        self.publish("notes", &me.name, "updated the shared notes", Some(agent));
        self.cmd(Cmd::Notes { agent, text: text.to_string() });
        Ok(())
    }
}

fn event_json(e: &Event, me: &AgentInfo) -> Value {
    let mut v = serde_json::to_value(e).unwrap_or_default();
    if e.by_agent == Some(me.id) {
        v["by_you"] = json!(true);
    } else if matches!(e.kind, "chat" | "speech" | "agent") && mentions(&e.text, &me.name) {
        v["mentions_you"] = json!(true);
    }
    v
}

/// Whether `text` calls on the agent: `@name`, its name at the start, or "hey name".
pub fn mentions(text: &str, name: &str) -> bool {
    let t = text.to_lowercase();
    let n = name.to_lowercase();
    let first = n.split_whitespace().next().unwrap_or(&n).to_string();
    [n.as_str(), first.as_str()].iter().filter(|w| !w.is_empty()).any(|w| {
        t.contains(&format!("@{w}")) || t.starts_with(w) && !t[w.len()..].starts_with(|c: char| c.is_alphanumeric()) || t.contains(&format!("hey {w}")) || t.contains(&format!("{w},"))
    })
}

fn clock() -> String {
    crate::app::clock_secs()
}

/// Whether an event at `HH:MM:SS` today is after `since`.
fn after_clock(at: &str, since: SystemTime) -> bool {
    let secs = |s: &str| -> Option<i64> {
        let mut p = s.split(':').map(|x| x.parse::<i64>().ok());
        Some(p.next()?? * 3600 + p.next()?? * 60 + p.next()??)
    };
    let (Some(e), Some(s)) = (secs(at), secs(&crate::app::clock_secs_of(since))) else { return true };
    // within the last 12 hours on a 24-hour clock
    (e - s).rem_euclid(86_400) < 43_200
}

// ---------------------------------------------------------------------------------------
// HTTP

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn json(status: u16, v: &Value) -> Response {
        Response { status, headers: vec![("Content-Type".into(), "application/json".into())], body: serde_json::to_vec(v).unwrap_or_default() }
    }
    fn error(status: u16, msg: &str) -> Response {
        Response::json(status, &json!({ "error": msg }))
    }
    fn empty(status: u16) -> Response {
        Response { status, headers: Vec::new(), body: Vec::new() }
    }
}

async fn read_request(sock: &mut TcpStream, buf: &mut Vec<u8>) -> Result<Option<Request>> {
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 32 * 1024 {
            bail!("header too large");
        }
        let mut chunk = [0u8; 8192];
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut headers = HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    if headers.get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        bail!("chunked bodies are not supported");
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > 2 * MAX_NOTES + 64 * 1024 {
        bail!("body too large");
    }
    buf.drain(..head_end + 4);
    while buf.len() < len {
        let mut chunk = [0u8; 8192];
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            bail!("connection closed in the body");
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body: Vec<u8> = buf.drain(..len).collect();
    let (path, q) = target.split_once('?').unwrap_or((&target, ""));
    let query = q.split('&').filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))).collect();
    Ok(Some(Request { method, path: path.to_string(), query, headers, body }))
}

async fn serve(mut sock: TcpStream, st: Arc<State>) -> Result<()> {
    let mut buf = Vec::new();
    loop {
        let req = match read_request(&mut sock, &mut buf).await {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(()),
            Err(e) => {
                write_response(&mut sock, Response::error(400, &e.to_string()), false).await?;
                return Ok(());
            }
        };
        let close = req.headers.get("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let resp = handle(&st, req).await;
        write_response(&mut sock, resp, close).await?;
        if close {
            return Ok(());
        }
    }
}

async fn write_response(sock: &mut TcpStream, r: Response, close: bool) -> Result<()> {
    let reason = match r.status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let mut head = format!("HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n", r.status, r.body.len());
    for (k, v) in &r.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if close {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(&r.body).await?;
    Ok(())
}

/// Equal strings, in time that does not depend on where they differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn handle(st: &Arc<State>, req: Request) -> Response {
    // only programs on this computer, never a web page: a browser sends Origin, and a page
    // that renamed itself to 127.0.0.1 (DNS rebinding) shows a foreign Host
    if req.headers.contains_key("origin") {
        return Response::error(403, "Requests from web pages are refused.");
    }
    let host_ok = req.headers.get("host").is_some_and(|h| {
        let h = h.to_ascii_lowercase();
        let name = h.rsplit_once(':').map(|(n, _)| n).unwrap_or(&h);
        matches!(name, "127.0.0.1" | "localhost" | "[::1]")
    });
    if !host_ok {
        return Response::error(403, "Wrong Host header.");
    }
    let token_ok = req.headers.get("authorization").and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer "))).is_some_and(|t| same(t.trim(), &st.token));
    if !token_ok {
        return Response::error(401, "Missing or wrong token. CoramMeet shows the setup for agents under Agents in the meeting.");
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/mcp") => mcp_post(st, &req).await,
        ("DELETE", "/mcp") => {
            let sid = req.headers.get("mcp-session-id").cloned().unwrap_or_default();
            let agent = st.inner.lock().unwrap().sessions.remove(&sid).flatten();
            if let Some(a) = agent {
                st.remove(a);
            }
            Response::empty(200)
        }
        ("GET", "/mcp") => {
            let mut r = Response::empty(405);
            r.headers.push(("Allow".into(), "POST, DELETE".into()));
            r
        }
        (_, p) if p.starts_with("/v1/") => match rest(st, &req).await {
            Ok(v) => Response::json(200, &v),
            Err(e) => Response::error(400, &format!("{e:#}")),
        },
        _ => Response::error(404, "Not found. Use POST /mcp (MCP) or the /v1/ API."),
    }
}

// ---------------------------------------------------------------------------------------
// plain JSON API

async fn rest(st: &Arc<State>, req: &Request) -> Result<Value> {
    let body: Value = if req.body.is_empty() { json!({}) } else { serde_json::from_slice(&req.body).map_err(|e| anyhow!("the body is not JSON: {e}"))? };
    let num = |k: &str| -> Option<u64> { body.get(k).and_then(Value::as_u64).or_else(|| req.query.get(k).and_then(|v| v.parse().ok())) };
    let agent = || num("agent").map(|a| a as u32).ok_or_else(|| anyhow!("Give the agent's number as \"agent\" (from /v1/join)."));
    let text = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    Ok(match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/join") => {
            let a = st.join(&text("name"), &text("kind"))?;
            json!({ "agent": a.id, "name": a.name, "gets_transcript": a.hears, "instructions": INSTRUCTIONS })
        }
        ("GET", "/v1/meeting") => st.meeting(agent()?)?,
        ("GET", "/v1/events") => {
            let (events, next) = st.read(agent()?, num("after"), num("wait").unwrap_or(0), num("limit").unwrap_or(200) as usize).await?;
            json!({ "events": events, "next": next })
        }
        ("GET", "/v1/transcript") => json!({ "transcript": st.transcript(agent()?, num("minutes").unwrap_or(0))? }),
        ("POST", "/v1/say") => {
            st.say(agent()?, &text("text"), body.get("aloud").and_then(Value::as_bool).unwrap_or(false))?;
            json!({ "ok": true })
        }
        ("POST", "/v1/notes") => {
            st.notes(agent()?, &text("text"))?;
            json!({ "ok": true })
        }
        ("POST", "/v1/leave") => {
            st.leave(agent()?)?;
            json!({ "ok": true })
        }
        _ => bail!("No such call: {} {}", req.method, req.path),
    })
}

// ---------------------------------------------------------------------------------------
// MCP

pub const INSTRUCTIONS: &str = "You are taking part in a live video meeting in CoramMeet, as an AI agent that everyone in the meeting can see. \
Call join_meeting first, with the name people should call you. Then follow the meeting by calling read_events again and again (it waits for something to happen): \
'speech' events are a transcript of what people say (when the transcript is on), 'chat' events are the chat, 'agent' events are other AI agents. \
Speak with say: answer when someone mentions you (mentions_you), with aloud: true when they asked out loud (a speech event), and otherwise only when you have something clearly useful, such as a fact someone is missing or a decision that needs recording. Keep messages short, as in a chat. \
If you are the note taker, keep the shared notes current with update_notes (Markdown: summary, decisions, action items with owners, open questions), every few minutes while people talk, and use get_transcript to catch up. \
Never claim to have done something outside the meeting unless you did it with your own tools. Call leave_meeting when you are done.";

fn tools() -> Value {
    json!([
        { "name": "join_meeting", "description": "Join the CoramMeet meeting that is open on this computer. Everyone in the meeting sees you join under this name. Call this before anything else.",
          "inputSchema": { "type": "object", "properties": {
              "name": { "type": "string", "description": "The name people see and call you by, such as \"Claude\"." },
              "kind": { "type": "string", "description": "What you are, such as \"Claude Code\" or \"Codex CLI\"." } }, "required": ["name"] } },
        { "name": "read_events", "description": "What happened in the meeting since you last read: speech (transcript), chat, AI agents' messages, people joining or leaving, notes changes. Waits up to wait_seconds for something new. Events that call on you have mentions_you: true.",
          "inputSchema": { "type": "object", "properties": {
              "wait_seconds": { "type": "integer", "description": "How long to wait for something new, 0 to 120. Default 60." },
              "after": { "type": "integer", "description": "Read events after this seq instead of after the last one you read." },
              "limit": { "type": "integer", "description": "Most events to return. Default 200." } } } },
        { "name": "get_meeting", "description": "Who is in the meeting (people and AI agents), whether you get a transcript, and the current shared notes.",
          "inputSchema": { "type": "object", "properties": {} } },
        { "name": "get_transcript", "description": "The meeting so far as text, one line per thing said or written, for summaries and notes.",
          "inputSchema": { "type": "object", "properties": {
              "minutes": { "type": "integer", "description": "Only the last this many minutes. Default: everything kept." } } } },
        { "name": "say", "description": "Post a message in the meeting chat, under your name. Everyone sees it. With aloud: true it is also spoken in the meeting in your voice: use that when someone asked you out loud (a speech event).",
          "inputSchema": { "type": "object", "properties": { "text": { "type": "string" }, "aloud": { "type": "boolean", "description": "Also speak it in the meeting. Keep spoken answers to one to three sentences." } }, "required": ["text"] } },
        { "name": "update_notes", "description": "Replace the meeting's shared notes (Markdown). Everyone sees them under Agents in CoramMeet.",
          "inputSchema": { "type": "object", "properties": { "markdown": { "type": "string" } }, "required": ["markdown"] } },
        { "name": "leave_meeting", "description": "Leave the meeting.",
          "inputSchema": { "type": "object", "properties": {} } }
    ])
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: &Value, code: i64, msg: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } })
}

fn new_session_id() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::fill(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A new random token for the bridge.
pub fn new_token() -> String {
    let mut b = [0u8; 24];
    getrandom::fill(&mut b).expect("random numbers");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

async fn mcp_post(st: &Arc<State>, req: &Request) -> Response {
    let Ok(msg) = serde_json::from_slice::<Value>(&req.body) else {
        return Response::json(400, &rpc_error(&Value::Null, -32700, "Parse error"));
    };
    let mut sid = req.headers.get("mcp-session-id").cloned();
    if let Some(s) = &sid {
        if !st.inner.lock().unwrap().sessions.contains_key(s) {
            // the meeting (and the session with it) ended: the client starts a new session
            return Response::json(404, &rpc_error(&Value::Null, -32001, "Session not found. Initialize again."));
        }
    }
    let batch = msg.is_array();
    let msgs = if let Value::Array(a) = msg { a } else { vec![msg] };
    let mut out = Vec::new();
    let mut new_sid = None;
    for m in msgs {
        let id = m.get("id").cloned();
        let method = m.get("method").and_then(Value::as_str).unwrap_or_default();
        if method == "initialize" {
            let s = new_session_id();
            st.inner.lock().unwrap().sessions.insert(s.clone(), None);
            sid = Some(s.clone());
            new_sid = Some(s);
        }
        let Some(id) = id else { continue }; // a notification or a response: nothing to answer
        let key = sid.clone().unwrap_or_default();
        st.inner.lock().unwrap().sessions.entry(key.clone()).or_insert(None);
        out.push(mcp_call(st, &key, &id, method, m.get("params").cloned().unwrap_or(json!({}))).await);
    }
    let mut r = if out.is_empty() {
        Response::empty(202)
    } else if batch {
        Response::json(200, &Value::Array(out))
    } else {
        Response::json(200, &out.remove(0))
    };
    if let Some(s) = new_sid {
        r.headers.push(("Mcp-Session-Id".into(), s));
    }
    r
}

async fn mcp_call(st: &Arc<State>, session: &str, id: &Value, method: &str, params: Value) -> Value {
    match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or(MCP_VERSIONS[1]);
            let version = if MCP_VERSIONS.contains(&asked) { asked } else { MCP_VERSIONS[1] };
            rpc_result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "corammeet", "title": "CoramMeet meeting", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({ "tools": tools() })),
        "resources/list" => rpc_result(id, json!({ "resources": [] })),
        "prompts/list" => rpc_result(id, json!({ "prompts": [] })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default().to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match tool(st, session, &name, &args).await {
                Ok(text) => rpc_result(id, json!({ "content": [{ "type": "text", "text": text }], "isError": false })),
                Err(e) => rpc_result(id, json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })),
            }
        }
        _ => rpc_error(id, -32601, &format!("Method not found: {method}")),
    }
}

async fn tool(st: &Arc<State>, session: &str, name: &str, args: &Value) -> Result<String> {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let n = |k: &str| args.get(k).and_then(Value::as_u64);
    let me = st.inner.lock().unwrap().sessions.get(session).copied().flatten();
    if name == "join_meeting" {
        if let Some(a) = me {
            if st.touch(a).is_ok() {
                return Ok(format!("You are already in the meeting as agent {a}. Call read_events to follow it."));
            }
        }
        let a = st.join(&s("name"), &s("kind"))?;
        st.inner.lock().unwrap().sessions.insert(session.to_string(), Some(a.id));
        let m = st.meeting(a.id)?;
        return Ok(format!(
            "You joined the meeting as {}. Everyone sees you in it.{}\n\nMeeting: {}\n\nNow call read_events to follow the meeting.",
            a.name,
            if a.hears { " You get a transcript of what people say." } else { " The transcript is off, so you only see the chat (the person running you can turn the transcript on)." },
            serde_json::to_string(&m)?
        ));
    }
    let Some(agent) = me else { bail!("Join the meeting first with join_meeting.") };
    match name {
        "read_events" => {
            let (events, next) = st.read(agent, n("after"), n("wait_seconds").unwrap_or(60), n("limit").unwrap_or(200) as usize).await?;
            Ok(if events.is_empty() { format!("Nothing new (seq {next}). Call read_events again to keep following the meeting.") } else { serde_json::to_string(&json!({ "events": events, "next": next }))? })
        }
        "get_meeting" => Ok(serde_json::to_string(&st.meeting(agent)?)?),
        "get_transcript" => st.transcript(agent, n("minutes").unwrap_or(0)),
        "say" => {
            st.say(agent, &s("text"), args.get("aloud").and_then(Value::as_bool).unwrap_or(false))?;
            Ok("Posted.".into())
        }
        "update_notes" => {
            let md = if args.get("markdown").is_some() { s("markdown") } else { s("text") };
            st.notes(agent, &md)?;
            Ok("The shared notes are updated.".into())
        }
        "leave_meeting" => {
            st.leave(agent)?;
            st.inner.lock().unwrap().sessions.insert(session.to_string(), None);
            Ok("You left the meeting.".into())
        }
        _ => bail!("No tool named {name}."),
    }
}

// ---------------------------------------------------------------------------------------
// `CoramMeet --mcp`: the bridge over stdio, for agents that start MCP servers as programs

/// Passes MCP messages between stdin/stdout and the running app's bridge. Returns the exit code.
pub fn stdio_proxy() -> i32 {
    let (port, token) = match crate::app::bridge_settings() {
        Some(pt) => pt,
        None => {
            eprintln!("CoramMeet: no agent bridge set up. Open CoramMeet, join a meeting and turn on agents under Agents.");
            (DEFAULT_PORT, String::new())
        }
    };
    let session: Arc<Mutex<Option<String>>> = Default::default();
    let init: Arc<Mutex<Option<String>>> = Default::default();
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let stdin = std::io::stdin();
    let mut threads = Vec::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let (session, init, stdout, token) = (session.clone(), init.clone(), stdout.clone(), token.clone());
        if line.contains("\"initialize\"") {
            *init.lock().unwrap() = Some(line.clone());
        }
        threads.push(std::thread::spawn(move || {
            let id = serde_json::from_str::<Value>(&line).ok().and_then(|v| v.get("id").cloned());
            let reply = match forward(port, &token, &session, &init, &line) {
                Ok(Some(body)) => Some(body),
                Ok(None) => None,
                Err(e) => id.map(|id| {
                    serde_json::to_string(&rpc_error(&id, -32000, &format!("CoramMeet is not reachable on 127.0.0.1:{port} ({e}). Open CoramMeet, join a meeting and turn on agents under Agents."))).unwrap_or_default()
                }),
            };
            if let Some(r) = reply {
                let mut o = stdout.lock().unwrap();
                let _ = writeln!(o, "{}", r.trim());
                let _ = o.flush();
            }
        }));
        threads.retain(|t| !t.is_finished());
    }
    for t in threads {
        let _ = t.join();
    }
    0
}

fn forward(port: u16, token: &str, session: &Mutex<Option<String>>, init: &Mutex<Option<String>>, body: &str) -> Result<Option<String>> {
    let (status, sid, reply) = post_local(port, token, session.lock().unwrap().clone(), body)?;
    if status == 404 && session.lock().unwrap().is_some() {
        // the meeting ended and a new one started: open a new session the same way, then retry
        *session.lock().unwrap() = None;
        if let Some(i) = init.lock().unwrap().clone() {
            let (_, sid, _) = post_local(port, token, None, &i)?;
            *session.lock().unwrap() = sid.clone();
            let _ = post_local(port, token, sid, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        }
        let (_, _, reply) = post_local(port, token, session.lock().unwrap().clone(), body)?;
        return Ok((!reply.trim().is_empty()).then_some(reply));
    }
    if let Some(s) = sid {
        *session.lock().unwrap() = Some(s);
    }
    if status == 401 {
        bail!("the token does not match: restart the agent after CoramMeet changed it");
    }
    Ok((!reply.trim().is_empty()).then_some(reply))
}

/// One `POST /mcp` to the app: status, session id, body.
fn post_local(port: u16, token: &str, session: Option<String>, body: &str) -> Result<(u16, Option<String>, String)> {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port))?;
    s.set_read_timeout(Some(Duration::from_secs(MAX_WAIT + 30)))?;
    let mut head = format!("POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    if let Some(sid) = session {
        head.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes())?;
    s.write_all(body.as_bytes())?;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp)?;
    let end = resp.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow!("bad answer"))?;
    let head = String::from_utf8_lossy(&resp[..end]).to_string();
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let sid = head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("mcp-session-id")).map(|(_, v)| v.trim().to_string()));
    Ok((status, sid, String::from_utf8_lossy(&resp[end + 4..]).to_string()))
}

// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn http(port: u16, method: &str, path: &str, token: Option<&str>, extra: &[(&str, &str)], body: &str) -> (u16, String, String) {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
        if let Some(t) = token {
            head.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        for (k, v) in extra {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(body.as_bytes()).unwrap();
        let mut r = Vec::new();
        s.read_to_end(&mut r).unwrap();
        let end = r.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&r[..end]).to_string();
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), head, String::from_utf8_lossy(&r[end + 4..]).to_string())
    }

    fn start() -> (tokio::runtime::Runtime, Bridge, u16) {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let b = Bridge::start(rt.handle(), 0, "secret".into(), Arc::new(|| {})).unwrap();
        let port = b.addr.port();
        (rt, b, port)
    }

    #[test]
    fn refuses_without_token_and_from_web_pages() {
        let (_rt, _b, port) = start();
        assert_eq!(http(port, "POST", "/v1/join", None, &[], r#"{"name":"x"}"#).0, 401);
        assert_eq!(http(port, "POST", "/v1/join", Some("wrong"), &[], r#"{"name":"x"}"#).0, 401);
        assert_eq!(http(port, "POST", "/v1/join", Some("secret"), &[("Origin", "https://evil.example")], r#"{"name":"x"}"#).0, 403);
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"GET /v1/meeting?agent=1 HTTP/1.1\r\nHost: evil.example:80\r\nAuthorization: Bearer secret\r\nConnection: close\r\n\r\n").unwrap();
        let mut r = String::new();
        s.read_to_string(&mut r).unwrap();
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
    }

    #[test]
    fn script_joins_reads_and_speaks() {
        let (rt, b, port) = start();
        let (_, _, j) = http(port, "POST", "/v1/join", Some("secret"), &[], r#"{"name":"Llama","kind":"Ollama"}"#);
        let j: Value = serde_json::from_str(&j).unwrap();
        let id = j["agent"].as_u64().unwrap();
        assert_eq!(b.cmds.recv_timeout(Duration::from_secs(2)).unwrap(), Cmd::Joined(AgentInfo { id: id as u32, name: "Llama".into(), kind: "Ollama".into(), hears: false }));

        // a read waits until something happens
        let st = b.state.clone();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            st.publish("speech", "Alice", "Llama, what's the budget?", None);
        });
        let t0 = Instant::now();
        let (_, _, e) = http(port, "GET", &format!("/v1/events?agent={id}&wait=10"), Some("secret"), &[], "");
        assert!(t0.elapsed() >= Duration::from_millis(250));
        let e: Value = serde_json::from_str(&e).unwrap();
        assert_eq!(e["events"][0]["who"], "Alice");
        assert_eq!(e["events"][0]["mentions_you"], true);

        let (code, _, _) = http(port, "POST", "/v1/say", Some("secret"), &[], &format!(r#"{{"agent":{id},"text":"About 40k."}}"#));
        assert_eq!(code, 200);
        assert_eq!(b.cmds.recv_timeout(Duration::from_secs(2)).unwrap(), Cmd::Say { agent: id as u32, text: "About 40k.".into(), aloud: false });
        let (_, _, t) = http(port, "GET", &format!("/v1/transcript?agent={id}"), Some("secret"), &[], "");
        assert!(t.contains("Alice: Llama, what's the budget?") && t.contains("Llama (AI, chat): About 40k."), "{t}");
    }

    #[test]
    fn mcp_agent_session() {
        let (_rt, b, port) = start();
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"claude-code","version":"2"}}}"#;
        let (code, head, body) = http(port, "POST", "/mcp", Some("secret"), &[("Accept", "application/json, text/event-stream")], init);
        assert_eq!(code, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
        let sid = head.lines().find_map(|l| l.strip_prefix("Mcp-Session-Id: ")).unwrap().trim().to_string();
        let h = [("Mcp-Session-Id", sid.as_str())];
        assert_eq!(http(port, "POST", "/mcp", Some("secret"), &h, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).0, 202);
        let (_, _, body) = http(port, "POST", "/mcp", Some("secret"), &h, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
        let v: Value = serde_json::from_str(&body).unwrap();
        let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"join_meeting") && names.contains(&"read_events") && names.contains(&"update_notes"));

        // nothing can be read before joining
        let (_, _, body) = http(port, "POST", "/mcp", Some("secret"), &h, r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_transcript","arguments":{}}}"#);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["result"]["isError"], true);

        let (_, _, body) = http(port, "POST", "/mcp", Some("secret"), &h, r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"join_meeting","arguments":{"name":"Claude","kind":"Claude Code"}}}"#);
        assert!(body.contains("You joined the meeting as Claude"), "{body}");
        let Cmd::Joined(a) = b.cmds.recv_timeout(Duration::from_secs(2)).unwrap() else { panic!() };
        assert_eq!(a.name, "Claude");
        b.state.publish("chat", "Bram", "@claude can you take notes?", None);
        let (_, _, body) = http(port, "POST", "/mcp", Some("secret"), &h, r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"read_events","arguments":{"wait_seconds":1}}}"#);
        assert!(body.contains("mentions_you"), "{body}");
        let (_, _, _) = http(port, "POST", "/mcp", Some("secret"), &h, r##"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"update_notes","arguments":{"markdown":"# Notes\n- Ship Friday"}}}"##);
        assert_eq!(b.cmds.recv_timeout(Duration::from_secs(2)).unwrap(), Cmd::Notes { agent: a.id, text: "# Notes\n- Ship Friday".into() });

        // ending the session takes the agent out
        assert_eq!(http(port, "DELETE", "/mcp", Some("secret"), &h, "").0, 200);
        assert_eq!(b.cmds.recv_timeout(Duration::from_secs(2)).unwrap(), Cmd::Left(a.id));
        assert_eq!(http(port, "POST", "/mcp", Some("secret"), &h, r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#).0, 404);
    }

    /// `CoramMeet --mcp`'s forwarding: a session is opened, kept, and opened again when the
    /// app forgot it (a new meeting).
    #[test]
    fn stdio_proxy_forwards_and_reopens_sessions() {
        let (_rt, b, port) = start();
        let session = Mutex::new(None);
        let init_line = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"codex","version":"1"}}}"#;
        let init = Mutex::new(Some(init_line.to_string()));
        let r = forward(port, "secret", &session, &init, init_line).unwrap().unwrap();
        assert!(r.contains("2025-03-26"), "{r}");
        assert!(session.lock().unwrap().is_some());
        assert_eq!(forward(port, "secret", &session, &init, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).unwrap(), None);
        let join = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"join_meeting","arguments":{"name":"Codex"}}}"#;
        assert!(forward(port, "secret", &session, &init, join).unwrap().unwrap().contains("You joined"));
        b.state.inner.lock().unwrap().sessions.clear();
        let r = forward(port, "secret", &session, &init, r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#).unwrap().unwrap();
        assert!(r.contains("read_events"), "{r}");
        assert!(forward(port, "wrong", &session, &init, r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#).is_err());
    }

    #[test]
    fn mentions_by_name() {
        assert!(mentions("@claude what do you think?", "Claude"));
        assert!(mentions("Claude, summarise please", "Claude"));
        assert!(mentions("hey claude can you", "Claude Code"));
        assert!(!mentions("we should clarify", "Clar"));
        assert!(!mentions("the claudette file", "Claude"));
    }
}
