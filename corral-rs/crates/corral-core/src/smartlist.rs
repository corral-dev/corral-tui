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

/// Server-owned ordered Smart List section (`topic`, `other`, or `pinned_active`).
///
/// Group-shaped wire object: `{ id, name, sessions, last_active_at, kind }`.
/// Topic sections carry their original group ID; the client normalizes internal
/// section IDs (`smart.group.<id>`, `smart.fallback`, `smart.pinned_active`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmartListSection {
    #[serde(default, deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub sessions: Vec<SmartListMember>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub last_active_at: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub kind: String,
}

impl SmartListSection {
    /// Returns the normalized client section identity for this server section.
    pub fn normalized_id(&self) -> String {
        normalized_section_id(&self.id, parse_section_kind(&self.kind))
    }

    pub fn is_topic(&self) -> bool {
        parse_section_kind(&self.kind) == ProjectedSectionKind::Topic
    }

    pub fn is_other(&self) -> bool {
        parse_section_kind(&self.kind) == ProjectedSectionKind::Other
    }

    pub fn is_pinned_active(&self) -> bool {
        parse_section_kind(&self.kind) == ProjectedSectionKind::PinnedActive
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectedSectionKind {
    Topic,
    Other,
    PinnedActive,
}

fn parse_section_kind(kind: &str) -> ProjectedSectionKind {
    match kind.trim().to_ascii_lowercase().as_str() {
        "other" => ProjectedSectionKind::Other,
        "pinned_active" | "pinned-active" | "pinned" => ProjectedSectionKind::PinnedActive,
        _ => ProjectedSectionKind::Topic,
    }
}

fn normalized_section_id(id: &str, kind: ProjectedSectionKind) -> String {
    match kind {
        ProjectedSectionKind::Other => "smart.fallback".to_string(),
        ProjectedSectionKind::PinnedActive => "smart.pinned_active".to_string(),
        ProjectedSectionKind::Topic => {
            if id.starts_with("smart.group.") {
                id.to_string()
            } else {
                format!("smart.group.{id}")
            }
        }
    }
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
    /// Optional server-ordered section read model. `None` means legacy server;
    /// `Some(vec![])` is an explicit empty section list and must not reconstruct legacy buckets.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "null_as_default"
    )]
    pub sections: Option<Vec<SmartListSection>>,
    #[serde(default)]
    pub failure_state: Option<SmartListFailureState>,
}

impl SmartListSnapshot {
    /// Finds the normalized section ID currently owning `key`, preferring server sections
    /// when present and falling back to legacy buckets only when `sections` is absent.
    pub fn section_id_for_key(&self, key: &str) -> Option<String> {
        if let Some(sections) = self.sections.as_ref() {
            for section in sections {
                if section.sessions.iter().any(|m| m.key == key) {
                    return Some(section.normalized_id());
                }
            }
            return None;
        }
        if self.pinned_active.iter().any(|m| m.key == key) {
            return Some("smart.pinned_active".to_string());
        }
        if let Some(group) = self
            .groups
            .iter()
            .find(|g| g.sessions.iter().any(|m| m.key == key))
        {
            return Some(format!("smart.group.{}", group.id));
        }
        if self.fallback_recent.iter().any(|m| m.key == key)
            || self.staging_new.iter().any(|m| m.key == key)
        {
            return Some("smart.fallback".to_string());
        }
        None
    }

    /// Returns member summaries belonging to a normalized section ID.
    pub fn section_members_for_id(&self, section_id: &str) -> Vec<&SmartListMember> {
        if let Some(sections) = self.sections.as_ref() {
            for section in sections {
                if section.normalized_id() == section_id {
                    return section.sessions.iter().collect();
                }
            }
            return Vec::new();
        }
        if let Some(gid) = section_id.strip_prefix("smart.group.") {
            return self
                .groups
                .iter()
                .find(|g| g.id == gid)
                .map(|g| g.sessions.iter().collect())
                .unwrap_or_default();
        }
        if section_id == "smart.pinned_active" {
            return self.pinned_active.iter().collect();
        }
        if section_id == "smart.fallback" {
            return self
                .staging_new
                .iter()
                .chain(self.fallback_recent.iter())
                .collect();
        }
        Vec::new()
    }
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
    if let Some(sections) = snapshot.sections.as_mut() {
        for section in sections {
            rewrite(&mut section.sessions);
        }
    }
    changed
}

