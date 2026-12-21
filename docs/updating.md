# Updating

## Update the binary

```sh
cd /path/to/code-factory
git pull
cargo install --path .
```

## Update a running service

The background service points at the executable path captured at install
time: the macOS LaunchAgent plist (`com.codefactory.worker`) or the Linux
systemd user unit (`factory-worker.service`). If `cargo install` replaced
the binary in place (same path), restart to pick it up:

```sh
factory service restart
```

If the binary moved (different install prefix), reinstall the service so
the definition is rewritten and reloaded without duplicate units/workers:

```sh
factory service install    # rewrites the plist/unit and reloads it
```

Platform guides: [macOS installation](installation-macos.md) and
[Linux installation](installation-linux.md).

## What happens to in-flight work

- Queued tasks survive updates untouched.
- If the worker is killed while a task is running, that task is marked
  failed with outcome `interrupted` when the next worker starts; it is
  never silently re-run. Inspect it with `factory show <TASK>` and
  `factory history <TASK>`, then resubmit if desired.

## Rotating credentials

`factory secrets set <NAME>` updates the native credential entry. Executors
resolve allowlisted secrets immediately before each spawn, so the next task
picks up the new value without reinstalling or restarting the service.

## Schema

The SQLite schema is versioned (`schema_version` table, currently v1). MVP
migrations are additive; no downgrade path is provided.
