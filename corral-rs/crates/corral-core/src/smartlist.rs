//! Shared SmartList domain types, SWR snapshot persistence, and pure sidebar projection
//! engine consumed by `corral-tui` and reusable across other Corral surfaces.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const OPTIMISTIC_STAGING_RECENCY_SECS: f64 = 300.0;
pub const FRESH_NEW_STAGING_RECENCY_SECS: f64 = 120.0;
pub const SMART_GROUP_PREVIEW_LIMIT: usize = 3;
pub const SMART_DEFAULT_EXPANDED_GROUP_COUNT: usize = 4;

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn default_schema_version() -> u32 {
    1
}

fn default_ttl_seconds() -> f64 {
    129600.0
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmartListMember {
    pub key: String,
    #[serde(rename = "ref", default, deserialize_with = "null_as_default")]
    pub ref_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub title: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub runtime: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub mtime: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub effective_active_at: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub live: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub attention_kind: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub project: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmartListGroup {
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub desc: String,
    #[serde(default)]
    pub parent_domain_id: Option<String>,
    #[serde(default)]
    pub parent_domain_name: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub locked_name: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub last_active_at: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub session_count: usize,
    #[serde(default, deserialize_with = "null_as_default")]
    pub sessions: Vec<SmartListMember>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmartListFailureState {
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub failed_at: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub cooldown_until: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub consecutive_failures: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmartListSnapshot {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default, deserialize_with = "null_as_default")]
    pub revision: i64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub generated_at: f64,
    #[serde(default = "default_ttl_seconds")]
    pub session_ttl_seconds: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub staging_new: Vec<SmartListMember>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub groups: Vec<SmartListGroup>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub fallback_recent: Vec<SmartListMember>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub pinned_active: Vec<SmartListMember>,
    #[serde(default)]
    pub failure_state: Option<SmartListFailureState>,
}

/// Checks whether an enabled plugin provides the `smartlist.` RPC namespace.
pub fn is_smartlist_available() -> bool {
    crate::plugins::resolve_remote_namespace_plugin("smartlist.").is_some()
}

/// Default disk path for the SWR SmartList snapshot cache.
pub fn cached_snapshot_path() -> PathBuf {
    crate::paths::cache_dir().join("smartlist-tui-snapshot.json")
}

/// Loads a persisted `SmartListSnapshot` from `path` for instant frame-0 SWR hydration.
pub fn load_cached_snapshot_from(path: &Path) -> Option<SmartListSnapshot> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Loads the last persisted `SmartListSnapshot` for instant frame-0 SWR hydration.
pub fn load_cached_snapshot() -> Option<SmartListSnapshot> {
    load_cached_snapshot_from(&cached_snapshot_path())
}

/// Atomically persists a `SmartListSnapshot` to `path`.
pub fn save_cached_snapshot_to(path: &Path, snapshot: &SmartListSnapshot) {
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(snapshot) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Atomically persists the latest `SmartListSnapshot` for frame-0 hydration on next launch.
pub fn save_cached_snapshot(snapshot: &SmartListSnapshot) {
    save_cached_snapshot_to(&cached_snapshot_path(), snapshot);
}

/// Lightweight live-session metadata needed by the pure SmartList projection engine.
#[derive(Clone, Debug)]
pub struct SmartCandidate {
    pub key: String,
    pub mtime: f64,
    pub live: bool,
    pub has_first_user_msg: bool,
}

/// Localized labels for synthetic SmartList sections.
#[derive(Clone, Copy, Debug)]
pub struct SmartSectionLabels<'a> {
    pub staging: &'a str,
    pub pinned_active: &'a str,
    pub fallback: &'a str,
}

/// A projected SmartList section ready for UI row rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedSmartSection {
    pub id: String,
    pub title: String,
    pub is_staging: bool,
    pub is_pinned_active: bool,
    pub is_smart_group: bool,
    pub keys: Vec<String>,
    pub collapsed: bool,
    pub show_all: bool,
    pub display_count: usize,
}

/// Mutable ordering & expansion state persisted across rebuilds.
pub struct SmartProjectionState<'a> {
    pub group_order: &'a mut Vec<(String, f64)>,
    pub member_order: &'a mut Vec<(String, f64)>,
    pub section_collapsed: &'a mut HashMap<String, bool>,
    pub expanded_full_groups: &'a mut HashSet<String>,
}

