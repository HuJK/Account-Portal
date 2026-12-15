//! The merge of DESIGN §6.2 and §6.3 as pure functions: local file contents and a snapshot
//! in, new file contents out. Nothing here touches the disk.
//!
//! Lines outside the managed ranges are carried over byte for byte, so the files are
//! handled as bytes: a GECOS field in some old encoding must survive.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::Hasher;

use anyhow::{bail, ensure, Result};
use portal_types::snapshot::{GroupKindWire, Snapshot};
use portal_types::HostGroup;

use crate::host_groups::{merge_members, pick_local_group};

/// Ids below this are never the agent's business, whatever the server says (DESIGN §6.2).
pub const MIN_MANAGED_ID: u32 = 1000;

/// The id ranges this run manages: the snapshot's ranges plus the ranges of the previous
/// run, so entries that fell out of a shrunken range are still cleaned up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Managed(Vec<(u32, u32)>);

impl Managed {
    pub fn new(ranges: impl IntoIterator<Item = (u32, u32)>) -> Result<Self> {
        let ranges: Vec<(u32, u32)> = ranges.into_iter().collect();
        for (lo, hi) in &ranges {
            ensure!(
                *lo >= MIN_MANAGED_ID && lo <= hi,
                "refusing the range {lo}-{hi}: it is empty or reaches below {MIN_MANAGED_ID}"
            );
        }
        Ok(Self(ranges))
    }
    pub fn contains(&self, id: u32) -> bool {
        self.0.iter().any(|(lo, hi)| (*lo..=*hi).contains(&id))
    }
}

/// The four files as read from disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Local {
    pub passwd: Vec<u8>,
    pub shadow: Vec<u8>,
    pub group: Vec<u8>,
    /// `None` when the system has no gshadow.
    pub gshadow: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub files: Local,
    /// Local group → members the agent is responsible for (DESIGN §6.3 step 4).
    pub host_members: BTreeMap<String, BTreeSet<String>>,
    /// Things worth a log line: an attribute nobody can honour here, and the like.
    pub notes: Vec<String>,
}

fn lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split(|b| *b == b'\n').filter(|l| !l.is_empty())
}

fn fields(line: &[u8]) -> Vec<&[u8]> {
    line.split(|b| *b == b':').collect()
}

/// The numeric id in field `n`, when the line has the shape of an entry at all.
fn id_field(line: &[u8], n: usize) -> Option<u32> {
    std::str::from_utf8(fields(line).get(n)?).ok()?.parse().ok()
}

fn name_of(line: &[u8]) -> &[u8] {
    line.split(|b| *b == b':').next().unwrap_or(&[])
}

fn push_line(out: &mut Vec<u8>, line: &[u8]) {
    out.extend_from_slice(line);
    out.push(b'\n');
}

fn posix_name(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        && s.len() <= 32
}

/// Text that lands in a colon separated, line based file.
fn field_safe(s: &str) -> bool {
    !s.chars().any(|c| c == ':' || c.is_control())
}

fn path_safe(s: &str) -> bool {
    s.starts_with('/') && field_safe(s) && !s.chars().any(char::is_whitespace)
}

