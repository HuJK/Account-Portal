//! Looking into a directory of the NAS from the portal (DESIGN §10.10). The portal has no
//! mount and no root of its own: it asks the machine that runs `portal-agent jobs`, which
//! answers at once with what somebody with the given uid and groups could `ls` there.

use serde::{Deserialize, Serialize};

/// `POST /sync/v1/files/claim`: a directory to list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOrder {
    pub id: u64,
    /// Address of the NAS, numeric.
    pub nfs_host: String,
    /// The directory, an absolute path on the NAS.
    pub nfs_path: String,
    /// Whose eyes to look with: only what this uid, with `gids`, may enter and read is
    /// listed. `None`: everything (a team admin asked).
    #[serde(default)]
    pub uid: Option<u32>,
    #[serde(default)]
    pub gids: Vec<u32>,
    /// Entries described at most; the rest is only counted.
    pub limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Dir,
    File,
    Link,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    /// Unix seconds.
    pub mtime: i64,
    pub uid: u32,
    pub gid: u32,
    /// Permission bits with setuid, setgid and sticky.
    pub mode: u32,
}

/// `POST /sync/v1/files/{id}`: the answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListReply {
    /// Directories first, then by name.
    #[serde(default)]
    pub entries: Vec<FileEntry>,
    /// How many entries the directory has.
    #[serde(default)]
    pub total: u64,
    /// `not_mounted`, `not_found`, `denied`, `not_a_directory` or `failed` when it could
    /// not be listed; `message` says more for a person.
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub message: String,
}

/// Whether `uid` with `gids` gets the permission `want` (4 read, 2 write, 1 search) on
/// something owned by `owner`:`group` with `mode`, the way the kernel decides: the owner's
/// bits for the owner, else the group's for a member, else the others'.
pub fn permits(uid: u32, gids: &[u32], owner: u32, group: u32, mode: u32, want: u32) -> bool {
    let bits = if uid == owner {
        mode >> 6
    } else if gids.contains(&group) {
        mode >> 3
    } else {
        mode
    };
    uid == 0 || bits & want == want
}

#[cfg(test)]
mod tests {
    use super::permits;

    #[test]
    fn the_first_class_that_applies_decides() {
        // owner, member, somebody else on rwxr-x---
        assert!(permits(5000, &[6500], 5000, 6500, 0o750, 7));
        assert!(permits(5001, &[6500], 5000, 6500, 0o750, 5));
        assert!(!permits(5001, &[6500], 5000, 6500, 0o750, 2));
        assert!(!permits(5002, &[6501], 5000, 6500, 0o750, 1));
        // the owner's bits count even when the group's would give more
        assert!(!permits(5000, &[6500], 5000, 6500, 0o070, 4));
        assert!(permits(5002, &[], 5000, 6500, 0o2775, 5));
        assert!(permits(0, &[], 5000, 6500, 0, 7));
    }
}
