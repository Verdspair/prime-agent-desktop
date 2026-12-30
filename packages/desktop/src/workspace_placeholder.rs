//! Optimistic sidebar placeholders for workspace session creation.
//!
//! Pure state and pure state-transition logic only: no GPUI types, no fake chat
//! messages, and no fabricated context usage. The sidebar renders `items` from
//! `PrimeAgentApp::pending_workspaces`, and `tick_ui_orchestrator` / RPC callbacks
//! drive the state machine via the methods below.

use std::collections::{HashMap, HashSet};

/// Default timeout for a `session.new` request before a placeholder fails.
pub const DEFAULT_PLACEHOLDER_TIMEOUT_MS: u64 = 30_000;
/// After `session.new` succeeds, keep the placeholder for up to this grace
/// period until a refreshed `sessions.list` includes the real session id.
pub const RPC_SUCCESS_GRACE_MS: u64 = 15_000;

/// A single optimistic workspace/session placeholder shown in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingWorkspacePlaceholder {
    pub key: String,
    pub folder_name: String,
    pub cwd: String,
    pub started_at_ms: u64,
    /// `"creating"` or `"failed"`.
    pub status: String,
}

impl PendingWorkspacePlaceholder {
    pub fn is_creating(&self) -> bool {
        self.status == "creating"
    }

    pub fn is_failed(&self) -> bool {
        self.status == "failed"
    }

    pub fn display_label(&self) -> &str {
        if self.status == "failed" {
            "Failed to create - click to retry"
        } else {
            "Creating session..."
        }
    }

    pub fn context_label(&self) -> &'static str {
        "--%"
    }
}

/// Container stored on `PrimeAgentApp::pending_workspaces`.
#[derive(Clone, Debug, Default)]
pub struct PendingWorkspaceList {
    pub items: Vec<PendingWorkspacePlaceholder>,
    /// Per-placeholder error detail (used for tooltip and failure toasts).
    pub failure_reasons: HashMap<String, String>,
    /// Session ids already present in `sessions.list` when the placeholder was
    /// created, so an existing session in the same `cwd` never prematurely
    /// replaces a brand-new placeholder.
    pub baseline_sids: HashMap<String, HashSet<String>>,
    /// Session id returned by the `session.new` RPC before `sessions.list` catches up.
    pub bound_sids: HashMap<String, String>,
    /// Timestamp when `session.new` succeeded; after the grace period the
    /// placeholder is retired even if `sessions.list` lags, avoiding duplicates.
    pub rpc_succeeded_at: HashMap<String, u64>,
    next_seq: u64,
}

/// Summary of state changes produced by a reconcile pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileChanges {
    pub changed: bool,
    pub newly_timed_out: Vec<String>,
    pub removed_keys: Vec<String>,
}

/// Normalize a filesystem path into a comparison key shared by placeholders
/// and sidebar project groups. Strips the Windows verbatim prefix, converts
/// separators to `/`, drops trailing slashes, and lowercases for Windows.
pub fn normalize_cwd_key(path: &str) -> String {
    normalize_cwd_key_for(path, cfg!(windows))
}

/// Parameterized path normalization helper (case-insensitive on Windows, case-preserving on Unix).
pub fn normalize_cwd_key_for(path: &str, case_insensitive: bool) -> String {
    let trimmed = path.trim();
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let unified = stripped.replace('\\', "/");
    let trimmed_end = unified.trim_end_matches('/');
    // Preserve a bare root like "/" rather than turning it into "".
    let root_safe = if trimmed_end.is_empty() && !unified.is_empty() {
        "/"
    } else {
        trimmed_end
    };
    if case_insensitive {
        root_safe.to_ascii_lowercase()
    } else {
        root_safe.to_string()
    }
}

/// Human-readable folder name from a path (last non-empty path segment).
pub fn folder_name_of(cwd: &str) -> String {
    let unified = cwd.trim().replace('\\', "/");
    let name = unified
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim();
    if name.is_empty() {
        "workspace".to_string()
    } else {
        name.to_string()
    }
}

/// Sidebar `project_key_of` compatibility: lower-case slash path without trailing slash.
pub fn sidebar_project_key(cwd: &str) -> String {
    normalize_cwd_key(cwd)
}

