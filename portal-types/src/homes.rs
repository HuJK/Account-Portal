//! `GET /sync/v1/homes` for `portal-agent jobs` (DESIGN §6.4): the home directories to make.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomesOrder {
    /// The NAS directory that holds the homes; empty when the team makes none.
    pub nfs_host: String,
    pub nfs_path: String,
    /// What a new home gets: a directory on the machine that makes it; empty: nothing.
    pub skel: String,
    /// Octal, e.g. `0750`.
    pub mode: String,
    pub homes: Vec<HomeOrder>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeOrder {
    pub user_id: i64,
    pub username: String,
    /// The home's name in `nfs_path`: one path component.
    pub dir: String,
    pub uid: u32,
    pub gid: u32,
}

/// `POST /sync/v1/homes/{user}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeReport {
    pub ok: bool,
    /// `true`: it was there already and was left alone.
    #[serde(default)]
    pub existed: bool,
    #[serde(default)]
    pub message: String,
}