/// The agent runs as root and writes what it is told into passwd and shadow, so it checks
/// the snapshot itself instead of trusting that the server did (DESIGN §8).
pub fn check_snapshot(snap: &Snapshot, min_users: usize) -> Result<()> {
    ensure!(
        snap.users.len() >= min_users,
        "the snapshot has {} users, fewer than min_users_guard = {min_users}: not applying it",
        snap.users.len()
    );
    let uid_ranges = Managed::new(snap.team.uid_ranges.iter().copied())?;
    let gid_ranges = Managed::new(snap.team.gid_ranges.iter().copied())?;
    ensure!(
        path_safe(&snap.team.home_pattern.replace("{username}", "u")),
        "bad home pattern"
    );
    ensure!(path_safe(&snap.team.default_shell), "bad default shell");

    let mut names = BTreeSet::new();
    let mut uids = BTreeSet::new();
    for u in &snap.users {
        let n = &u.username;
        ensure!(posix_name(n), "bad username {n:?}");
        ensure!(
            uid_ranges.contains(u.uid),
            "{n}: uid {} is outside the team's uid ranges",
            u.uid
        );
        ensure!(names.insert(n.as_str()), "username {n} appears twice");
        ensure!(uids.insert(u.uid), "uid {} appears twice", u.uid);
        ensure!(
            field_safe(&u.crypt_hash) && !u.crypt_hash.chars().any(char::is_whitespace),
            "{n}: bad characters in the password hash"
        );
        ensure!(field_safe(&u.gecos), "{n}: bad characters in the GECOS field");
        ensure!(u.home.as_deref().is_none_or(path_safe), "{n}: bad home directory");
        ensure!(u.shell.as_deref().is_none_or(path_safe), "{n}: bad shell");
        for key in &u.ssh_keys {
            ensure!(
                !key.trim().is_empty() && !key.chars().any(char::is_control),
                "{n}: bad characters in an ssh key"
            );
        }
    }
    let mut group_names = BTreeSet::new();
    let mut gids = BTreeMap::new();
    for g in &snap.groups {
        let n = &g.name;
        ensure!(posix_name(n), "bad group name {n:?}");
        ensure!(group_names.insert(n.as_str()), "group {n} appears twice");
        ensure!(gids.insert(g.gid, g.kind).is_none(), "gid {} appears twice", g.gid);
        match g.kind {
            GroupKindWire::User => ensure!(
                snap.users.iter().any(|u| u.uid == g.gid && u.username == *n),
                "user group {n} has no user"
            ),
            GroupKindWire::Normal => {
                ensure!(
                    gid_ranges.contains(g.gid),
                    "{n}: gid {} is outside the team's gid ranges",
                    g.gid
                )
            }
        }
        for m in &g.members {
            ensure!(
                names.contains(m.as_str()),
                "group {n}: member {m} is not in the snapshot"
            );
        }
    }
    for u in &snap.users {
        let ok = u.gid == u.uid || gids.get(&u.gid) == Some(&GroupKindWire::Normal);
        ensure!(
            ok,
            "{}: primary gid {} is neither the own uid nor a normal group",
            u.username,
            u.gid
        );
    }
    Ok(())
}

/// The shadow password field. A locked user keeps the hash behind `!`; an empty hash is
/// never written, because an empty field means "no password needed".
fn shadow_hash(hash: &str, locked: bool) -> String {
    let already = hash.starts_with('!') || hash.starts_with('*');
    if hash.is_empty() {
        "!".into()
    } else if locked && !already {
        format!("!{hash}")
    } else {
        hash.into()
    }
}

