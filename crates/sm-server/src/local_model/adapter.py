"""One fixed local model, two SM clients. No model-management routes."""
import hmac
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


MUSE = "muse-glimmer-1.5-30b"


def launch(engine, program, weights, port, name, context):
    model = weights.name
    args = [program, "--host", "127.0.0.1", "--port", str(port)]
    if engine == "llama.cpp":
        model = name
        if name == MUSE:
            args += ["-m", str(weights)]
        else:
            args += ["-m", str(weights / "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ2_XXS-E312-00001-of-00006.gguf"),
                     "--ple", str(weights / "engram/DeepSeek-V4.1-Flash-1214-engram-Q8_0.gguf_file"),
                     "-ot", "per_layer_token_embd=CPU", "--load-mode", "mmap", "--lazy-mode", "on"]
        args += ["-ngl", "99", "-fit", "off", "-fa", "on", "--no-context-shift", "-c", context, "-np", "1",
                 "-b", "512", "-ub", "512", "-ctk", "q8_0", "-ctv", "q8_0",
                 "--cache-ram", "0", "--reasoning", "auto", "--reasoning-format", "deepseek", "--no-webui", "--jinja", "-a", name]
    else:
        args += ["--model", str(weights) if engine == "mlx-lm" else model]
        if engine == "mlx-lm":
            model = "default_model"
        args += ["--max-tokens", context]
    return model, subprocess.Popen(args, cwd=weights.parent, env=dict(os.environ, HF_HUB_OFFLINE="1"))


def judge_request(body, model):
    # Copy the complete policy and action from the judge, without agent history.
    return dict(model=model, messages=[dict(role="system", content=body["system"]), *body["messages"]],
                max_tokens=body["max_tokens"], temperature=body["temperature"], stream=False,
                chat_template_kwargs={"enable_thinking": False, "reasoning_effort": "off" if model == "default_model" else "none"})


def text_messages(messages):
    # An inference server outside the agent wall must never fetch a URL or open a client path.
    if not isinstance(messages, list):
        return False
    for message in messages:
        if not isinstance(message, dict):
            return False
        parts = message.get("content")
        if parts is None or isinstance(parts, str):
            continue
        if not isinstance(parts, list) or not all(
            isinstance(part, dict) and part.get("type") == "text" and isinstance(part.get("text"), str)
            for part in parts
        ):
            return False
    return True


def post(conn, data):
    conn.request("POST", "/v1/chat/completions", json.dumps(data).encode(),
                 {"Content-Type": "application/json"})
    return conn.getresponse()


class Handler(BaseHTTPRequestHandler):
    def authorized(self):
        auth = self.headers.get("Authorization", "")
        key = self.headers.get("x-api-key", "")
        return hmac.compare_digest(auth, "Bearer " + self.server.token) or (
            bool(key) and hmac.compare_digest(key, self.server.token))

    def do_GET(self):
        if self.path != "/v1/models" or not self.authorized():
            return self.send_error(403)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps({"data": [{"id": self.server.name, "object": "model"}]}).encode())

    def do_POST(self):
        judge = self.path == "/v1/messages"
        if not self.authorized() or not (judge or self.path == "/v1/chat/completions"):
            return self.send_error(403)
        conn = http.client.HTTPConnection("127.0.0.1", self.server.backend_port, timeout=300 if judge else 3000)
        started = False
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= 64 * 1024 * 1024:
                return self.send_error(400)
            body = json.loads(self.rfile.read(size))
            if not isinstance(body, dict) or not text_messages(body.get("messages")):
                return self.send_error(400)
            if judge:
                if body.get("model") != "judge" or not isinstance(body.get("system"), str):
                    return self.send_error(400)
                data = judge_request(body, self.server.model)
            else:
                if body.get("model") != self.server.name:
                    return self.send_error(400)
                data = {k: body[k] for k in ("messages", "tools", "tool_choice", "stream",
                        "stream_options", "temperature", "top_p", "stop", "max_tokens") if k in body}
                data["model"] = self.server.model
            if self.server.name == MUSE:
                data["chat_template_kwargs"] = {"reasoning_effort": "low" if judge else "xhigh"}
            elif self.server.engine == "llama.cpp":
                # DeepSeek's template checks thinking_mode before enable_thinking.
                data["chat_template_kwargs"] = {
                    "thinking_mode": "chat" if judge else "thinking",
                    "enable_thinking": not judge,
                }
            resp = post(conn, data)
            if resp.status != 200:
                return self.send_error(resp.status)
            if judge:
                choice = json.loads(resp.read())["choices"][0]
                answer = choice["message"]["content"]
                if choice["finish_reason"] != "stop" or not isinstance(answer, str) or not answer.strip():
                    return self.send_error(502)
                event = {"type": "content_block_delta", "delta": {"type": "text_delta", "text": answer}}
                payload = ("data: " + json.dumps(event) + '\n\ndata: {"type":"message_stop"}\n\n').encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream" if judge else resp.getheader("Content-Type", "application/json"))
            self.end_headers()
            started = True
            if judge:
                self.wfile.write(payload)
            else:
                while chunk := resp.read1(65536):
                    self.wfile.write(chunk)
        except (ValueError, KeyError, TypeError, IndexError, OSError, http.client.HTTPException):
            if not started:
                self.send_error(502)
        finally:
            conn.close()


def ready(port, engine, model):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    try:
        if engine == "mlx-vlm":
            conn.request("GET", "/health")
            state = json.loads(conn.getresponse().read())
            if state.get("preload_failures"):
                raise RuntimeError(str(state["preload_failures"]))
            if not state.get("model_ready"):
                return False
        resp = post(conn, dict(model=model, messages=[dict(role="user", content="Hi")], max_tokens=1, stream=False))
        if resp.status == 503:
            return False
        if resp.status != 200 or not json.loads(resp.read()).get("choices"):
            raise RuntimeError("Local generation readiness probe failed")
        return True
    except (ConnectionError, http.client.RemoteDisconnected):
        return False
    finally:
        conn.close()


def main(name, engine, program, weights, port, token, context):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        backend = sock.getsockname()[1]
    stopping = False
    def stop(*_):
        nonlocal stopping
        stopping = True
        if proc.poll() is None:
            proc.terminate()
    model, proc = launch(engine, program, Path(weights), backend, name, context)
    try:
        signal.signal(signal.SIGTERM, stop)
        signal.signal(signal.SIGINT, stop)
        while proc.poll() is None and not stopping:
            if ready(backend, engine, model):
                break
            time.sleep(.5)
        if stopping or proc.poll() is not None:
            return
        with ThreadingHTTPServer(("127.0.0.1", int(port)), Handler) as host:
            host.engine = engine
            host.backend_port, host.name, host.model, host.token = backend, name, model, token
            host.timeout = .5
            while proc.poll() is None and not stopping:
                host.handle_request()
    finally:
        if proc.poll() is None:
            proc.terminate()
        proc.wait()


if __name__ == "__main__":
    main(*sys.argv[1:])
