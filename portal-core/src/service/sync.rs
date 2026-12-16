//! What machines pull (DESIGN §4.2, §10.6). Read only; the caller has already checked the
//! machine token and compared the serial with `If-None-Match`.

use std::collections::BTreeMap;

use portal_types::nodes::{NodeMount, NodeVolume, NodesSnapshot, StorageNodes};
use portal_types::snapshot::{GroupKindWire, HostGroup, MachineRules, Snapshot, SnapshotGroup, SnapshotUser, TeamInfo};
use portal_types::storage::VolumeState;

use crate::entity::*;
use crate::error::Result;
use crate::ports::Store;
use crate::storage::dir_mode;
use crate::vo::{gecos, IdRange};

pub struct SyncService;

impl SyncService {
    /// The ETag of everything below.
    pub fn serial(store: &dyn Store, team: TeamId) -> Result<u64> {
        Ok(store.team_get(team)?.serial)
    }

    /// `now` decides which identity memberships still count (§2.11).
    pub fn snapshot(store: &dyn Store, team: TeamId, now: i64) -> Result<Snapshot> {
        let team = store.team_get(team)?;
        let ranges = store.team_ranges(team.id)?;
        let pairs = |r: &[IdRange]| r.iter().map(|r| (r.lo(), r.hi())).collect::<Vec<_>>();

        let mut keys: BTreeMap<UserId, Vec<String>> = BTreeMap::new();
        for k in store.ssh_keys_of_team(team.id)? {
            let line = if k.comment.is_empty() {
                k.key
            } else {
                format!("{} {}", k.key, k.comment)
            };
            keys.entry(k.user_id).or_default().push(line);
        }
        let mut users = store.user_list(team.id)?;
        users.sort_by_key(|u| u.uid);
        let names: BTreeMap<UserId, String> = users.iter().map(|u| (u.id, u.username.as_str().to_string())).collect();

        let mut members: BTreeMap<GroupId, Vec<String>> = BTreeMap::new();
        for (group, user) in store.memberships_of_team(team.id)? {
            if let Some(name) = names.get(&user) {
                members.entry(group).or_default().push(name.clone());
            }
        }
        // A project group that waits for approval, or did not get it, is not on the machines.
        let mut groups = store.group_list(team.id)?;
        groups.retain(|g| g.status == GroupStatus::Active);
        groups.sort_by_key(|g| g.gid);

        // Machines with docker / sudo of their own (§2.8), and machines of an identity, where
        // only its members may log in (§2.11); the rest go by the users as listed.
        let mut machines: BTreeMap<String, MachineRules> = BTreeMap::new();
        let mut members_of: BTreeMap<IdentityId, Vec<String>> = BTreeMap::new();
        // Every member of the org holds its default identity: no machine is closed by it.
        let default = store.org_get(team.org_id)?.default_identity;
        for node in store.node_list(team.id)? {
            let mut rules = MachineRules::default();
            if node.own_host_groups {
                let mut own: BTreeMap<String, Vec<HostGroup>> = BTreeMap::new();
                for (user, group) in store.node_host_groups(node.id)? {
                    if let Some(name) = names.get(&user) {
                        own.entry(name.clone()).or_default().push(group);
                    }
                }
                rules.host_groups = Some(own);
            }
            // Who may log in (§11.1): whoever a live claim on the node covers, and of them
            // only the members of the node's identity. team-everyone with no identity: anybody.
            let claimed = super::gpu::logins(store, &node, now)?;
            let identity = node.identity.filter(|i| Some(*i) != default);
            if let Some(i) = identity {
                if let std::collections::btree_map::Entry::Vacant(slot) = members_of.entry(i) {
                    let accounts: Vec<AccountId> = store
                        .identity_members(i)?
                        .into_iter()
                        .filter(|m| m.current(now))
                        .map(|m| m.account)
                        .collect();
                    let names: Vec<String> = users
                        .iter()
                        .filter(|u| u.account_id.is_some_and(|a| accounts.contains(&a)))
                        .map(|u| u.username.as_str().to_string())
                        .collect();
                    slot.insert(names);
                }
            }
            if claimed.is_some() || identity.is_some() {
                let held = identity.and_then(|i| members_of.get(&i));
                rules.only = Some(
                    users
                        .iter()
                        .filter(|u| claimed.as_ref().is_none_or(|c| c.contains(&u.id)))
                        .map(|u| u.username.as_str().to_string())
                        .filter(|name| held.is_none_or(|h| h.contains(name)))
                        .collect(),
                );
            }
            if rules != MachineRules::default() {
                machines.insert(node.hostname.clone(), rules);
            }
        }

        Ok(Snapshot {
            machines,
            serial: team.serial,
            team: TeamInfo {
                name: team.name,
                uid_ranges: pairs(ranges.uid_ranges()),
                gid_ranges: pairs(ranges.gid_ranges()),
                home_pattern: team.home_pattern,
                default_shell: team.default_shell,
            },
            users: users
                .into_iter()
                .map(|u| SnapshotUser {
                    username: u.username.as_str().to_string(),
                    uid: u.uid.0,
                    gid: u.gid.0,
                    crypt_hash: u.crypt_hash.as_str().to_string(),
                    locked: u.locked,
                    gecos: gecos(&u.profile.full_name),
                    home: u.home,
                    shell: u.shell,
                    password_changed_days: u.password_changed_at.map(|t| (t.max(0) / 86400) as u32),
                    ssh_keys: keys.remove(&u.id).unwrap_or_default(),
                    host_groups: u.host_groups.into_iter().collect(),
                })
                .collect(),
            groups: groups
                .into_iter()
                .map(|g| {
                    let mut m = members.remove(&g.id).unwrap_or_default();
                    m.sort();
                    SnapshotGroup {
                        name: g.name.as_str().to_string(),
                        gid: g.gid.0,
                        kind: match g.kind {
                            GroupKind::User { .. } => GroupKindWire::User,
                            GroupKind::Normal { .. } => GroupKindWire::Normal,
                        },
                        members: m,
                    }
                })
                .collect(),
        })
    }

