<p align="center"><img src="docs/icon.png" width="128" alt="CoramMeet icon"></p>

# CoramMeet

CoramMeet is a Zoom-style video meeting app written in Rust, with video, voice, screen sharing and chat, and no meeting server. The host's app is the meeting room, and guests connect to it over encrypted QUIC from anywhere. Routers are crossed with built-in NAT traversal; public relays only introduce the computers, or carry ciphertext when no direct path exists. The UI uses the Tellus design language: the same theme tokens (`src/theme.rs` is Tellus3D's), Inter / JetBrains Mono / Noto Sans Thai, Lucide icons, the segmented control, the floating toolbar and the status bar.

![Screen sharing: the shared screen fills the stage, the cameras move to a strip, chat on the right](docs/screenshots/share.png)

| Start page | People: who is connected directly or through the relay |
|---|---|
| ![Start page: host or join a meeting](docs/screenshots/home.png) | ![Gallery view with the People panel](docs/screenshots/people.png) |

<details><summary>Light theme</summary>

![Screen sharing in the light theme](docs/screenshots/share-light.png)

</details>

The pictures come from the app's own screenshot mode, with made-up participants added to a real hosted meeting: `CORAMMEET_SHOT=out.png CORAMMEET_SCENE=home|call|people|share [CORAMMEET_LIGHT=1] ./target/release/corammeet`.

## Download

