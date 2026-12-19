"""Exercise the two protocol boundaries without loading a model."""
import http.client
import json
import threading
import unittest
from unittest.mock import patch

import adapter


class TestAdapter(unittest.TestCase):
    @patch("adapter.subprocess.Popen")
    def test_llama_uses_session_context(self, spawn):
        adapter.launch("llama.cpp", "llama-server", adapter.Path("weights"), 1234, "deepseek", "262144")
        args = spawn.call_args.args[0]
        self.assertEqual(args[args.index("-c") + 1], "262144")
        self.assertEqual(args[args.index("--reasoning-format") + 1], "deepseek")
        self.assertNotEqual(args[args.index("--reasoning") + 1], "off")

    @patch("adapter.subprocess.Popen")
    def test_muse_loads_one_gguf(self, spawn):
        adapter.launch("llama.cpp", "llama-server", adapter.Path("muse.gguf"), 1234, adapter.MUSE, "1048576")
        args = spawn.call_args.args[0]
        self.assertEqual(args[args.index("-m") + 1], "muse.gguf")
        self.assertEqual(args[args.index("-c") + 1], "1048576")
        self.assertNotIn("--ple", args)

    @patch("adapter.subprocess.Popen")
    def test_mlx_generation_defaults_follow_the_selected_window(self, spawn):
        for engine, window in [("mlx-lm", "262144"), ("mlx-vlm", "32768")]:
            adapter.launch(engine, "mlx", adapter.Path("weights"), 1234, "local", window)
            args = spawn.call_args.args[0]
            self.assertEqual(args[args.index("--max-tokens") + 1], window)

    def setUp(self):
        host = adapter.ThreadingHTTPServer(("127.0.0.1", 0), adapter.Handler)
        self.host = host
        host.engine = "mlx-lm"
        host.token, host.name, host.model, host.backend_port = "local", "qwen4-35b-a3b", "default_model", 1
        threading.Thread(target=host.serve_forever, args=(.01,), daemon=True).start()
        self.addCleanup(host.server_close)
        self.addCleanup(host.shutdown)
        self.port = host.server_port

    def request(self, body, path="/v1/messages", key="local"):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=2)
        self.addCleanup(conn.close)
        conn.request("POST", path, json.dumps(body), {"x-api-key": key})
        response = conn.getresponse()
        return response.status, response.read()

    @patch("adapter.post")
    def test_judge_copies_exact_policy_and_action_in_fresh_conversation(self, post):
        policy = "line one\n\nline two \u2192 safe?\n"
        messages = [dict(role="user", content="Action:\nwrite the file\n")]
        body = dict(model="judge", system=policy, messages=messages, max_tokens=200, temperature=0)
        response = post.return_value
        response.status = 200
        for finish, status in (("length", 502), ("stop", 200)):
            response.read.return_value = json.dumps(dict(choices=[
                dict(finish_reason=finish, message=dict(content="DENY: destructive action"))
            ])).encode()
            code, text = self.request(body)
            self.assertEqual(code, status)
            data = post.call_args.args[1]
            self.assertEqual(data["messages"], [dict(role="system", content=policy), *messages])
            self.assertEqual(data["model"], "default_model")
            self.assertEqual((data["temperature"], data["max_tokens"]), (0, 200))
            if code == 200:
                self.assertIn(b"DENY: destructive action", text)
                self.assertIn(b"message_stop", text)

    @patch("adapter.post")
    def test_deepseek_reasoning_is_scoped_to_agent_requests(self, post):
        self.host.engine = "llama.cpp"
        self.host.model = self.host.name = "deepseek-v4.1-flash-e312"
        post.return_value.status = 503
        messages = [dict(role="user", content="hello")]
        self.request(dict(model=self.host.name, messages=messages, stream=True),
                     "/v1/chat/completions")
        self.request(dict(model="judge", messages=messages, system="policy", temperature=0, max_tokens=200))
        agent, judge = [call.args[1] for call in post.call_args_list]
        self.assertEqual(agent["chat_template_kwargs"], dict(thinking_mode="thinking", enable_thinking=True))
        self.assertEqual(judge["chat_template_kwargs"], dict(thinking_mode="chat", enable_thinking=False))
        self.assertEqual(judge["messages"], [dict(role="system", content="policy"), *messages])

    @patch("adapter.post")
    def test_muse_judge_uses_fresh_policy_and_low_effort(self, post):
        self.host.engine = "llama.cpp"
        self.host.model = self.host.name = adapter.MUSE
        post.return_value.status = 503
        messages = [dict(role="user", content="hello")]
        self.request(dict(model=adapter.MUSE, messages=messages), "/v1/chat/completions")
        self.request(dict(model="judge", messages=messages, system="policy", temperature=0, max_tokens=200))
        agent, judge = [call.args[1] for call in post.call_args_list]
        self.assertEqual(agent["chat_template_kwargs"], dict(reasoning_effort="xhigh"))
        self.assertEqual(judge["chat_template_kwargs"], dict(reasoning_effort="low"))
        self.assertEqual(judge["messages"], [dict(role="system", content="policy"), *messages])

    @patch("adapter.post")
    def test_only_fixed_model_and_no_management(self, post):
        self.assertEqual(self.request({}, key="invalid")[0], 403)
        self.assertEqual(self.request({}, "/v1/load")[0], 403)
        self.assertEqual(self.request({"model":"other"}, "/v1/chat/completions")[0], 400)
        media = [{"role":"user","content":[{"type":"image_url","image_url":{"url":"file:///x"}}]}]
        self.assertEqual(self.request(dict(model="qwen4-35b-a3b",messages=media), "/v1/chat/completions")[0],400)
        post.assert_not_called()
        post.return_value.status = 503
        body = dict(model="qwen4-35b-a3b", messages=[], adapter="/tmp/test", tools=[{"type":"function"}])
        self.assertEqual(self.request(body, "/v1/chat/completions")[0], 503)
        self.assertEqual(post.call_args.args[1], dict(model="default_model", messages=[], tools=body["tools"]))


if __name__ == "__main__":
    unittest.main()