fn identity_present(seen: &HashSet<String>, member: &SmartListMember, key: &str) -> bool {
    seen.contains(key)
        || seen.contains(&member.key)
        || (!member.ref_id.is_empty() && seen.contains(&member.ref_id))
}

fn mark_identity(seen: &mut HashSet<String>, member: &SmartListMember, key: &str) {
    seen.insert(key.to_string());
    if !member.key.is_empty() {
        seen.insert(member.key.clone());
    }
    if !member.ref_id.is_empty() {
        seen.insert(member.ref_id.clone());
    }
}

fn resolve_snapshot_member<F>(
    member: &SmartListMember,
    allow_fallback: bool,
    tombstones: &HashSet<String>,
    live_by_key: &HashMap<&str, &SmartCandidate>,
    resolved_mtimes: &mut HashMap<String, f64>,
    resolve_fallback: &mut F,
) -> Option<(String, f64)>
where
    F: FnMut(&SmartListMember) -> Option<f64>,
{
    if tombstones.contains(&member.key)
        || (!member.ref_id.is_empty() && tombstones.contains(&member.ref_id))
    {
        return None;
    }
    if let Some(candidate) = live_by_key.get(member.key.as_str()) {
        resolved_mtimes.insert(member.key.clone(), candidate.mtime);
        return Some((member.key.clone(), candidate.mtime));
    }
    if allow_fallback {
        if let Some(mtime) = resolve_fallback(member) {
            resolved_mtimes.insert(member.key.clone(), mtime);
            return Some((member.key.clone(), mtime));
        }
    }
    None
}

fn optimistic_candidate_eligible(
    candidate: &SmartCandidate,
    now: f64,
    open_pane_keys: &HashSet<&str>,
    recent_created_keys: &HashSet<String>,
) -> bool {
    let age = now - candidate.mtime;
    let is_recent_live = candidate.live && age <= OPTIMISTIC_STAGING_RECENCY_SECS;
    let is_open_pane = open_pane_keys.contains(candidate.key.as_str())
        && (candidate.live || recent_created_keys.contains(&candidate.key));
    let is_fresh_new = age <= FRESH_NEW_STAGING_RECENCY_SECS
        && (recent_created_keys.contains(&candidate.key) || candidate.has_first_user_msg);
    is_recent_live || is_open_pane || is_fresh_new
}

/// Server `sections` are authoritative: only overlay explicit pending local creations
/// (recently created keys or rows newer than a positive snapshot timestamp), never
/// arbitrary recent live sessions the server omitted.
fn server_pending_creation_eligible(
    candidate: &SmartCandidate,
    generated_at: f64,
    recent_created_keys: &HashSet<String>,
) -> bool {
    recent_created_keys.contains(&candidate.key)
        || (generated_at > 0.0 && candidate.mtime > generated_at)
}

