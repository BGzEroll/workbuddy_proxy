"""SSE fixture for the Docker/Sub2API integration test."""
import json
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Upstream(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path != "/v2/chat/completions":
            self.send_error(404)
            return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if body.get("model") != "mock-workbuddy" or body.get("stream") is not True:
            self.send_error(422)
            return
        errors = {
            "MOCK_RATE_LIMIT": (429, "rate_limit_exceeded", "2"),
            "MOCK_AUTH_ERROR": (401, "authentication_error", None),
            "MOCK_UPSTREAM_ERROR": (503, "service_unavailable", None),
        }
        last_content = body["messages"][-1].get("content")
        if isinstance(last_content, str) and last_content in errors:
            status, kind, retry_after = errors[last_content]
            payload = json.dumps({"error": {"type": kind, "message": "Mock upstream failure"}}).encode()
            self.send_response(status)
            if retry_after:
                self.send_header("Retry-After", retry_after)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        wants_tools = bool(body.get("tools")) and not any(
            message["role"] == "tool" for message in body["messages"]
        )
        if wants_tools:
            deltas = [
                ({"role": "assistant", "reasoning_content": "Inspect two independent values."}, None),
                ({"tool_calls": [
                    {"index": index, "id": f"call_{index}", "type": "function",
                     "function": {"name": body["tools"][0]["function"]["name"], "arguments": '{"value":'}}
                    for index in range(2)
                ]}, None),
                ({"tool_calls": [
                    {"index": index, "function": {"arguments": f"{index}}}"}}
                    for index in range(2)
                ]}, "tool_calls"),
            ]
        else:
            content = "mock tool results received" if any(message["role"] == "tool" for message in body["messages"]) else "mock 已连接"
            deltas = [({"role": "assistant", "content": content}, None), ({}, "stop")]

        metadata = {
            "id": "chatcmpl-mock-workbuddy",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": "mock-workbuddy",
        }
        usage = {
            "prompt_tokens": 20, "completion_tokens": 8, "total_tokens": 28,
            "prompt_tokens_details": {"cached_tokens": 5},
        }
        try:
            for delta, finish in deltas:
                self.event({**metadata, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
            self.event({**metadata, "choices": [], "usage": usage})
            self.wfile.write(b"data: [DONE]\r\n\r\n")
        except (BrokenPipeError, ConnectionResetError):
            pass

    def event(self, data):
        frame = f"data: {json.dumps(data, ensure_ascii=False)}\r\n\r\n".encode()
        for offset in range(0, len(frame), 5):
            self.wfile.write(frame[offset:offset + 5])
        self.wfile.flush()


if __name__ == "__main__":
    ThreadingHTTPServer(("0.0.0.0", 8100), Upstream).serve_forever()
