---
name: corral-smartlist
description: Inspect and refresh Corral's LLM-powered active work-domain smart session list (`corral smartlist` / `corral sl`).
---

# corral smartlist

Group recent active Corral sessions into dynamic work domains across repositories and runtimes.

## Commands

```bash
corral smartlist list --json
corral smartlist list --format tsv
corral smartlist refresh --json
corral smartlist refresh --consolidate --force --json
corral smartlist status --json
corral smartlist reset --yes --json
```

Alias: `corral sl <subcommand>`.

## Notes

- `list` applies local 72-hour recency decay immediately and never blocks on LLM calls.
- `refresh` runs incremental assignment, unassigned buffer flush, dynamic split/collapse evaluation, and periodic consolidation under an advisory lock.
- State is stored under `~/.config/corral/smartlist/` (overridable with `CORRAL_SMARTLIST_STATE_DIR`).