/// Step 3 and step 4 of §6.2, then the host groups of §6.3.
pub fn merge(
    local: &Local,
    snap: &Snapshot,
    managed: &Managed,
    host_groups: &BTreeMap<HostGroup, Vec<String>>,
    previous_host_members: &BTreeMap<String, BTreeSet<String>>,
    min_users: usize,
) -> Result<Merged> {
    check_snapshot(snap, min_users)?;
    // Everything the snapshot brings must be inside what this run manages; otherwise the
    // next run would not recognise its own lines.
    for u in &snap.users {
        ensure!(managed.contains(u.uid), "uid {} is not in the managed set", u.uid);
    }
    for g in &snap.groups {
        ensure!(managed.contains(g.gid), "gid {} is not in the managed set", g.gid);
    }
    let new_users: BTreeSet<&[u8]> = snap.users.iter().map(|u| u.username.as_bytes()).collect();
    let new_groups: BTreeSet<&[u8]> = snap.groups.iter().map(|g| g.name.as_bytes()).collect();

    // Names the portal brings that a local line outside M already has: all of them are
    // reported at once, so that whoever sets the machine up can settle them in one go.
    let mut clashes: Vec<String> = Vec::new();

    // ---- passwd: keep what is outside M, append the snapshot
    let mut passwd = Vec::with_capacity(local.passwd.len());
    let mut gone_users: BTreeSet<&[u8]> = BTreeSet::new();
    for line in lines(&local.passwd) {
        match id_field(line, 2) {
            Some(uid) if managed.contains(uid) => {
                gone_users.insert(name_of(line));
            }
            _ => {
                if new_users.contains(name_of(line)) {
                    clashes.push(format!(
                        "the local account {} (uid {}) is outside the managed ranges and has the name of a portal user: \
                         remove or rename it here first",
                        String::from_utf8_lossy(name_of(line)),
                        id_field(line, 2).map(|u| u.to_string()).unwrap_or_default()
                    ));
                }
                push_line(&mut passwd, line);
            }
        }
    }
    let mut users: Vec<_> = snap.users.iter().collect();
    users.sort_by_key(|u| u.uid);
    for u in &users {
        let home = match &u.home {
            Some(h) => h.clone(),
            None => snap.team.home_pattern.replace("{username}", &u.username),
        };
        let shell = u.shell.as_deref().unwrap_or(&snap.team.default_shell);
        let line = format!("{}:x:{}:{}:{}:{home}:{shell}", u.username, u.uid, u.gid, u.gecos);
        push_line(&mut passwd, line.as_bytes());
    }

    // ---- shadow: by name, since it has no uid
    let mut shadow = Vec::with_capacity(local.shadow.len());
    for line in lines(&local.shadow) {
        let name = name_of(line);
        if !gone_users.contains(name) && !new_users.contains(name) {
            push_line(&mut shadow, line);
        }
    }
    for u in &users {
        let changed = u.password_changed_days.map(|d| d.to_string()).unwrap_or_default();
        // A locked account is also expired: `!` alone does not stop ssh keys or cron.
        let expire = if u.locked { "1" } else { "" };
        let line = format!(
            "{}:{}:{changed}:0:99999:7::{expire}:",
            u.username,
            shadow_hash(&u.crypt_hash, u.locked)
        );
        push_line(&mut shadow, line.as_bytes());
    }

    // ---- group
    let mut group = Vec::with_capacity(local.group.len());
    let mut gone_groups: BTreeSet<&[u8]> = BTreeSet::new();
    let mut local_groups = BTreeSet::new();
    for line in lines(&local.group) {
        match id_field(line, 2) {
            Some(gid) if managed.contains(gid) => {
                gone_groups.insert(name_of(line));
            }
            _ => {
                if new_groups.contains(name_of(line)) {
                    clashes.push(format!(
                        "the local group {} (gid {}) is outside the managed ranges and has the name of a portal group: \
                         remove or rename it here first (groupdel)",
                        String::from_utf8_lossy(name_of(line)),
                        id_field(line, 2).map(|g| g.to_string()).unwrap_or_default()
                    ));
                }
                if let Ok(name) = std::str::from_utf8(name_of(line)) {
                    local_groups.insert(name.to_string());
                }
                push_line(&mut group, line);
            }
        }
    }
    if !clashes.is_empty() {
        bail!(
            "{} local name(s) clash with the portal; nothing was changed:\n  {}",
            clashes.len(),
            clashes.join("\n  ")
        );
    }
    let mut groups: Vec<_> = snap.groups.iter().collect();
    groups.sort_by_key(|g| g.gid);
    for g in &groups {
        let line = format!("{}:x:{}:{}", g.name, g.gid, g.members.join(","));
        push_line(&mut group, line.as_bytes());
    }

    // ---- gshadow, where the system has one
    let mut gshadow = local.gshadow.as_ref().map(|old| {
        let mut out = Vec::with_capacity(old.len());
        for line in lines(old) {
            let name = name_of(line);
            if !gone_groups.contains(name) && !new_groups.contains(name) {
                push_line(&mut out, line);
            }
        }
        for g in &groups {
            push_line(&mut out, format!("{}:!::{}", g.name, g.members.join(",")).as_bytes());
        }
        out
    });

    // ---- host groups (§6.3): the member field of existing local groups, nothing else
    let mut notes = Vec::new();
    let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (attr, candidates) in host_groups {
        let holders: BTreeSet<String> = snap
            .users
            .iter()
            .filter(|u| u.host_groups.contains(attr))
            .map(|u| u.username.clone())
            .collect();
        match pick_local_group(candidates, &local_groups) {
            Some(name) => wanted.entry(name.to_string()).or_default().extend(holders),
            None if !holders.is_empty() && candidates.is_empty() => notes.push(format!(
                "{} users have the {} attribute, which this node refuses",
                holders.len(),
                attr.as_str()
            )),
            None if !holders.is_empty() => notes.push(format!(
                "{} users have the {} attribute, but none of the groups {candidates:?} exists here",
                holders.len(),
                attr.as_str()
            )),
            None => {}
        }
    }
    let mut host_members = BTreeMap::new();
    let touched: BTreeSet<&String> = wanted.keys().chain(previous_host_members.keys()).collect();
    for name in touched {
        if !local_groups.contains(name) {
            continue;
        }
        let empty = BTreeSet::new();
        let want = wanted.get(name).unwrap_or(&empty);
        let before = previous_host_members.get(name).unwrap_or(&empty);
        let mut current = Vec::new();
        group = rewrite_members(&group, name, 3, |members| {
            current = members.to_vec();
            merge_members(members, before, want)
        });
        if let Some(gs) = &mut gshadow {
            *gs = rewrite_members(gs, name, 3, |members| merge_members(members, before, want));
        }
        // Responsible for: what it added before and still wants, and what it adds now.
        // Somebody an administrator put there by hand is never recorded, so never removed.
        let mine: BTreeSet<String> = want
            .iter()
            .filter(|u| before.contains(*u) || !current.contains(u))
            .cloned()
            .collect();
        if !mine.is_empty() {
            host_members.insert(name.clone(), mine);
        }
    }

    Ok(Merged {
        files: Local {
            passwd,
            shadow,
            group,
            gshadow,
        },
        host_members,
        notes,
    })
}

