#!/usr/bin/env python3
"""Run the compiled CLI against a disposable loopback model and trace receiver."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread

PROMPT = "Please read demo.txt."
FIXTURE = "local example file"
ANSWER = "Read the local example file."


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path == "/v1/traces":
            self.server.traces.append(
                (self.headers.get("x-mlflow-experiment-id"), body)
            )
            self.reply("application/x-protobuf", b"")
            return
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        request = json.loads(body)
        self.server.requests.append(request)
        messages = request["messages"]
        if any(message.get("role") == "tool" for message in messages):
            chunks = [({"content": ANSWER}, None), ({}, "stop")]
        else:
            call = {
                "index": 0,
                "id": "local-read",
                "type": "function",
                "function": {
                    "name": "read_file",
                    "arguments": json.dumps(
                        {"path": "demo.txt", "description": "Read the fixture"}
                    ),
                },
            }
            chunks = [({"tool_calls": [call]}, None), ({}, "tool_calls")]
        frames = []
        for delta, finish in chunks:
            frame = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            frames.append(f"data: {json.dumps(frame)}\n\n")
        self.reply("text/event-stream", ("".join(frames) + "data: [DONE]\n\n").encode())

    def reply(self, content_type, body):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="Path to the built tapestry-cli")
    parser.add_argument("--sandbox", action="store_true", help="Require Linux Bubblewrap")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)

    with tempfile.TemporaryDirectory(prefix="tapestry-cli-example-") as tmp:
        root = Path(tmp).resolve()
        work = root / "workspace"
        work.mkdir()
        (work / "demo.txt").write_text(FIXTURE, encoding="utf-8")
        config = root / "trusted" if args.sandbox else work / ".tapestry"
        agents = config / "agents"
        agents.mkdir(parents=True)
        (agents / "example.yaml").write_text(
            "system_prompt: Read a fixture.\nallow_tools: [read_file]\n", encoding="utf-8"
        )
        with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
            server.requests = []
            server.traces = []
            base_url = f"http://127.0.0.1:{server.server_port}"
            (config / "config.yaml").write_text(
                f'base_url: "{base_url}/v1"\napi_key: local-placeholder\nmodel: gpt-4o-mini\n',
                encoding="utf-8",
            )
            env = dict(os.environ, MLFLOW_TRACKING_URI=base_url, MLFLOW_EXPERIMENT_ID="42")
            env.pop("MLFLOW_TRACKING_TOKEN", None)
            env["NO_PROXY"] = env["no_proxy"] = "127.0.0.1"
            command = [str(binary), "-a", "example", "-p", PROMPT, "--trace", "mlflow"]
            if args.sandbox:
                command.extend(["--sandbox", "--sandbox-config-dir", str(config)])
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                result = subprocess.run(
                    command, cwd=work, env=env, capture_output=True, text=True, timeout=60
                )
            finally:
                server.shutdown()
                thread.join()

            if result.returncode:
                raise SystemExit(f"CLI failed ({result.returncode}):\n{result.stderr}")
            assert "tool call: read_file" in result.stdout, result.stdout
            assert FIXTURE in result.stdout and ANSWER in result.stdout, result.stdout
            assert len(server.requests) == 2, "expected model, tool, model"
            assert [
                tool["function"]["name"] for tool in server.requests[0]["tools"]
            ] == ["read_file"], "unexpected tool in the profile"
            assert len(server.traces) == 1, result.stderr
            experiment, payload = server.traces[0]
            assert experiment == "42" and payload
            for value in (PROMPT, FIXTURE, ANSWER):
                assert value.encode() not in payload, "trace contained conversation content"
            print(result.stdout, end="")
            print("Verified one loopback OTLP trace without conversation content.")


if __name__ == "__main__":
    main()
