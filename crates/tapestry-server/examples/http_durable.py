#!/usr/bin/env python3
"""Run the real mock server, exercise HTTP/SSE, and recover a task after restart."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile
import time
from contextlib import contextmanager
from urllib.request import Request, urlopen

A2A = {"Content-Type": "application/a2a+json", "A2A-Version": "1.0"}
COMPLETED = "TASK_STATE_COMPLETED"


@contextmanager
def server(binary, directory):
    # The server itself allocates the ephemeral port; no port-selection race.
    log_path = directory / "server.log"
    with log_path.open("wb") as log, subprocess.Popen(
        [
            str(binary), "--mock", "--protocol", "msg,a2a",
            "--bind", "127.0.0.1:0",
            "--event-db", str(directory / "events.sqlite"),
            "--a2a-task-db", str(directory / "tasks.sqlite"),
        ],
        stdout=log, stderr=log,
    ) as process:
        def log_text():
            return log_path.read_text(errors="replace")

        try:
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline and process.poll() is None:
                address = re.search(r"127\.0\.0\.1:(\d+)", log_text())
                if address:
                    base = f"http://{address[0]}"
                    request(base, "/healthz")
                    break
                time.sleep(0.05)
            else:
                raise RuntimeError(f"server did not start:\n{log_text()}")
            yield base
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def request(base, path, payload=None, headers=None, stream=False):
    data = None if payload is None else json.dumps(payload).encode()
    with urlopen(Request(base + path, data=data, headers=headers or {}), timeout=10) as response:
        if stream:
            assert response.headers.get_content_type() == "text/event-stream"
            return [json.loads(line[5:]) for line in response if line.startswith(b"data:")]
        return json.load(response)


def message(text, request_id):
    return {
        "message": {
            "messageId": request_id,
            "role": "ROLE_USER",
            "parts": [{"text": text}],
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the built tapestry-server binary")
    binary = parser.parse_args().binary.resolve(strict=True)

    with tempfile.TemporaryDirectory(prefix="tapestry-http-") as tmp:
        directory = Path(tmp)
        with server(binary, directory) as base:
            events = request(
                base, "/msg", {"type": "start_turn", "content": "native demo"},
                {"Content-Type": "application/json"}, stream=True,
            )
            assert events[-1]["msg"]["type"] == "turn_complete", events[-1]
            print("Native SSE: turn_complete")
            session = events[-1]["session_id"]
            native_path = f"/sessions/{session}/events"
            native_cursor = events[0]["log_position"] - 1

            card = request(base, "/.well-known/agent-card.json")
            assert card["supportedInterfaces"][0]["protocolVersion"] == "1.0"
            frames = request(
                base, "/message:stream", message("stream demo", "demo-stream"), A2A, stream=True,
            )
            assert frames[-1]["statusUpdate"]["status"]["state"] == COMPLETED, frames[-1]
            print("A2A SSE: TASK_STATE_COMPLETED")

            payload = message("durable demo", "demo-durable")
            payload["configuration"] = {"returnImmediately": True}
            task = request(base, "/message:send", payload, A2A)["task"]
            task_path = f"/tasks/{task['id']}"
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                task = request(base, task_path, headers=A2A)
                state = task["status"]["state"]
                if state == COMPLETED:
                    break
                assert state == "TASK_STATE_WORKING", task
                time.sleep(0.05)
            else:
                raise RuntimeError(f"task did not complete: {task}")

        with server(binary, directory) as base:
            replayed = []
            while True:
                page = request(base, f"{native_path}?after={native_cursor}&limit=2")
                replayed.extend(page["events"])
                native_cursor = page["next_after"]
                if not page["has_more"]:
                    break
            assert replayed == events, replayed
            print("Native replay after process restart: identical turn events")
            cursor = events[-1]["log_position"] - 1
            with urlopen(Request(base + native_path + "/stream?after=0",
                                 headers={"Last-Event-ID": str(cursor)}), timeout=10) as response:
                assert response.headers.get_content_type() == "text/event-stream"
                for line in response:
                    if line.startswith(b"data:"):
                        assert json.loads(line[5:]) == events[-1], line
                        break
                else:
                    raise RuntimeError("missing SSE replay event")
            print("Native SSE reconnect after restart: terminal event replayed")
            restored = request(base, task_path, headers=A2A)
            assert restored["id"] == task["id"]
            assert restored["contextId"] == task["contextId"]
            assert restored["status"]["state"] == COMPLETED
            assert restored["artifacts"] == task["artifacts"]
            text = restored["artifacts"][0]["parts"][0]["text"]
            assert text == "Echo: durable demo", text
            print(f"A2A after process restart: {text} (same task ID and artifacts)")


if __name__ == "__main__":
    main()