/// Rewrites the comma separated member list in field `n` of the line named `name`; every
/// other byte of the file stays.
fn rewrite_members(data: &[u8], name: &str, n: usize, mut f: impl FnMut(&[String]) -> Vec<String>) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    for line in lines(data) {
        let mut parts = fields(line);
        if name_of(line) != name.as_bytes() || parts.len() <= n {
            push_line(&mut out, line);
            continue;
        }
        let members: Vec<String> = String::from_utf8_lossy(parts[n])
            .split(',')
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .collect();
        let new = f(&members).join(",");
        parts[n] = new.as_bytes();
        push_line(&mut out, &parts.join(&b':'));
    }
    out
}

/// A fingerprint of the lines the agent owns in the local files. When it no longer matches
/// what the last run recorded, somebody changed them and the snapshot is applied again
/// even though the server has nothing new.
pub fn managed_digest(local: &Local, managed: &Managed, host_members: &BTreeMap<String, BTreeSet<String>>) -> u64 {
    // SipHash with fixed keys: stable from run to run. Should a toolchain change the
    // function, the worst case is one extra full sync.
    #[allow(deprecated)]
    let mut h = std::hash::SipHasher::new();
    let mut names: BTreeSet<&[u8]> = BTreeSet::new();
    for line in lines(&local.passwd) {
        if id_field(line, 2).is_some_and(|uid| managed.contains(uid)) {
            names.insert(name_of(line));
            h.write(line);
            h.write_u8(b'\n');
        }
    }
    for line in lines(&local.shadow) {
        if names.contains(name_of(line)) {
            h.write(line);
            h.write_u8(b'\n');
        }
    }
    for line in lines(&local.group) {
        let host = std::str::from_utf8(name_of(line)).is_ok_and(|n| host_members.contains_key(n));
        if host || id_field(line, 2).is_some_and(|gid| managed.contains(gid)) {
            h.write(line);
            h.write_u8(b'\n');
        }
    }
    h.finish()
}

/// What a run would change, for `--dry-run`. Password hashes are not shown.
pub fn describe(old: &Local, new: &Local) -> Vec<String> {
    fn mask(file: &str, line: &[u8]) -> String {
        let text = String::from_utf8_lossy(line).into_owned();
        if file != "shadow" && file != "gshadow" {
            return text;
        }
        let mut parts: Vec<&str> = text.split(':').collect();
        if parts.len() > 1 && parts[1].len() > 1 {
            parts[1] = if parts[1].starts_with('!') { "!<hash>" } else { "<hash>" };
        }
        parts.join(":")
    }
    let empty = Vec::new();
    let mut out = Vec::new();
    for (file, a, b) in [
        ("passwd", &old.passwd, &new.passwd),
        ("shadow", &old.shadow, &new.shadow),
        ("group", &old.group, &new.group),
        (
            "gshadow",
            old.gshadow.as_ref().unwrap_or(&empty),
            new.gshadow.as_ref().unwrap_or(&empty),
        ),
    ] {
        let before: BTreeSet<&[u8]> = lines(a).collect();
        let after: BTreeSet<&[u8]> = lines(b).collect();
        // A changed hash would show as the same masked line removed and added.
        let removed: BTreeSet<String> = before.difference(&after).map(|l| mask(file, l)).collect();
        let added: BTreeSet<String> = after.difference(&before).map(|l| mask(file, l)).collect();
        for line in &removed {
            if added.contains(line) {
                out.push(format!("{file}: ~{line}   (password changed)"));
            } else {
                out.push(format!("{file}: -{line}"));
            }
        }
        for line in added.difference(&removed) {
            out.push(format!("{file}: +{line}"));
        }
    }
    out
}

#[cfg(test)]
pub mod tests {
    use portal_types::snapshot::{SnapshotGroup, SnapshotUser, TeamInfo};

    use super::*;

