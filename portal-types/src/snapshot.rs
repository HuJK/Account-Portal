//! `GET /sync/v1/snapshot` (DESIGN §4.2).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Team-level monotonic version; also the ETag.
    pub serial: u64,
    pub team: TeamInfo,
    pub users: Vec<SnapshotUser>,
    pub groups: Vec<SnapshotGroup>,
    /// What differs on some machines, by hostname (DESIGN §2.8, §2.11). Every other machine
    /// goes by the users as they are listed.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub machines: std::collections::BTreeMap<String, MachineRules>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineRules {
    /// docker / sudo of its own: username → groups; nobody else has any there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_groups: Option<std::collections::BTreeMap<String, Vec<HostGroup>>>,
    /// The machine belongs to an identity: only these users may log in there. The others
    /// keep their accounts (so files show their names) but are locked on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
}

impl Snapshot {
    /// The snapshot as the machine called `hostname` is to apply it: its own docker / sudo
    /// when it has them, and the users it is not for locked, without keys or host groups.
    pub fn for_host(&mut self, hostname: &str) {
        let machines = std::mem::take(&mut self.machines);
        let Some(rules) = machines.get(hostname) else { return };
        for u in &mut self.users {
            if let Some(own) = &rules.host_groups {
                u.host_groups = own.get(&u.username).cloned().unwrap_or_default();
            }
            if rules.only.as_ref().is_some_and(|only| !only.contains(&u.username)) {
                u.locked = true;
                u.ssh_keys.clear();
                u.host_groups.clear();
            }
        }
    }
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

    #[test]
    fn a_machine_with_its_own_host_groups() {
        let mut snap: Snapshot = serde_json::from_str(
            r#"{"serial": 1,
                "team": {"name": "t", "uid_ranges": [], "gid_ranges": [], "home_pattern": "/home/{username}",
                         "default_shell": "/bin/bash"},
                "users": [{"username": "alice", "uid": 5001, "gid": 5001, "crypt_hash": "!", "locked": false,
                           "gecos": "", "home": null, "shell": null, "password_changed_days": null, "ssh_keys": [],
                           "host_groups": ["docker"]},
                          {"username": "bob", "uid": 5002, "gid": 5002, "crypt_hash": "!", "locked": false,
                           "gecos": "", "home": null, "shell": null, "password_changed_days": null, "ssh_keys": []}],
                "groups": [],
                "machines": {"node02": {"host_groups": {"bob": ["sudo"]}},
                             "phd01": {"only": ["bob"]}}}"#,
        )
        .unwrap();
        let mut other = snap.clone();
        other.for_host("node01");
        assert_eq!(other.users[0].host_groups, vec![HostGroup::Docker]);
        assert!(other.users[1].host_groups.is_empty());
        let mut phd = snap.clone();
        phd.for_host("phd01");
        assert!(phd.users[0].locked && phd.users[0].host_groups.is_empty());
        assert!(!phd.users[1].locked);
        snap.for_host("node02");
        assert!(snap.users[0].host_groups.is_empty());
        assert_eq!(snap.users[1].host_groups, vec![HostGroup::Sudo]);
        assert!(snap.machines.is_empty());
    }
}
