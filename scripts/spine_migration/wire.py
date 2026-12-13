#!/usr/bin/env python3
"""Compare Responses requests captured by the ignored Spine integration test."""

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

from environment import isolated_env

CAPTURE_TEST = "suite::spine_e2_capture::spine_e2_capture"
CHANNELS = {
    ("fold", "root"): 5,
    ("resume", "root"): 1,
    ("spawn", "parent-start"): 1,
    ("spawn", "child-first"): 1,
    ("spawn", "child-second"): 1,
    ("spawn", "parent-return"): 1,
}
UUID = re.compile(
    r"(?<![0-9a-fA-F])[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}(?![0-9a-fA-F])"
)
ENV_DATE = re.compile(r"(?<=<current_date>)\d{4}-\d{2}-\d{2}(?=</current_date>)")
EXECUTION_REF = re.compile(rf'("execution_ref"\s*:\s*")({UUID.pattern})(?=")')
TURN_METADATA = ("client_metadata", "x-codex-turn-metadata")
ITEM_METADATA = "internal_chat_message_metadata_passthrough"
IDENTITY_FIELDS = {
    "thread_id",
    "turn_id",
    "root_turn_id",
    "session_id",
    "parent_turn_id",
    "parent_thread_id",
    "window_id",
    "context_window_id",
    "installation_id",
    "x-codex-window-id",
    "x-codex-parent-thread-id",
    "x-codex-installation-id",
}


def capture(binary, root):
    env = isolated_env(root)
    workspace = root / "workspace"
    workspace.mkdir()
    output = root / "capture"
    env.update(
        E2_CAPTURE_DIR=str(output),
        E2_WORKSPACE=str(root / "e2"),
        RUST_MIN_STACK="16777216",
    )
    result = subprocess.run(
        [binary, "--ignored", "--exact", CAPTURE_TEST],
        cwd=workspace,
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=180,
    )
    if result.returncode != 0 or not (output / "requests.json").is_file():
        raise RuntimeError(
            f"{binary.name}: capture failed\n{result.stdout}{result.stderr}"
        )
    return read_requests(output / "requests.json")


def read_requests(path):
    records = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(records, list):
        raise ValueError("requests.json must contain a list")
    requests = {}
    for entry in records:
        if not isinstance(entry, dict):
            raise ValueError("every captured request must be an object")
        address = entry.get("scenario"), entry.get("channel"), entry.get("index")
        body = entry.get("body")
        if (
            not all(isinstance(label, str) for label in address[:2])
            or type(address[2]) is not int
        ):
            raise ValueError(
                "request requires scenario and channel strings and an integer index"
            )
        if address in requests:
            raise ValueError(f"duplicate request address {address}")
        if not isinstance(body, dict) or not isinstance(body.get("input"), list):
            raise ValueError(f"missing object body or input array at {address}")
        requests[address] = body
    expected = {
        (scenario, channel, index)
        for (scenario, channel), count in CHANNELS.items()
        for index in range(count)
    }
    if requests.keys() != expected:
        raise ValueError(
            f"missing requests {sorted(expected - requests.keys())}; "
            f"unexpected requests {sorted(requests.keys() - expected)}"
        )
    return requests


def normalize(requests, root):
    aliases = {}
    roots = {str(root), root.as_posix()}
    if str(root).startswith("/private/var/"):
        roots.add(str(root).removeprefix("/private"))
    elif str(root).startswith("/var/"):
        roots.add("/private" + str(root))
    root_pattern = re.compile(
        "(?:"
        + "|".join(re.escape(path) for path in sorted(roots, key=len, reverse=True))
        + r")(?![\w.-])"
    )

    def alias(match):
        return aliases.setdefault(match[0].lower(), f"<UUID:{len(aliases) + 1}>")

    def visit(value, path):
        if isinstance(value, dict):
            return {key: visit(value[key], (*path, key)) for key in sorted(value)}
        if isinstance(value, list):
            return [visit(item, (*path, index)) for index, item in enumerate(value)]
        timestamp = path == (*TURN_METADATA, "turn_started_at_unix_ms") or (
            path[:1] == ("input",) and path[2:] == (ITEM_METADATA, "create_time")
        )
        if timestamp and type(value) in (int, float):
            return type(value)(0)
        if not isinstance(value, str):
            return value
        if path == TURN_METADATA:
            try:
                decoded = json.loads(value)
            except json.JSONDecodeError:
                pass
            else:
                if isinstance(decoded, dict):
                    return json.dumps(visit(decoded, path), ensure_ascii=False)
        value = root_pattern.sub("<RUN>", value)
        if value.startswith("<environment_context>"):
            value = ENV_DATE.sub("<DATE>", value)
        if (
            path == ("prompt_cache_key",)
            or (path[:1] == ("client_metadata",) and path[-1] in IDENTITY_FIELDS)
            or (
                path[:1] == ("input",)
                and (
                    (len(path) == 3 and path[-1] in {"id", "call_id", "item_id"})
                    or path[2:] == (ITEM_METADATA, "turn_id")
                )
            )
        ):
            return UUID.sub(alias, value)
        if value.startswith("<spine_spawn_evidence "):
            return EXECUTION_REF.sub(
                lambda match: match[1] + UUID.sub(alias, match[2]), value
            )
        return value

    def bind_references(value):
        if isinstance(value, dict):
            return {key: bind_references(item) for key, item in value.items()}
        if isinstance(value, list):
            return [bind_references(item) for item in value]
        if isinstance(value, str):
            return UUID.sub(
                lambda match: aliases.get(match[0].lower(), match[0]), value
            )
        return value

    normalized = {
        address: visit(body, ()) for address, body in sorted(requests.items())
    }
    return {address: bind_references(body) for address, body in normalized.items()}


def differences(left, right, path=""):
    if type(left) is not type(right):
        yield path, "type changed"
    elif isinstance(left, dict):
        for key in sorted(left.keys() | right.keys()):
            child = path + "/" + key.replace("~", "~0").replace("/", "~1")
            if key not in left:
                yield child, "added"
            elif key not in right:
                yield child, "removed"
            else:
                yield from differences(left[key], right[key], child)
    elif isinstance(left, list):
        for index, (old, new) in enumerate(zip(left, right)):
            yield from differences(old, new, f"{path}/{index}")
        for index in range(min(len(left), len(right)), max(len(left), len(right))):
            yield f"{path}/{index}", "added" if index >= len(left) else "removed"
    elif left != right:
        yield path, "changed"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "baseline", type=Path, help="baseline codex-core integration executable"
    )
    parser.add_argument(
        "candidate", type=Path, help="candidate codex-core integration executable"
    )
    args = parser.parse_args()

    try:
        with TemporaryDirectory(prefix="spine-wire-") as directory:
            root = Path(directory).resolve()
            left = normalize(
                capture(args.baseline.resolve(strict=True), root / "baseline"),
                root / "baseline",
            )
            right = normalize(
                capture(args.candidate.resolve(strict=True), root / "candidate"),
                root / "candidate",
            )
        failed = False
        for address, body in left.items():
            for path, change in differences(body, right[address]):
                print(f"{address[0]}/{address[1]}/{address[2]} {path}: {change}")
                failed = True
        if failed:
            return 1
        print(f"{len(left)} Responses requests match across {len(CHANNELS)} channels")
        return 0
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
