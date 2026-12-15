import json
import tempfile
import unittest
from pathlib import Path

from wire import differences, normalize, read_requests

PARENT = ("spawn", "parent-start", 0)
CHILD = ("spawn", "child-first", 0)
LITERAL = "ffffffff-ffff-4fff-8fff-ffffffffffff"


def spawn_requests(root, parent_id, child_id, parent_reference):
    return {
        PARENT: {"client_metadata": {"thread_id": parent_id}, "input": []},
        CHILD: {
            "client_metadata": {
                "thread_id": child_id,
                "x-codex-parent-thread-id": parent_reference,
            },
            "input": [
                {
                    "content": [
                        {
                            "text": f"Workspace {root}/work, parent {parent_id}, literal {LITERAL}"
                        }
                    ]
                }
            ],
        },
    }


class WireTest(unittest.TestCase):
    def test_normalizes_generated_ids_and_paths_together(self):
        one = "00000000-0000-4000-8000-000000000001"
        two = "00000000-0000-4000-8000-000000000002"
        three = "00000000-0000-4000-8000-000000000003"
        four = "00000000-0000-4000-8000-000000000004"
        first, second = Path("/tmp/old"), Path("/tmp/new")
        baseline = normalize(spawn_requests(first, one, two, one), first)
        candidate = normalize(spawn_requests(second, three, four, three), second)
        self.assertEqual(baseline, candidate)
        text = candidate[CHILD]["input"][0]["content"][0]["text"]
        parent_alias = candidate[PARENT]["client_metadata"]["thread_id"]
        self.assertIn(f"parent {parent_alias}, literal {LITERAL}", text)

        inconsistent = normalize(spawn_requests(second, three, four, four), second)
        self.assertIn(
            ("/client_metadata/x-codex-parent-thread-id", "changed"),
            differences(baseline[CHILD], inconsistent[CHILD]),
        )

    def test_distinguishes_booleans_from_numbers(self):
        self.assertEqual(
            list(differences({"store": False}, {"store": 0})),
            [("/store", "type changed")],
        )

    def test_preserves_tool_order(self):
        left = {"tools": [{"name": "open"}, {"name": "close"}]}
        right = {"tools": list(reversed(left["tools"]))}
        self.assertEqual(
            list(differences(left, right)),
            [("/tools/0/name", "changed"), ("/tools/1/name", "changed")],
        )

    def test_rejects_incomplete_capture(self):
        with tempfile.TemporaryDirectory() as directory:
            capture = Path(directory) / "requests.json"
            capture.write_text(
                json.dumps(
                    [
                        {
                            "scenario": "fold",
                            "channel": "root",
                            "index": 0,
                            "body": {"input": []},
                        }
                    ]
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "missing requests"):
                read_requests(capture)