    pub const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n\
        daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin\n\
        +::::::\n\
        # a comment somebody left\n\
        localadmin:x:1000:1000:Local Admin,,,:/home/localadmin:/bin/bash\n\
        nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n";
    pub const SHADOW: &str = "root:$y$j9T$rootsalt$roothash:19000:0:99999:7:::\n\
        daemon:*:19000:0:99999:7:::\n\
        localadmin:$6$localsalt$localhash:19500:0:99999:7:::\n\
        nobody:*:19000:0:99999:7:::\n";
    pub const GROUP: &str = "root:x:0:\n\
        sudo:x:27:localadmin\n\
        docker:x:998:\n\
        localadmin:x:1000:\n\
        nogroup:x:65534:\n";
    pub const GSHADOW: &str = "root:*::\nsudo:*::localadmin\ndocker:!::\nlocaladmin:!::\nnogroup:*::\n";

    pub fn local() -> Local {
        Local {
            passwd: PASSWD.into(),
            shadow: SHADOW.into(),
            group: GROUP.into(),
            gshadow: Some(GSHADOW.into()),
        }
    }

    pub fn user(name: &str, uid: u32) -> SnapshotUser {
        SnapshotUser {
            username: name.into(),
            uid,
            gid: uid,
            crypt_hash: format!("$y$j9T${name}salt${name}hash"),
            locked: false,
            gecos: String::new(),
            home: None,
            shell: None,
            password_changed_days: Some(20000),
            ssh_keys: vec![],
            host_groups: vec![],
        }
    }

    fn user_group(name: &str, gid: u32) -> SnapshotGroup {
        SnapshotGroup {
            name: name.into(),
            gid,
            kind: GroupKindWire::User,
            members: vec![],
        }
    }

    pub fn snapshot() -> Snapshot {
        Snapshot {
            serial: 7,
            team: TeamInfo {
                name: "nlplab".into(),
                uid_ranges: vec![(5000, 5999)],
                gid_ranges: vec![(6500, 6599)],
                home_pattern: "/home/{username}".into(),
                default_shell: "/bin/bash".into(),
            },
            users: vec![
                SnapshotUser {
                    gecos: "Bob".into(),
                    gid: 6500,
                    shell: Some("/bin/zsh".into()),
                    home: Some("/data/bob".into()),
                    ..user("bob", 5002)
                },
                SnapshotUser {
                    gecos: "Alice Wang".into(),
                    host_groups: vec![HostGroup::Docker, HostGroup::Sudo],
                    ..user("alice", 5001)
                },
            ],
            groups: vec![
                SnapshotGroup {
                    name: "gpu".into(),
                    gid: 6500,
                    kind: GroupKindWire::Normal,
                    members: vec!["alice".into(), "bob".into()],
                },
                user_group("bob", 5002),
                user_group("alice", 5001),
            ],
            machines: Default::default(),
        }
    }

    pub fn managed() -> Managed {
        Managed::new([(5000, 5999), (6500, 6599)]).unwrap()
    }

    fn host_cfg() -> BTreeMap<HostGroup, Vec<String>> {
        BTreeMap::from([
            (HostGroup::Docker, vec!["docker".to_string()]),
            (HostGroup::Sudo, vec!["sudo".to_string(), "wheel".to_string()]),
        ])
    }

    fn run(local: &Local, snap: &Snapshot) -> Merged {
        merge(local, snap, &managed(), &host_cfg(), &BTreeMap::new(), 1).unwrap()
    }

    fn text(v: &[u8]) -> &str {
        std::str::from_utf8(v).unwrap()
    }

    #[test]
    fn appends_the_snapshot_and_keeps_everything_else() {
        let m = run(&local(), &snapshot());
        assert_eq!(
            text(&m.files.passwd),
            format!(
                "{PASSWD}alice:x:5001:5001:Alice Wang:/home/alice:/bin/bash\n\
                 bob:x:5002:6500:Bob:/data/bob:/bin/zsh\n"
            )
        );
        assert_eq!(
            text(&m.files.shadow),
            format!(
                "{SHADOW}alice:$y$j9T$alicesalt$alicehash:20000:0:99999:7:::\n\
                 bob:$y$j9T$bobsalt$bobhash:20000:0:99999:7:::\n"
            )
        );
        // docker and sudo got alice in their member field and nothing else changed
        assert_eq!(
            text(&m.files.group),
            "root:x:0:\nsudo:x:27:localadmin,alice\ndocker:x:998:alice\nlocaladmin:x:1000:\nnogroup:x:65534:\n\
             alice:x:5001:\nbob:x:5002:\ngpu:x:6500:alice,bob\n"
        );
        assert_eq!(
            text(m.files.gshadow.as_ref().unwrap()),
            "root:*::\nsudo:*::localadmin,alice\ndocker:!::alice\nlocaladmin:!::\nnogroup:*::\n\
             alice:!::\nbob:!::\ngpu:!::alice,bob\n"
        );
        let alice: BTreeSet<String> = ["alice".to_string()].into();
        assert_eq!(
            m.host_members,
            BTreeMap::from([("docker".to_string(), alice.clone()), ("sudo".to_string(), alice)])
        );
        assert!(m.notes.is_empty());
    }

