//! `GET /sync/v1/nodes` for `portal-agent` (DESIGN §10.4, §10.6): the storages of a team and
//! every volume on them, named by where they are on the NAS. The agent creates the
//! directories through its own NFS mount and hands the list to the `portal_nfs` kernel
//! module (§10.7).

use serde::{Deserialize, Serialize};

use crate::storage::{OtherMode, Rw, VolumeState};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodesSnapshot {
    /// Team serial; also the ETag.
    pub serial: u64,
    pub storages: Vec<StorageNodes>,
    /// The NFS shares a machine doing the portal's jobs is to have mounted (DESIGN §10.8).
    #[serde(default)]
    pub mounts: Vec<NodeMount>,
}

/// An NFS share: `nfs_host` is always numeric, `nfs_path` absolute and canonical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeMount {
    pub nfs_host: String,
    pub nfs_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageNodes {
    pub id: i64,
    pub name: String,
    /// Address of the NAS, always numeric.
    pub nfs_host: String,
    /// Path of the storage root on the NAS.
    pub nfs_path: String,
    /// Parents before their sub-volumes.
    pub volumes: Vec<NodeVolume>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeVolume {
    pub id: i64,
    /// Relative to the storage root, e.g. `Dataset/Audio`.
    pub path: String,
    pub state: VolumeState,
    /// Owning group; 0 once archived.
    pub gid: u32,
    pub group_mode: Rw,
    pub other_mode: OtherMode,
    /// Mode of the directory itself, octal with setgid / sticky, e.g. `"3775"`; `"0"` once
    /// archived.
    pub mode: String,
}

/// A directory the way NFS clients name it: `address:/path`, e.g.
/// `10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio`. A compute node's kernel knows the
/// directory by this name wherever the export is mounted. `host` must be an address, the
/// kernel cannot resolve names.
pub fn nfs_target(host: &str, root: &str, path: &str) -> Result<String, String> {
    let addr: std::net::IpAddr = host
        .parse()
        .map_err(|_| format!("storage address must be an IP address: {host}"))?;
    if !root.starts_with('/') {
        return Err(format!("storage path must be absolute: {root}"));
    }
    let mut out = match addr {
        std::net::IpAddr::V4(a) => format!("{a}:"),
        std::net::IpAddr::V6(a) => format!("[{a}]:"),
    };
    let mut parts = 0;
    for part in root.split('/').chain(path.split('/')).filter(|p| !p.is_empty()) {
        if part == "." || part == ".." || part.chars().any(char::is_control) || part != part.trim() {
            return Err(format!("bad path component: {part:?}"));
        }
        out.push('/');
        out.push_str(part);
        parts += 1;
    }
    if parts == 0 {
        return Err("the path must name a directory below /".into());
    }
    Ok(out)
}

/// One line of `/proc/fs/portal_nfs/nodes`.
pub fn kmod_line(gid: u32, group_mode: Rw, other_mode: OtherMode, target: &str) -> Result<String, String> {
    if gid == 0 {
        return Err("gid 0 cannot be managed".into());
    }
    if other_mode == OtherMode::Rw && group_mode == Rw::Ro {
        return Err("other_mode must not exceed group_mode".into());
    }
    Ok(format!(
        "{gid} {} {} {target}\n",
        group_mode.as_str(),
        other_mode.as_str()
    ))
}

impl NodesSnapshot {
    /// What goes into `/proc/fs/portal_nfs/nodes`: every volume that is not archived as one
    /// flat line with its full location, then `commit`. A volume that cannot be expressed
    /// fails the whole list, so a broken entry never silently drops a rule.
    pub fn kmod_list(&self) -> Result<String, String> {
        let mut out = String::new();
        for s in &self.storages {
            for v in s.volumes.iter().filter(|v| v.state == VolumeState::Active) {
                let target = nfs_target(&s.nfs_host, &s.nfs_path, &v.path)?;
                out.push_str(&kmod_line(v.gid, v.group_mode, v.other_mode, &target)?);
            }
        }
        out.push_str("commit\n");
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(id: i64, path: &str, gid: u32, group_mode: Rw, other_mode: OtherMode) -> NodeVolume {
        NodeVolume {
            id,
            path: path.into(),
            state: VolumeState::Active,
            gid,
            group_mode,
            other_mode,
            mode: "2770".into(),
        }
    }

    #[test]
    fn list_for_the_module() {
        let mut snap = NodesSnapshot {
            serial: 9,
            storages: vec![StorageNodes {
                id: 1,
                name: "nas07".into(),
                nfs_host: "10.0.0.7".into(),
                nfs_path: "/mnt/MainPool/Storage".into(),
                volumes: vec![
                    volume(1, "Dataset/Audio", 6501, Rw::Rw, OtherMode::None),
                    volume(2, "Dataset/Audio/raw", 6501, Rw::Ro, OtherMode::Ro),
                    NodeVolume {
                        state: VolumeState::Archived,
                        gid: 0,
                        mode: "0".into(),
                        ..volume(3, "Code/old", 0, Rw::Rw, OtherMode::None)
                    },
                ],
            }],
            mounts: vec![],
        };
        assert_eq!(
            snap.kmod_list().unwrap(),
            "6501 rw none 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio\n\
             6501 ro ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio/raw\n\
             commit\n"
        );
        let again: NodesSnapshot = serde_json::from_str(&serde_json::to_string(&snap).unwrap()).unwrap();
        assert_eq!(snap, again);

        snap.storages[0].volumes[0].path = "Dataset/../../etc".into();
        assert!(snap.kmod_list().is_err());
        snap.storages[0].volumes[0].path = "Dataset/Audio\n1 rw rw 10.0.0.7:/".into();
        assert!(snap.kmod_list().is_err());
        snap.storages[0].volumes[0] = volume(1, "Dataset/Audio", 0, Rw::Rw, OtherMode::None);
        assert!(snap.kmod_list().is_err());
        assert_eq!(
            NodesSnapshot {
                serial: 1,
                storages: vec![],
                mounts: vec![],
            }
            .kmod_list()
            .unwrap(),
            "commit\n"
        );
    }

    #[test]
    fn targets() {
        assert_eq!(
            nfs_target("10.0.0.7", "/pool/", "/a//b/").unwrap(),
            "10.0.0.7:/pool/a/b"
        );
        assert_eq!(
            nfs_target("2001:db8::7", "/pool", "a").unwrap(),
            "[2001:db8::7]:/pool/a"
        );
        assert!(nfs_target("nas07", "/pool", "a").is_err());
        assert!(nfs_target("10.0.0.7", "pool", "a").is_err());
        assert!(nfs_target("10.0.0.7", "/pool", "a/../b").is_err());
        assert!(nfs_target("10.0.0.7", "/pool", "a /b").is_err());
        assert!(nfs_target("10.0.0.7", "/", "").is_err());
    }
}
