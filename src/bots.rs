//! Voice bots: ChatGPT, Grok and Claude as voice participants, run by this computer with the
//! user's own API key (never sent to anyone else in the meeting).
//!
//! A bot answers when someone calls it by name, out loud (the agents' transcript finds the
//! name) or in the chat (`@Name`). It gets the question, the spoken audio when there is some,
//! and the recent meeting as context, and answers in its own voice and in the chat.
//! - **ChatGPT:** OpenAI's Realtime API (`wss://api.openai.com/v1/realtime`), the speech-to-speech
//!   model behind ChatGPT's voice mode. It hears the question itself.
//! - **Grok:** xAI's Grok Voice Agent API (`wss://api.grok.com/v1/realtime`), the same protocol,
//!   with Grok's own web and X search.
//! - **Claude:** Anthropic's Messages API with web search. It reads the transcript, and its
//!   answer is spoken with the agents' text-to-speech, since Claude has no realtime voice API.
//!
//! Every bot has a weather tool (Open-Meteo, no key), and the tool list is easy to extend
//! (`TOOLS`, `run_tool`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::voice::{Pcm, TtsConfig};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Provider {
    ChatGpt,
    Grok,
    Claude,
}

impl Provider {
    pub const ALL: [Provider; 3] = [Provider::ChatGpt, Provider::Grok, Provider::Claude];

    pub fn label(self) -> &'static str {
        match self {
            Provider::ChatGpt => "ChatGPT",
            Provider::Grok => "Grok",
            Provider::Claude => "Claude",
        }
    }

    /// What the meeting sees as the bot's kind.
    pub fn kind(self) -> &'static str {
        match self {
            Provider::ChatGpt => "ChatGPT voice (OpenAI Realtime)",
            Provider::Grok => "Grok voice (xAI)",
            Provider::Claude => "Claude (Anthropic API)",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Provider::ChatGpt => "gpt-realtime",
            Provider::Grok => "grok-voice-latest",
            Provider::Claude => "claude-opus-5-5",
        }
    }

    pub fn default_voice(self) -> &'static str {
        match self {
            Provider::ChatGpt => "marin",
            Provider::Grok => "eve",
            Provider::Claude => "",
        }
    }

    /// The environment variable that can hold the key.
    pub fn key_env(self) -> &'static str {
        match self {
            Provider::ChatGpt => "OPENAI_API_KEY",
            Provider::Grok => "XAI_API_KEY",
            Provider::Claude => "ANTHROPIC_API_KEY",
        }
    }

    pub fn key_hint(self) -> &'static str {
        match self {
            Provider::ChatGpt => "OpenAI API key (sk-…)",
            Provider::Grok => "xAI API key (xai-…)",
            Provider::Claude => "Anthropic API key (sk-ant-…)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BotConfig {
    pub provider: Provider,
    pub name: String,
    pub model: String,
    pub voice: String,
    /// Kept in memory unless the user asks to remember keys.
    #[serde(default)]
    pub key: String,
    /// Another realtime address than the provider's (a proxy, a test server).
    #[serde(default)]
    pub url: String,
}

/// A question for a bot.
pub struct Ask {
    pub who: String,
    pub text: String,
    /// The question as spoken, 16 kHz mono, when it was spoken.
    pub audio: Option<Arc<Vec<i16>>>,
    /// The meeting lately, one line each.
    pub context: String,
}

/// What a bot does.
pub enum BotEvent {
    /// Its answer, as text (also spoken).
    Said { bot: u32, text: String },
    /// Speech to play in its voice.
    Audio { bot: u32, pcm: Pcm },
    Problem { bot: u32, text: String },
    Working { bot: u32 },
}

pub type BotOut = Arc<dyn Fn(BotEvent) + Send + Sync>;