/// Projects a `SmartListSnapshot` and filtered live candidates into ordered,
/// collapse/preview-resolved sections shared across clients.
///
/// When the server provides ordered `sections`, their section order and member order are
/// authoritative (only eligible filtering and pending local creations are overlaid).
/// Legacy snapshots without `sections` reconstruct sections from the legacy buckets, merging
/// eligible staging, optimistic new and fallback rows into one unified Other section.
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
    let mut resolved_mtimes: HashMap<String, f64> = HashMap::new();

    struct RawSection {
        id: String,
        title: String,
        is_pinned_active: bool,
        is_smart_group: bool,
        /// Legacy staging / optimistic rows replaced the old always-expanded staging section.
        contains_local_new: bool,
        keys: Vec<String>,
    }

    let mut sections: Vec<RawSection> = Vec::new();
    let has_server_sections = snapshot.and_then(|s| s.sections.as_ref()).is_some();

    if let Some(snapshot) = snapshot {
        if let Some(server_sections) = snapshot.sections.as_ref() {
            // New server path: consume section and member order verbatim (after eligibility
            // filtering), never locally sorting or merging backend categories.
            let mut seen: HashSet<String> = HashSet::new();
            for section in server_sections {
                let kind = parse_section_kind(&section.kind);
                let id = normalized_section_id(&section.id, kind);
                let title = match kind {
                    ProjectedSectionKind::Topic => {
                        if section.name.is_empty() {
                            section
                                .id
                                .strip_prefix("smart.group.")
                                .unwrap_or(&section.id)
                                .to_string()
                        } else {
                            section.name.clone()
                        }
                    }
                    ProjectedSectionKind::Other => labels.fallback.to_string(),
                    ProjectedSectionKind::PinnedActive => labels.pinned_active.to_string(),
                };
                let mut keys = Vec::new();
                for member in &section.sessions {
                    let Some((key, _t)) = resolve_snapshot_member(
                        member,
                        true,
                        tombstones,
                        &live_by_key,
                        &mut resolved_mtimes,
                        &mut resolve_fallback,
                    ) else {
                        continue;
                    };
                    if identity_present(&seen, member, &key) {
                        continue;
                    }
                    mark_identity(&mut seen, member, &key);
                    keys.push(key);
                }
                if !keys.is_empty() {
                    sections.push(RawSection {
                        id,
                        title,
                        is_pinned_active: kind == ProjectedSectionKind::PinnedActive,
                        is_smart_group: kind == ProjectedSectionKind::Topic,
                        contains_local_new: false,
                        keys,
                    });
                }
            }

            // Overlay pending local creations until the server acknowledges them in `sections`.
            let mut optimistic: Vec<(String, f64)> = Vec::new();
            for candidate in live_candidates {
                if !tombstones.contains(&candidate.key)
                    && server_pending_creation_eligible(
                        candidate,
                        snapshot.generated_at,
                        recent_created_keys,
                    )
                    && !seen.contains(&candidate.key)
                {
                    optimistic.push((candidate.key.clone(), candidate.mtime));
                }
            }
            optimistic.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            if !optimistic.is_empty() {
                let optimistic_keys: Vec<String> =
                    optimistic.iter().map(|(key, _)| key.clone()).collect();
                for (key, _) in &optimistic {
                    seen.insert(key.clone());
                }
                if let Some(other) = sections
                    .iter_mut()
                    .find(|section| section.id == "smart.fallback")
                {
                    let mut merged = optimistic_keys;
                    merged.extend(std::mem::take(&mut other.keys));
                    other.keys = merged;
                    other.contains_local_new = true;
                } else {
                    sections.push(RawSection {
                        id: "smart.fallback".to_string(),
                        title: labels.fallback.to_string(),
                        is_pinned_active: false,
                        is_smart_group: false,
                        contains_local_new: true,
                        keys: optimistic_keys,
                    });
                }
            }
        } else {
            // Legacy server path: reconstruct ordered sections from legacy buckets.
            let mut seen: HashSet<String> = HashSet::new();

            let mut pinned_keys = Vec::new();
            for member in &snapshot.pinned_active {
                let Some((key, _t)) = resolve_snapshot_member(
                    member,
                    true,
                    tombstones,
                    &live_by_key,
                    &mut resolved_mtimes,
                    &mut resolve_fallback,
                ) else {
                    continue;
                };
                if identity_present(&seen, member, &key) {
                    continue;
                }
                mark_identity(&mut seen, member, &key);
                pinned_keys.push(key);
            }

            struct OrderedEntry {
                last_active: f64,
                order_idx: usize,
                sec: RawSection,
            }

            let mut ordered_groups: Vec<OrderedEntry> = Vec::new();
            for (idx, group) in snapshot.groups.iter().enumerate() {
                let mut keys = Vec::new();
                for member in &group.sessions {
                    let Some((key, _t)) = resolve_snapshot_member(
                        member,
                        true,
                        tombstones,
                        &live_by_key,
                        &mut resolved_mtimes,
                        &mut resolve_fallback,
                    ) else {
                        continue;
                    };
                    if identity_present(&seen, member, &key) {
                        continue;
                    }
                    mark_identity(&mut seen, member, &key);
                    keys.push(key);
                }
                if !keys.is_empty() {
                    let last_active = keys
                        .iter()
                        .filter_map(|k| {
                            live_by_key
                                .get(k.as_str())
                                .map(|c| c.mtime)
                                .or_else(|| resolved_mtimes.get(k).copied())
                        })
                        .fold(group.last_active_at, f64::max);
                    ordered_groups.push(OrderedEntry {
                        last_active,
                        order_idx: idx,
                        sec: RawSection {
                            id: format!("smart.group.{}", group.id),
                            title: if group.name.is_empty() {
                                group.id.clone()
                            } else {
                                group.name.clone()
                            },
                            is_pinned_active: false,
                            is_smart_group: true,
                            contains_local_new: false,
                            keys,
                        },
                    });
                }
            }

            let mut other_members: Vec<(String, f64)> = Vec::new();
            let mut other_contains_local_new = false;
            // Staging entries only render when present in the live session list, preserving
            // existing ghost-suppression eligibility.
            for member in &snapshot.staging_new {
                let Some((key, t)) = resolve_snapshot_member(
                    member,
                    false,
                    tombstones,
                    &live_by_key,
                    &mut resolved_mtimes,
                    &mut resolve_fallback,
                ) else {
                    continue;
                };
                if identity_present(&seen, member, &key) {
                    continue;
                }
                mark_identity(&mut seen, member, &key);
                other_contains_local_new = true;
                other_members.push((key, t));
            }
            for member in &snapshot.fallback_recent {
                let Some((key, t)) = resolve_snapshot_member(
                    member,
                    true,
                    tombstones,
                    &live_by_key,
                    &mut resolved_mtimes,
                    &mut resolve_fallback,
                ) else {
                    continue;
                };
                if identity_present(&seen, member, &key) {
                    continue;
                }
                mark_identity(&mut seen, member, &key);
                other_members.push((key, t));
            }
            for candidate in live_candidates {
                if !tombstones.contains(&candidate.key)
                    && optimistic_candidate_eligible(
                        candidate,
                        now,
                        open_pane_keys,
                        recent_created_keys,
                    )
                    && seen.insert(candidate.key.clone())
                {
                    resolved_mtimes.insert(candidate.key.clone(), candidate.mtime);
                    other_contains_local_new = true;
                    other_members.push((candidate.key.clone(), candidate.mtime));
                }
            }
            other_members.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let other_keys: Vec<String> =
                other_members.iter().map(|(key, _)| key.clone()).collect();
            if !other_keys.is_empty() {
                let last_active = other_members
                    .iter()
                    .fold(0.0_f64, |acc, (_, t)| acc.max(*t));
                let other_entry = OrderedEntry {
                    last_active,
                    order_idx: snapshot.groups.len(),
                    sec: RawSection {
                        id: "smart.fallback".to_string(),
                        title: labels.fallback.to_string(),
                        is_pinned_active: false,
                        is_smart_group: false,
                        contains_local_new: other_contains_local_new,
                        keys: other_keys,
                    },
                };
                if let Some(insert_idx) = ordered_groups
                    .iter()
                    .position(|entry| entry.last_active < last_active)
                {
                    ordered_groups.insert(insert_idx, other_entry);
                } else {
                    ordered_groups.push(other_entry);
                }
            }

            let seed_groups = state.group_order.is_empty();
            let seed_members = state.member_order.is_empty();
            for entry in &mut ordered_groups {
                for key in &entry.sec.keys {
                    let t = live_by_key
                        .get(key.as_str())
                        .map(|c| c.mtime)
                        .or_else(|| resolved_mtimes.get(key).copied())
                        .unwrap_or(0.0);
                    register_first_seen(state.member_order, key, t, seed_members);
                }
                if entry.sec.id != "smart.fallback" {
                    entry.sec.keys.sort_by_key(|k| {
                        state
                            .member_order
                            .iter()
                            .position(|(id, _)| id == k)
                            .unwrap_or(usize::MAX)
                    });
                }
                register_first_seen(
                    state.group_order,
                    &entry.sec.id,
                    entry.last_active,
                    seed_groups,
                );
            }
            ordered_groups.sort_by(|a, b| {
                let ra = state
                    .group_order
                    .iter()
                    .position(|(id, _)| id == &a.sec.id)
                    .unwrap_or(usize::MAX);
                let rb = state
                    .group_order
                    .iter()
                    .position(|(id, _)| id == &b.sec.id)
                    .unwrap_or(usize::MAX);
                ra.cmp(&rb).then_with(|| a.order_idx.cmp(&b.order_idx))
            });

            if !pinned_keys.is_empty() {
                sections.push(RawSection {
                    id: "smart.pinned_active".to_string(),
                    title: labels.pinned_active.to_string(),
                    is_pinned_active: true,
                    is_smart_group: false,
                    contains_local_new: false,
                    keys: pinned_keys,
                });
            }
            for entry in ordered_groups {
                sections.push(entry.sec);
            }
        }
    }

    // Legacy cold-start fallback only when the server did not supply a `sections` array.
    if sections.is_empty() && !has_server_sections && !live_candidates.is_empty() {
        let mut fallback_members: Vec<(String, f64)> = live_candidates
            .iter()
            .map(|c| (c.key.clone(), c.mtime))
            .collect();
        fallback_members.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        sections.push(RawSection {
            id: "smart.fallback".to_string(),
            title: labels.fallback.to_string(),
            is_pinned_active: false,
            is_smart_group: false,
            contains_local_new: false,
            keys: fallback_members.into_iter().map(|(k, _)| k).collect(),
        });
    }

    let sole_other = sections.len() == 1 && sections[0].id == "smart.fallback";
    let is_counted_group_section = |sec: &RawSection| {
        !sec.is_pinned_active && !(!sec.is_smart_group && sec.contains_local_new)
    };
    let group_section_count = sections
        .iter()
        .filter(|s| is_counted_group_section(s))
        .count();
    let mut group_ord = 0usize;
    let mut projected = Vec::with_capacity(sections.len());

    for sec in sections {
        let count = sec.keys.len();
        let default_collapsed =
            if has_scope || sec.is_pinned_active || !is_counted_group_section(&sec) {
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
        if has_recent_created {
            state.section_collapsed.insert(sec.id.clone(), false);
            if let Some(pos) = recent_pos {
                if sec.is_smart_group && pos >= SMART_GROUP_PREVIEW_LIMIT {
                    state.expanded_full_groups.insert(sec.id.clone());
                }
            }
        }
        let is_sole_other = sole_other && sec.id == "smart.fallback";
        let reveal_local_new = !sec.is_smart_group && sec.contains_local_new;
        let collapsed = if is_sole_other || has_scope || has_recent_created || reveal_local_new {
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
            is_staging: false,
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
                fallback: "Other",
            },
            &mut state,
            |m| Some(m.mtime),
        );

        assert_eq!(sections[0].id, "smart.fallback");
        assert_eq!(sections[0].title, "Other");
        assert_eq!(sections[0].keys, vec!["antigravity:new", "pi:fresh_other"]);
        assert!(!sections.iter().any(|s| s.id == "smart.staging"));
        // g0 auto-expanded both section and full preview because `codex:m3` is at index 3.
        let g0 = sections.iter().find(|s| s.id == "smart.group.g0").unwrap();
        assert!(!g0.collapsed);
        assert!(g0.show_all);
        assert_eq!(g0.display_count, 4);
        // Other (now - 30) interleaved before older groups.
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
                fallback: "Other",
            },
            &mut state,
            |m| Some(m.mtime),
        );
        assert_eq!(sections[0].id, "smart.fallback");
        assert_eq!(
            sections[0].keys,
            vec!["antigravity:newest", "codex:second", "codex:existing_stage"]
        );
    }

    #[test]
    fn snapshot_sections_serde_roundtrip_and_normalize_kinds() {
        let snap: SmartListSnapshot = serde_json::from_value(serde_json::json!({
            "revision": 3,
            "sections": [
                {
                    "id": "grp_topic",
                    "name": "Topic",
                    "last_active_at": 123.0,
                    "kind": "topic",
                    "sessions": [{"key": "codex:a", "ref": "codex:a", "mtime": 120.0}]
                },
                {
                    "id": "other",
                    "name": "Other",
                    "last_active_at": 100.0,
                    "kind": "other",
                    "sessions": [{"key": "codex:b", "mtime": 100.0}]
                },
                {
                    "id": "pinned_active",
                    "name": "Active",
                    "last_active_at": 90.0,
                    "kind": "pinned_active",
                    "sessions": [{"key": "codex:c", "mtime": 90.0}]
                }
            ]
        }))
        .unwrap();
        let sections = snap.sections.as_ref().unwrap();
        assert_eq!(sections[0].normalized_id(), "smart.group.grp_topic");
        assert!(sections[0].is_topic());
        assert_eq!(sections[1].normalized_id(), "smart.fallback");
        assert!(sections[1].is_other());
        assert_eq!(sections[2].normalized_id(), "smart.pinned_active");
        assert!(sections[2].is_pinned_active());
        assert_eq!(
            snap.section_id_for_key("codex:b"),
            Some("smart.fallback".into())
        );
        assert_eq!(
            snap.section_members_for_id("smart.group.grp_topic")
                .iter()
                .map(|m| m.key.as_str())
                .collect::<Vec<_>>(),
            vec!["codex:a"]
        );

        let serialized = serde_json::to_value(&snap).unwrap();
        assert_eq!(serialized["sections"].as_array().unwrap().len(), 3);
        let roundtrip: SmartListSnapshot = serde_json::from_value(serialized).unwrap();
        assert_eq!(roundtrip.sections, snap.sections);

        let missing: SmartListSnapshot =
            serde_json::from_value(serde_json::json!({"revision": 1})).unwrap();
        assert!(missing.sections.is_none());
        let empty: SmartListSnapshot =
            serde_json::from_value(serde_json::json!({"sections": []})).unwrap();
        assert_eq!(empty.sections.as_deref().map(|s| s.len()), Some(0));
    }

    #[test]
    fn server_sections_respect_order_and_members_without_local_sorting() {
        let now = 10_000.0;
        let snap = SmartListSnapshot {
            sections: Some(vec![
                SmartListSection {
                    id: "other".into(),
                    name: "Other".into(),
                    kind: "other".into(),
                    last_active_at: now - 100.0,
                    sessions: vec![
                        member("codex:fb_older", now - 100.0),
                        member("codex:fb_newer", now - 10.0),
                    ],
                },
                SmartListSection {
                    id: "g1".into(),
                    name: "Topic One".into(),
                    kind: "topic".into(),
                    last_active_at: now - 50.0,
                    sessions: vec![
                        member("codex:topic_b", now - 20.0),
                        member("codex:topic_a", now + 80.0),
                    ],
                },
                SmartListSection {
                    id: "pinned_active".into(),
                    name: "Active".into(),
                    kind: "pinned_active".into(),
                    last_active_at: now - 200.0,
                    sessions: vec![member("codex:pin", now - 200.0)],
                },
            ]),
            groups: vec![SmartListGroup {
                id: "legacy".into(),
                name: "Legacy".into(),
                sessions: vec![member("codex:legacy", now)],
                ..Default::default()
            }],
            staging_new: vec![member("codex:legacy_stage", now)],
            ..Default::default()
        };
        let live = vec![
            SmartCandidate {
                key: "codex:topic_b".into(),
                mtime: now - 20.0,
                live: true,
                has_first_user_msg: true,
            },
            SmartCandidate {
                key: "codex:topic_a".into(),
                mtime: now + 80.0,
                live: true,
                has_first_user_msg: true,
            },
        ];
        let mut group_order = vec![
            ("smart.group.legacy".into(), now),
            ("smart.fallback".into(), now - 500.0),
        ];
        let mut member_order = vec![
            ("codex:topic_a".into(), now + 80.0),
            ("codex:topic_b".into(), now - 20.0),
        ];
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
                staging: "Other",
                pinned_active: "Active",
                fallback: "其他",
            },
            &mut state,
            |m| Some(m.mtime),
        );
        assert_eq!(
            sections.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["smart.fallback", "smart.group.g1", "smart.pinned_active"]
        );
        assert_eq!(sections[0].title, "其他");
        assert_eq!(sections[0].keys, vec!["codex:fb_older", "codex:fb_newer"]);
        assert_eq!(sections[1].title, "Topic One");
        assert_eq!(sections[1].keys, vec!["codex:topic_b", "codex:topic_a"]);
        assert!(sections[1].is_smart_group);
        assert_eq!(sections[2].keys, vec!["codex:pin"]);
        assert!(sections[2].is_pinned_active);
        assert!(!sections.iter().any(|s| s
            .keys
            .iter()
            .any(|k| k == "codex:legacy" || k == "codex:legacy_stage")));
    }

    #[test]
    fn server_pending_only_other_appends_after_pinned_and_topic() {
        let now = 10_000.0;
        let snap = SmartListSnapshot {
            generated_at: now - 10.0,
            sections: Some(vec![
                SmartListSection {
                    id: "pinned_active".into(),
                    name: "Active".into(),
                    kind: "pinned_active".into(),
                    last_active_at: now - 50.0,
                    sessions: vec![member("codex:pin", now - 50.0)],
                },
                SmartListSection {
                    id: "g1".into(),
                    name: "Topic".into(),
                    kind: "topic".into(),
                    last_active_at: now - 40.0,
                    sessions: vec![member("codex:topic", now - 40.0)],
                },
            ]),
            ..Default::default()
        };
        let live = vec![SmartCandidate {
            key: "codex:pending".into(),
            mtime: now - 5.0,
            live: true,
            has_first_user_msg: true,
        }];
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
                staging: "Other",
                pinned_active: "Active",
                fallback: "Other",
            },
            &mut state,
            |m| Some(m.mtime),
        );
        assert_eq!(
            sections.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["smart.pinned_active", "smart.group.g1", "smart.fallback"]
        );
        assert_eq!(sections[2].keys, vec!["codex:pending"]);
    }

    #[test]
    fn server_empty_sections_are_respected_and_overlay_pending_local_creation_until_ack() {
        let now = 10_000.0;
        let snap = SmartListSnapshot {
            generated_at: now - 10.0,
            sections: Some(vec![]),
            groups: vec![SmartListGroup {
                id: "legacy".into(),
                name: "Legacy".into(),
                sessions: vec![member("codex:legacy", now)],
                ..Default::default()
            }],
            ..Default::default()
        };
        let old_live = vec![SmartCandidate {
            key: "codex:old_live".into(),
            mtime: now - 10_000.0,
            live: true,
            has_first_user_msg: true,
        }];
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
        let empty = project_smart_sections(
            Some(&snap),
            &old_live,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            false,
            now,
            SmartSectionLabels {
                staging: "Other",
                pinned_active: "Active",
                fallback: "Other",
            },
            &mut state,
            |m| Some(m.mtime),
        );
        assert!(
            empty.is_empty(),
            "explicit empty sections must not reconstruct legacy buckets"
        );

        let pending_live = vec![SmartCandidate {
            key: "codex:pending".into(),
            mtime: now - 5.0,
            live: true,
            has_first_user_msg: true,
        }];
        let pending = project_smart_sections(
            Some(&snap),
            &pending_live,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            false,
            now,
            SmartSectionLabels {
                staging: "Other",
                pinned_active: "Active",
                fallback: "Other",
            },
            &mut state,
            |m| Some(m.mtime),
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "smart.fallback");
        assert_eq!(pending[0].keys, vec!["codex:pending"]);

        let acked = SmartListSnapshot {
            generated_at: now - 10.0,
            sections: Some(vec![SmartListSection {
                id: "g1".into(),
                name: "Topic".into(),
                kind: "topic".into(),
                last_active_at: now - 5.0,
                sessions: vec![member("codex:pending", now - 5.0)],
            }]),
            ..Default::default()
        };
        let after_ack = project_smart_sections(
            Some(&acked),
            &pending_live,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            false,
            now,
            SmartSectionLabels {
                staging: "Other",
                pinned_active: "Active",
                fallback: "Other",
            },
            &mut state,
            |m| Some(m.mtime),
        );
        assert_eq!(after_ack.len(), 1);
        assert_eq!(after_ack[0].id, "smart.group.g1");
        assert_eq!(after_ack[0].keys, vec!["codex:pending"]);
    }

    #[test]
    fn legacy_other_merges_by_identity_newest_first_and_sole_other_ignores_collapse() {
        let now = 10_000.0;
        let snap = SmartListSnapshot {
            staging_new: vec![member("codex:shared", now - 80.0)],
            fallback_recent: vec![
                member("codex:shared", now - 10.0),
                member("codex:older", now - 200.0),
            ],
            ..Default::default()
        };
        let live = vec![
            SmartCandidate {
                key: "codex:shared".into(),
                mtime: now - 80.0,
                live: true,
                has_first_user_msg: true,
            },
            SmartCandidate {
                key: "codex:newest".into(),
                mtime: now - 5.0,
                live: true,
                has_first_user_msg: true,
            },
        ];
        let mut group_order = Vec::new();
        let mut member_order = Vec::new();
        let mut collapsed = HashMap::new();
        collapsed.insert("smart.fallback".to_string(), true);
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
                staging: "Other",
                pinned_active: "Active",
                fallback: "Other",
            },
            &mut state,
            |m| Some(m.mtime),
        );
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].id, "smart.fallback");
        assert_eq!(
            sections[0].keys,
            vec!["codex:newest", "codex:shared", "codex:older"]
        );
        assert!(!sections[0].is_staging);
        assert!(!sections[0].is_smart_group);
        assert!(
            !sections[0].collapsed,
            "sole Other must render flat even if previously collapsed"
        );
        assert!(collapsed.get("smart.fallback").copied().unwrap_or(false));
    }

    #[test]
    fn server_sections_never_resurrect_recent_live_omissions_but_overlay_pending_new() {
        let now = 10_000.0;
        let snap = SmartListSnapshot {
            generated_at: now - 10.0,
            sections: Some(vec![]),
            ..Default::default()
        };
        let recent_omitted = vec![
            SmartCandidate {
                key: "codex:recent_live".into(),
                mtime: now - 30.0,
                live: true,
                has_first_user_msg: true,
            },
            SmartCandidate {
                key: "codex:open_pane".into(),
                mtime: now - 20.0,
                live: true,
                has_first_user_msg: true,
            },
        ];
        let open_panes: HashSet<&str> = ["codex:open_pane"].into_iter().collect();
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
        let labels = SmartSectionLabels {
            staging: "Other",
            pinned_active: "Active",
            fallback: "Other",
        };
        let omitted = project_smart_sections(
            Some(&snap),
            &recent_omitted,
            &HashSet::new(),
            &open_panes,
            &HashSet::new(),
            false,
            now,
            labels,
            &mut state,
            |m| Some(m.mtime),
        );
        assert!(
            omitted.is_empty(),
            "sections:[] must not resurrect omitted rows merely active within 5 minutes"
        );

        let pending = vec![SmartCandidate {
            key: "codex:newer_than_snapshot".into(),
            mtime: now - 5.0,
            live: true,
            has_first_user_msg: true,
        }];
        let mut recent_created = HashSet::new();
        recent_created.insert("codex:locally_created".into());
        let mut with_local = pending.clone();
        with_local.push(SmartCandidate {
            key: "codex:locally_created".into(),
            mtime: now - 500.0,
            live: true,
            has_first_user_msg: false,
        });
        let overlaid = project_smart_sections(
            Some(&snap),
            &with_local,
            &HashSet::new(),
            &open_panes,
            &recent_created,
            false,
            now,
            labels,
            &mut state,
            |m| Some(m.mtime),
        );
        assert_eq!(overlaid[0].id, "smart.fallback");
        assert_eq!(
            overlaid[0].keys,
            vec!["codex:newer_than_snapshot", "codex:locally_created"]
        );
    }

    #[test]
    fn migrate_snapshot_key_updates_ordered_sections() {
        let mut snap = SmartListSnapshot {
            sections: Some(vec![SmartListSection {
                id: "g1".into(),
                name: "Topic".into(),
                kind: "topic".into(),
                sessions: vec![member("antigravity:old", 10.0)],
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert!(migrate_snapshot_key(
            &mut snap,
            "antigravity:old",
            "antigravity:canon"
        ));
        let section = &snap.sections.as_ref().unwrap()[0];
        assert_eq!(section.sessions[0].key, "antigravity:canon");
        assert_eq!(section.sessions[0].ref_id, "antigravity:canon");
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
