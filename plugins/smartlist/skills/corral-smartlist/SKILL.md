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

- `list` uses a 36-hour focus window by default, widening to recent history on idle hosts. It never blocks on LLM calls.
- Read `data.sections` in server order, including an empty array. `kind` identifies `pinned_active`, `topic` or `other`. Other combines new and unassigned sessions. Never append legacy buckets to the sections; use them only when `sections` is absent.
- `refresh` runs incremental assignment, unassigned buffer flush, dynamic split/collapse evaluation, and periodic consolidation under an advisory lock.
- State is stored under `~/.config/corral/smartlist/` (overridable with `CORRAL_SMARTLIST_STATE_DIR`).