/// A running bot: questions go in, `BotEvent`s come out.
pub struct Bot {
    pub id: u32,
    pub config: BotConfig,
    tx: mpsc::UnboundedSender<Ask>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Bot {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Bot {
    pub fn start(rt: &tokio::runtime::Handle, id: u32, config: BotConfig, tts: Arc<Mutex<TtsConfig>>, out: BotOut) -> Bot {
        let (tx, rx) = mpsc::unbounded_channel();
        let c = config.clone();
        let task = rt.spawn(async move {
            match c.provider {
                Provider::ChatGpt | Provider::Grok => realtime(id, c, rx, out).await,
                Provider::Claude => claude(id, c, rx, tts, out).await,
            }
        });
        Bot { id, config, tx, task }
    }

    pub fn ask(&self, a: Ask) {
        let _ = self.tx.send(a);
    }
}

fn instructions(name: &str) -> String {
    format!(
        "You are {name}, an AI voice assistant taking part in a live video meeting in CoramMeet. Everyone in the meeting hears you and sees your words in the chat. \
You are asked something only when someone says your name; answer that question. Speak naturally and briefly: one to three short sentences, no lists or Markdown, in the language you were asked in. \
Use your tools for facts you don't know, such as the weather. If you are unsure, say so. Never claim to have done something you did not do."
    )
}

// ---------------------------------------------------------------------------------------
// tools every bot has

/// The custom tools, as JSON Schema: (name, description, parameters).
pub fn tools() -> Vec<(&'static str, &'static str, Value)> {
    vec![(
        "get_weather",
        "The current weather and today's forecast for a place, from Open-Meteo.",
        json!({ "type": "object", "properties": { "place": { "type": "string", "description": "A city or town, such as \"Bangkok\" or \"Paris, France\"." } }, "required": ["place"], "additionalProperties": false }),
    )]
}

/// Runs a tool and returns its result as text.
pub async fn run_tool(name: &str, args: &Value) -> String {
    let r = match name {
        "get_weather" => weather(args["place"].as_str().unwrap_or_default()).await,
        _ => Err(anyhow!("there is no tool named {name}")),
    };
    r.unwrap_or_else(|e| format!("Error: {e:#}"))
}

/// Weather codes of WMO, as Open-Meteo gives them.
fn sky(code: i64) -> &'static str {
    match code {
        0 => "clear sky",
        1 => "mainly clear",
        2 => "partly cloudy",
        3 => "overcast",
        45 | 48 => "fog",
        51..=57 => "drizzle",
        61..=67 => "rain",
        71..=77 => "snow",
        80..=82 => "rain showers",
        85 | 86 => "snow showers",
        95..=99 => "thunderstorm",
        _ => "unknown conditions",
    }
}

async fn weather(place: &str) -> Result<String> {
    let place = place.trim();
    if place.is_empty() {
        bail!("say which place");
    }
    let client = crate::transcribe::http_client()?;
    let city = place.split(',').next().unwrap_or(place).trim();
    let g: Value = client.get("https://geocoding-api.open-meteo.com/v1/search").query(&[("name", city), ("count", "1"), ("format", "json")]).send().await?.error_for_status()?.json().await?;
    let Some(p) = g["results"].get(0) else { bail!("no place called {place} found") };
    let (lat, lon) = (p["latitude"].as_f64().unwrap_or(0.0), p["longitude"].as_f64().unwrap_or(0.0));
    let w: Value = client
        .get("https://api.open-meteo.com/v1/forecast")
        .query(&[
            ("latitude", lat.to_string()),
            ("longitude", lon.to_string()),
            ("current", "temperature_2m,relative_humidity_2m,weather_code,wind_speed_10m".into()),
            ("daily", "temperature_2m_max,temperature_2m_min,precipitation_probability_max".into()),
            ("timezone", "auto".into()),
            ("forecast_days", "1".into()),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let c = &w["current"];
    let d = &w["daily"];
    Ok(format!(
        "{}, {}: now {} °C, {}, humidity {} %, wind {} km/h. Today {} to {} °C, chance of rain {} %. (Open-Meteo, local time {})",
        p["name"].as_str().unwrap_or(city),
        p["country"].as_str().unwrap_or(""),
        c["temperature_2m"],
        sky(c["weather_code"].as_i64().unwrap_or(-1)),
        c["relative_humidity_2m"],
        c["wind_speed_10m"],
        d["temperature_2m_min"][0],
        d["temperature_2m_max"][0],
        d["precipitation_probability_max"][0],
        c["time"].as_str().unwrap_or("")
    ))
}

// ---------------------------------------------------------------------------------------
// ChatGPT and Grok: realtime speech to speech over a WebSocket

type Ws = tokio_websockets::WebSocketStream<tokio_websockets::MaybeTlsStream<tokio::net::TcpStream>>;

/// The realtime WebSocket's address.
pub fn realtime_url(c: &BotConfig) -> String {
    let model = if c.model.trim().is_empty() { c.provider.default_model() } else { c.model.trim() };
    if !c.url.trim().is_empty() {
        return c.url.trim().to_string();
    }
    match c.provider {
        Provider::Grok => format!("wss://api.grok.com/v1/realtime?model={model}"),
        _ => format!("wss://api.openai.com/v1/realtime?model={model}"),
    }
}

/// The `session.update` that sets the bot up: manual turns (we decide when it answers),
/// 24 kHz PCM both ways, its voice, its instructions and tools.
pub fn session_update(c: &BotConfig) -> Value {
    let voice = if c.voice.trim().is_empty() { c.provider.default_voice() } else { c.voice.trim() };
    let mut tools: Vec<Value> = tools().into_iter().map(|(name, description, parameters)| json!({ "type": "function", "name": name, "description": description, "parameters": parameters })).collect();
    let pcm = json!({ "type": "audio/pcm", "rate": 24000 });
    match c.provider {
        Provider::Grok => {
            tools.push(json!({ "type": "web_search" }));
            json!({ "type": "session.update", "session": {
                "instructions": instructions(&c.name),
                "voice": voice,
                "turn_detection": { "type": null },
                "audio": { "input": { "format": pcm }, "output": { "format": pcm } },
                "tools": tools,
            }})
        }
        _ => json!({ "type": "session.update", "session": {
            "type": "realtime",
            "instructions": instructions(&c.name),
            "output_modalities": ["audio"],
            "audio": { "input": { "format": pcm, "turn_detection": null }, "output": { "format": pcm, "voice": voice } },
            "tools": tools,
            "tool_choice": "auto",
        }}),
    }
}

async fn connect(c: &BotConfig) -> Result<Ws> {
    let _ = iroh_relay::tls::default_provider().as_ref().clone().install_default();
    let tls = iroh::tls::CaTlsConfig::system().client_config(iroh_relay::tls::default_provider())?;
    let connector = tokio_websockets::Connector::Rustls(tokio_rustls::TlsConnector::from(Arc::new(tls)));
    let url = realtime_url(c);
    let (ws, _) = tokio_websockets::ClientBuilder::new()
        .uri(&url)?
        .connector(&connector)
        .add_header(http::header::AUTHORIZATION, http::HeaderValue::from_str(&format!("Bearer {}", c.key.trim()))?)?
        .connect()
        .await
        .map_err(|e| anyhow!("could not open {url}: {e}"))?;
    Ok(ws)
}

async fn send(ws: &mut Ws, v: Value) -> Result<()> {
    ws.send(tokio_websockets::Message::text(v.to_string())).await.map_err(|e| anyhow!("the connection broke: {e}"))
}

/// The events that hand a question to a realtime bot: the meeting as context, the question
/// (its audio when it was spoken), then a request for an answer.
pub fn ask_events(a: &Ask) -> Vec<Value> {
    let mut v = Vec::new();
    let mut text = format!("(The meeting lately, for context:)\n{}\n\n", a.context.trim());
    match &a.audio {
        Some(pcm) => {
            text.push_str(&format!("{} now asks you the question in the audio that follows.", a.who));
            v.push(json!({ "type": "conversation.item.create", "item": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] } }));
            let pcm24 = crate::voice::resample(pcm, 16_000, 24_000);
            for chunk in pcm24.chunks(12_000) {
                let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
                v.push(json!({ "type": "input_audio_buffer.append", "audio": base64::engine::general_purpose::STANDARD.encode(bytes) }));
            }
            v.push(json!({ "type": "input_audio_buffer.commit" }));
        }
        None => {
            text.push_str(&format!("{} asks you: {}", a.who, a.text));
            v.push(json!({ "type": "conversation.item.create", "item": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] } }));
        }
    }
    v.push(json!({ "type": "response.create" }));
    v
}

