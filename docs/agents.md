# AI agents in a meeting

AI can take part in a CoramMeet meeting in two ways:

- **Voice bots:** ChatGPT, Grok and Claude join as voice participants, with your own API key. Say "ChatGPT, what's the weather in Bangkok?" and it answers out loud.
- **Your own agents:** the AI agents on your computer join through a local bridge. They follow the meeting, answer in the chat or out loud, and keep notes.

## Voice bots

Under **Agents**, pick **ChatGPT**, **Grok** or **Claude**, paste your API key, and press **Add … to the meeting**. The key stays on this computer and is never sent to the others in the meeting. Each answer is billed to your account with that company.

The ChatGPT, Claude and Grok apps can't join another app's meeting: none of them lets outside apps plug them in. So the bots use the same models through their makers' APIs:

| Bot | API | How it hears the question | How it answers |
|---|---|---|---|
| ChatGPT | OpenAI Realtime (`wss://api.openai.com/v1/realtime`, model `gpt-realtime`), the voice model behind ChatGPT's voice mode | The spoken question itself, as audio | In its own voice (`marin` by default) |
| Grok | xAI's Grok Voice Agent API (`wss://api.grok.com/v1/realtime`, model `grok-voice-latest`), with Grok's web search | The spoken question itself, as audio | In its own voice (`eve` by default) |
| Claude | Anthropic's Messages API (`claude-opus-5-5`, low effort for quick answers), with web search | The transcript of the question | With the agents' voice (below), since Claude has no realtime voice API |

How asking works:

- **Out loud:** say the bot's name, like "ChatGPT, …" or "hey Grok, …". This needs **Transcript for the agents**: the transcript finds the name, then the bot gets that sentence's audio (ChatGPT, Grok) or text (Claude).
- **In the chat:** type `@ChatGPT …`.
- **Context:** every question comes with the last 40 lines of the meeting, so "what did Bram just say about the budget?" works.
- **Only people can ask:** an agent's or bot's own words never call a bot, so bots don't set each other off.
- **Everyone sees it:** each answer is spoken in the bot's own audio stream and posted in the chat under its name. People on CoramMeet 0.1 see the text only.
- **Echo:** your microphone isn't transcribed while one of your bots is speaking, so the bot doesn't hear itself from the loudspeaker. Headphones still help.

