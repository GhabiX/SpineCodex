# Verify a Spine migration

Use Python 3.11 or newer. Build from the SpineCodex `v0.6.0` tag and from the
candidate commit in separate worktrees. In each worktree's `codex-rs` directory,
run these commands. Keep the two Cargo target directories separate.

```sh
cargo test --locked -p codex-core --test all --no-run
cargo build --locked -p codex-app-server --bin codex-app-server
```

The first command prints the path to the Core integration test executable
(`all-<hash>`). The second builds the debug `codex-app-server` executable.
Pass the corresponding executable paths to each script from this checkout.

## Compare model requests

```sh
python3 scripts/spine_migration/wire.py "$baseline_core_test" "$candidate_core_test"
```

The script explicitly runs the ignored `spine_e2_capture` test once per
executable. It compares the ten Responses request bodies by scenario, channel,
and index. The six channels cover Fold, cold Resume, and the start, two
children, and return of Spawn. The comparison preserves array order and JSON
types. It normalizes the isolated run path, generated environment date and
timestamps, and observed UUIDs. UUID aliases preserve references across
requests. A mismatch prints the request address and JSON pointer.

## Resume histories created by v0.6.0

```sh
python3 scripts/spine_migration/history.py "$v060_app_server" "$candidate_app_server"
```

The script exercises ordinary history with Spine disabled, an active branch,
a closed branch, nested branches, Spawn, compaction, a fork, and an interrupted
turn. It generates each history through the v0.6.0 stdio API, then resumes a copy
in a separate app-server process. Each case checks thread identity, recovered
tree state, the first continuation request, and the persisted assistant reply.
The interrupted case also checks the restored turn status. Use `--case NAME`
to run a subset.

Both scripts use fresh Codex homes and loopback model providers. They remove
the temporary run directories when they exit. Pass the baseline executable
twice for a control run.
