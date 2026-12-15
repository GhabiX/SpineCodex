#!/usr/bin/env python3
"""Generate sessions with v0.6.0 and cold-resume copies with a second app-server."""

import argparse
import hashlib
import json
import shutil
import sys
from dataclasses import dataclass
from pathlib import Path
from tempfile import TemporaryDirectory

from app_server import (
    PARTIAL,
    TREE_EVENT,
    app_server,
    input_texts,
    message,
    mock_provider,
)

RESUMED = "MIGRATION_COLD_RESUMED"
TREE_FIELDS = (
    "nodeId",
    "parentId",
    "kind",
    "status",
    "summary",
    "memorySummary",
    "spawnOutcome",
)
DIRECTIONS = ("LEFT", "RIGHT")
ASSIGNMENTS = {side: f"MIGRATION_SPAWN_{side}_ASSIGNMENT" for side in DIRECTIONS}
MEMORIES = {side: f"MIGRATION_SPAWN_{side}_MEMORY" for side in DIRECTIONS}
CHILD_ONLY = {side: f"MIGRATION_SPAWN_{side}_CHILD_ONLY" for side in DIRECTIONS}


def tool(call_id, name, **arguments):
    return [
        {
            "type": "function_call",
            "call_id": call_id,
            "namespace": "spine",
            "name": name,
            "arguments": json.dumps(arguments),
        }
    ]


@dataclass(frozen=True)
class Case:
    active: str | None
    prompts: tuple
    replies: tuple
    retained: tuple
    excluded: tuple = ()


CASES = {
    "ordinary": Case(
        None,
        ("MIGRATION_ORDINARY_PROMPT",),
        ([message("MIGRATION_ORDINARY_ANSWER")],),
        ("MIGRATION_ORDINARY_PROMPT", "MIGRATION_ORDINARY_ANSWER"),
    ),
    "active": Case(
        "1.1",
        ("MIGRATION_ACTIVE_PROMPT",),
        (
            tool("active-open", "open", summary="Active scope"),
            [message("MIGRATION_ACTIVE_DETAIL")],
        ),
        ("MIGRATION_ACTIVE_PROMPT", "MIGRATION_ACTIVE_DETAIL"),
    ),
    "closed": Case(
        "1",
        ("Open closed specimen", "Close with the retained result"),
        (
            tool("closed-open", "open", summary="Closed scope"),
            [message("MIGRATION_CLOSED_LOCAL")],
            tool("closed-close", "close", memory="MIGRATION_CLOSED_MEMORY"),
            [message("MIGRATION_CLOSED_ANSWER")],
        ),
        ("MIGRATION_CLOSED_MEMORY", "MIGRATION_CLOSED_ANSWER"),
        ("MIGRATION_CLOSED_LOCAL",),
    ),
    "nested": Case(
        "1.1.2",
        ("Open outer scope", "Open first inner scope", "Move to the sibling scope"),
        (
            tool("outer-open", "open", summary="Outer scope"),
            [message("MIGRATION_NESTED_OUTER")],
            tool("inner-open", "open", summary="First inner scope"),
            [message("MIGRATION_NESTED_LOCAL")],
            tool(
                "inner-next",
                "next",
                memory="MIGRATION_NESTED_MEMORY",
                summary="Second inner scope",
            ),
            [message("MIGRATION_NESTED_ACTIVE")],
        ),
        (
            "MIGRATION_NESTED_OUTER",
            "MIGRATION_NESTED_MEMORY",
            "MIGRATION_NESTED_ACTIVE",
        ),
        ("MIGRATION_NESTED_LOCAL",),
    ),
    "spawn": Case(
        "1",
        ("Run two assignments in parallel",),
        (
            tool(
                "migration-spawn",
                "spawn",
                tasks=[
                    {
                        "summary": side.title(),
                        "prompt": f"{marker}\nShared blackboard: ./blackboard",
                    }
                    for side, marker in ASSIGNMENTS.items()
                ],
            ),
            [message("MIGRATION_SPAWN_ANSWER")],
        ),
        (*MEMORIES.values(), *ASSIGNMENTS.values(), "MIGRATION_SPAWN_ANSWER"),
        tuple(CHILD_ONLY.values()),
    ),
    "compact": Case(
        "2",
        ("Write content to compact",),
        (
            [message("MIGRATION_COMPACT_PREVIOUS_DETAIL")],
            [message("MIGRATION_COMPACT_MEMORY")],
        ),
        ("MIGRATION_COMPACT_MEMORY",),
        ("MIGRATION_COMPACT_PREVIOUS_DETAIL",),
    ),
    "fork": Case(
        "1.1",
        ("MIGRATION_FORK_PREFIX_PROMPT", "MIGRATION_FORK_SUFFIX_PROMPT"),
        (
            tool("prefix-open", "open", summary="Fork prefix scope"),
            [message("MIGRATION_FORK_PREFIX_DETAIL")],
            tool("suffix-open", "open", summary="Fork suffix scope"),
            [message("MIGRATION_FORK_SUFFIX_DETAIL")],
        ),
        ("MIGRATION_FORK_PREFIX_PROMPT", "MIGRATION_FORK_PREFIX_DETAIL"),
        (
            "MIGRATION_FORK_SUFFIX_PROMPT",
            "MIGRATION_FORK_SUFFIX_DETAIL",
            "Fork suffix scope",
        ),
    ),
    "interrupted": Case(
        "1.1",
        ("Open a scope before interruption", "Interrupt this turn"),
        (
            tool("interrupt-open", "open", summary="Interrupted scope"),
            [message("MIGRATION_INTERRUPTED_DETAIL")],
            None,
        ),
        ("MIGRATION_INTERRUPTED_DETAIL",),
        (PARTIAL,),
    ),
}


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def tree(rpc, thread_id, case, start=0):
    if case.active is None:
        require(
            not any(
                event["method"] == TREE_EVENT
                and event["params"]["threadId"] == thread_id
                for event in rpc.notifications
            ),
            "unexpected Spine tree with Spine disabled",
        )
        return None
    rpc.notification(TREE_EVENT, thread_id, start)
    snapshot = next(
        event["params"]
        for event in reversed(rpc.notifications)
        if event["method"] == TREE_EVENT and event["params"]["threadId"] == thread_id
    )
    require(
        snapshot["activeNodeId"] == case.active,
        f"expected active node {case.active}, got {snapshot['activeNodeId']}",
    )
    return {
        "nodes": [
            tuple(node.get(key) for key in TREE_FIELDS) for node in snapshot["nodes"]
        ],
        "settled_calls": snapshot.get("settledSpawnCallIds", []),
        "settled_threads": snapshot.get("settledSpawnThreadIds", []),
    }


