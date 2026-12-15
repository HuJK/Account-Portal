//! Who may use which GPUs and mount points on one node (DESIGN §2.11, §11).
//!
//! The portal does not send "what everybody has now" but the rules and the data behind them:
//! the node's GPU mode, each GPU's identity, who holds which identity until when, and the
//! approved requests with their times. [`AccessPlan::gpus_at`] works out what everybody has at
//! a given moment; the portal uses it for its pages, `portal-agent` on the node to write the
//! local files that code-server-hub reads. So a request starts and ends on time on the node
//! even while the portal cannot be reached: the agent keeps going with the last plan it got.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// `GET /sync/v1/access`: the plan for the node behind the token.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessPlan {
    /// Every user of the team who is not locked.
    pub users: Vec<String>,
    /// Locked users: no GPU and no mount point, whatever else says so.
    #[serde(default)]
    pub locked: Vec<String>,
    /// Identity key → username → end of the membership (`None`: no end). Only identities
    /// that something in this plan belongs to.
    #[serde(default)]
    pub identities: BTreeMap<String, BTreeMap<String, Option<i64>>>,
    #[serde(default)]
    pub mode: GpuMode,
    /// The GPUs this node has now (absent ones are left out).
    #[serde(default)]
    pub gpus: Vec<PlanGpu>,
    /// Approved requests that have not ended.
    #[serde(default)]
    pub grants: Vec<Grant>,
    /// The team's mount points and the identity each belongs to.
    #[serde(default)]
    pub mounts: Vec<PlanMount>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuMode {
    /// GPUs nobody asked for go to everybody whose identities fit.
    #[default]
    Shared,
    /// The same, but a GPU with an active request goes only to the project that asked.
    Mixed,
    /// Only projects that asked get GPUs.
    Reserved,
}