async fn realtime(id: u32, c: BotConfig, mut asks: mpsc::UnboundedReceiver<Ask>, out: BotOut) {
    let mut ws: Option<Ws> = None;
    // the event names in use: the current ones, or the older ones some servers still send
    let mut new_names = false;
    let mut calls: Vec<(String, String, Value)> = Vec::new();
    loop {
        let msg = match ws.as_mut() {
            None => {
                let Some(a) = asks.recv().await else { return };
                match open(&c).await {
                    Ok(mut w) => {
                        let mut ok = true;
                        for e in ask_events(&a) {
                            if let Err(e) = send(&mut w, e).await {
                                out(BotEvent::Problem { bot: id, text: format!("{}: {e:#}", c.provider.label()) });
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            out(BotEvent::Working { bot: id });
                            ws = Some(w);
                        }
                    }
                    Err(e) => out(BotEvent::Problem { bot: id, text: format!("{}: {e:#}", c.provider.label()) }),
                }
                continue;
            }
            Some(w) => tokio::select! {
                a = asks.recv() => {
                    let Some(a) = a else { return };
                    for e in ask_events(&a) {
                        if send(w, e).await.is_err() {
                            ws = None;
                            out(BotEvent::Problem { bot: id, text: format!("{}: the connection closed; ask again", c.provider.label()) });
                            break;
                        }
                    }
                    continue;
                }
                m = w.next() => m,
            },
        };
        let text = match msg {
            Some(Ok(m)) if m.is_text() => m.as_text().unwrap_or_default().to_string(),
            Some(Ok(m)) if m.is_close() => {
                ws = None;
                continue;
            }
            Some(Ok(_)) => continue,
            Some(Err(e)) => {
                out(BotEvent::Problem { bot: id, text: format!("{}: {e}", c.provider.label()) });
                ws = None;
                continue;
            }
            None => {
                ws = None;
                continue;
            }
        };
        let Ok(e) = serde_json::from_str::<Value>(&text) else { continue };
        let kind = e["type"].as_str().unwrap_or_default();
        match kind {
            "response.output_audio.delta" | "response.audio.delta" => {
                if kind == "response.output_audio.delta" {
                    new_names = true;
                } else if new_names {
                    continue; // the same audio under its older name
                }
                if let Ok(b) = base64::engine::general_purpose::STANDARD.decode(e["delta"].as_str().unwrap_or_default()) {
                    let samples = b.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]])).collect();
                    out(BotEvent::Audio { bot: id, pcm: Pcm { samples, rate: 24_000 } });
                }
            }
            "response.output_audio_transcript.done" | "response.audio_transcript.done" | "response.output_text.done" | "response.text.done" => {
                if kind == "response.audio_transcript.done" && new_names {
                    continue;
                }
                let t = e["transcript"].as_str().or(e["text"].as_str()).unwrap_or_default().trim().to_string();
                if !t.is_empty() {
                    out(BotEvent::Said { bot: id, text: t });
                }
            }
            "response.function_call_arguments.done" => {
                let args = serde_json::from_str(e["arguments"].as_str().unwrap_or("{}")).unwrap_or(json!({}));
                calls.push((e["call_id"].as_str().unwrap_or_default().to_string(), e["name"].as_str().unwrap_or_default().to_string(), args));
            }
            "response.done" if !calls.is_empty() => {
                // answer every call, then ask for the spoken answer
                let w = ws.as_mut().unwrap();
                for (call_id, name, args) in std::mem::take(&mut calls) {
                    let result = run_tool(&name, &args).await;
                    let _ = send(w, json!({ "type": "conversation.item.create", "item": { "type": "function_call_output", "call_id": call_id, "output": result } })).await;
                }
                let _ = send(w, json!({ "type": "response.create" })).await;
            }
            "error" => {
                let m = e["error"]["message"].as_str().unwrap_or("unknown error").to_string();
                out(BotEvent::Problem { bot: id, text: format!("{}: {m}", c.provider.label()) });
            }
            _ => {}
        }
    }
}