    /// Every storage of the team with its live volumes. Archived ones are not on the list:
    /// their directories are in the storage's trash, which no machine looks after but the
    /// one that moved them there (DESIGN §10.4).
    pub fn nodes(store: &dyn Store, team: TeamId) -> Result<NodesSnapshot> {
        let serial = store.team_get(team)?.serial;
        let mut storages = Vec::new();
        for s in store.storage_list(team)? {
            let mut volumes = store.volumes_of_storage(s.id)?;
            volumes.retain(|v| !v.is_archived());
            // Parents sort before what is inside them.
            volumes.sort_by(|a, b| a.path.cmp(&b.path));
            // Looked up once per volume: a scan of the list each time would be quadratic.
            let parents: std::collections::BTreeSet<VolumeId> = volumes
                .iter()
                .filter(|v| !v.is_archived())
                .filter_map(|v| v.parent)
                .collect();
            let has_live_child = |id: VolumeId| parents.contains(&id);
            let mut gids = std::collections::BTreeMap::new();
            let mut out = Vec::with_capacity(volumes.len());
            for v in &volumes {
                let (state, gid, mode) = match v.group {
                    Some(g) if !v.is_archived() => (
                        VolumeState::Active,
                        match gids.get(&g) {
                            Some(gid) => *gid,
                            None => {
                                let gid = store.group_get(g)?.gid.0;
                                gids.insert(g, gid);
                                gid
                            }
                        },
                        format!("{:o}", dir_mode(v.group_mode, v.other_mode, has_live_child(v.id))),
                    ),
                    _ => (VolumeState::Archived, 0, "0".to_string()),
                };
                out.push(NodeVolume {
                    id: v.id.0,
                    path: v.path.clone(),
                    state,
                    gid,
                    group_mode: v.group_mode,
                    other_mode: v.other_mode,
                    mode,
                });
            }
            storages.push(StorageNodes {
                id: s.id.0,
                name: s.name,
                nfs_host: s.nfs_host,
                nfs_path: s.nfs_path,
                volumes: out,
            });
        }
        let mounts = store
            .mount_list(team)?
            .into_iter()
            .map(|m| NodeMount {
                nfs_host: m.nfs_host,
                nfs_path: m.nfs_path,
            })
            .collect();
        Ok(NodesSnapshot {
            serial,
            storages,
            mounts,
        })
    }
}
