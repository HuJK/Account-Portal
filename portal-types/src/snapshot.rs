//! `GET /sync/v1/snapshot` (DESIGN §4.2).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Team-level monotonic version; also the ETag.
    pub serial: u64,
    pub team: TeamInfo,
    pub users: Vec<SnapshotUser>,
    pub groups: Vec<SnapshotGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamInfo {
    pub name: String,
    /// Inclusive `[lo, hi]` pairs.
    pub uid_ranges: Vec<(u32, u32)>,
    pub gid_ranges: Vec<(u32, u32)>,
    pub home_pattern: String,
    pub default_shell: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotUser {
    pub username: String,
    pub uid: u32,
    pub gid: u32,
    pub crypt_hash: String,
    pub locked: bool,
    pub gecos: String,
    /// `None` → expand `team.home_pattern`.
    pub home: Option<String>,
    /// `None` → `team.default_shell`.
    pub shell: Option<String>,
    pub password_changed_days: Option<u32>,
    pub ssh_keys: Vec<String>,
    /// docker / sudo attributes (DESIGN §2.8).
    #[serde(default)]
    pub host_groups: Vec<HostGroup>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostGroup {
    Docker,
    Sudo,
}

impl HostGroup {
    pub fn as_str(self) -> &'static str {
        match self {
            HostGroup::Docker => "docker",
            HostGroup::Sudo => "sudo",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotGroup {
    pub name: String,
    pub gid: u32,
    pub kind: GroupKindWire,
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupKindWire {
    User,
    Normal,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example from DESIGN §4.2 must keep deserializing.
    #[test]
    fn design_example_round_trips() {
        let json = r#"{
          "serial": 42,
          "team": {"name": "nlplab", "uid_ranges": [[5000, 5999]], "gid_ranges": [[6500, 6599]],
                   "home_pattern": "/home/{username}", "default_shell": "/bin/bash"},
          "users": [{"username": "alice", "uid": 5001, "gid": 5001,
                     "crypt_hash": "$y$j9T$salt$hash", "locked": false,
                     "gecos": "Alice Wang", "home": null, "shell": null,
                     "password_changed_days": 20659,
                     "ssh_keys": ["ssh-ed25519 AAAA... alice@laptop"],
                     "host_groups": ["docker"]}],
          "groups": [{"name": "alice", "gid": 5001, "kind": "user", "members": []},
                     {"name": "gpu", "gid": 6501, "kind": "normal", "members": ["alice", "bob"]}]
        }"#;
        let snap: Snapshot = serde_json::from_str(json).unwrap();
        assert_eq!(snap.users[0].host_groups, vec![HostGroup::Docker]);
        assert_eq!(snap.team.uid_ranges, vec![(5000, 5999)]);
        let again: Snapshot = serde_json::from_str(&serde_json::to_string(&snap).unwrap()).unwrap();
        assert_eq!(snap, again);
    }
}
