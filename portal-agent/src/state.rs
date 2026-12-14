//! What the agent remembers between runs (DESIGN §6.2 step 7, §6.3 step 4).
//!
//! Losing the file is safe: the next run manages only the snapshot's current ranges and
//! treats every member of docker / sudo as put there by hand.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::fsx::{Dir, Meta};

const FILE: &str = "state.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Serial of the snapshot applied last; sent as `If-None-Match`.
    pub serial: Option<u64>,
    /// Ranges of that snapshot: a range that shrinks is still cleaned once.
    pub uid_ranges: Vec<(u32, u32)>,
    pub gid_ranges: Vec<(u32, u32)>,
    /// Local group → members the agent added.
    pub host_members: BTreeMap<String, BTreeSet<String>>,
    /// Users whose authorized_keys the agent wrote.
    pub keys_written: BTreeSet<String>,
    /// Fingerprint of the agent's lines in passwd / shadow / group after the last run.
    pub digest: Option<u64>,
    /// Serial of the volume list applied last.
    pub nodes_serial: Option<u64>,
    /// The last run could not finish every directory: look at all of them again.
    pub nodes_pending: bool,
}

/// The state directory, private to root.
pub fn open_dir(dir: &Path) -> Result<Dir> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let d = Dir::open(dir).with_context(|| format!("open {}", dir.display()))?;
    d.chmod(0o700).with_context(|| format!("chmod {}", dir.display()))?;
    Ok(d)
}

impl State {
    pub fn load(dir: &Path) -> Self {
        match std::fs::read(dir.join(FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                eprintln!("portal-agent: {FILE} is unreadable ({e}); starting without it");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let d = open_dir(dir)?;
        let me = d.meta()?;
        let data = serde_json::to_vec_pretty(self)?;
        d.replace(OsStr::new(FILE), &data, Meta { mode: 0o600, ..me })
            .with_context(|| format!("write {}", dir.join(FILE).display()))
    }
}

/// A cached response body next to the state (the volume list; it holds no secrets).
pub fn save_cache(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    let d = open_dir(dir)?;
    let me = d.meta()?;
    d.replace(OsStr::new(name), data, Meta { mode: 0o600, ..me })
        .with_context(|| format!("write {}", dir.join(name).display()))
}

pub fn load_cache(dir: &Path, name: &str) -> Option<Vec<u8>> {
    std::fs::read(dir.join(name)).ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::fsx::tests::Tmp;

    #[test]
    fn round_trip_and_recovery() {
        let tmp = Tmp::new("state");
        let dir = tmp.path("lib");
        assert_eq!(State::load(&dir), State::default(), "no file yet");
        let state = State {
            serial: Some(42),
            uid_ranges: vec![(5000, 5999)],
            host_members: BTreeMap::from([("docker".to_string(), BTreeSet::from(["alice".to_string()]))]),
            digest: Some(u64::MAX),
            nodes_pending: true,
            ..Default::default()
        };
        state.save(&dir).unwrap();
        assert_eq!(State::load(&dir), state);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&dir.join(FILE))), (0o700, 0o600));
        // a state file from an older agent, with fewer fields, still loads
        std::fs::write(dir.join(FILE), r#"{"serial": 7}"#).unwrap();
        assert_eq!(State::load(&dir).serial, Some(7));
        // a damaged one is the same as none
        std::fs::write(dir.join(FILE), "{ not json").unwrap();
        assert_eq!(State::load(&dir), State::default());
        save_cache(&dir, "nodes.json", b"{}").unwrap();
        assert_eq!(load_cache(&dir, "nodes.json").unwrap(), b"{}");
        assert_eq!(load_cache(&dir, "missing.json"), None);
    }
}
