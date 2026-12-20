#!/usr/bin/env python3
"""A CoramMeet agent made of a local model: it joins the meeting open in CoramMeet on this
computer, answers when someone mentions it, and keeps the shared notes.

It needs only Python 3 and a model server with an OpenAI-style chat API, such as Ollama
(http://127.0.0.1:11434/v1, the default), LM Studio or llama.cpp's server.

    1. In CoramMeet, open Agents in a meeting and tick "Let AI agents on this computer join".
    2. Copy the "Scripts and local models" line: it holds the port and the token.
    3. python3 tools/agent_ollama.py --port 47860 --token <token> --model llama3.2 --name Llama

Press Ctrl+C to leave the meeting.
"""

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request

SYSTEM = (
    "You are {name}, an AI agent in a live video meeting in CoramMeet, which everyone in the meeting can see. "
    "You get the meeting as lines of text: what people say (when the transcript is on) and the chat. "
    "Answer the question you were asked in one to four short sentences, in the language it was asked in. "
    "If the meeting does not say, say you don't know. Never pretend to have done things outside the meeting."
)
NOTES = (
    "Write the meeting's notes in Markdown from the transcript below, replacing the previous notes. "
    "Sections: Summary (2-4 sentences), Decisions, Action items (owner: task, due date if said), Open questions. "
    "Leave out a section with nothing in it. Use only what the transcript says."
)


class Meeting:
    def __init__(self, port, token):
        self.base = f"http://127.0.0.1:{port}/v1"
        self.token = token
        self.agent = None

    def call(self, method, path, body=None, timeout=150):
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(self.base + path, data=data, method=method)
        req.add_header("Authorization", f"Bearer {self.token}")
        req.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                return json.load(r)
        except urllib.error.HTTPError as e:
            raise SystemExit(f"CoramMeet: {json.load(e).get('error', e)}")
        except urllib.error.URLError as e:
            raise SystemExit(f"CoramMeet is not reachable on {self.base} ({e.reason}). Is a meeting open with agents turned on?")

    def join(self, name, kind):
        r = self.call("POST", "/join", {"name": name, "kind": kind})
        self.agent = r["agent"]
        return r

    def events(self, wait):
        return self.call("GET", f"/events?agent={self.agent}&wait={wait}")["events"]

    def say(self, text):
        return self.call("POST", "/say", {"agent": self.agent, "text": text[:8000]})

    def notes(self, text):
        return self.call("POST", "/notes", {"agent": self.agent, "text": text})

    def transcript(self, minutes=0):
        return self.call("GET", f"/transcript?agent={self.agent}&minutes={minutes}")["transcript"]

    def leave(self):
        try:
            self.call("POST", "/leave", {"agent": self.agent}, timeout=5)
        except SystemExit:
            pass


def chat(url, model, key, messages):
    req = urllib.request.Request(url.rstrip("/") + "/chat/completions", data=json.dumps({"model": model, "messages": messages}).encode(), method="POST")
    req.add_header("Content-Type", "application/json")
    if key:
        req.add_header("Authorization", f"Bearer {key}")
    with urllib.request.urlopen(req, timeout=300) as r:
        return json.load(r)["choices"][0]["message"]["content"].strip()


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--port", type=int, default=int(os.environ.get("CORAMMEET_PORT", 47860)))
    p.add_argument("--token", default=os.environ.get("CORAMMEET_TOKEN", ""))
    p.add_argument("--name", default="Llama", help="the name people see and mention (@Llama)")
    p.add_argument("--model", default="llama3.2")
    p.add_argument("--llm-url", default="http://127.0.0.1:11434/v1", help="OpenAI-style API of the model server")
    p.add_argument("--llm-key", default=os.environ.get("LLM_API_KEY", ""))
    p.add_argument("--notes-every", type=int, default=5, help="minutes between notes updates, 0 for none")
    a = p.parse_args()
    if not a.token:
        sys.exit("Give the bridge token with --token (CoramMeet shows it under Agents).")

    m = Meeting(a.port, a.token)
    joined = m.join(a.name, f"{a.model} (local model)")
    print(f"Joined as {a.name}. Transcript: {'on' if joined['gets_transcript'] else 'off'}. Ctrl+C to leave.")
    last_notes, new_lines = time.time(), 0
    try:
        while True:
            for e in m.events(wait=30):
                if e["kind"] in ("speech", "chat", "agent"):
                    new_lines += 1
                if e.get("mentions_you") and not e.get("by_you"):
                    print(f"{e['who']}: {e['text']}")
                    context = m.transcript(minutes=30)
                    try:
                        answer = chat(a.llm_url, a.model, a.llm_key, [
                            {"role": "system", "content": SYSTEM.format(name=a.name)},
                            {"role": "user", "content": f"The meeting so far:\n{context}\n\n{e['who']} asks you: {e['text']}"},
                        ])
                    except Exception as err:  # the model server is down or busy
                        answer = f"Sorry, my model is not answering right now ({err})."
                    print(f"-> {answer}")
                    m.say(answer)
            if a.notes_every and new_lines >= 5 and time.time() - last_notes > a.notes_every * 60:
                try:
                    m.notes(chat(a.llm_url, a.model, a.llm_key, [{"role": "system", "content": NOTES}, {"role": "user", "content": m.transcript()}]))
                    print("Notes updated.")
                except Exception as err:
                    print(f"Notes not updated: {err}")
                last_notes, new_lines = time.time(), 0
    except KeyboardInterrupt:
        pass
    finally:
        m.leave()
        print("Left the meeting.")


if __name__ == "__main__":
    main()
