# AI agents in a meeting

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
| `say(text)` | Posts in the chat (8,000 characters at most, one message per 2 s). |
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
| `POST /v1/say {"agent": 1, "text": "…"}` | `{"ok": true}` |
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
