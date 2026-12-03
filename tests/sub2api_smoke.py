"""Exercise the Gateway as a custom OpenAI API Key account in a test Sub2API."""
import argparse
import http.cookiejar
import json
import os
import urllib.error
import urllib.request

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--sub", required=True)
parser.add_argument("--gateway", required=True)
parser.add_argument("--gateway-docker-url", required=True)
parser.add_argument("--state", required=True, help="path for generated test IDs and client key")
args = parser.parse_args()

MODEL = "gpt-4o-mini"
UPSTREAM = "mock-workbuddy"
gateway_key = os.environ["WB_GATEWAY_KEY"]
sub_client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
gateway_client = urllib.request.build_opener(
    urllib.request.ProxyHandler({}), urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar())
)


def request(client, base, path, body=None, key=None, status=200):
    headers = {"Content-Type": "application/json"} if body is not None else {}
    if key:
        headers["Authorization"] = f"Bearer {key}"
    req = urllib.request.Request(base + path, json.dumps(body).encode() if body is not None else None, headers)
    try:
        response = client.open(req, timeout=20)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        data = response.read().decode()
        if response.status != status:
            message = next((line for line in data.splitlines() if "error" in line or "message" in line), "")[:250]
            for secret in (gateway_key, os.environ["SUB_ADMIN_PASSWORD"], os.environ["WB_ADMIN_PASSWORD"]):
                message = message.replace(secret, "[REDACTED]")
            raise RuntimeError(f"{path}: HTTP {response.status} expected {status} ({message})")
        if "text/event-stream" in response.headers.get("Content-Type", ""):
            return data, response.headers
        return json.loads(data), response.headers


def gateway(path, body=None, key=None, status=200):
    return request(gateway_client, args.gateway, path, body, key, status)


def sub(path, body=None, key=None, status=200):
    return request(sub_client, args.sub, path, body, key, status)


gateway("/health")
gateway("/api/accounts", key=gateway_key, status=401)
gateway("/api/gateway/login", {"password": os.environ["WB_ADMIN_PASSWORD"]})
gateway("/api/gateway/settings", {"models": [
    {"id": MODEL, "upstream_model": UPSTREAM, "provider": "mock", "enabled": True, "source": "tests/mock_upstream.py"}
]})
assert gateway("/v1/models", key=gateway_key)[0]["data"][0]["id"] == MODEL

login, _ = sub("/api/v1/auth/login", {"email": os.environ["SUB_ADMIN_EMAIL"], "password": os.environ["SUB_ADMIN_PASSWORD"]})
admin = login["data"]["access_token"]
if os.path.exists(args.state):
    with open(args.state, encoding="utf-8") as state:
        group, account, key = json.load(state)
else:
    group = sub("/api/v1/admin/groups", {
        "name": "WorkBuddy Mock smoke test", "platform": "openai", "rate_multiplier": 1,
    }, admin)[0]["data"]["id"]
    account = sub("/api/v1/admin/accounts", {
        "name": "WorkBuddy Gateway (Mock)", "platform": "openai", "type": "apikey",
        "concurrency": 1, "priority": 1, "group_ids": [group],
        "credentials": {"base_url": args.gateway_docker_url, "api_key": gateway_key, "model_mapping": {MODEL: MODEL}},
        "extra": {"openai_responses_mode": "force_chat_completions", "openai_endpoint_capabilities": ["chat_completions"]},
    }, admin)[0]["data"]["id"]
    key = sub("/api/v1/keys", {"name": "WorkBuddy Mock smoke test", "group_id": group}, admin)[0]["data"]["key"]
    with os.fdopen(os.open(args.state, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w", encoding="utf-8") as state:
        json.dump([group, account, key], state)

chat = {"model": MODEL, "messages": [{"role": "user", "content": "hey"}]}
completion = gateway("/v1/chat/completions", chat, gateway_key)[0]
assert completion["model"] == UPSTREAM
assert completion["usage"]["prompt_tokens_details"]["cached_tokens"] == 5
assert completion["choices"][0]["message"]["content"] == "mock 已连接"

assert MODEL in {model["id"] for model in sub("/v1/models", key=key)[0]["data"]}
completion = sub("/v1/chat/completions", chat, key)[0]
assert completion["choices"][0]["message"]["content"] == "mock 已连接"
assert completion["usage"]["completion_tokens"] == 8
assert completion["usage"]["prompt_tokens_details"]["cached_tokens"] == 5
print("PASS Sub2API models, non-stream Chat, cache and usage")

stream, _ = sub("/v1/chat/completions", {**chat, "stream": True, "stream_options": {"include_usage": True}}, key)
events = [json.loads(line[6:]) for line in stream.splitlines() if line.startswith("data: {")]
assert any(choice.get("delta", {}).get("content") == "mock 已连接" for event in events for choice in event.get("choices", []))
assert "data: [DONE]" in stream and any((event.get("usage") or {}).get("completion_tokens") == 8 for event in events)
print("PASS Sub2API Chat SSE, usage and [DONE]")

with_tools = {**chat, "parallel_tool_calls": True, "tools": [
    {"type": "function", "function": {"name": "lookup", "parameters": {"type": "object", "properties": {"value": {"type": "integer"}}}}}
]}
completion = sub("/v1/chat/completions", with_tools, key)[0]
message = completion["choices"][0]["message"]
assert message["reasoning_content"] == "Inspect two independent values."
assert [call["id"] for call in message["tool_calls"]] == ["call_0", "call_1"]
assert [json.loads(call["function"]["arguments"]) for call in message["tool_calls"]] == [{"value": 0}, {"value": 1}]
tool_results = [{"role": "tool", "tool_call_id": call["id"], "content": "ok"} for call in message["tool_calls"]]
again = {**with_tools, "messages": [*chat["messages"], message, *tool_results]}
assert sub("/v1/chat/completions", again, key)[0]["choices"][0]["message"]["content"] == "mock tool results received"
print("PASS Sub2API parallel tools, tool results, reasoning and ID preservation")

def error_request(marker):
    return {**chat, "messages": [{"role": "user", "content": marker}]}


auth_error, _ = gateway("/v1/chat/completions", error_request("MOCK_AUTH_ERROR"), gateway_key, 401)
assert auth_error["error"]["type"] == "upstream_authentication_error"
upstream_error, _ = gateway("/v1/chat/completions", error_request("MOCK_UPSTREAM_ERROR"), gateway_key, 503)
assert upstream_error["error"]["type"] == "upstream_error"
_, headers = sub("/v1/chat/completions", error_request("MOCK_RATE_LIMIT"), key, 429)
assert headers["Retry-After"] == "2"
assert gateway("/api/gateway/status")[0]["recent"][0]["status"] == 429
print("PASS Gateway 401 and 503, Sub2API preserves 429 Retry-After")
