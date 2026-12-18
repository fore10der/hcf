# Updating

## Update the binary

```sh
cd /path/to/code-factory
git pull
cargo install --path .
```

## Update a running service

The LaunchAgent points at the executable path captured at install time. If
`cargo install` replaced the binary in place (same path), restart to pick it
up:

```sh
factory service restart
```

If the binary moved (different install prefix), re-install the service so
the plist is rewritten:

```sh
factory service install    # rewrites the plist and reloads the agent
```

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