impl GpuMode {
    pub fn as_str(self) -> &'static str {
        match self {
            GpuMode::Shared => "shared",
            GpuMode::Mixed => "mixed",
            GpuMode::Reserved => "reserved",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "shared" => Some(GpuMode::Shared),
            "mixed" => Some(GpuMode::Mixed),
            "reserved" => Some(GpuMode::Reserved),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanGpu {
    pub uuid: String,
    pub index: u32,
    /// The identity it belongs to (its own, or the node's); `None`: anybody.
    #[serde(default)]
    pub identity: Option<String>,
}

/// An approved request: `users` (the project's members) may use `gpus` from `from` until
/// `until`, as far as their identities fit each GPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: i64,
    pub gpus: Vec<String>,
    pub from: i64,
    pub until: i64,
    pub users: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanMount {
    pub id: i64,
    pub nfs_host: String,
    pub nfs_path: String,
    #[serde(default)]
    pub identity: Option<String>,
}

impl AccessPlan {
    /// Whether `user` holds `identity` at `t`; no identity means anybody.
    pub fn fits(&self, user: &str, identity: Option<&str>, t: i64) -> bool {
        match identity {
            None => true,
            Some(key) => self
                .identities
                .get(key)
                .and_then(|m| m.get(user))
                .is_some_and(|until| until.is_none_or(|u| t < u)),
        }
    }

    /// Username → the UUIDs of the GPUs they may use at `t`, in index order. Every user of
    /// the plan is listed; those with none get an empty list.
    pub fn gpus_at(&self, t: i64) -> BTreeMap<String, Vec<String>> {
        let active: Vec<&Grant> = self.grants.iter().filter(|g| g.from <= t && t < g.until).collect();
        let taken: BTreeSet<&str> = active.iter().flat_map(|g| g.gpus.iter().map(String::as_str)).collect();
        let mut out: BTreeMap<String, BTreeSet<u32>> =
            self.users.iter().map(|u| (u.clone(), BTreeSet::new())).collect();
        let by_uuid: BTreeMap<&str, &PlanGpu> = self.gpus.iter().map(|g| (g.uuid.as_str(), g)).collect();
        for user in &self.users {
            let mine = out.get_mut(user).expect("listed above");
            for gpu in &self.gpus {
                let open = match self.mode {
                    GpuMode::Shared => true,
                    GpuMode::Mixed => !taken.contains(gpu.uuid.as_str()),
                    GpuMode::Reserved => false,
                };
                if open && self.fits(user, gpu.identity.as_deref(), t) {
                    mine.insert(gpu.index);
                }
            }
            for grant in active.iter().filter(|g| g.users.iter().any(|u| u == user)) {
                for uuid in &grant.gpus {
                    if let Some(gpu) = by_uuid.get(uuid.as_str()) {
                        if self.fits(user, gpu.identity.as_deref(), t) {
                            mine.insert(gpu.index);
                        }
                    }
                }
            }
        }
        let uuid_of: BTreeMap<u32, &str> = self.gpus.iter().map(|g| (g.index, g.uuid.as_str())).collect();
        out.into_iter()
            .map(|(u, idx)| {
                (
                    u,
                    idx.into_iter()
                        .filter_map(|i| uuid_of.get(&i).map(|s| s.to_string()))
                        .collect(),
                )
            })
            .collect()
    }

    /// Username → ids of the mount points they may use at `t`.
    pub fn mounts_at(&self, t: i64) -> BTreeMap<String, Vec<i64>> {
        self.users
            .iter()
            .map(|u| {
                let ids = self
                    .mounts
                    .iter()
                    .filter(|m| self.fits(u, m.identity.as_deref(), t))
                    .map(|m| m.id)
                    .collect();
                (u.clone(), ids)
            })
            .collect()
    }

    /// The next moment after `t` at which [`Self::gpus_at`] or [`Self::mounts_at`] may give
    /// something else: a request starting or ending, a membership ending.
    pub fn next_change(&self, t: i64) -> Option<i64> {
        let grants = self.grants.iter().flat_map(|g| [g.from, g.until]);
        let members = self.identities.values().flat_map(|m| m.values().filter_map(|u| *u));
        grants.chain(members).filter(|&x| x > t).min()
    }
}

/// `POST /sync/v1/node`: what the node is and has.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeReport {
    pub hostname: String,
    #[serde(default)]
    pub gpus: Vec<ReportedGpu>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedGpu {
    pub uuid: String,
    pub index: u32,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub memory_mb: u64,
}

/// `/var/lib/account-agent/gpus.json`, the file code-server-hub reads: the same shape as its
/// own mirror (`{"version", "users": {name: [gpu, …]}}`). GPUs are named by their index on
/// this node, as the NVIDIA CDI spec names them, so a node in `shared` mode gives exactly what
/// the hub's own `"all"` gives. Every user of the team is listed, locked ones with none; a
/// user not listed is not the portal's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuFile {
    pub version: u64,
    pub users: BTreeMap<String, Vec<String>>,
    /// Index and UUID of every GPU, for a reader whose CDI spec names GPUs by UUID (older
    /// `nvidia-ctk` does).
    #[serde(default)]
    pub gpus: Vec<FileGpu>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileGpu {
    pub index: u32,
    pub uuid: String,
}

/// `/var/lib/account-agent/mounts.json`: the portal's mount points on this node, and which of
/// them each user may use. The ones a user may not are the ones to hide from them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountFile {
    pub version: u64,
    pub mounts: Vec<LocalMount>,
    pub users: BTreeMap<String, Vec<i64>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalMount {
    pub id: i64,
    /// `address:/path` on the NAS.
    pub server: String,
    /// Where it is mounted on this node; empty when it is not.
    pub local: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> AccessPlan {
        AccessPlan {
            users: vec!["alice".into(), "bob".into(), "carol".into()],
            locked: Vec::new(),
            identities: BTreeMap::from([(
                "phd".to_string(),
                BTreeMap::from([("alice".to_string(), None), ("bob".to_string(), Some(500))]),
            )]),
            mode: GpuMode::Mixed,
            gpus: vec![
                PlanGpu {
                    uuid: "GPU-a".into(),
                    index: 0,
                    identity: None,
                },
                PlanGpu {
                    uuid: "GPU-b".into(),
                    index: 1,
                    identity: None,
                },
                PlanGpu {
                    uuid: "GPU-c".into(),
                    index: 2,
                    identity: Some("phd".into()),
                },
            ],
            grants: vec![Grant {
                id: 1,
                gpus: vec!["GPU-b".into(), "GPU-c".into()],
                from: 100,
                until: 200,
                users: vec!["bob".into(), "carol".into()],
            }],
            mounts: vec![
                PlanMount {
                    id: 1,
                    nfs_host: "10.0.0.7".into(),
                    nfs_path: "/a".into(),
                    identity: None,
                },
                PlanMount {
                    id: 2,
                    nfs_host: "10.0.0.7".into(),
                    nfs_path: "/b".into(),
                    identity: Some("phd".into()),
                },
            ],
        }
    }

    fn at(p: &AccessPlan, t: i64, u: &str) -> Vec<String> {
        p.gpus_at(t)[u].clone()
    }

    #[test]
    fn mixed_mode_and_identities() {
        let p = plan();
        // before the grant: unrequested GPUs for everybody who fits
        assert_eq!(at(&p, 50, "alice"), ["GPU-a", "GPU-b", "GPU-c"]);
        assert_eq!(at(&p, 50, "carol"), ["GPU-a", "GPU-b"]);
        // during it: b and c only for the project, and c only for those with the identity
        assert_eq!(at(&p, 150, "alice"), ["GPU-a"]);
        assert_eq!(at(&p, 150, "bob"), ["GPU-a", "GPU-b", "GPU-c"]);
        assert_eq!(at(&p, 150, "carol"), ["GPU-a", "GPU-b"]);
        // after it, and after bob's membership ended
        assert_eq!(at(&p, 600, "bob"), ["GPU-a", "GPU-b"]);
        assert_eq!(p.next_change(0), Some(100));
        assert_eq!(p.next_change(150), Some(200));
        assert_eq!(p.next_change(200), Some(500));
        assert_eq!(p.next_change(500), None);
    }

    #[test]
    fn shared_and_reserved() {
        let mut p = plan();
        p.mode = GpuMode::Shared;
        assert_eq!(at(&p, 150, "alice"), ["GPU-a", "GPU-b", "GPU-c"]);
        p.mode = GpuMode::Reserved;
        assert!(at(&p, 50, "alice").is_empty());
        assert_eq!(at(&p, 150, "carol"), ["GPU-b"]);
    }

    #[test]
    fn mounts_follow_identities() {
        let p = plan();
        let m = p.mounts_at(600);
        assert_eq!(m["alice"], [1, 2]);
        assert_eq!(m["bob"], [1]);
        assert_eq!(p.mounts_at(0)["bob"], [1, 2]);
    }
}