def generate(binary, root, name, case):
    spawn = name == "spawn"
    children = (
        {
            marker: (
                tool(f"{side}-open", "open", summary=CHILD_ONLY[side]),
                tool(f"{side}-close", "close", memory=f"{CHILD_ONLY[side]}_NOTE"),
                [message(MEMORIES[side])],
            )
            for side, marker in ASSIGNMENTS.items()
        }
        if spawn
        else {}
    )
    spine = case.active is not None
    with mock_provider("generate", case.replies, children) as provider:
        with app_server(binary, root, provider, spine=spine, spawn=spawn) as (
            rpc,
            workspace,
        ):
            if spawn:
                (workspace / "blackboard").mkdir()
            thread = rpc.call(
                "thread/start",
                cwd=str(workspace),
                historyMode="legacy",
                baseInstructions="Use only the synthetic migration test data.",
            )["thread"]
            thread_id = thread["id"]
            for index, prompt in enumerate(case.prompts):
                interrupt = (
                    provider.finish_stream
                    if name == "interrupted" and index == 1
                    else None
                )
                turn = rpc.turn(thread_id, prompt, interrupt)
            if name == "compact":
                start = len(rpc.notifications)
                rpc.call("thread/compact/start", threadId=thread_id)
                rpc.notification(
                    "turn/completed",
                    thread_id,
                    start,
                    lambda event: event["turn"]["status"] == "completed",
                )
            if name == "fork":
                rpc.notification(
                    TREE_EVENT,
                    thread_id,
                    match=lambda event: event["activeNodeId"] == "1.1.1",
                )
                thread = rpc.call(
                    "thread/fork",
                    threadId=thread_id,
                    beforeTurnId=turn["id"],
                    cwd=str(workspace),
                )["thread"]
                require(thread["id"] != thread_id, "fork reused the source thread ID")
            snapshot = tree(rpc, thread["id"], case)
        if spawn:
            require(
                any(
                    event["method"] == TREE_EVENT
                    and event["params"]["threadId"] == thread_id
                    and event["params"].get("settledSpawnCallIds")
                    == ["migration-spawn"]
                    for event in rpc.notifications
                ),
                "missing settled spawn call event",
            )
            child_ids = snapshot["settled_threads"]
            request_ids = {request_id for request_id, _ in provider.requests} - {
                thread_id
            }
            require(
                len(child_ids) == 2 and set(child_ids) == request_ids,
                "incorrect settled child IDs",
            )
    return thread, snapshot