    #[test]
    fn is_idempotent() {
        let once = run(&local(), &snapshot());
        let twice = merge(&once.files, &snapshot(), &managed(), &host_cfg(), &once.host_members, 1).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn follows_deletions_changes_and_locks() {
        let first = run(&local(), &snapshot());
        let mut snap = snapshot();
        snap.users.retain(|u| u.username != "bob"); // deleted on the server
        snap.groups.retain(|g| g.name != "bob");
        snap.groups[0].members = vec!["alice".into()];
        snap.users[0].locked = true;
        snap.users[0].host_groups = vec![HostGroup::Docker]; // sudo taken away
        snap.users.push(user("carol", 5003));
        snap.groups.push(user_group("carol", 5003));
        let m = merge(&first.files, &snap, &managed(), &host_cfg(), &first.host_members, 1).unwrap();
        assert_eq!(
            text(&m.files.passwd),
            format!(
                "{PASSWD}alice:x:5001:5001:Alice Wang:/home/alice:/bin/bash\n\
                 carol:x:5003:5003::/home/carol:/bin/bash\n"
            )
        );
        // locked: the hash is kept behind `!` and the account is expired
        assert_eq!(
            text(&m.files.shadow),
            format!(
                "{SHADOW}alice:!$y$j9T$alicesalt$alicehash:20000:0:99999:7::1:\n\
                 carol:$y$j9T$carolsalt$carolhash:20000:0:99999:7:::\n"
            )
        );
        assert_eq!(
            text(&m.files.group),
            "root:x:0:\nsudo:x:27:localadmin\ndocker:x:998:alice\nlocaladmin:x:1000:\nnogroup:x:65534:\n\
             alice:x:5001:\ncarol:x:5003:\ngpu:x:6500:alice\n"
        );
        assert_eq!(m.host_members.keys().collect::<Vec<_>>(), ["docker"]);
        // and back to nothing: every line the agent ever added is gone again
        let mut none = snapshot();
        none.users.clear();
        none.groups.clear();
        let m = merge(&m.files, &none, &managed(), &host_cfg(), &m.host_members, 0).unwrap();
        assert_eq!(m.files, local());
        assert!(m.host_members.is_empty());
    }

    #[test]
    fn a_range_that_shrank_is_still_cleaned() {
        let first = run(&local(), &snapshot());
        // The team moved to 7000-7999 / 8500-8599; the previous ranges come from the state.
        let mut snap = snapshot();
        snap.team.uid_ranges = vec![(7000, 7999)];
        snap.team.gid_ranges = vec![(8500, 8599)];
        snap.users = vec![user("alice", 7001)];
        snap.groups = vec![user_group("alice", 7001)];
        let both = Managed::new([(7000, 7999), (8500, 8599), (5000, 5999), (6500, 6599)]).unwrap();
        let m = merge(&first.files, &snap, &both, &BTreeMap::new(), &first.host_members, 1).unwrap();
        assert_eq!(
            text(&m.files.passwd),
            format!("{PASSWD}alice:x:7001:7001::/home/alice:/bin/bash\n")
        );
        assert_eq!(
            text(&m.files.group),
            format!("{GROUP}alice:x:7001:\n"),
            "bob, gpu and the old alice are gone; docker and sudo lost what the agent had added"
        );
        // Without the old ranges, the stale lines would stay and alice would exist twice.
        let only_new = Managed::new([(7000, 7999), (8500, 8599)]).unwrap();
        assert!(merge(&first.files, &snap, &only_new, &BTreeMap::new(), &BTreeMap::new(), 1).is_err());
    }

    #[test]
    fn host_groups_leave_manual_members_alone() {
        // An administrator put alice into docker by hand before the portal said so.
        let mut l = local();
        l.group = GROUP.replace("docker:x:998:", "docker:x:998:alice").into();
        let m = run(&l, &snapshot());
        assert!(text(&m.files.group).contains("docker:x:998:alice\n"));
        assert!(
            !m.host_members.contains_key("docker"),
            "not the agent's doing, so not recorded"
        );
        // The portal takes the attribute away: alice stays, because the agent never added her.
        let mut snap = snapshot();
        snap.users[1].host_groups = vec![];
        let m = merge(&m.files, &snap, &managed(), &host_cfg(), &m.host_members, 1).unwrap();
        assert!(text(&m.files.group).contains("docker:x:998:alice\n"));
        assert!(text(&m.files.group).contains("sudo:x:27:localadmin\n"));
    }

    #[test]
    fn host_group_candidates() {
        // Fedora: no sudo group, wheel instead. No docker installed.
        let mut l = local();
        l.group = "root:x:0:\nwheel:x:10:localadmin\n".into();
        l.gshadow = None;
        let m = run(&l, &snapshot());
        assert_eq!(
            text(&m.files.group),
            "root:x:0:\nwheel:x:10:localadmin,alice\nalice:x:5001:\nbob:x:5002:\ngpu:x:6500:alice,bob\n"
        );
        assert_eq!(m.files.gshadow, None);
        assert_eq!(m.notes.len(), 1);
        assert!(m.notes[0].contains("docker") && m.notes[0].contains("exists here"));
        // `sudo = []`: the node refuses the attribute and takes back what it had given.
        let cfg = BTreeMap::from([
            (HostGroup::Sudo, vec![]),
            (HostGroup::Docker, vec!["docker".to_string()]),
        ]);
        let m2 = merge(&m.files, &snapshot(), &managed(), &cfg, &m.host_members, 1).unwrap();
        assert!(text(&m2.files.group).contains("wheel:x:10:localadmin\n"));
        assert!(m2.notes.iter().any(|n| n.contains("sudo") && n.contains("refuses")));
        assert!(m2.host_members.is_empty());
    }

    #[test]
    fn refuses_what_would_damage_the_system() {
        let l = local();
        let try_merge = |snap: &Snapshot, min| merge(&l, snap, &managed(), &host_cfg(), &BTreeMap::new(), min);
        // min_users_guard: a wiped server must not wipe the node
        let mut empty = snapshot();
        empty.users.clear();
        empty.groups.clear();
        assert!(try_merge(&empty, 1)
            .unwrap_err()
            .to_string()
            .contains("min_users_guard"));
        assert!(try_merge(&snapshot(), 3).is_err());
        // ranges below 1000 are refused whatever the server says
        let mut low = snapshot();
        low.team.uid_ranges = vec![(0, 5999)];
        assert!(try_merge(&low, 1).unwrap_err().to_string().contains("below 1000"));
        assert!(Managed::new([(999, 2000)]).is_err());
        // a name that already belongs to a local account or group
        let mut clash = snapshot();
        clash.users[1].username = "localadmin".into();
        clash.groups[2].name = "localadmin".into();
        clash.groups[0].members = vec!["bob".into()];
        // all of them at once, the account and the group
        let e = try_merge(&clash, 1).unwrap_err().to_string();
        assert!(
            e.contains("2 local name(s)")
                && e.contains("local account localadmin")
                && e.contains("local group localadmin"),
            "{e}"
        );
        let mut clash = snapshot();
        clash.groups[0].name = "docker".into();
        assert!(try_merge(&clash, 1).unwrap_err().to_string().contains("docker"));

        type Break = fn(&mut Snapshot);
        let cases: &[(&str, Break)] = &[
            ("line injection through GECOS", |s| {
                s.users[0].gecos = "x\nroot2::0:0::/:/bin/sh".into()
            }),
            ("a colon in GECOS", |s| s.users[0].gecos = "a:b".into()),
            ("a colon in the hash", |s| s.users[0].crypt_hash = "$6$a:b".into()),
            ("a newline in the hash", |s| s.users[0].crypt_hash = "x\nroot::0".into()),
            ("a relative shell", |s| s.users[0].shell = Some("bin/sh".into())),
            ("a home with a colon", |s| s.users[0].home = Some("/home/a:b".into())),
            ("a bad default shell", |s| s.team.default_shell = "/bin/sh\n".into()),
            ("an upper case username", |s| s.users[0].username = "Bob".into()),
            ("uid 0", |s| s.users[0].uid = 0),
            ("a uid outside the ranges", |s| s.users[0].uid = 6000),
            ("a duplicate uid", |s| s.users[0].uid = 5001),
            ("a duplicate username", |s| s.users[0].username = "alice".into()),
            ("a primary gid that is somebody's user group", |s| s.users[0].gid = 5001),
            ("a primary gid of 0", |s| s.users[0].gid = 0),
            ("a normal group in the uid range", |s| s.groups[0].gid = 5500),
            ("a group with gid 0", |s| s.groups[0].gid = 0),
            ("a member that does not exist", |s| {
                s.groups[0].members.push("root".into())
            }),
            ("a user group without its user", |s| s.groups[1].gid = 5009),
            ("a key with a line break", |s| {
                s.users[0].ssh_keys = vec!["ssh-ed25519 A\nssh-ed25519 B".into()]
            }),
        ];
        for (what, damage) in cases {
            let mut snap = snapshot();
            damage(&mut snap);
            assert!(try_merge(&snap, 1).is_err(), "accepted {what}");
        }
    }

    #[test]
    fn an_empty_hash_never_becomes_an_empty_password() {
        let mut snap = snapshot();
        snap.users[0].crypt_hash = String::new();
        snap.users[1].crypt_hash = "!".into();
        snap.users[1].locked = true;
        let m = run(&local(), &snap);
        let shadow = text(&m.files.shadow);
        assert!(shadow.contains("bob:!:20000:"), "{shadow}");
        assert!(shadow.contains("alice:!:20000:0:99999:7::1:"), "{shadow}");
        assert_eq!(shadow_hash("$6$x", true), "!$6$x");
        assert_eq!(shadow_hash("!$6$x", true), "!$6$x");
        assert_eq!(shadow_hash("*", true), "*");
    }

    #[test]
    fn bytes_outside_the_ranges_survive() {
        // A Latin-1 GECOS, a line without newline at the end, a blank line in the middle.
        let mut l = local();
        l.passwd = b"root:x:0:0:root:/root:/bin/bash\nren\xe9:x:1001:1001:Ren\xe9:/home/rene:/bin/sh\n\nlast:x:1002:1002::/home/last:/bin/sh".to_vec();
        let m = run(&l, &snapshot());
        assert!(m.files.passwd.starts_with(
            b"root:x:0:0:root:/root:/bin/bash\nren\xe9:x:1001:1001:Ren\xe9:/home/rene:/bin/sh\nlast:x:1002:1002::/home/last:/bin/sh\nalice:x:5001:"
        ));
    }

    #[test]
    fn digest_notices_tampering_with_managed_lines_only() {
        let m = run(&local(), &snapshot());
        let d = |l: &Local| managed_digest(l, &managed(), &m.host_members);
        let base = d(&m.files);
        assert_eq!(base, d(&m.files.clone()));
        // somebody edits an unmanaged line: not the agent's business
        let mut other = m.files.clone();
        other.passwd = text(&other.passwd).replace("Local Admin", "Somebody").into();
        assert_eq!(d(&other), base);
        // a managed passwd line, a managed shadow line, a host group line
        for (file, from, to) in [
            (0, "/home/alice", "/root"),
            (1, "alicehash", "otherhash"),
            (2, "docker:x:998:alice", "docker:x:998:"),
            (2, "gpu:x:6500:alice,bob", "gpu:x:6500:alice,bob,mallory"),
        ] {
            let mut t = m.files.clone();
            let target = match file {
                0 => &mut t.passwd,
                1 => &mut t.shadow,
                _ => &mut t.group,
            };
            *target = text(target).replace(from, to).into();
            assert_ne!(d(&t), base, "{from}");
        }
    }

    #[test]
    fn dry_run_description_hides_hashes() {
        let first = run(&local(), &snapshot());
        let lines = describe(&local(), &first.files);
        assert!(lines.contains(&"passwd: +alice:x:5001:5001:Alice Wang:/home/alice:/bin/bash".to_string()));
        assert!(lines.contains(&"shadow: +alice:<hash>:20000:0:99999:7:::".to_string()));
        assert!(lines.contains(&"group: -docker:x:998:".to_string()));
        assert!(lines.contains(&"group: +docker:x:998:alice".to_string()));
        assert!(!lines.iter().any(|l| l.contains("alicehash")), "{lines:?}");
        let mut snap = snapshot();
        snap.users[1].crypt_hash = "$y$j9T$new$new".into();
        let second = merge(&first.files, &snap, &managed(), &host_cfg(), &first.host_members, 1).unwrap();
        assert_eq!(
            describe(&first.files, &second.files),
            ["shadow: ~alice:<hash>:20000:0:99999:7:::   (password changed)"]
        );
        assert!(describe(&first.files, &first.files).is_empty());
    }
}