/// Pure filter helper for simple callers that do not track baseline session ids.
/// Drops placeholders whose cwd now has a matching real session, marks timed-out
/// `creating` items as `failed`, and never fabricates chat data.
pub fn filter_active_placeholders(
    items: &[PendingWorkspacePlaceholder],
    existing_cwds: &[String],
    now_ms: u64,
    timeout_ms: u64,
) -> Vec<PendingWorkspacePlaceholder> {
    let existing_keys: HashSet<String> = existing_cwds
        .iter()
        .filter(|c| !c.trim().is_empty())
        .map(|c| normalize_cwd_key(c))
        .collect();
    items
        .iter()
        .filter(|p| !existing_keys.contains(&normalize_cwd_key(&p.cwd)))
        .map(|p| {
            let mut next = p.clone();
            if next.is_creating() && now_ms.saturating_sub(next.started_at_ms) >= timeout_ms {
                next.status = "failed".to_string();
            }
            next
        })
        .collect()
}

impl PendingWorkspaceList {
    pub fn active_items(&self) -> &[PendingWorkspacePlaceholder] {
        &self.items
    }

    pub fn iter(&self) -> std::slice::Iter<'_, PendingWorkspacePlaceholder> {
        self.items.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&PendingWorkspacePlaceholder> {
        self.items.iter().find(|p| p.key == key)
    }

    pub fn failure_reason(&self, key: &str) -> Option<&str> {
        self.failure_reasons.get(key).map(String::as_str)
    }

    /// Insert a new `creating` placeholder immediately. If an identical cwd is
    /// already `creating`, returns its existing key and `false` so rapid clicks
    /// do not spawn duplicate backend sessions. A `failed` placeholder is
    /// replaced with a fresh `creating` entry (retry behavior).
    /// `known_session_ids` should be all currently known `activeSessionId`s.
    pub fn begin(&mut self, cwd: &str, now_ms: u64, known_session_ids: &[String]) -> (String, bool) {
        let cwd_key = normalize_cwd_key(cwd);
        if let Some(existing) = self
            .items
            .iter()
            .find(|p| normalize_cwd_key(&p.cwd) == cwd_key && p.is_creating())
        {
            return (existing.key.clone(), false);
        }
        self.remove_matching_failed(&cwd_key);
        let key = self.next_key(now_ms);
        let entry = PendingWorkspacePlaceholder {
            key: key.clone(),
            folder_name: folder_name_of(cwd),
            cwd: cwd.trim().trim_end_matches(['\\', '/']).to_string(),
            started_at_ms: now_ms,
            status: "creating".to_string(),
        };
        self.items.push(entry);
        self.baseline_sids.insert(key.clone(), known_session_ids.iter().cloned().collect());
        (key, true)
    }

    /// Tag for `send_rpc_tracked("session.new", ...)` that preserves the
    /// existing `session.new:` callback prefix while identifying the placeholder.
    pub fn rpc_tag(&self, key: &str) -> String {
        format!("session.new:ws:{}", key)
    }

    pub fn key_from_rpc_tag(tag: &str) -> Option<&str> {
        tag.strip_prefix("session.new:ws:").filter(|k| !k.is_empty())
    }