def session_hashes(directory):
    paths = sorted(directory.rglob("rollout-*.jsonl"))
    hashes = {}
    for path in paths:
        with path.open("rb") as stream:
            hashes[path.relative_to(directory)] = hashlib.file_digest(
                stream, "sha256"
            ).hexdigest()
    return hashes


def resume(binary, root, name, case, sessions, source_path, thread_id, expected_tree):
    spine = case.active is not None
    with mock_provider("resume", ([message(RESUMED)],), {}) as provider:
        shutil.copytree(sessions, root / "codex" / "sessions")
        target = root / "codex" / "sessions" / source_path
        with app_server(binary, root, provider, spine=spine, spawn=name == "spawn") as (
            rpc,
            workspace,
        ):
            thread = rpc.call(
                "thread/resume",
                threadId=thread_id,
                path=str(target),
                cwd=str(workspace),
            )["thread"]
            require(thread["id"] == thread_id, "resumed a different thread ID")
            require(
                thread.get("path")
                and Path(thread["path"]).resolve() == target.resolve(),
                "resumed a different rollout",
            )
            if name == "interrupted":
                require(
                    thread["turns"] and thread["turns"][-1]["status"] == "interrupted",
                    "interrupted turn was not restored",
                )
            recovered = tree(rpc, thread_id, case)
            require(
                recovered == expected_tree,
                "the resumed tree differs from the v0.6.0 tree",
            )
            require(not provider.requests, "resume sampled before continuation")
            rpc.turn(thread_id, "Continue this saved session")
            if not spine:
                tree(rpc, thread_id, case)

        require(
            len(provider.requests) == 1,
            f"expected one continuation request, got {len(provider.requests)}",
        )
        request_id, body = provider.requests[0]
        require(
            request_id == thread_id, "continuation request belongs to another thread"
        )
        texts = input_texts(body["input"])
        for marker in case.retained:
            count = sum(text.count(marker) for text in texts)
            require(
                count == 1,
                f"expected one {marker} in the continuation request, got {count}",
            )
        encoded_input = json.dumps(body["input"])
        for marker in case.excluded:
            require(
                marker not in encoded_input,
                f"{marker} leaked into the continuation request",
            )

    with target.open(encoding="utf-8") as stream:
        records = (json.loads(line) for line in stream)
        assistant_items = [
            record["payload"]
            for record in records
            if record["type"] == "response_item"
            and record["payload"].get("role") == "assistant"
        ]
    require(
        input_texts(assistant_items).count(RESUMED) == 1,
        "continuation reply missing from the copied rollout",
    )


def check_case(baseline, candidate, root, name):
    case = CASES[name]
    original = root / "generate"
    sessions = original / "codex" / "sessions"
    thread, snapshot = generate(baseline, original, name, case)
    source_path = Path(thread["path"]).resolve().relative_to(sessions.resolve())
    originals = session_hashes(sessions)
    count = {"spawn": 3, "fork": 2}.get(name, 1)
    require(
        source_path in originals and len(originals) == count,
        f"expected {count} v0.6.0 rollouts including the resume target, got {len(originals)}",
    )
    try:
        resume(
            candidate,
            root / "resume",
            name,
            case,
            sessions,
            source_path,
            thread["id"],
            snapshot,
        )
    finally:
        require(session_hashes(sessions) == originals, "v0.6.0 source rollouts changed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "baseline",
        type=Path,
        help="codex-app-server executable built from SpineCodex v0.6.0",
    )
    parser.add_argument(
        "candidate", type=Path, help="candidate codex-app-server executable"
    )
    parser.add_argument(
        "--case", choices=CASES, action="append", help="run only the selected cases"
    )
    args = parser.parse_args()

    case = "setup"
    try:
        baseline = args.baseline.resolve(strict=True)
        candidate = args.candidate.resolve(strict=True)
        with TemporaryDirectory(prefix="spine-history-") as directory:
            for case in dict.fromkeys(args.case or CASES):
                check_case(baseline, candidate, Path(directory).resolve() / case, case)
                print(f"{case}: cold resume and continuation passed", flush=True)
    except (OSError, ValueError, RuntimeError, KeyError, IndexError) as error:
        print(f"{case}: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
