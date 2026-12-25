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

## Storage default and existing services

The default Factory home is `~/.factory/` on both macOS and Linux; a nonempty
`FACTORY_HOME` overrides it directly. Upgrading does not migrate existing
data or rewrite a service definition. An installed LaunchAgent or systemd
user unit keeps the `FACTORY_HOME` recorded at install time (and on macOS its
recorded log paths), while the upgraded CLI defaults to `~/.factory/` unless
`FACTORY_HOME` is set.

To keep using legacy storage, set `FACTORY_HOME` explicitly for CLI commands
and reinstall the service with the same value:

```sh
FACTORY_HOME=/path/to/old/factory factory service install
```

To move data to the new default manually, follow
[Migrating existing installations](installation.md#migrating-existing-installations),
then reinstall the service with `FACTORY_HOME` unset so the plist/unit records
the new root.

## What happens to in-flight work

- Queued tasks survive updates untouched.
- If the worker is killed while a task is running, that task is marked
  failed with outcome `interrupted` when the next worker starts; it is
  never silently re-run. Inspect it with `factory show <TASK>` and
  `factory history <TASK>`, then resubmit if desired.

## Rotating credentials

In the default native backend, `factory secrets set <NAME>` updates the OS
credential entry. In the optional env backend (`[secrets] backend = "env"`),
edit the owner-only `0600` `env_file` directly or change the variable in the
worker's process environment. Executors resolve allowlisted secrets
immediately before each spawn (and notifications resolve on delivery), so
the next task picks up the new env-file or native value without reinstalling
the service. Changes to the worker's process environment or service
settings still require `factory service restart`.

Switching backends is manual and lazy: env mode never reads or modifies
native credentials, so rolling back to `backend = "native"` preserves any
existing native entries. Do not delete native credentials as part of moving
to env; keep them until rollback is no longer needed.

## Schema

The SQLite schema is versioned (`schema_version` table, currently v1). MVP
migrations are additive; no downgrade path is provided.
