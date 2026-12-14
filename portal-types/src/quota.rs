//! Space quotas on the NAS (DESIGN §10.11). The portal says what each user and each
//! project may use on a ZFS dataset; a machine running `portal-agent jobs` sets it there
//! over ssh (`zfs set userquota@uid=…`, `groupquota@gid=…`) and reports what is used.

use serde::{Deserialize, Serialize};

/// `GET /sync/v1/quotas`: one dataset and what goes for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaOrder {
    pub mount_id: i64,
    /// Address of the NAS, numeric.
    pub nfs_host: String,
    /// ZFS dataset, e.g. `MainPool/DS`.
    pub dataset: String,
    /// `false`: only read what is used and what is set; change nothing.
    pub enforce: bool,
    /// Every user of the team: uid and bytes, 0 for no limit.
    pub users: Vec<QuotaLimit>,
    /// Every project group: gid and bytes, 0 for no limit.
    pub groups: Vec<QuotaLimit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaLimit {
    pub id: u32,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaKind {
    User,
    Group,
}

impl QuotaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            QuotaKind::User => "user",
            QuotaKind::Group => "group",
        }
    }
}

/// What the NAS says about one uid or gid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaUsage {
    pub kind: QuotaKind,
    pub id: u32,
    pub used: u64,
    /// The quota in force on the NAS, 0 for none.
    pub quota: u64,
}

/// `POST /sync/v1/quotas/{mount}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaReport {
    #[serde(default)]
    pub rows: Vec<QuotaUsage>,
    /// How many quotas were changed on the NAS this round.
    #[serde(default)]
    pub changed: u64,
    /// Why it could not be read or set; empty when all went well.
    #[serde(default)]
    pub problem: String,
    /// The dataset as a whole; `None` from an agent that does not read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<DatasetSpace>,
}

/// The dataset as a whole, as `zfs get used,available,usedbysnapshots` says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetSpace {
    /// Snapshots and datasets below included.
    pub used: u64,
    pub available: u64,
    /// Of `used`, what only snapshots hold.
    pub snapshots: u64,
}

/// A ZFS dataset name the agent will put on a command line: pool and components of
/// letters, digits and `_ . : -`, nothing that a shell or `zfs` could read as more.
pub fn dataset_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('-')
                && part != "."
                && part != ".."
                && part.chars().all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
        })
}

#[cfg(test)]
mod tests {
    use super::dataset_ok;

    #[test]
    fn dataset_names() {
        for good in ["MainPool/DS", "tank", "pool-1/a.b/c_d:e"] {
            assert!(dataset_ok(good), "{good}");
        }
        for bad in [
            "",
            "/tank",
            "tank/",
            "tank//x",
            "tank/-rf",
            "tank/..",
            "tank/a b",
            "tank;id",
            "tank/$(id)",
            "tank@snap",
        ] {
            assert!(!dataset_ok(bad), "{bad}");
        }
    }
}
