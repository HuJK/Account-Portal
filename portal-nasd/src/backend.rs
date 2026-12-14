//! Account backends. Both NAS systems are appliances: hand-edited `/etc/passwd` and
//! `/etc/group` get overwritten, so accounts go through the vendor's own tooling.

use portal_types::storage::{Problem, StorageGroup, StorageUser};
use serde::Deserialize;

pub trait AccountBackend {
    /// Make the NAS know these users and groups. Accounts are created locked, without a
    /// login shell or home. Only ids inside the team ranges are touched; a name or id that
    /// collides with an existing local account is skipped and reported.
    fn apply(&self, users: &[StorageUser], groups: &[StorageGroup]) -> Vec<Problem>;

    /// Membership changes only take effect once the NAS drops its group cache.
    fn flush_group_cache(&self);
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    Truenas,
    Synology,
}

pub fn make(kind: BackendKind) -> Box<dyn AccountBackend> {
    match kind {
        BackendKind::Truenas => Box::new(TrueNasBackend),
        BackendKind::Synology => Box::new(SynologyBackend),
    }
}

/// TrueNAS Core: `midclt call user.create / group.create / …` (work item NAS-06).
pub struct TrueNasBackend;

impl AccountBackend for TrueNasBackend {
    fn apply(&self, _users: &[StorageUser], _groups: &[StorageGroup]) -> Vec<Problem> {
        vec![not_implemented("TrueNasBackend::apply (NAS-06)")]
    }
    fn flush_group_cache(&self) {}
}

/// Synology DSM: `synouser` / `synogroup` (work item NAS-07).
pub struct SynologyBackend;

impl AccountBackend for SynologyBackend {
    fn apply(&self, _users: &[StorageUser], _groups: &[StorageGroup]) -> Vec<Problem> {
        vec![not_implemented("SynologyBackend::apply (NAS-07)")]
    }
    fn flush_group_cache(&self) {}
}

fn not_implemented(what: &str) -> Problem {
    Problem {
        subject: "backend".into(),
        message: format!("not implemented: {what}"),
    }
}