/// Registers an unseen entry in a first-seen stable order vector.
///
/// If an entry was previously seeded with a `0.0` placeholder timestamp, re-seats it once
/// a real positive timestamp arrives instead of pinning it permanently at the end.
pub fn register_first_seen(
    order: &mut Vec<(String, f64)>,
    id: &str,
    time: f64,
    preserve_input_order: bool,
) {
    if let Some(pos) = order.iter().position(|(existing, _)| existing == id) {
        if order[pos].1 <= 0.0 && time > 0.0 {
            order.remove(pos);
        } else {
            return;
        }
    }
    if preserve_input_order {
        order.push((id.to_string(), time));
        return;
    }
    let pos = order
        .iter()
        .position(|(_, existing_t)| *existing_t < time)
        .unwrap_or(order.len());
    order.insert(pos, (id.to_string(), time));
}

/// Migrates a provisional session key to its canonical key inside a stable order table.
pub fn migrate_order_key(order: &mut Vec<(String, f64)>, old_key: &str, new_key: &str) {
    if old_key.is_empty() || new_key.is_empty() || old_key == new_key {
        return;
    }
    let new_exists = order.iter().any(|(k, _)| k == new_key);
    if new_exists {
        order.retain(|(k, _)| k != old_key);
    } else if let Some(entry) = order.iter_mut().find(|(k, _)| k == old_key) {
        entry.0 = new_key.to_string();
    }
}

/// Rewrites provisional member keys inside an in-memory `SmartListSnapshot`.
/// Returns `true` if any member key changed.
pub fn migrate_snapshot_key(
    snapshot: &mut SmartListSnapshot,
    old_key: &str,
    new_key: &str,
) -> bool {
    if old_key.is_empty() || new_key.is_empty() || old_key == new_key {
        return false;
    }
    let mut changed = false;
    let mut rewrite = |list: &mut Vec<SmartListMember>| {
        let has_new = list.iter().any(|m| m.key == new_key);
        if has_new {
            let before = list.len();
            list.retain(|m| m.key != old_key);
            if list.len() != before {
                changed = true;
            }
            return;
        }
        for m in list.iter_mut() {
            if m.key == old_key {
                m.key = new_key.to_string();
                if m.ref_id == old_key {
                    m.ref_id = new_key.to_string();
                }
                changed = true;
            }
        }
    };
    rewrite(&mut snapshot.staging_new);
    rewrite(&mut snapshot.pinned_active);
    rewrite(&mut snapshot.fallback_recent);
    for g in &mut snapshot.groups {
        rewrite(&mut g.sessions);
    }
    changed
}

