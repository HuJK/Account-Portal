//! `GET /sync/v1/storage` and `POST /sync/v1/storage/status` for `portal-nasd` (DESIGN §10.4).
//! Carries no password hashes and no ssh keys.

use serde::{Deserialize, Serialize};

/// What the members of a volume's group may do (DESIGN §10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rw {
    Ro,
    Rw,
}

impl Rw {
    pub fn as_str(self) -> &'static str {
        match self {
            Rw::Ro => "ro",
            Rw::Rw => "rw",
        }
    }
}

/// What everybody else may do. Never more than the group. Ordered: none < ro < rw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OtherMode {
    None,
    Ro,
    Rw,
}

impl OtherMode {
    pub fn as_str(self) -> &'static str {
        match self {
            OtherMode::None => "none",
            OtherMode::Ro => "ro",
            OtherMode::Rw => "rw",
        }
    }
}

/// A project group's default for the `other_mode` of the volumes created for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Everybody may read and write.
    Public,
    /// Everybody may read.
    #[default]
    PublicRead,
    /// Only the group.
    Private,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Public => "public",
            Visibility::PublicRead => "public_read",
            Visibility::Private => "private",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "public" => Visibility::Public,
            "public_read" => Visibility::PublicRead,
            "private" => Visibility::Private,
            _ => return None,
        })
    }

    /// The `other_mode` a volume with this `group_mode` starts with: never above the group.
    pub fn other_mode(self, group: Rw) -> OtherMode {
        match (self, group) {
            (Visibility::Private, _) => OtherMode::None,
            (Visibility::Public, Rw::Rw) => OtherMode::Rw,
            _ => OtherMode::Ro,
        }
    }

    /// The most `other_mode` any volume of the group may have: a private project stays private.
    pub fn max_other(self) -> OtherMode {
        match self {
            Visibility::Public => OtherMode::Rw,
            Visibility::PublicRead => OtherMode::Ro,
            Visibility::Private => OtherMode::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageSnapshot {
    pub serial: u64,
    pub storage: StorageInfo,
    pub users: Vec<StorageUser>,
    pub groups: Vec<StorageGroup>,
    pub volumes: Vec<VolumeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageInfo {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageUser {
    pub username: String,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageGroup {
    pub name: String,
    pub gid: u32,
    pub members: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeEntry {
    pub id: i64,
    /// Relative to the storage root, fixed at creation.
    pub path: String,
    pub gid: u32,
    /// Octal string including setgid / sticky, e.g. `"3775"`.
    pub mode: String,
    pub state: VolumeState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VolumeState {
    Active,
    /// `chown root:root` + `chmod 000`; data is never deleted.
    Archived,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageStatus {
    /// Serial the daemon has finished applying.
    pub serial: u64,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// `"user:alice"`, `"group:llm-proj"`, `"volume:12"` …
    pub subject: String,
    pub message: String,
}
