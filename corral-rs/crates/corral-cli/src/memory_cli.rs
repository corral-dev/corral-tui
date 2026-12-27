//! Agent-friendly CLI for Coco's daemon-owned personal memory (`corral memory ...`).

use anyhow::Result;
use clap::Subcommand;
use corral_core::coco_memory::{
    now_unix_ms, CocoMemoryStore, MemoryKind, MemoryListFilter, MemoryRecord, MemoryUpsert,
};
use serde_json::json;

#[derive(Debug, Subcommand)]
pub enum MemoryCommands {
    /// Save or update a personal memory (idempotent when --id is given)
    Remember {
        /// Concise fact, preference, or note to remember
        content: String,
        /// Stable key/ID for in-place updates (e.g. user.name, pref.coffee)
        #[arg(long)]
        id: Option<String>,
        /// Memory kind: profile, preference, fact, decision, person, note
        #[arg(long, default_value = "fact")]
        kind: String,
        /// Always render this memory into Coco's Core Memory block
        #[arg(long, conflicts_with = "unpinned")]
        pinned: bool,
        /// Keep out of Core Memory (still searchable via `corral memory search`)
        #[arg(long, conflicts_with = "pinned")]
        unpinned: bool,
        /// Comma-separated tags
        #[arg(long = "tag", value_delimiter = ',')]
        tags: Vec<String>,
        /// Optional TTL in days before automatic expiration
        #[arg(long)]
        ttl_days: Option<u64>,
        /// Actor recorded in audit log
        #[arg(long, default_value = "coco-agent")]
        actor: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Soft-delete a memory by ID
    Forget {
        id: String,
        #[arg(long, default_value = "coco-agent")]
        actor: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// List stored Coco memories
    List {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        pinned: bool,
        #[arg(long)]
        include_deleted: bool,
        #[arg(short = 'n', long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Search Coco memories by keywords (English + CJK)
    Search {
        query: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Show a single memory by ID
    Get {
        id: String,
        #[arg(long)]
        include_deleted: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Inspect append-only memory audit trail
    Audit {
        #[arg(long)]
        id: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
    /// Re-render Coco's derived AGENTS.md from memory.sqlite3
    Render {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compact: bool,
    },
}

pub fn run_memory_command(sub: MemoryCommands) -> Result<()> {
    match sub {
        MemoryCommands::Remember {
            content,
            id,
            kind,
            pinned,
            unpinned,
            tags,
            ttl_days,
            actor,
            json: as_json,
            compact,
        } => {
            let parsed_kind = MemoryKind::parse(&kind)?;
            let pin_override = if pinned {
                Some(true)
            } else if unpinned {
                Some(false)
            } else {
                None
            };
            let expires_at = ttl_days.map(|days| now_unix_ms() + (days as i64) * 86_400_000);
            let mut store = CocoMemoryStore::open_default()?;
            let rec = store.upsert(MemoryUpsert {
                id,
                kind: parsed_kind,
                pinned: pin_override,
                content,
                tags,
                source: "agent".to_string(),
                actor,
                expires_at,
                expected_revision: None,
            })?;
            if as_json || compact {
                emit_json(&json!({ "ok": true, "memory": rec }), compact);
            } else {
                println!(
                    "Saved memory `{}` (kind={}, pinned={}, rev={}): {}",
                    rec.id,
                    rec.kind.as_str(),
                    rec.pinned,
                    rec.revision,
                    rec.content
                );
            }
            Ok(())
        }
        MemoryCommands::Forget {
            id,
            actor,
            json: as_json,
            compact,
        } => {
            let mut store = CocoMemoryStore::open_default()?;
            let deleted = store.delete(&id, &actor)?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": true, "id": id, "deleted": deleted }),
                    compact,
                );
            } else if deleted {
                println!("Forgot memory `{id}`.");
            } else {
                println!("Memory `{id}` was not found or already deleted.");
            }
            Ok(())
        }
        MemoryCommands::List {
            kind,
            pinned,
            include_deleted,
            limit,
            json: as_json,
            compact,
        } => {
            let parsed_kind = kind.as_deref().map(MemoryKind::parse).transpose()?;
            let store = CocoMemoryStore::open_default()?;
            let items = store.list(&MemoryListFilter {
                kind: parsed_kind,
                pinned_only: pinned,
                include_deleted,
                include_expired: false,
                limit,
            })?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": true, "count": items.len(), "memories": items }),
                    compact,
                );
            } else {
                print_memory_list(&items);
            }
            Ok(())
        }
        MemoryCommands::Search {
            query,
            kind,
            limit,
            json: as_json,
            compact,
        } => {
            let parsed_kind = kind.as_deref().map(MemoryKind::parse).transpose()?;
            let store = CocoMemoryStore::open_default()?;
            let items = store.search(&query, parsed_kind, limit)?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": true, "query": query, "count": items.len(), "memories": items }),
                    compact,
                );
            } else {
                print_memory_list(&items);
            }
            Ok(())
        }
        MemoryCommands::Get {
            id,
            include_deleted,
            json: as_json,
            compact,
        } => {
            let store = CocoMemoryStore::open_default()?;
            let rec = store.get(&id, include_deleted)?;
            if as_json || compact {
                emit_json(&json!({ "ok": rec.is_some(), "memory": rec }), compact);
            } else if let Some(r) = rec {
                print_memory_list(&[r]);
            } else {
                println!("Memory `{id}` not found.");
            }
            Ok(())
        }
        MemoryCommands::Audit {
            id,
            limit,
            json: as_json,
            compact,
        } => {
            let store = CocoMemoryStore::open_default()?;
            let entries = store.audit_log(id.as_deref(), limit)?;
            if as_json || compact {
                emit_json(
                    &json!({ "ok": true, "count": entries.len(), "entries": entries }),
                    compact,
                );
            } else if entries.is_empty() {
                println!("No memory audit entries.");
            } else {
                for e in entries {
                    println!(
                        "#{} [{}] {} {} by {}",
                        e.seq, e.timestamp_ms, e.action, e.memory_id, e.actor
                    );
                }
            }
            Ok(())
        }
        MemoryCommands::Render {
            json: as_json,
            compact,
        } => {
            let store = CocoMemoryStore::open_default()?;
            let report = store.sync_workspace_agents_md()?;
            if as_json || compact {
                emit_json(&json!({ "ok": true, "report": report }), compact);
            } else {
                println!(
                    "Rendered {} ({}/{} active memories).",
                    report.agents_md_path, report.rendered_count, report.total_active
                );
            }
            Ok(())
        }
    }
}

fn print_memory_list(items: &[MemoryRecord]) {
    if items.is_empty() {
        println!("No memories found.");
        return;
    }
    let now_ms = now_unix_ms();
    for r in items {
        let tier = if r.pinned { " [core]" } else { " [recall]" };
        let ttl = r
            .expires_at
            .map(|exp| {
                let rem_ms = exp.saturating_sub(now_ms);
                let days = rem_ms / 86_400_000;
                if days >= 1 {
                    format!(" [ttl:{days}d]")
                } else {
                    let hours = (rem_ms / 3_600_000).max(1);
                    format!(" [ttl:{hours}h]")
                }
            })
            .unwrap_or_default();
        let del = if r.deleted_at.is_some() {
            " [deleted]"
        } else {
            ""
        };
        println!(
            "- `{}` ({}{}{}{} rev={}): {}",
            r.id,
            r.kind.as_str(),
            tier,
            ttl,
            del,
            r.revision,
            r.content
        );
    }
}

fn emit_json(val: &serde_json::Value, compact: bool) {
    if compact {
        println!("{}", serde_json::to_string(val).unwrap_or_default());
    } else {
        println!("{}", serde_json::to_string_pretty(val).unwrap_or_default());
    }
}