    /// Handle completion of a placeholder's `session.new` RPC. Returns a toast
    /// message on failure (and marks the placeholder `failed`), or `None` on
    /// success (real replacement still happens via `reconcile`).
    pub fn mark_rpc_result(
        &mut self,
        tag: &str,
        ok: bool,
        active_session_id: Option<String>,
        error_message: Option<String>,
        now_ms: u64,
    ) -> Option<String> {
        let key = Self::key_from_rpc_tag(tag)?.to_string();
        if self.get(&key).is_none() {
            return None;
        }
        if ok {
            self.failure_reasons.remove(&key);
            self.rpc_succeeded_at.insert(key.clone(), now_ms);
            if let Some(sid) = active_session_id.filter(|s| !s.trim().is_empty()) {
                self.bound_sids.insert(key, sid);
            }
            None
        } else {
            let reason = error_message
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| "session.new failed".to_string());
            self.mark_failed(&key, reason.clone());
            Some(reason)
        }
    }

    /// Reconcile placeholders against current real sessions `(session_id, cwd)`.
    /// - Removes a placeholder once a *new* real session (not in baseline) with a
    ///   matching cwd appears in `sessions.list`.
    /// - Removes a placeholder as soon as its bound RPC `activeSessionId` appears
    ///   in `sessions.list`.
    /// - Retires a placeholder `RPC_SUCCESS_GRACE_MS` after RPC success even if
    ///   `sessions.list` has not caught up (the real session exists on backend).
    /// - Marks still-creating placeholders past `timeout_ms` as `failed`.
    pub fn reconcile(&mut self, existing_sessions: &[(String, String)], now_ms: u64) -> ReconcileChanges {
        self.reconcile_with_timeout(existing_sessions, now_ms, DEFAULT_PLACEHOLDER_TIMEOUT_MS)
    }

    pub fn reconcile_with_timeout(
        &mut self,
        existing_sessions: &[(String, String)],
        now_ms: u64,
        timeout_ms: u64,
    ) -> ReconcileChanges {
        let mut changes = ReconcileChanges::default();
        let existing_by_key: Vec<(String, String)> = existing_sessions
            .iter()
            .map(|(sid, cwd)| (sid.clone(), normalize_cwd_key(cwd)))
            .collect();

        let mut to_remove: Vec<String> = Vec::new();
        for item in self.items.iter_mut() {
            let cwd_key = normalize_cwd_key(&item.cwd);
            let baseline = self.baseline_sids.get(&item.key);
            let replaced_by_new = existing_by_key.iter().any(|(sid, ecwd)| {
                *ecwd == cwd_key && !baseline.map(|set| set.contains(sid)).unwrap_or(false)
            });
            let replaced_by_bound = self
                .bound_sids
                .get(&item.key)
                .map(|bound| existing_by_key.iter().any(|(sid, _)| sid == bound))
                .unwrap_or(false);
            let grace_expired = self
                .rpc_succeeded_at
                .get(&item.key)
                .map(|t| now_ms.saturating_sub(*t) >= RPC_SUCCESS_GRACE_MS)
                .unwrap_or(false);

            if replaced_by_new || replaced_by_bound || grace_expired {
                to_remove.push(item.key.clone());
                continue;
            }

            if item.is_creating() && now_ms.saturating_sub(item.started_at_ms) >= timeout_ms {
                let reason = format!("Timed out after {}s while creating session", timeout_ms / 1000);
                self.failure_reasons.insert(item.key.clone(), reason);
                item.status = "failed".to_string();
                changes.changed = true;
                changes.newly_timed_out.push(item.key.clone());
            }
        }

        if !to_remove.is_empty() {
            changes.removed_keys = to_remove.clone();
            self.items.retain(|p| !to_remove.contains(&p.key));
            for k in &to_remove {
                self.purge_meta(k);
            }
            changes.changed = true;
        }
        changes
    }

    /// User clicked dismiss (`x`) on a placeholder row.
    pub fn dismiss(&mut self, key: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|p| p.key != key);
        self.purge_meta(key);
        before != self.items.len()
    }

    fn mark_failed(&mut self, key: &str, reason: String) {
        if let Some(item) = self.items.iter_mut().find(|p| p.key == key) {
            item.status = "failed".to_string();
            self.failure_reasons.insert(key.to_string(), reason);
            self.rpc_succeeded_at.remove(key);
        }
    }

    fn remove_matching_failed(&mut self, cwd_key: &str) {
        let keys: Vec<String> = self
            .items
            .iter()
            .filter(|p| p.is_failed() && normalize_cwd_key(&p.cwd) == cwd_key)
            .map(|p| p.key.clone())
            .collect();
        self.items.retain(|p| !keys.contains(&p.key));
        for k in &keys {
            self.purge_meta(k);
        }
    }

    fn purge_meta(&mut self, key: &str) {
        self.failure_reasons.remove(key);
        self.baseline_sids.remove(key);
        self.bound_sids.remove(key);
        self.rpc_succeeded_at.remove(key);
    }

    fn next_key(&mut self, now_ms: u64) -> String {
        self.next_seq = self.next_seq.wrapping_add(1);
        loop {
            let candidate = format!("wp-{}-{}", now_ms, self.next_seq);
            if !self.items.iter().any(|p| p.key == candidate) {
                return candidate;
            }
            self.next_seq = self.next_seq.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(items: &[(String, String)]) -> Vec<(String, String)> {
        items.to_vec()
    }

    #[test]
    fn path_normalization_and_folder_name() {
        // Explicit cross-platform rules verified on every host OS
        assert_eq!(
            normalize_cwd_key_for(r"\\?\C:\Users\Foo\Bar\", true),
            normalize_cwd_key_for("c:/users/foo/bar", true)
        );
        assert_eq!(normalize_cwd_key_for("/Users/Foo/Bar/", false), "/Users/Foo/Bar");
        assert_ne!(
            normalize_cwd_key_for("/Users/Foo/Bar", false),
            normalize_cwd_key_for("/users/foo/bar", false)
        );

        #[cfg(windows)]
        assert_eq!(normalize_cwd_key(r"\\?\C:\Users\Foo\Bar\"), normalize_cwd_key("c:/users/foo/bar"));
        #[cfg(not(windows))]
        {
            assert_eq!(normalize_cwd_key("/Users/Foo/Bar/"), "/Users/Foo/Bar");
            assert_ne!(normalize_cwd_key("/Users/Foo/Bar"), normalize_cwd_key("/users/foo/bar"));
        }

        assert_eq!(folder_name_of(r"C:\dev\my-project"), "my-project");
        assert_eq!(folder_name_of("/home/user/demo/"), "demo");
        assert_eq!(folder_name_of(""), "workspace");
        assert_eq!(normalize_cwd_key("C:/"), normalize_cwd_key(r"C:\"));
        assert_eq!(normalize_cwd_key("/"), "/");
    }

    #[test]
    fn begin_inserts_immediately_and_dedups_creating() {
        let mut list = PendingWorkspaceList::default();
        let (p1, p2) = if cfg!(windows) {
            (r"C:\dev\alpha", "c:/dev/alpha/")
        } else {
            ("/dev/alpha", "/dev/alpha/")
        };
        let (k1, created1) = list.begin(p1, 1_000, &["sid-old".into()]);
        assert!(created1);
        assert_eq!(list.items.len(), 1);
        assert_eq!(list.items[0].status, "creating");
        assert_eq!(list.items[0].folder_name, "alpha");
        assert_eq!(list.items[0].context_label(), "--%");
        assert_eq!(list.items[0].display_label(), "Creating session...");

        // Second click for same path while creating does not spawn a duplicate.
        let (k2, created2) = list.begin(p2, 1_050, &["sid-old".into()]);
        assert!(!created2);
        assert_eq!(k1, k2);
        assert_eq!(list.items.len(), 1);
    }

    #[test]
    fn preexisting_sessions_in_same_cwd_do_not_replace_placeholder() {
        let mut list = PendingWorkspaceList::default();
        let (p_alpha, p_other, p_alpha_variant) = if cfg!(windows) {
            (r"C:\dev\alpha", r"C:\dev\other", "c:/dev/alpha/")
        } else {
            ("/dev/alpha", "/dev/other", "/dev/alpha/")
        };
        let (key, _) = list.begin(p_alpha, 1_000, &["sid-1".into(), "sid-2".into()]);

        // Existing session in same cwd arrives in sessions.list: placeholder must stay.
        let ch = list.reconcile(&pair(&[("sid-1".into(), p_alpha.into())]), 2_000);
        assert!(!ch.changed);
        assert_eq!(list.items.len(), 1);

        // Unrelated cwd session also leaves it alone.
        list.reconcile(&pair(&[("sid-9".into(), p_other.into())]), 2_100);
        assert_eq!(list.items.len(), 1);

        // New session with matching cwd replaces it seamlessly.
        let ch = list.reconcile(
            &pair(&[
                ("sid-1".into(), p_alpha.into()),
                ("sid-new".into(), p_alpha_variant.into()),
            ]),
            2_500,
        );
        assert!(ch.changed);
        assert!(ch.removed_keys.contains(&key));
        assert!(list.items.is_empty());
        assert!(list.baseline_sids.is_empty());
    }

    #[test]
    fn rpc_success_binds_sid_and_fails_cleanly_on_error() {
        let mut list = PendingWorkspaceList::default();
        let (key, _) = list.begin("/tmp/beta", 10_000, &[]);
        let tag = list.rpc_tag(&key);
        assert_eq!(tag, format!("session.new:ws:{}", key));
        assert_eq!(PendingWorkspaceList::key_from_rpc_tag(&tag), Some(key.as_str()));

        let toast = list.mark_rpc_result(&tag, true, Some("act-42".into()), None, 11_000);
        assert!(toast.is_none());
        // Before sessions.list catches up, placeholder remains (no flash of nothing).
        list.reconcile(&[], 11_500);
        assert_eq!(list.items.len(), 1);
        // Once sessions.list includes act-42, placeholder disappears.
        list.reconcile(&pair(&[("act-42".into(), "/tmp/beta".into())]), 12_000);
        assert!(list.items.is_empty());

        // Failure path: mark failed with real error message, never fake chat.
        let (k_fail, _) = list.begin("/tmp/gamma", 20_000, &[]);
        let tag_fail = list.rpc_tag(&k_fail);
        let err = list.mark_rpc_result(&tag_fail, false, None, Some("model catalog unavailable".into()), 20_500);
        assert_eq!(err.as_deref(), Some("model catalog unavailable"));
        let item = list.get(&k_fail).unwrap();
        assert_eq!(item.status, "failed");
        assert_eq!(item.display_label(), "Failed to create - click to retry");
        assert_eq!(list.failure_reason(&k_fail), Some("model catalog unavailable"));

        // Failed items never time out away silently and survive reconcile.
        list.reconcile(&[], 999_999);
        assert_eq!(list.items.len(), 1);
        assert!(list.dismiss(&k_fail));
        assert!(list.items.is_empty());
    }

    #[test]
    fn timeout_marks_failed_not_infinite_creating_and_retry_resets() {
        let mut list = PendingWorkspaceList::default();
        let (key, _) = list.begin("/tmp/slow", 1_000, &[]);

        // At 29.999s still creating.
        let ch = list.reconcile_with_timeout(&[], 30_999, 30_000);
        assert!(!ch.changed);
        assert!(list.get(&key).unwrap().is_creating());

        // At 30.0s exact boundary transitions to failed and emits timeout key.
        let ch = list.reconcile_with_timeout(&[], 31_000, 30_000);
        assert!(ch.changed);
        assert_eq!(ch.newly_timed_out, vec![key.clone()]);
        assert!(list.get(&key).unwrap().is_failed());
        assert!(list.failure_reason(&key).unwrap().contains("Timed out after 30s"));

        // Retrying via begin replaces the failed item with a fresh creating item.
        let (key2, created2) = list.begin("/tmp/slow", 40_000, &[]);
        assert!(created2);
        assert_ne!(key, key2);
        assert_eq!(list.items.len(), 1);
        assert!(list.get(&key2).unwrap().is_creating());
    }

    #[test]
    fn pure_filter_active_placeholders_handles_cwd_and_timeout() {
        let mut list = PendingWorkspaceList::default();
        let (k_a, _) = list.begin("/ws/a", 1_000, &[]);
        let (k_b, _) = list.begin("/ws/b", 1_000, &[]);
        list.begin("/ws/c", 40_000, &[]);

        let filtered = filter_active_placeholders(
            &list.items,
            &["/ws/a/".to_string()],
            32_000,
            30_000,
        );
        // /ws/a filtered out by real session cwd; /ws/b timed out -> failed; /ws/c still creating.
        assert_eq!(filtered.len(), 2);
        assert!(!filtered.iter().any(|p| p.key == k_a));
        let fb = filtered.iter().find(|p| p.key == k_b).unwrap();
        assert_eq!(fb.status, "failed");
        assert_eq!(filtered[1].status, "creating");
        assert!(filter_active_placeholders(&[], &[], 0, 30_000).is_empty());
    }

    #[test]
    fn rpc_success_grace_period_prevents_duplicate_stuck_row() {
        let mut list = PendingWorkspaceList::default();
        let (key, _) = list.begin("/ws/delta", 1_000, &["old".into()]);
        let tag = list.rpc_tag(&key);
        list.mark_rpc_result(&tag, true, Some("new-sid".into()), None, 2_000);

        // Grace period not yet elapsed: keep visible if sessions.list lags.
        list.reconcile(&[("old".into(), "/ws/delta".into())], 2_000 + RPC_SUCCESS_GRACE_MS - 1);
        assert_eq!(list.items.len(), 1);

        // Grace elapsed: retire placeholder so real session never duplicates.
        list.reconcile(&[("old".into(), "/ws/delta".into())], 2_000 + RPC_SUCCESS_GRACE_MS);
        assert!(list.items.is_empty());
    }
}