/// Projects a `SmartListSnapshot` and filtered live candidates into ordered,
/// collapse/preview-resolved sections shared across clients.
///
/// `resolve_fallback` is invoked for non-live snapshot members when fallback entries are
/// allowed; returning `Some(mtime)` accepts the member into the section (letting the caller
/// apply runtime/project filters and record its fallback display model).
#[allow(clippy::too_many_arguments)]
pub fn project_smart_sections<F>(
    snapshot: Option<&SmartListSnapshot>,
    live_candidates: &[SmartCandidate],
    tombstones: &HashSet<String>,
    open_pane_keys: &HashSet<&str>,
    recent_created_keys: &HashSet<String>,
    has_scope: bool,
    now: f64,
    labels: SmartSectionLabels<'_>,
    state: &mut SmartProjectionState<'_>,
    mut resolve_fallback: F,
) -> Vec<ProjectedSmartSection>
where
    F: FnMut(&SmartListMember) -> Option<f64>,
{
    let live_by_key: HashMap<&str, &SmartCandidate> = live_candidates
        .iter()
        .map(|c| (c.key.as_str(), c))
        .collect();
    let mut fallback_mtimes: HashMap<String, f64> = HashMap::new();

    struct RawSection {
        id: String,
        title: String,
        is_staging: bool,
        is_pinned_active: bool,
        is_smart_group: bool,
        keys: Vec<String>,
    }

    let mut sections: Vec<RawSection> = Vec::new();

    if let Some(snapshot) = snapshot {
        let mut seen: HashSet<String> = HashSet::new();

        let mut resolve_members = |members: &[SmartListMember],
                                   allow_fallback: bool,
                                   fb_mtimes: &mut HashMap<String, f64>|
         -> Vec<String> {
            let mut out = Vec::new();
            for m in members {
                if tombstones.contains(&m.key)
                    || (!m.ref_id.is_empty() && tombstones.contains(&m.ref_id))
                {
                    continue;
                }
                if !seen.insert(m.key.clone()) {
                    continue;
                }
                if live_by_key.contains_key(m.key.as_str()) {
                    out.push(m.key.clone());
                } else if allow_fallback {
                    if let Some(mtime) = resolve_fallback(m) {
                        fb_mtimes.insert(m.key.clone(), mtime);
                        out.push(m.key.clone());
                    }
                }
            }
            out
        };

        let mut staging_keys = resolve_members(&snapshot.staging_new, false, &mut fallback_mtimes);
        let pinned_keys = resolve_members(&snapshot.pinned_active, true, &mut fallback_mtimes);

        let mut ordered_groups: Vec<(f64, usize, RawSection)> = Vec::new();
        for (idx, group) in snapshot.groups.iter().enumerate() {
            let keys = resolve_members(&group.sessions, true, &mut fallback_mtimes);
            if !keys.is_empty() {
                let last_active = keys
                    .iter()
                    .filter_map(|k| {
                        live_by_key
                            .get(k.as_str())
                            .map(|c| c.mtime)
                            .or_else(|| fallback_mtimes.get(k).copied())
                    })
                    .fold(group.last_active_at, f64::max);
                ordered_groups.push((
                    last_active,
                    idx,
                    RawSection {
                        id: format!("smart.group.{}", group.id),
                        title: if group.name.is_empty() {
                            group.id.clone()
                        } else {
                            group.name.clone()
                        },
                        is_staging: false,
                        is_pinned_active: false,
                        is_smart_group: true,
                        keys,
                    },
                ));
            }
        }

        let fallback_keys = resolve_members(&snapshot.fallback_recent, true, &mut fallback_mtimes);
        if !fallback_keys.is_empty() {
            let last_active = fallback_keys
                .iter()
                .filter_map(|k| {
                    live_by_key
                        .get(k.as_str())
                        .map(|c| c.mtime)
                        .or_else(|| fallback_mtimes.get(k).copied())
                })
                .fold(0.0_f64, f64::max);
            let fallback_entry = (
                last_active,
                snapshot.groups.len(),
                RawSection {
                    id: "smart.fallback".to_string(),
                    title: labels.fallback.to_string(),
                    is_staging: false,
                    is_pinned_active: false,
                    is_smart_group: false,
                    keys: fallback_keys,
                },
            );
            // Interleave Recent Other by latest member activity ahead of older groups.
            if let Some(insert_idx) = ordered_groups
                .iter()
                .position(|(group_last_active, _, _)| *group_last_active < last_active)
            {
                ordered_groups.insert(insert_idx, fallback_entry);
            } else {
                ordered_groups.push(fallback_entry);
            }
        }

        let seed_groups = state.group_order.is_empty();
        let seed_members = state.member_order.is_empty();

        for (last_active, _, sec) in &mut ordered_groups {
            for key in &sec.keys {
                let t = live_by_key
                    .get(key.as_str())
                    .map(|c| c.mtime)
                    .or_else(|| fallback_mtimes.get(key).copied())
                    .unwrap_or(0.0);
                register_first_seen(state.member_order, key, t, seed_members);
            }
            sec.keys.sort_by_key(|k| {
                state
                    .member_order
                    .iter()
                    .position(|(id, _)| id == k)
                    .unwrap_or(usize::MAX)
            });
            register_first_seen(state.group_order, &sec.id, *last_active, seed_groups);
        }

        ordered_groups.sort_by(|a, b| {
            let ra = state
                .group_order
                .iter()
                .position(|(id, _)| id == &a.2.id)
                .unwrap_or(usize::MAX);
            let rb = state
                .group_order
                .iter()
                .position(|(id, _)| id == &b.2.id)
                .unwrap_or(usize::MAX);
            ra.cmp(&rb).then_with(|| a.1.cmp(&b.1))
        });

        // 0ms optimistic staging for brand-new or open sessions not yet in `smart_snapshot`,
        // resilient to transient `!live` scan lag and >5min open panes. Preserve newest-first
        // order across simultaneously staged candidates while placing them ahead of snapshot entries.
        let mut optimistic_keys = Vec::new();
        for c in live_candidates {
            let age = now - c.mtime;
            let is_recent_live = c.live && age <= OPTIMISTIC_STAGING_RECENCY_SECS;
            let is_open_pane = open_pane_keys.contains(c.key.as_str())
                && (c.live || recent_created_keys.contains(&c.key));
            let is_fresh_new = age <= FRESH_NEW_STAGING_RECENCY_SECS
                && (recent_created_keys.contains(&c.key) || c.has_first_user_msg);
            if (is_recent_live || is_open_pane || is_fresh_new) && seen.insert(c.key.clone()) {
                optimistic_keys.push(c.key.clone());
            }
        }
        if !optimistic_keys.is_empty() {
            optimistic_keys.extend(staging_keys);
            staging_keys = optimistic_keys;
        }

        if !staging_keys.is_empty() {
            sections.push(RawSection {
                id: "smart.staging".to_string(),
                title: labels.staging.to_string(),
                is_staging: true,
                is_pinned_active: false,
                is_smart_group: false,
                keys: staging_keys,
            });
        }
        if !pinned_keys.is_empty() {
            sections.push(RawSection {
                id: "smart.pinned_active".to_string(),
                title: labels.pinned_active.to_string(),
                is_staging: false,
                is_pinned_active: true,
                is_smart_group: false,
                keys: pinned_keys,
            });
        }
        for (_, _, sec) in ordered_groups {
            sections.push(sec);
        }
    }

    // Cold-start or empty-snapshot fallback: show filtered live sessions under Recent Other.
    if sections.is_empty() && !live_candidates.is_empty() {
        sections.push(RawSection {
            id: "smart.fallback".to_string(),
            title: labels.fallback.to_string(),
            is_staging: false,
            is_pinned_active: false,
            is_smart_group: false,
            keys: live_candidates.iter().map(|c| c.key.clone()).collect(),
        });
    }

    let group_section_count = sections
        .iter()
        .filter(|s| !s.is_staging && !s.is_pinned_active)
        .count();
    let mut group_ord = 0usize;
    let mut projected = Vec::with_capacity(sections.len());

    for sec in sections {
        let count = sec.keys.len();
        let default_collapsed = if has_scope || sec.is_staging || sec.is_pinned_active {
            false
        } else {
            let ord = group_ord;
            group_ord += 1;
            if group_section_count <= 1 {
                false
            } else {
                ord >= SMART_DEFAULT_EXPANDED_GROUP_COUNT
            }
        };

        let recent_pos = sec
            .keys
            .iter()
            .rposition(|k| recent_created_keys.contains(k));
        let has_recent_created = recent_pos.is_some();
        if has_recent_created && !sec.is_staging {
            state.section_collapsed.insert(sec.id.clone(), false);
            if let Some(pos) = recent_pos {
                if sec.is_smart_group && pos >= SMART_GROUP_PREVIEW_LIMIT {
                    state.expanded_full_groups.insert(sec.id.clone());
                }
            }
        }
        let collapsed = if has_scope || has_recent_created {
            false
        } else {
            state
                .section_collapsed
                .get(&sec.id)
                .copied()
                .unwrap_or(default_collapsed)
        };
        let show_all = has_scope
            || !sec.is_smart_group
            || state.expanded_full_groups.contains(&sec.id)
            || count <= SMART_GROUP_PREVIEW_LIMIT;
        let display_count = if show_all {
            count
        } else {
            SMART_GROUP_PREVIEW_LIMIT
        };

        projected.push(ProjectedSmartSection {
            id: sec.id,
            title: sec.title,
            is_staging: sec.is_staging,
            is_pinned_active: sec.is_pinned_active,
            is_smart_group: sec.is_smart_group,
            keys: sec.keys,
            collapsed,
            show_all,
            display_count,
        });
    }

    projected
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn member(key: &str, mtime: f64) -> SmartListMember {
        SmartListMember {
            key: key.into(),
            ref_id: key.into(),
            title: key.into(),
            runtime: key.split(':').next().unwrap_or("codex").into(),
            mtime,
            effective_active_at: mtime,
            live: false,
            attention_kind: String::new(),
            project: "Corral".into(),
        }
    }

    #[test]
    fn swr_cache_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("corral-smartlist-cache-{nanos}.json"));
        let snap = SmartListSnapshot {
            revision: 42,
            groups: vec![SmartListGroup {
                id: "g1".into(),
                name: "Core".into(),
                sessions: vec![member("codex:1", 100.0)],
                ..Default::default()
            }],
            ..Default::default()
        };
        save_cached_snapshot_to(&path, &snap);
        let loaded = load_cached_snapshot_from(&path).unwrap();
        assert_eq!(loaded, snap);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn register_first_seen_reseats_zero_timestamp_placeholder() {
        let mut order = Vec::new();
        register_first_seen(&mut order, "old", 100.0, false);
        register_first_seen(&mut order, "provisional", 0.0, false);
        assert_eq!(order[1].0, "provisional");

        register_first_seen(&mut order, "provisional", 500.0, false);
        assert_eq!(order[0], ("provisional".to_string(), 500.0));
        assert_eq!(order[1], ("old".to_string(), 100.0));
    }

    #[test]
    fn migrate_key_updates_order_and_snapshot() {
        let mut order = vec![("antigravity:tmp".into(), 10.0), ("codex:b".into(), 20.0)];
        migrate_order_key(&mut order, "antigravity:tmp", "antigravity:canon");
        assert_eq!(order[0].0, "antigravity:canon");

        // When canonical already exists, provisional is removed.
        order.push(("antigravity:dup".into(), 5.0));
        migrate_order_key(&mut order, "antigravity:dup", "codex:b");
        assert!(!order.iter().any(|(k, _)| k == "antigravity:dup"));

        let mut snap = SmartListSnapshot {
            staging_new: vec![member("antigravity:tmp", 10.0)],
            groups: vec![SmartListGroup {
                id: "g1".into(),
                sessions: vec![member("antigravity:tmp", 10.0)],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(migrate_snapshot_key(
            &mut snap,
            "antigravity:tmp",
            "antigravity:canon"
        ));
        assert_eq!(snap.staging_new[0].key, "antigravity:canon");
        assert_eq!(snap.groups[0].sessions[0].key, "antigravity:canon");
        assert!(!migrate_snapshot_key(
            &mut snap,
            "antigravity:tmp",
            "antigravity:canon"
        ));
    }

    #[test]
    fn project_smart_sections_stages_new_interleaves_fallback_and_auto_expands_preview() {
        let now = 10_000.0;
        let snap = SmartListSnapshot {
            groups: vec![
                SmartListGroup {
                    id: "g0".into(),
                    name: "G0".into(),
                    last_active_at: now - 500.0,
                    sessions: vec![
                        member("codex:m0", now - 500.0),
                        member("codex:m1", now - 600.0),
                        member("codex:m2", now - 700.0),
                        member("codex:m3", now - 800.0),
                    ],
                    ..Default::default()
                },
                SmartListGroup {
                    id: "g1".into(),
                    name: "G1".into(),
                    last_active_at: now - 2000.0,
                    sessions: vec![member("claude:old", now - 2000.0)],
                    ..Default::default()
                },
            ],
            fallback_recent: vec![member("pi:fresh_other", now - 900.0)],
            ..Default::default()
        };
        let live = vec![SmartCandidate {
            key: "antigravity:new".into(),
            mtime: now - 30.0,
            live: false,
            has_first_user_msg: true,
        }];
        let tombstones = HashSet::new();
        let open_panes = HashSet::new();
        let mut recent_created = HashSet::new();
        recent_created.insert("codex:m3".into());

        let mut group_order = Vec::new();
        let mut member_order = Vec::new();
        let mut collapsed = HashMap::new();
        collapsed.insert("smart.group.g0".into(), true);
        let mut expanded = HashSet::new();
        let mut state = SmartProjectionState {
            group_order: &mut group_order,
            member_order: &mut member_order,
            section_collapsed: &mut collapsed,
            expanded_full_groups: &mut expanded,
        };

        let sections = project_smart_sections(
            Some(&snap),
            &live,
            &tombstones,
            &open_panes,
            &recent_created,
            false,
            now,
            SmartSectionLabels {
                staging: "Staging",
                pinned_active: "Pinned",
                fallback: "Recent Other",
            },
            &mut state,
            |m| Some(m.mtime),
        );

        assert_eq!(sections[0].id, "smart.staging");
        assert_eq!(sections[0].keys, vec!["antigravity:new"]);
        // g0 auto-expanded both section and full preview because `codex:m3` is at index 3.
        let g0 = sections.iter().find(|s| s.id == "smart.group.g0").unwrap();
        assert!(!g0.collapsed);
        assert!(g0.show_all);
        assert_eq!(g0.display_count, 4);
        // Recent Other (now - 900) interleaved before older G1 (now - 2000).
        let fb_idx = sections
            .iter()
            .position(|s| s.id == "smart.fallback")
            .unwrap();
        let g1_idx = sections
            .iter()
            .position(|s| s.id == "smart.group.g1")
            .unwrap();
        assert!(fb_idx < g1_idx);
    }

    #[test]
    fn optimistic_staging_preserves_newest_first_order_across_multiple_new_sessions() {
        let now = 10_000.0;
        let snap = SmartListSnapshot {
            staging_new: vec![member("codex:existing_stage", now - 200.0)],
            ..Default::default()
        };
        let live = vec![
            SmartCandidate {
                key: "antigravity:newest".into(),
                mtime: now - 10.0,
                live: true,
                has_first_user_msg: true,
            },
            SmartCandidate {
                key: "codex:second".into(),
                mtime: now - 20.0,
                live: true,
                has_first_user_msg: true,
            },
            // Snapshot staging_new entries only render when present in live_candidates (allow_fallback = false).
            SmartCandidate {
                key: "codex:existing_stage".into(),
                mtime: now - 200.0,
                live: false,
                has_first_user_msg: true,
            },
        ];
        let mut group_order = Vec::new();
        let mut member_order = Vec::new();
        let mut collapsed = HashMap::new();
        let mut expanded = HashSet::new();
        let mut state = SmartProjectionState {
            group_order: &mut group_order,
            member_order: &mut member_order,
            section_collapsed: &mut collapsed,
            expanded_full_groups: &mut expanded,
        };
        let sections = project_smart_sections(
            Some(&snap),
            &live,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            false,
            now,
            SmartSectionLabels {
                staging: "Staging",
                pinned_active: "Pinned",
                fallback: "Recent Other",
            },
            &mut state,
            |m| Some(m.mtime),
        );
        assert_eq!(sections[0].id, "smart.staging");
        assert_eq!(
            sections[0].keys,
            vec!["antigravity:newest", "codex:second", "codex:existing_stage"]
        );
    }

    #[test]
    fn migrate_snapshot_key_dedups_when_canonical_exists_and_updates_ref_id() {
        let mut snap = SmartListSnapshot {
            staging_new: vec![member("antigravity:old", 10.0)],
            groups: vec![SmartListGroup {
                id: "g1".into(),
                sessions: vec![
                    member("antigravity:old", 10.0),
                    member("antigravity:canon", 20.0),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(migrate_snapshot_key(
            &mut snap,
            "antigravity:old",
            "antigravity:canon"
        ));
        assert_eq!(snap.staging_new.len(), 1);
        assert_eq!(snap.staging_new[0].key, "antigravity:canon");
        assert_eq!(snap.staging_new[0].ref_id, "antigravity:canon");
        assert_eq!(snap.groups[0].sessions.len(), 1);
        assert_eq!(snap.groups[0].sessions[0].key, "antigravity:canon");
    }
}