/// Connects and sets the session up.
async fn open(c: &BotConfig) -> Result<Ws> {
    if c.key.trim().is_empty() {
        bail!("no API key (paste it under Agents, or set {})", c.provider.key_env());
    }
    let mut w = tokio::time::timeout(Duration::from_secs(15), connect(c)).await.map_err(|_| anyhow!("no answer from the server in 15 s"))??;
    send(&mut w, session_update(c)).await?;
    Ok(w)
}

// ---------------------------------------------------------------------------------------
// Claude: the Messages API with tools; its answer is spoken by the agents' text to speech

async fn claude(id: u32, c: BotConfig, mut asks: mpsc::UnboundedReceiver<Ask>, tts: Arc<Mutex<TtsConfig>>, out: BotOut) {
    let speech = crate::transcribe::http_client();
    while let Some(a) = asks.recv().await {
        out(BotEvent::Working { bot: id });
        match claude_answer(&c, &a).await {
            Ok(text) => {
                out(BotEvent::Said { bot: id, text: text.clone() });
                let config = tts.lock().unwrap().clone();
                let spoken = match &speech {
                    Ok(client) => crate::voice::speak(client, &config, &text).await,
                    Err(e) => Err(anyhow!("{e:#}")),
                };
                match spoken {
                    Ok(pcm) => out(BotEvent::Audio { bot: id, pcm }),
                    Err(e) => out(BotEvent::Problem { bot: id, text: format!("Voice for {}: {e:#}", c.name) }),
                }
            }
            Err(e) => out(BotEvent::Problem { bot: id, text: format!("Claude: {e:#}") }),
        }
    }
}

