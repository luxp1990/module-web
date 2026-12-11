#!/usr/bin/env python3
"""Minimal OpenAI-compatible mock for module-web AI tests.
Run ON the GCP server: python3 mock_openai.py  (listens on 127.0.0.1:18099)
- GET  /v1/models            -> two fake models
- POST /v1/chat/completions  -> canned JSON depending on the prompt:
    * prompt mentions weekly report / 周报  -> plain-text report
    * otherwise                            -> JSON array of task objects
"""
import json
from http.server import BaseHTTPRequestHandler, HTTPServer


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _json(self, obj, code=200):
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.endswith("/models"):
            self._json({"object": "list", "data": [
                {"id": "mock-model-1", "object": "model"},
                {"id": "mock-model-2", "object": "model"},
            ]})
        else:
            self._json({"error": "not found"}, 404)

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n) if n else b"{}"
        try:
            req = json.loads(raw.decode("utf-8"))
        except Exception:
            req = {}
        msgs = req.get("messages") or []
        blob = " ".join(str(m.get("content", "")) for m in msgs)
        if "周报" in blob or "weekly" in blob.lower():
            content = "本周完成：mock 周报内容。\n下周计划：继续推进。"
        else:
            content = json.dumps([
                {"content": "Mock 提取任务一", "priority": "p1"},
                {"content": "Mock 提取任务二", "deadline": "2026-12-10"},
            ], ensure_ascii=False)
        self._json({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30},
        })


if __name__ == "__main__":
    HTTPServer(("127.0.0.1", 18099), H).serve_forever()
