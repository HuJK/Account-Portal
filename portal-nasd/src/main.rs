//! NAS daemon (DESIGN §10.4). Runs on the NAS itself (Synology = Linux, TrueNAS Core =
//! FreeBSD) and does three things: sync accounts and groups so the NAS can look up group
//! membership server side, provision volume directories, and repair permissions.

// Skeleton: stubs leave helpers unused. Remove once the work items that call them land.
#![allow(dead_code)]

mod backend;
mod provision;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Config {
    server: String,
    /// Storage token (`aps_…`), 0600 root.
    token_file: String,
    /// Where the storage root lives on this NAS, e.g. `/mnt/tank/nas07` or `/volume1/nas07`.
    root: String,
    backend: backend::BackendKind,
    /// Seconds between permission repair scans.
    #[serde(default = "default_repair_interval")]
    repair_interval: u64,
}

fn default_repair_interval() -> u64 {
    600
}

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/etc/portal-nasd.toml".into());
    let text = std::fs::read_to_string(&path).with_context(|| format!("read {path}"))?;
    let config: Config = toml::from_str(&text).with_context(|| format!("parse {path}"))?;
    let _backend = backend::make(config.backend);

    // NAS-01  Poll GET {server}/sync/v1/storage (ETag = team serial).
    // NAS-02  backend.apply(users, groups), then backend.flush_group_cache().
    // NAS-03  provision: mkdir / chown root:<gid> / chmod; archive = root:root + 000.
    // NAS-04  Every repair_interval: walk active volumes and repair (provision::repair_mode).
    // NAS-05  POST /sync/v1/storage/status with the applied serial and the problem list.
    let _ = (&config.server, &config.token_file, &config.root, config.repair_interval);
    bail!("portal-nasd is not implemented yet (work items NAS-01 … NAS-05)")
}