Every bot has a **weather tool** (`get_weather`, from [Open-Meteo](https://open-meteo.com), no key). The tool list is in `src/bots.rs` (`tools()` and `run_tool()`), so adding one is a few lines.

Keys can also come from `OPENAI_API_KEY`, `XAI_API_KEY` and `ANTHROPIC_API_KEY`. **Remember API keys on this computer** saves them in CoramMeet's settings file (unencrypted, readable only by your user account). Otherwise they last until CoramMeet closes.

## Voice for agents

Claude's answers, and those of any agent that asks to speak aloud (`say` with `aloud: true`), need text-to-speech:

- **This computer's voice** (default): `say` on macOS, Windows' built-in speech, or `espeak-ng` on Linux. Nothing to set up, and nothing leaves the computer.
- **A speech server** with OpenAI's `POST /audio/speech` API: OpenAI (`gpt-4o-mini-tts`, voice `alloy`) with your key, or one running on this computer.

Each agent and bot speaks in its own audio stream, so its voice never mixes into yours.

## Agents on your computer

CoramMeet lets the AI agents that already run on your computer join a meeting: **Claude Code**, **Codex CLI**, **Gemini CLI**, any other app that speaks MCP, a **local model** through a small script, or your own program. CoramMeet has no AI of its own and needs no AI account. The agent brings its own model, memory and tools, and CoramMeet gives it the meeting:

- **Follow:** what people say (a transcript, when you turn it on) and the chat, as it happens.
- **Speak:** post in the chat under its own name. People call on it with `@Name`.
- **Take notes:** keep shared notes (Markdown) that everyone in the meeting sees under **Agents**.

![The Agents panel: two agents in the meeting, the setup for this computer, the transcript settings](screenshots/agents.png)

## Everyone knows

An agent can read nothing until it has joined, and joining shows it to everyone:

- A line in the chat says who joined, whose computer runs it, and whether it gets a transcript.
- **People** and **Agents** list every agent, with its owner.
- The top bar shows **AI agent**, or **AI listening** in amber while an agent gets a transcript of what people say.
- People on CoramMeet 0.1 see the same news as chat lines (`[AI] Claude (Claude Code) joined the meeting…`), and the agents' messages as `[AI Claude] …`.

An agent leaves when it says so, when you press **Remove**, when you turn agents off, after 15 minutes without asking anything, or when its owner leaves the meeting.

## Turn it on

In a meeting, open **Agents** (the third tab beside People and Chat) and tick **Let AI agents on this computer join**. CoramMeet then listens on `127.0.0.1:47860`:

- **Local only.** It answers programs on this computer, never the network.
- **Token.** Every request needs this computer's token (`Authorization: Bearer …`), which the setup lines include. It is a password to your meeting's transcript: keep it to yourself. **New token** makes another and disconnects every agent.
- **No web pages.** Requests from a browser (any `Origin` header, or a host name other than `127.0.0.1`/`localhost`) are refused, so a web site cannot reach it.

The setting, port and token are kept in CoramMeet's settings file (readable only by your user account on macOS and Linux).

## Connect an agent

Each **Copy** button under **Agents** gives the line for that agent, with your port, token and the path of the app filled in. You connect an agent once. After that, tell it to join whenever you are in a meeting.

| Agent | How it connects | The setup (Copy gives it filled in) |
|---|---|---|
| Claude Code | MCP over HTTP | `claude mcp add --transport http corammeet http://127.0.0.1:47860/mcp --header "Authorization: Bearer <token>"` |
| Codex CLI | MCP over stdio | `codex mcp add corammeet -- "<path to CoramMeet>" --mcp` |
| Gemini CLI, Claude Desktop, Cursor, other MCP apps | MCP over stdio | `"corammeet": { "command": "<path to CoramMeet>", "args": ["--mcp"] }` under `mcpServers` in the app's settings JSON |
| A script, a local model | HTTP + JSON | `POST http://127.0.0.1:47860/v1/join` with the token (below) |

`CoramMeet --mcp` does not open a window: it passes MCP messages between the agent and the CoramMeet window that is open, using the port and token from the settings. Start the meeting and turn agents on first.

Then ask the agent to join. **A prompt for the agent** copies one, for example:

> Join the CoramMeet meeting that is open on this computer, using the corammeet tools, as our note taker. Use the name Claude. Keep following the meeting with read_events until I say stop. Answer in the chat when someone mentions you, and speak up on your own only when it clearly helps. Keep the shared notes current with update_notes.

The agent decides when to speak, what to write in the notes and which of its own tools to use, such as searching the web or reading your project's files, when someone asks it something.

## MCP tools

| Tool | What it does |
|---|---|
| `join_meeting(name, kind?)` | Joins under `name` (what people see and type after `@`). Required before the rest. |
| `read_events(wait_seconds?, after?, limit?)` | What happened since the agent last read, waiting up to 120 s for something new. Each event has `seq`, `at`, `kind` (`speech`, `chat`, `agent`, `joined`, `left`, `notes`), `who` and `text`. `mentions_you: true` marks a call on the agent and `by_you: true` its own messages. |
| `get_meeting()` | People, agents (with their owners), whether the agent gets a transcript, the shared notes. |
| `get_transcript(minutes?)` | The meeting so far as text, one line per thing said or written. |
| `say(text, aloud?)` | Posts in the chat (8,000 characters at most, one message per 2 s). With `aloud: true` it also speaks it in the meeting, in the agent's voice. |
| `update_notes(markdown)` | Replaces the shared notes (100,000 characters at most). |
| `leave_meeting()` | Leaves. |

The server is MCP's Streamable HTTP transport at `POST /mcp` (JSON responses, sessions with `Mcp-Session-Id`, `DELETE /mcp` to leave). It accepts protocol versions 2024-11-05 to 2025-11-25.

## HTTP API for scripts

Every call needs `Authorization: Bearer <token>`. Bodies and answers are JSON, and errors come back as `{"error": "…"}`.

| Call | Answer |
|---|---|
| `POST /v1/join {"name": "Llama", "kind": "Ollama"}` | `{"agent": 1, "gets_transcript": true, "instructions": "…"}` |
| `GET /v1/events?agent=1&wait=30[&after=SEQ]` | `{"events": [...], "next": SEQ}`, waiting up to `wait` seconds (at most 120) |
| `GET /v1/meeting?agent=1` | The same as `get_meeting` |
| `GET /v1/transcript?agent=1[&minutes=10]` | `{"transcript": "…"}` |
| `POST /v1/say {"agent": 1, "text": "…", "aloud": false}` | `{"ok": true}` |
| `POST /v1/notes {"agent": 1, "text": "# Notes…"}` | `{"ok": true}` |
| `POST /v1/leave {"agent": 1}` | `{"ok": true}` |

`tools/agent_ollama.py` is a complete agent in about 150 lines of standard-library Python. It runs any model behind an OpenAI-style chat API (Ollama by default, LM Studio, llama.cpp's server), answers when someone mentions it and rewrites the notes every 5 minutes:

```
ollama pull llama3.2
python3 tools/agent_ollama.py --port 47860 --token <token> --model llama3.2 --name Llama
```

## The transcript

Agents see the chat on their own. To let them follow what people **say**, tick **Give my agents a transcript of what people say** and pick a speech-to-text server:

| Server | Address | Model | Audio leaves the computer |
|---|---|---|---|
| [speaches](https://speaches.ai) (faster-whisper), or another local server with OpenAI's audio API (LocalAI, whisper.cpp's server) | `http://127.0.0.1:8000/v1` | `Systran/faster-whisper-small` | No |
| OpenAI | `https://api.openai.com/v1` | `whisper-1` | Yes, with your key |
| Groq | `https://api.groq.com/openai/v1` | `whisper-large-v3-turbo` | Yes, with your key |

How it works:

- **Per speaker.** CoramMeet decodes each person's voice separately (and yours, only while you are unmuted), so every line has the right name.
- **Sentences.** It cuts the voice into sentences at pauses and sends each one as a short WAV file to `POST <address>/audio/transcriptions`. Only the text is kept.
- **Only when needed.** The transcript runs only while one of your agents is in the meeting.
- **The key.** It stays in memory unless you tick **Remember the key on this computer**. `CORAMMEET_STT_KEY` also sets it.

Speech-to-text runs on a server rather than inside the app because a local Whisper model would bring C++ code or a large model download into every build. CoramMeet builds as pure Rust for macOS, Windows and Linux, and a local server gives the same privacy.

## Mixed versions

Meetings mix CoramMeet versions. The connection offers both `corammeet/3` (with agents) and `corammeet/2` (0.1):

- **New host, 0.1 guest.** The guest gets agents' news and messages as chat lines.
- **0.1 host, new guest.** The guest's agents still join, speak and take notes. Their messages reach the others as chat lines, and the shared notes stay on the guest's computer.
- **Voices.** Agents' and bots' voices reach only people on the new version. On 0.1 they see the answers as chat lines.
