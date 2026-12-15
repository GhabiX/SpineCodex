import json
import queue
import subprocess
import sys
import threading
import time
from collections import deque
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from tempfile import TemporaryFile

from environment import isolated_env

TIMEOUT = 40
TREE_EVENT = "turn/spineTree/updated"
PARTIAL = "MIGRATION_INTERRUPTED_PARTIAL"
BRANCH_PROMPT = "You are a spawned execution branch."


def message(text, phase="final_answer"):
    return {
        "type": "message",
        "role": "assistant",
        "phase": phase,
        "content": [{"type": "output_text", "text": text}],
    }


def input_texts(items):
    return [
        part["text"]
        for item in items
        if item.get("type") == "message"
        for part in item.get("content", [])
        if isinstance(part.get("text"), str)
    ]


class ResponseHandler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        self.server.errors.append(f"unexpected GET {self.path}")
        self.send_error(404)

    def do_POST(self):
        provider = self.server
        try:
            if self.path != "/v1/responses":
                raise ValueError("unexpected provider endpoint")
            if self.headers.get("authorization") or self.headers.get("api-key"):
                raise ValueError("unexpected credential header")
            if self.headers.get("content-encoding") not in (None, "identity"):
                raise ValueError("the test provider requires an uncompressed request")
            body = json.loads(self.rfile.read(int(self.headers["content-length"])))
            branch = next(
                (
                    text
                    for text in reversed(input_texts(body["input"]))
                    if BRANCH_PROMPT in text
                ),
                None,
            )
            with provider.lock:
                provider.requests.append((self.headers["thread-id"], body))
                response_id = f"{provider.label}-{len(provider.requests)}"
                if branch is None:
                    items = provider.parent.popleft()
                else:
                    matches = [
                        marker for marker in provider.children if marker in branch
                    ]
                    if len(matches) != 1:
                        raise ValueError(
                            "spawned request lacks one synthetic assignment"
                        )
                    items = provider.children[matches[0]].popleft()
        except (KeyError, TypeError, ValueError, IndexError) as error:
            provider.errors.append(str(error))
            self.send_error(500)
            return

        events = [{"type": "response.created", "response": {"id": response_id}}]
        if items is None:
            events.extend(
                [
                    {
                        "type": "response.output_item.added",
                        "item": message("", "commentary")
                        | {"id": f"{response_id}-partial"},
                    },
                    {"type": "response.output_text.delta", "delta": PARTIAL},
                ]
            )
        else:
            for index, item in enumerate(items):
                if item["type"] == "message":
                    item = item | {"id": f"{response_id}-message-{index}"}
                events.append({"type": "response.output_item.done", "item": item})
            events.append(
                {
                    "type": "response.completed",
                    "response": {
                        "id": response_id,
                        "usage": {
                            "input_tokens": 100,
                            "output_tokens": 1,
                            "total_tokens": 101,
                        },
                    },
                }
            )
        data = "".join(
            f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        if items is not None:
            self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
        self.wfile.flush()
        if items is None:
            provider.finish_stream.wait(TIMEOUT)


@contextmanager
def mock_provider(label, replies, children):
    with ThreadingHTTPServer(("127.0.0.1", 0), ResponseHandler) as provider:
        provider.label = label
        provider.parent = deque(replies)
        provider.children = {marker: deque(steps) for marker, steps in children.items()}
        provider.requests = []
        provider.errors = []
        provider.lock = threading.Lock()
        provider.finish_stream = threading.Event()
        worker = threading.Thread(target=provider.serve_forever, daemon=True)
        worker.start()
        try:
            yield provider
            if provider.errors or provider.parent or any(provider.children.values()):
                raise RuntimeError(
                    f"{label} provider errors {provider.errors}, "
                    f"{len(provider.parent)} unused parent and "
                    f"{sum(map(len, provider.children.values()))} unused child replies"
                )
        finally:
            provider.finish_stream.set()
            provider.shutdown()
            worker.join()


def configure(root, provider, spine, spawn):
    env = isolated_env(root)
    (root / "codex" / "config.toml").write_text(
        f"""model = "gpt-5.4"
model_provider = "migration_mock"
model_auto_compact_token_limit = 100000
approval_policy = "never"
sandbox_mode = "read-only"
web_search = "disabled"
cli_auth_credentials_store = "file"
check_for_update_on_startup = false

[analytics]
enabled = false

[features]
spine_jit = {str(spine).lower()}
spine_spawn = {str(spawn).lower()}
remote_models = false
plugins = false
apps = false
shell_tool = false
enable_request_compression = false

[model_providers.migration_mock]
name = "Spine migration loopback test"
base_url = "http://127.0.0.1:{provider.server_port}/v1"
wire_api = "responses"
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
stream_idle_timeout_ms = 30000
""",
        encoding="utf-8",
    )
    return env


class Rpc:
    def __init__(self, process):
        self.process = process
        self.events = queue.Queue()
        self.notifications = []
        self.next_id = 0
        self.reader = threading.Thread(target=self.read_stdout, daemon=True)
        self.reader.start()

    def read_stdout(self):
        try:
            for line in self.process.stdout:
                self.events.put(json.loads(line))
        except (OSError, ValueError) as error:
            self.events.put(error)
        finally:
            self.events.put(None)

    def send(self, request):
        self.process.stdin.write(json.dumps(request) + "\n")
        self.process.stdin.flush()

    def wait(self, match, description):
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            try:
                event = self.events.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                break
            if event is None or isinstance(event, Exception):
                raise RuntimeError(
                    f"app-server disconnected while waiting for {description}"
                )
            if "method" in event:
                if "id" in event:
                    raise RuntimeError(
                        f"unexpected app-server request {event['method']}"
                    )
                self.notifications.append(event)
            if match(event):
                return event
        recent = [event["method"] for event in self.notifications[-8:]]
        raise TimeoutError(
            f"waiting for {description} timed out after notifications {recent}"
        )

    def call(self, method, **params):
        self.next_id += 1
        request_id = self.next_id
        self.send({"id": request_id, "method": method, "params": params})
        reply = self.wait(lambda event: event.get("id") == request_id, method)
        if "error" in reply:
            raise RuntimeError(f"{method}: {reply['error']}")
        return reply["result"]

    def notification(self, method, thread_id, start=0, match=lambda _params: True):
        def matches(event):
            params = event.get("params", {})
            return (
                event.get("method") == method
                and params.get("threadId") == thread_id
                and match(params)
            )

        for event in self.notifications[start:]:
            if matches(event):
                return event["params"]
        return self.wait(matches, method)["params"]

    def turn(self, thread_id, prompt, interrupt_stream=None):
        start = len(self.notifications)
        turn = self.call(
            "turn/start",
            threadId=thread_id,
            input=[{"type": "text", "text": prompt, "text_elements": []}],
        )["turn"]
        if interrupt_stream is not None:
            self.notification(
                "item/agentMessage/delta",
                thread_id,
                start,
                lambda event: event["delta"] == PARTIAL,
            )
            self.call("turn/interrupt", threadId=thread_id, turnId=turn["id"])
            interrupt_stream.set()
        completed = self.notification(
            "turn/completed",
            thread_id,
            start,
            lambda event: event["turn"]["id"] == turn["id"],
        )["turn"]
        expected = "interrupted" if interrupt_stream is not None else "completed"
        if completed["status"] != expected:
            raise RuntimeError(f"expected {expected} turn, got {completed['status']}")
        return completed


@contextmanager
def app_server(binary, root, provider, *, spine, spawn):
    env = configure(root, provider, spine, spawn)
    workspace = root / "workspace"
    workspace.mkdir()
    with TemporaryFile(mode="w+", encoding="utf-8", errors="replace") as stderr:
        with subprocess.Popen(
            [
                binary,
                "--listen",
                "stdio://",
                "--strict-config",
                "--disable-plugin-startup-tasks-for-tests",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr,
            cwd=workspace,
            env=env,
            encoding="utf-8",
            bufsize=1,
        ) as process:
            rpc = Rpc(process)
            try:
                rpc.call(
                    "initialize",
                    clientInfo={"name": "spine-migration-test", "version": "1.0"},
                    capabilities={"experimentalApi": True},
                )
                rpc.send({"method": "initialized"})
                yield rpc, workspace
            except Exception:
                stderr.seek(0)
                last_lines = stderr.read().splitlines()[-8:]
                if last_lines:
                    print("\n".join(last_lines), file=sys.stderr)
                raise
            finally:
                try:
                    process.stdin.close()
                except BrokenPipeError:
                    pass
                try:
                    process.wait(timeout=12)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
                rpc.reader.join()
            if process.returncode != 0:
                raise RuntimeError(
                    f"{binary.name}: app-server exited {process.returncode}"
                )
