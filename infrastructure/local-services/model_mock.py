"""Synthetic OpenAI-compatible upstream for the local LiteLLM gateway.

Adapted from the infrastructure model-gateway mock. It needs no credential, has no
upstream, never logs bodies and speaks the Registry assistant's JSON reply contract:
the first turn calls article_search with a word from the question, the next turn
answers from the returned matches. Anything else gets {"ok": true}. /v1/embeddings
answers with deterministic vectors: each word adds to one of DIMENSIONS numbers.
"""

import base64
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import re
import struct

MODELS = {"fixture-assistant", "fixture-reasoning"}
EMBEDDING_MODEL = "fixture-embedding"
# The "dimensions" nabsctl writes into embedding.json.
DIMENSIONS = 1024
MAX_BODY = 64 * 1024
FILLER = {"which", "what", "show", "find", "list", "have", "has", "with", "the", "for", "and", "any",
          "part", "parts", "article", "articles", "mention", "mentions", "their", "description", "about",
          "welche", "teile", "artikel", "haben", "zeige", "finde", "mit", "der", "die", "das", "und"}


def reply(messages):
    system = next((m["content"] for m in messages if m.get("role") == "system"), "")
    try:
        turn = json.loads(messages[-1]["content"])
        question, results = turn["question"], turn["tool_results"]
    except (KeyError, TypeError, ValueError):
        return {"ok": True}
    if "article_search" not in system or not isinstance(question, str):
        return {"action": "unsupported"}
    if not results:
        words = [w for w in re.findall(r"[\w-]{3,}", question) if w.lower() not in FILLER]
        return {"action": "call_tool", "tool": "article_search",
                "arguments": {"text": words[-1] if words else question.strip()}}
    step = results[0]
    data = step.get("data") or {}
    matches = data.get("rows") or data.get("matches") or []
    if not matches:
        answer = "The synthetic model found no matching Article."
    else:
        first = matches[0]
        answer = f"Synthetic answer: {first.get('sku')} is {first.get('name')}."
    return {"action": "final", "answer": answer, "evidence": [step.get("step", 1)]}


def vector(text):
    """The same text always gives the same unit vector; shared words make vectors close."""
    values = [0.0] * DIMENSIONS
    for word in re.findall(r"\w+", text.lower()):
        values[int.from_bytes(sha256(word.encode()).digest()[:4], "big") % DIMENSIONS] += 1.0
    norm = math.sqrt(sum(value * value for value in values)) or 1.0
    return [value / norm for value in values] if any(values) else [1.0] + [0.0] * (DIMENSIONS - 1)


def embeddings(data):
    if data["model"] != EMBEDDING_MODEL:
        raise ValueError
    texts = data["input"] if isinstance(data["input"], list) else [data["input"]]
    if not texts or not all(isinstance(text, str) for text in texts):
        raise ValueError
    items = []
    for index, text in enumerate(texts):
        values = vector(text)
        if data.get("encoding_format") == "base64":
            values = base64.b64encode(struct.pack(f"<{DIMENSIONS}f", *values)).decode()
        items.append({"object": "embedding", "index": index, "embedding": values})
    tokens = sum(-(-len(text.encode()) * 2 // 5) for text in texts)
    return {"object": "list", "model": data["model"], "data": items,
            "usage": {"prompt_tokens": tokens, "total_tokens": tokens}}


class Mock(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send(self, code, body):
        payload = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        try:
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self):
        self.send(200 if self.path == "/health" else 404, {})

    def do_POST(self):
        if self.path not in ("/v1/chat/completions", "/v1/embeddings"):
            self.send(404, {"error": {"message": "Unsupported fixture route"}})
            return
        try:
            length = int(self.headers["Content-Length"])
            if not 0 < length <= MAX_BODY:
                raise ValueError
            data = json.loads(self.rfile.read(length))
            if self.path == "/v1/embeddings":
                self.send(200, embeddings(data))
                return
            model, messages = data["model"], data["messages"]
            if model not in MODELS or not isinstance(messages, list) or not messages:
                raise ValueError
            # About 2.5 bytes per token, like real tokenizers and the Registry's own estimate.
            size = sum(len(str(m.get("content", "")).encode()) for m in messages)
            input_tokens = -(-size * 2 // 5) + 12
            content = json.dumps(reply(messages))
        except (AttributeError, KeyError, TypeError, ValueError):
            self.send(400, {"error": {"message": "Invalid fixture request"}})
            return
        output_tokens = min(len(content.encode()), 512)
        self.send(200, {
            "id": "chatcmpl-fixture",
            "object": "chat.completion",
            "created": 1,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop",
            }],
            "usage": {
                "prompt_tokens": input_tokens,
                "completion_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens,
            },
        })


if __name__ == "__main__":
    with ThreadingHTTPServer(("0.0.0.0", 8000), Mock) as server:
        server.serve_forever()