async fn claude_answer(c: &BotConfig, a: &Ask) -> Result<String> {
    use anthropic::types::beta::messages::{
        BetaContentBlock, BetaEffortLevel, BetaFallbacksParam, BetaMessageParam, BetaOutputConfig, BetaStopReason, BetaTool, BetaToolInputSchema, BetaToolResultBlockParam, BetaWebSearchTool20260318,
        MessageCreateParams,
    };
    if c.key.trim().is_empty() {
        bail!("no API key (paste it under Agents, or set ANTHROPIC_API_KEY)");
    }
    let _ = iroh_relay::tls::default_provider().as_ref().clone().install_default();
    let client = anthropic::Client::new(c.key.trim())?;
    let model = if c.model.trim().is_empty() { Provider::Claude.default_model().to_string() } else { c.model.trim().to_string() };
    let question = format!("The meeting lately, for context:\n{}\n\n{} asks you: {}", a.context.trim(), a.who, a.text);
    let mut params = MessageCreateParams::new(model, [BetaMessageParam::user(question)], 4000)
        .system(instructions(&c.name))
        .output_config(BetaOutputConfig::new().effort(BetaEffortLevel::Low))
        .add_beta("server-side-fallback-2026-07-01")
        .fallbacks(BetaFallbacksParam::Default)
        .add_tool(BetaWebSearchTool20260318::new().max_uses(3));
    for (name, description, schema) in tools() {
        params = params.add_tool(BetaTool::new(name, BetaToolInputSchema::try_from(schema)?).description(description));
    }
    for _ in 0..6 {
        let mut reply = client.beta().messages().create(&params).await?;
        reply.content.retain(|b| !matches!(b, BetaContentBlock::Text(t) if t.text.is_empty()));
        match reply.stop_reason {
            Some(BetaStopReason::ToolUse) => {
                let mut results: Vec<BetaToolResultBlockParam> = Vec::new();
                for call in reply.tool_uses() {
                    let args: Value = serde_json::to_value(&call.input).unwrap_or(json!({}));
                    results.push(call.result(run_tool(&call.name, &args).await));
                }
                params = params.add_message(reply).add_message(BetaMessageParam::user(results));
            }
            Some(BetaStopReason::PauseTurn) => params = params.add_message(reply),
            Some(BetaStopReason::Refusal) => bail!("Claude declined to answer that"),
            _ => {
                let t = reply.text().trim().to_string();
                if t.is_empty() {
                    bail!("Claude gave no answer");
                }
                return Ok(t);
            }
        }
    }
    bail!("no answer after 6 rounds of tools")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(p: Provider) -> BotConfig {
        BotConfig { provider: p, name: "Max".into(), model: String::new(), voice: String::new(), key: "k".into(), url: String::new() }
    }

    /// A stand-in realtime server: the bot sets the session up, sends the question, and plays
    /// and posts the answer the server streams back.
    #[test]
    fn realtime_bot_against_a_stand_in_server() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<Value>();
        let addr = rt.block_on(async {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            tokio::spawn(async move {
                let (sock, _) = l.accept().await.unwrap();
                let (_req, mut ws) = tokio_websockets::ServerBuilder::new().accept(sock).await.unwrap();
                while let Some(Ok(m)) = ws.next().await {
                    let Some(t) = m.as_text() else { continue };
                    let v: Value = serde_json::from_str(t).unwrap();
                    let done = v["type"] == "response.create";
                    let _ = seen_tx.send(v);
                    if done {
                        let audio = base64::engine::general_purpose::STANDARD.encode(vec![0u8; 4800]);
                        for e in [
                            json!({ "type": "response.output_audio.delta", "delta": audio }),
                            json!({ "type": "response.audio.delta", "delta": audio }),
                            json!({ "type": "response.output_audio_transcript.done", "transcript": "It's 31 degrees and sunny in Bangkok." }),
                            json!({ "type": "response.done" }),
                        ] {
                            ws.send(tokio_websockets::Message::text(e.to_string())).await.unwrap();
                        }
                    }
                }
            });
            addr
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let c = BotConfig { url: format!("ws://{addr}/v1/realtime"), ..cfg(Provider::ChatGpt) };
        let bot = Bot::start(rt.handle(), 1000, c, Default::default(), Arc::new(move |e| {
            let _ = tx.send(e);
        }));
        bot.ask(Ask { who: "Alice".into(), text: "Max, weather in Bangkok?".into(), audio: Some(Arc::new(vec![0i16; 8000])), context: String::new() });
        let (mut audio, mut said) = (0, None);
        while said.is_none() {
            match rx.recv_timeout(Duration::from_secs(10)).expect("the bot answered nothing") {
                BotEvent::Audio { bot: 1000, pcm } => audio += pcm.samples.len(),
                BotEvent::Said { bot: 1000, text } => said = Some(text),
                BotEvent::Problem { text, .. } => panic!("{text}"),
                _ => {}
            }
        }
        assert_eq!(said.as_deref(), Some("It's 31 degrees and sunny in Bangkok."));
        assert_eq!(audio, 2400, "the older event name repeats the audio and is skipped");
        let first = seen_rx.recv().unwrap();
        assert_eq!(first["type"], "session.update");
        let kinds: Vec<String> = seen_rx.try_iter().map(|v| v["type"].as_str().unwrap().to_string()).collect();
        assert!(kinds.contains(&"input_audio_buffer.commit".to_string()), "{kinds:?}");
    }

    #[test]
    fn realtime_sessions_use_manual_turns_and_the_weather_tool() {
        let s = session_update(&cfg(Provider::ChatGpt));
        assert_eq!(s["session"]["type"], "realtime");
        assert!(s["session"]["audio"]["input"]["turn_detection"].is_null());
        assert_eq!(s["session"]["audio"]["output"]["voice"], "marin");
        assert_eq!(s["session"]["tools"][0]["name"], "get_weather");
        assert_eq!(realtime_url(&cfg(Provider::ChatGpt)), "wss://api.openai.com/v1/realtime?model=gpt-realtime");
        let g = session_update(&cfg(Provider::Grok));
        assert_eq!(g["session"]["voice"], "eve");
        assert_eq!(g["session"]["audio"]["output"]["format"]["rate"], 24000);
        assert!(g["session"]["tools"].as_array().unwrap().iter().any(|t| t["type"] == "web_search"));
        assert_eq!(realtime_url(&cfg(Provider::Grok)), "wss://api.grok.com/v1/realtime?model=grok-voice-latest");
    }

    #[test]
    fn a_spoken_question_goes_as_audio_at_24_khz() {
        let a = Ask { who: "Alice".into(), text: "Max, what's the weather?".into(), audio: Some(Arc::new(vec![0i16; 16_000])), context: "Alice: hi".into() };
        let ev = ask_events(&a);
        assert_eq!(ev[0]["type"], "conversation.item.create");
        let appended: usize = ev.iter().filter(|e| e["type"] == "input_audio_buffer.append").map(|e| base64::engine::general_purpose::STANDARD.decode(e["audio"].as_str().unwrap()).unwrap().len()).sum();
        assert_eq!(appended, 24_000 * 2); // 1 s at 24 kHz, 16-bit
        assert_eq!(ev.iter().rev().nth(1).unwrap()["type"], "input_audio_buffer.commit");
        assert_eq!(ev.last().unwrap()["type"], "response.create");
        let t = ask_events(&Ask { audio: None, ..a });
        assert!(t[0]["item"]["content"][0]["text"].as_str().unwrap().ends_with("Alice asks you: Max, what's the weather?"));
    }

    #[test]
    fn weather_codes() {
        assert_eq!(sky(0), "clear sky");
        assert_eq!(sky(63), "rain");
        assert_eq!(sky(96), "thunderstorm");
    }

    /// Needs the internet: Open-Meteo.
    #[test]
    #[ignore]
    fn weather_in_bangkok() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let r = rt.block_on(run_tool("get_weather", &json!({ "place": "Bangkok" })));
        assert!(r.contains("Bangkok") && r.contains("°C"), "{r}");
    }
}
