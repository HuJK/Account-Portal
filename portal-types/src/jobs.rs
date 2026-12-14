//! Work a machine does on the NAS for the portal (DESIGN §10.8): moving an old directory
//! into a volume, and bringing group and modes below a volume in line with its settings.
//! `portal-agent jobs` claims the orders, carries them out through its NFS mount and reports.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    /// Rename an existing directory of the NAS into a volume. Instant within one file
    /// system; nothing is copied.
    Import,
    /// Walk the volume and set group and modes of everything in it.
    Repair,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Import => "import",
            JobKind::Repair => "repair",
        }
    }
}

/// What of the old directory goes into the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    /// Everything in it, each entry under its own name; the emptied directory stays.
    #[default]
    Contents,
    /// The directory itself, under its own name.
    Folder,
}

impl ImportMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ImportMode::Contents => "contents",
            ImportMode::Folder => "folder",
        }
    }
}

/// What a machine says when it asks for work with `POST /sync/v1/jobs/claim`. A machine does
/// several jobs at a time (DESIGN §10.8).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobClaim {
    /// The jobs it is doing right now. A job that is running on this machine and is not
    /// listed was lost when the machine restarted, and is handed out again.
    #[serde(default)]
    pub running: Vec<i64>,
    /// Its hands are full of repairs: only an import, which takes a moment, is welcome.
    #[serde(default)]
    pub imports_only: bool,
}

/// `POST /sync/v1/jobs/claim`: the job this machine is to do now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobOrder {
    pub id: i64,
    pub kind: JobKind,
    pub storage_id: i64,
    pub volume_id: i64,
    /// The volume, relative to the storage root.
    pub path: String,
    /// Import: the old directory, an absolute path on the NAS.
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub mode: Option<ImportMode>,
    /// Import: only if the old directory belongs to this uid. Absent when a team admin asked.
    #[serde(default)]
    pub owner_uid: Option<u32>,
}

/// `POST /sync/v1/jobs/{id}/progress` and, with `ok`, `…/finish`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobReport {
    /// Entries looked at so far.
    pub scanned: u64,
    /// Entries moved or corrected so far.
    pub changed: u64,
    /// The first few things that went wrong, for a person to read.
    #[serde(default)]
    pub problems: Vec<String>,
    #[serde(default)]
    pub message: String,
    /// Only read by `finish`: whether the job did all it was asked to.
    #[serde(default)]
    pub ok: bool,
}

/// The answer to a progress report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAck {
    /// Somebody asked for the job to stop.
    pub cancel: bool,
}

/// Problems kept per job; the rest is only counted.
pub const MAX_PROBLEMS: usize = 20;

/// Group and other bits as the volume says; owner bits, setuid and sticky stay. The same
/// rule as `pn_rule_mode` of the `portal_nfs` module (DESIGN §10.7): a directory is
/// searchable by whoever may read it and carries setgid; a file only gets execute where its
/// owner has it.
pub fn rule_mode(
    mode: u32,
    group_mode: crate::storage::Rw,
    other_mode: crate::storage::OtherMode,
    is_dir: bool,
) -> u32 {
    use crate::storage::{OtherMode, Rw};
    let group = match group_mode {
        Rw::Ro => 0o5,
        Rw::Rw => 0o7,
    };
    let other = match other_mode {
        OtherMode::None => 0,
        OtherMode::Ro => 0o5,
        OtherMode::Rw => 0o7,
    };
    let mut bits = (group << 3) | other;
    let mode = mode & !0o077;
    if is_dir {
        return mode | bits | 0o2000;
    }
    if mode & 0o100 == 0 {
        bits &= !0o011;
    }
    mode | bits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{OtherMode, Rw};

    #[test]
    fn modes_follow_the_volume() {
        // directories: setgid, searchable where readable
        assert_eq!(rule_mode(0o700, Rw::Rw, OtherMode::Ro, true), 0o2775);
        assert_eq!(rule_mode(0o1777, Rw::Ro, OtherMode::None, true), 0o3750);
        // files: no execute unless the owner has it; setuid and owner bits stay
        assert_eq!(rule_mode(0o600, Rw::Rw, OtherMode::Ro, false), 0o664);
        assert_eq!(rule_mode(0o755, Rw::Rw, OtherMode::Ro, false), 0o775);
        assert_eq!(rule_mode(0o4755, Rw::Ro, OtherMode::None, false), 0o4750);
        assert_eq!(rule_mode(0o666, Rw::Rw, OtherMode::None, false), 0o660);
        assert_eq!(rule_mode(0o400, Rw::Rw, OtherMode::Rw, false), 0o466);
    }
}