Get the latest build from [Releases](https://github.com/Sompote/CoramMeet/releases/latest):

- **macOS 11 or later, Intel and Apple Silicon:** `CoramMeet-<version>-macos-universal.zip`. Right-click CoramMeet.app and choose **Open** the first time, because the app is not signed by Apple.
- **Windows 10/11, 64-bit:** `CoramMeet-<version>-windows-x64.zip`. If SmartScreen warns, choose **More info**, then **Run anyway**.
- **Linux, 64-bit (x86_64):** `CoramMeet-<version>-linux-x64.tar.gz`. Unpack it and run `./CoramMeet`. It needs an X11 or Wayland desktop with the ALSA, GBM and XCB libraries (on Debian/Ubuntu: `libasound2 libgbm1 libxcb1`), and glibc 2.39 or newer, as in Ubuntu 24.04, Debian 13 or Fedora 40.

Releases are built by GitHub Actions (`.github/workflows/release.yml`) when a `v*` tag is pushed. Build them yourself with `tools/package_macos.sh` (universal, needs the `x86_64-apple-darwin` and `aarch64-apple-darwin` targets), `tools/package_windows.sh` (needs the `x86_64-pc-windows-gnu` target and MinGW-w64) and `tools/package_linux.sh` (the script lists the Debian/Ubuntu packages it needs).

## Run from source

```
cargo run --release
```

1. **Host:** type your name and click **Start meeting**. Copy the invite code from the top bar: a 64-character key such as `ae58ff88…02b6`.
2. **Guests:** paste the code and click **Join**. They can be on the same Wi-Fi or anywhere on the internet, and nobody installs Tailscale, forwards a port or makes an account.
3. **In the meeting:** Mute, Stop video, **Share screen** (pick a screen if there is more than one), People (which also shows whether each link is *Direct* or *Relayed*, and its latency), Chat, **Agents**, and Leave or End meeting.

On macOS the first run asks for camera and microphone access. Screen sharing needs **Screen Recording** permission (System Settings › Privacy & Security), followed by a restart of the app.

## AI agents

**Voice bots:** ChatGPT, Grok and Claude join as voice participants with your own API key. Say "ChatGPT, what's the weather in Bangkok?" and it answers out loud and in the chat. ChatGPT uses OpenAI's Realtime API and Grok uses xAI's Grok Voice Agent API, so both hear the question itself. Claude uses Anthropic's Messages API with web search and speaks with text-to-speech. All three have a weather tool.

**Your own agents:** the AI agents on your computer can join a meeting: Claude Code, Codex CLI, Gemini CLI and other MCP apps, a local model through a script (`tools/agent_ollama.py`), or your own program. They follow the chat and, if you turn it on, a transcript of what people say. They answer when someone writes `@Name` (out loud too, if they choose), speak up when it helps, and keep shared notes that everyone sees. CoramMeet has no AI of its own: each agent brings its own model and tools.

Under **Agents** in a meeting, tick **Let AI agents on this computer join**, copy the setup line for your agent, and ask it to join. The bridge is local only (`127.0.0.1`), needs a token, and refuses web pages. Everyone sees each agent join, whose computer runs it, and **AI listening** in the top bar while one gets a transcript. Speech to text goes to a server with OpenAI's audio API: a local one such as speaches keeps the audio on your computer. Details: [docs/agents.md](docs/agents.md).

![Chat with an AI agent answering a question](docs/screenshots/agents-chat.png)

## How it works

| piece | choice |
|---|---|
| Topology | A star: guests connect to the host, and the host forwards each person's media to the others (what a Zoom server does, run on the host's computer) |
| Connectivity | [iroh](https://iroh.computer), Tailscale-style NAT traversal built into the app. The code is the host's public key. iroh looks up the host's addresses, punches through both routers and connects directly (most networks); otherwise it relays through n0's public relay servers, end-to-end encrypted, so a relay only carries ciphertext |
| Voice | Opus (`ropus`, 48 kHz mono, 20 ms, 32 kbit/s, in-band FEC) over QUIC datagrams, one WebRTC NetEq per participant (`neteq`: adaptive jitter buffer, loss concealment, time stretching) |
| Video | VP9 (`videocall-codecs`, pure Rust). Camera 640×360 at 15 fps and about 400 kbit/s; screen up to 1920 px at 5 fps with a finer quantiser for text, sent only when the screen changes |
| Video robustness | Per-stream sequence numbers and key/delta flags. A receiver reorders, decodes only from a keyframe, and asks for one after a gap. The host rate-limits requests to 2/s per stream, and after a send drop it holds back deltas to that receiver until the next keyframe |
| Voice bots | OpenAI Realtime and xAI Grok Voice Agent over WebSocket (`tokio-websockets`, 24 kHz PCM, manual turns: a bot answers only when named), Claude through the official Rust SDK (`anthropic`). Each agent's voice is its own Opus stream (datagram tag 2), and text-to-speech is the OS voice or an OpenAI-compatible `/audio/speech` server |
| AI agents | A local bridge (`127.0.0.1`, token): MCP over HTTP at `/mcp`, MCP over stdio with `CoramMeet --mcp`, and JSON at `/v1/`. Agents' joins, messages and notes travel in the meeting as `corammeet/3` control messages, and as chat lines to CoramMeet 0.1. The transcript is cut per speaker at pauses and sent to an OpenAI-compatible `/audio/transcriptions` server |
| UI | egui / eframe 0.31 in the Tellus theme |

The media pipeline (Opus and NetEq, VP9, keyframe discipline) is adopted from [videocall-rs](https://github.com/security-union/videocall-rs) (MIT/Apache-2.0; `neteq` and `videocall-codecs` also BSD-3 for their WebRTC/libvpx-derived parts). Everything builds as pure Rust, with no C codec libraries.

Files: `src/net.rs` (protocol, host relay, client, routes), `src/bridge.rs` (the agent bridge: MCP and HTTP), `src/transcribe.rs` (speech to text for agents), `src/bots.rs` (ChatGPT, Grok and Claude voice bots, tools), `src/voice.rs` (agents' voices, text to speech), `src/funnel.rs` (own relay + Tailscale Funnel), `src/video.rs` (VP9, colour conversion, decoder threads), `src/media.rs` (camera, screen, Opus capture, NetEq mixer), `src/app.rs` (screens), `src/widgets.rs` and `src/theme.rs` (Tellus design language).

## Limits

- **TLS-inspecting firewalls.** On networks that inspect TLS (many campus and company networks, for example with Fortinet firewalls) the public relay's certificate is re-signed, and CoramMeet refuses it. The code then says **Same network only**, and the host gets two ways out:
  - **Share through Tailscale.** One button: the app starts its own iroh relay on `127.0.0.1` and publishes it with [Tailscale Funnel](https://tailscale.com/kb/1223/funnel) at `https://<host>.<tailnet>.ts.net:8443`. The new code carries that URL, guests anywhere join as usual and install nothing, and the meeting stays end-to-end encrypted. Only the host needs Tailscale, with Funnel allowed once for the tailnet (the app links to the admin page). Funnel has a bandwidth limit, so large meetings may lose picture quality. CoramMeet only adds and removes its own port 8443 and leaves other `tailscale serve` settings alone.
  - **Network-side fix.** IT exempts `*.iroh.link` from inspection, or installs its inspection CA on the computer (CoramMeet uses the OS trust store). CoramMeet does not bypass the check.
- **Host upload.** The host's upload carries every stream to every guest, about 0.4 Mbit/s per camera per receiver, so a meeting of about 8 people is practical.
- **Relays.** The relays are n0's free public servers. One self-hosted relay (`iroh-relay`) can replace them.
- **Not yet adopted.** Rate control (`videocall-rate-control`, viewer-driven bitrate and resolution tiers) and echo cancellation (use headphones).
- **Leaving.** The host leaving ends the meeting.

## Tests and screenshots

```
cargo test --release                                   # 26 tests, offline
cargo test --release over_internet -- --ignored        # through n0 lookup/relays
CORAMMEET_SHOT=out.png CORAMMEET_SCENE=home|call|people|share|agents|agents-chat [CORAMMEET_LIGHT=1] ./target/release/corammeet
```

The tests cover:
- **Relay:** a host and two guests (roster, screen-share relay, camera, audio, chat, keyframe requests in both directions, leave and end).
- **Audio:** Opus through NetEq with 10 % loss and reordering (27.8 kbit/s; a 440 Hz tone comes out at 439 Hz).
- **Video:** VP9 recovery from a lost frame, at about 7 ms per frame to encode 640×360 on an Intel Mac.
- **Colour:** conversion round trip.
- **Codes:** invite-code parsing, including Funnel relay URLs.
- **Own relay:** a guest that knows only the host's id and relay URL reaches the host through the host's embedded relay.
- **Agents in the meeting:** a guest's and the host's agents reach everyone, a late joiner gets them and the notes, a CoramMeet 0.1 guest sees chat lines, and an agent leaves with its owner.
- **Agent bridge:** the token, web-page and host checks; a script joining, waiting for events, speaking; an MCP session (initialize, tools, join, read, notes, end); `--mcp` forwarding and reopening sessions.
- **Transcript:** utterances cut at pauses and at 25 s, the WAV file, and Opus speech through a stand-in server coming back as a speaker's line.
- **Voice bots:** the realtime session set-up (manual turns, 24 kHz, the weather tool), a spoken question sent as 24 kHz audio, and a bot against a stand-in realtime server (its voice played, its words posted, the older event names not played twice).
- **Voices:** WAV reading, resampling, and an agent's speech played as 20 ms Opus packets in real time.
