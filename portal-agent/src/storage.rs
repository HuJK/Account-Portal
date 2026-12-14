//! Volumes on the NAS (DESIGN §10.4, §10.7): create and correct their directories through
//! this node's own NFS mounts, and hand the list to the `portal_nfs` kernel module.
//!
//! A volume is named by where it is on the NAS (`address:/path`). The mount table says
//! where that is on this node, if anywhere.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use portal_types::nodes::{NodeVolume, NodesSnapshot};
use portal_types::storage::VolumeState;

use crate::config::KmodMode;
use crate::fsx::Dir;

/// One NFS mount of this node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// The server as the kernel connected to it.
    pub addr: IpAddr,
    /// Path on the server that `point` shows, as components.
    pub export: Vec<String>,
    pub point: PathBuf,
}

/// mountinfo writes space, tab, newline and backslash as `\ooo`.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = |j: usize| {
            b.get(j)
                .filter(|c| (b'0'..=b'7').contains(c))
                .map(|c| u32::from(c - b'0'))
        };
        match (b[i], octal(i + 1), octal(i + 2), octal(i + 3)) {
            (b'\\', Some(a), Some(c), Some(d)) => {
                out.push((a * 64 + c * 8 + d) as u8);
                i += 4;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn components(path: &str) -> Vec<String> {
    path.split('/').filter(|c| !c.is_empty()).map(str::to_string).collect()
}

/// The NFS mounts in `/proc/self/mountinfo`.
pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
    let mut out = Vec::new();
    for line in text.lines() {
        // id parent major:minor root mount-point options [optional…] - fstype source super-options
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let left: Vec<&str> = left.split(' ').collect();
        let right: Vec<&str> = right.split(' ').collect();
        if left.len() < 5 || right.len() < 3 || !matches!(right[0], "nfs" | "nfs4") {
            continue;
        }
        // The address the kernel talks to; the source may spell the server as a name.
        let Some(addr) = right[2]
            .split(',')
            .find_map(|o| o.strip_prefix("addr="))
            .and_then(|a| a.parse::<IpAddr>().ok())
        else {
            continue;
        };
        let source = unescape(right[1]);
        let server_path = if source.starts_with('[') {
            source.split_once("]:").map(|(_, p)| p)
        } else {
            source.split_once(':').map(|(_, p)| p)
        };
        let Some(server_path) = server_path else { continue };
        // A bind mount of a sub-directory shows it in the root field.
        let mut export = components(server_path);
        export.extend(components(&unescape(left[3])));
        out.push(Mount {
            addr,
            export,
            point: PathBuf::from(unescape(left[4])),
        });
    }
    out
}

/// The mount through which `full` (a path on the server at `host`) is reachable, and what
/// is left of the path below the mount point. The most specific mount wins.
pub fn locate<'a>(mounts: &'a [Mount], host: IpAddr, full: &'a [String]) -> Option<(&'a Mount, &'a [String])> {
    mounts
        .iter()
        .filter(|m| m.addr == host && full.starts_with(&m.export))
        .max_by_key(|m| m.export.len())
        .map(|m| (m, &full[m.export.len()..]))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub unchanged: usize,
    pub created: usize,
    pub corrected: usize,
    pub archived: usize,
    /// Volumes whose storage this node has not mounted.
    pub not_mounted: usize,
    pub problems: Vec<String>,
    /// Volumes that are not done: not mounted here, or something failed. Looked at again.
    pub pending: BTreeSet<i64>,
}

enum Done {
    Unchanged,
    Created,
    Corrected,
    Archived,
}

fn os(s: &str) -> &OsStr {
    OsStr::new(s)
}

/// A template directory, or any other level between the storage root and a volume that is
/// not a volume itself: `root:root`, everybody may enter, only root may write (§10.3).
fn ensure_container(parent: &Dir, name: &str, dry: bool) -> io::Result<Dir> {
    match parent.child(os(name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && !dry => {
            let created = parent.mkdir(os(name), 0o755)?;
            let dir = parent.child(os(name))?;
            if created {
                // mkdir took the umask and maybe the parent's setgid group.
                dir.chown(0, 0)?;
                dir.chmod(0o755)?;
            }
            Ok(dir)
        }
        other => other,
    }
}

/// One volume directory. Several nodes do this at the same time: whoever comes second
/// finds the directory and only checks it, and a run that died half way is completed by
/// the next one, because owner, group and mode are looked at every time.
fn ensure_volume(parent: &Dir, name: &str, v: &NodeVolume, mode: u32, dry: bool) -> io::Result<Done> {
    if v.state == VolumeState::Archived {
        // Locked, never deleted (§10.4). A directory that was never made needs no lock.
        let dir = match parent.child(os(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Done::Unchanged),
            other => other?,
        };
        let m = dir.meta()?;
        if (m.uid, m.gid, m.mode) == (0, 0, 0) {
            return Ok(Done::Unchanged);
        }
        if !dry {
            dir.chown(0, 0)?;
            dir.chmod(0)?;
        }
        return Ok(Done::Archived);
    }
    let created = if dry {
        match parent.child(os(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Done::Created),
            other => other.map(|_| false)?,
        }
    } else {
        parent.mkdir(os(name), mode)?
    };
    // Whatever is there now, it has to be a real directory: a link would send the
    // chown below to wherever it points.
    let dir = parent.child(os(name))?;
    let m = dir.meta()?;
    let right = (m.uid, m.gid, m.mode) == (0, v.gid, mode);
    if !right && !dry {
        if (m.uid, m.gid) != (0, v.gid) {
            dir.chown(0, v.gid)?;
        }
        dir.chmod(mode)?;
    }
    Ok(match (created, right) {
        (true, _) => Done::Created,
        (false, true) => Done::Unchanged,
        (false, false) => Done::Corrected,
    })
}

/// Creates, corrects and archives the directory of every volume this node can reach.
/// Sets up the volumes' directories; with `only`, just those volumes (by id). The levels
/// above a volume are opened on the way, never looked at for their own sake.
pub fn provision(
    nodes: &NodesSnapshot,
    mounts: &[Mount],
    require_nfs: bool,
    dry: bool,
    only: Option<&BTreeSet<i64>>,
) -> Report {
    let mut report = Report::default();
    for storage in &nodes.storages {
        let Ok(host) = storage.nfs_host.parse::<IpAddr>() else {
            report.problems.push(format!(
                "storage {}: {} is not an address",
                storage.name, storage.nfs_host
            ));
            continue;
        };
        let root = components(&storage.nfs_path);
        let volume_paths: BTreeSet<Vec<String>> = storage.volumes.iter().map(|v| components(&v.path)).collect();
        for v in storage
            .volumes
            .iter()
            .filter(|v| only.is_none_or(|o| o.contains(&v.id)))
        {
            let label = format!("{}:{}/{}", storage.nfs_host, storage.nfs_path, v.path);
            let rel = components(&v.path);
            let mode = u32::from_str_radix(&v.mode, 8).ok().filter(|m| *m <= 0o7777);
            let (Some(mode), false) = (mode, rel.is_empty()) else {
                report.problems.push(format!("{label}: bad path or mode in the list"));
                continue;
            };
            if v.state == VolumeState::Active && v.gid == 0 {
                report
                    .problems
                    .push(format!("{label}: a volume cannot belong to gid 0"));
                continue;
            }
            let full: Vec<String> = root.iter().chain(rel.iter()).cloned().collect();
            let Some((mount, rest)) = locate(mounts, host, &full) else {
                report.not_mounted += 1;
                report.pending.insert(v.id);
                continue;
            };
            let outcome = (|| -> io::Result<Done> {
                let mut dir = Dir::open(&mount.point)?;
                if require_nfs && !dir.is_nfs()? {
                    return Err(io::Error::other(format!(
                        "{} is not an NFS mount any more",
                        mount.point.display()
                    )));
                }
                let Some((name, above)) = rest.split_last() else {
                    return Err(io::Error::other(
                        "the volume is the mount point itself; mount its parent",
                    ));
                };
                for (i, part) in above.iter().enumerate() {
                    // Position of this component in the path on the server.
                    let depth = mount.export.len() + i;
                    let inside_storage = depth >= root.len();
                    let is_volume = inside_storage && volume_paths.contains(&full[root.len()..=depth]);
                    let active = v.state == VolumeState::Active;
                    let next = if inside_storage && !is_volume && active {
                        ensure_container(&dir, part, dry)
                    } else {
                        // The storage root and parent volumes are not made here.
                        dir.child(os(part))
                    };
                    dir = match next {
                        // A dry run made nothing above this volume, so it would be new too.
                        Err(e) if dry && active && inside_storage && e.kind() == io::ErrorKind::NotFound => {
                            return Ok(Done::Created)
                        }
                        other => other?,
                    };
                }
                ensure_volume(&dir, name, v, mode, dry)
            })();
            match outcome {
                Ok(Done::Unchanged) => report.unchanged += 1,
                Ok(Done::Created) => report.created += 1,
                Ok(Done::Corrected) => report.corrected += 1,
                Ok(Done::Archived) => report.archived += 1,
                // An archived volume whose parents are gone has nothing left to lock.
                Err(e) if e.kind() == io::ErrorKind::NotFound && v.state == VolumeState::Archived => {
                    report.unchanged += 1
                }
                Err(e) => {
                    report.problems.push(format!("{label}: {e}"));
                    report.pending.insert(v.id);
                }
            }
        }
    }
    report
}

#[derive(Debug, PartialEq, Eq)]
pub enum Kmod {
    Unchanged,
    /// Lines now in force.
    Written(usize),
    /// What a dry run would write.
    WouldWrite(usize),
    NotLoaded,
    Off,
}

/// Makes the module's list equal to the volume list. Checked on every run, not only when
/// the portal has something new: after a reboot the module starts empty.
pub fn sync_kmod(nodes: &NodesSnapshot, path: &Path, mode: KmodMode, dry: bool) -> Result<Kmod> {
    if mode == KmodMode::Off {
        return Ok(Kmod::Off);
    }
    let wanted = nodes
        .kmod_list()
        .map_err(|e| anyhow!("the volume list cannot be given to portal_nfs: {e}"))?;
    let current = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if mode == KmodMode::Required {
                bail!("portal_nfs is not loaded ({} is missing)", path.display());
            }
            return Ok(Kmod::NotLoaded);
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let lines = |text: &str| -> BTreeSet<String> {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && *l != "commit")
            .map(str::to_string)
            .collect()
    };
    let want = lines(&wanted);
    if lines(&current) == want {
        return Ok(Kmod::Unchanged);
    }
    if dry {
        return Ok(Kmod::WouldWrite(want.len()));
    }
    // One open, the whole list, `commit` last: the module swaps the list in one step and
    // keeps the old one if any line is refused.
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut f| io::Write::write_all(&mut f, wanted.as_bytes()))
        .with_context(|| format!("write {} (the kernel log says which line was refused)", path.display()))?;
    let now = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if lines(&now) != want {
        bail!("portal_nfs did not take the list; the kernel log says why");
    }
    Ok(Kmod::Written(want.len()))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, MetadataExt};

    use portal_types::nodes::StorageNodes;
    use portal_types::storage::{OtherMode, Rw};

    use super::*;
    use crate::fsx::tests::Tmp;

    const MOUNTINFO: &str = "\
24 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
90 24 0:52 / /mnt/storage rw,relatime shared:50 - nfs4 nas07:/mnt/MainPool/Storage rw,vers=4.2,addr=10.0.0.7,clientaddr=10.0.0.21
91 24 0:53 / /home rw,relatime shared:51 - nfs 10.0.0.7:/mnt/MainPool/Home rw,vers=3,addr=10.0.0.7
92 24 0:54 / /mnt/with\\040space rw - nfs4 [2001:db8::7]:/pool/a\\040b rw,addr=2001:db8::7
93 24 0:52 /Dataset/Audio /srv/audio rw - nfs4 nas07:/mnt/MainPool/Storage rw,addr=10.0.0.7
94 24 0:55 / /mnt/other rw - nfs4 10.0.0.8:/mnt/MainPool/Storage rw,addr=10.0.0.8
95 24 0:56 / /mnt/cifs rw - cifs //nas07/share rw,addr=10.0.0.7
";

    fn parts(p: &str) -> Vec<String> {
        components(p)
    }

    #[test]
    fn mount_table() {
        let mounts = parse_mountinfo(MOUNTINFO);
        assert_eq!(mounts.len(), 5, "ext4 and cifs are not ours");
        assert_eq!(mounts[0].point, PathBuf::from("/mnt/storage"));
        assert_eq!(mounts[0].export, parts("/mnt/MainPool/Storage"));
        // octal escapes, IPv6 in brackets
        assert_eq!(mounts[2].point, PathBuf::from("/mnt/with space"));
        assert_eq!(mounts[2].export, ["pool", "a b"]);
        assert_eq!(mounts[2].addr, "2001:db8::7".parse::<IpAddr>().unwrap());
        // a bind mount of a sub-directory is known by where it really is on the server
        assert_eq!(mounts[3].export, parts("/mnt/MainPool/Storage/Dataset/Audio"));

        let nas: IpAddr = "10.0.0.7".parse().unwrap();
        let find = |path: &str| {
            let full = parts(path);
            locate(&mounts, nas, &full).map(|(m, rest)| (m.point.clone(), rest.to_vec()))
        };
        // the server is matched by address although it was mounted by name
        assert_eq!(
            find("/mnt/MainPool/Storage/Code/x"),
            Some((PathBuf::from("/mnt/storage"), parts("Code/x")))
        );
        // the most specific mount wins
        assert_eq!(
            find("/mnt/MainPool/Storage/Dataset/Audio/raw"),
            Some((PathBuf::from("/srv/audio"), parts("raw")))
        );
        assert_eq!(
            find("/mnt/MainPool/Storage/Dataset/Audio"),
            Some((PathBuf::from("/srv/audio"), vec![]))
        );
        // a prefix of a name is not a prefix of a path; another server is another server
        assert_eq!(find("/mnt/MainPool/StorageX/a"), None);
        assert_eq!(find("/mnt/MainPool"), None);
        let other: IpAddr = "10.0.0.9".parse().unwrap();
        assert!(locate(&mounts, other, &parts("/mnt/MainPool/Storage/a")).is_none());
        assert_eq!(unescape("a\\040b\\134c\\04"), "a b\\c\\04");
    }

    fn volume(id: i64, path: &str, gid: u32, mode: &str) -> NodeVolume {
        NodeVolume {
            id,
            path: path.into(),
            state: VolumeState::Active,
            gid,
            group_mode: Rw::Rw,
            other_mode: OtherMode::Ro,
            mode: mode.into(),
        }
    }

    fn archived(id: i64, path: &str) -> NodeVolume {
        NodeVolume {
            state: VolumeState::Archived,
            ..volume(id, path, 0, "0")
        }
    }

    fn nodes(volumes: Vec<NodeVolume>) -> NodesSnapshot {
        NodesSnapshot {
            serial: 1,
            storages: vec![StorageNodes {
                id: 1,
                name: "nas07".into(),
                nfs_host: "10.0.0.7".into(),
                nfs_path: "/mnt/MainPool/Storage".into(),
                volumes,
            }],
            mounts: Vec::new(),
        }
    }

    fn stat(p: &Path) -> (u32, u32, u32) {
        let m = std::fs::symlink_metadata(p).unwrap();
        (m.uid(), m.gid(), m.mode() & 0o7777)
    }

    #[test]
    fn directories_are_created_corrected_and_archived() {
        if !crate::fsx::is_root() {
            return; // chown to other groups
        }
        let tmp = Tmp::new("provision");
        let mount = tmp.path("mnt");
        std::fs::create_dir(&mount).unwrap();
        let mounts = vec![Mount {
            addr: "10.0.0.7".parse().unwrap(),
            export: parts("/mnt/MainPool/Storage"),
            point: mount.clone(),
        }];
        let list = nodes(vec![
            volume(1, "Dataset/imagenet", 6500, "3770"),
            volume(2, "Dataset/imagenet/preprocessed", 6500, "3755"),
            volume(3, "Dataset/imagenet/preprocessed/carol-224px", 5002, "2775"),
            volume(4, "Code/Audio Tools", 6501, "2775"),
        ]);

        // a dry run says what it would do and does nothing
        let r = provision(&list, &mounts, false, true, None);
        assert_eq!(
            r,
            Report {
                created: 4,
                ..Default::default()
            }
        );
        assert!(std::fs::read_dir(&mount).unwrap().next().is_none());

        let r = provision(&list, &mounts, false, false, None);
        assert_eq!(
            r,
            Report {
                created: 4,
                ..Default::default()
            }
        );
        // template directories: root's, everybody may enter, nobody else may write
        assert_eq!(stat(&mount.join("Dataset")), (0, 0, 0o755));
        assert_eq!(stat(&mount.join("Code")), (0, 0, 0o755));
        assert_eq!(stat(&mount.join("Dataset/imagenet")), (0, 6500, 0o3770));
        assert_eq!(
            stat(&mount.join("Dataset/imagenet/preprocessed/carol-224px")),
            (0, 5002, 0o2775)
        );
        assert_eq!(stat(&mount.join("Code/Audio Tools")), (0, 6501, 0o2775));
        // again: nothing to do
        assert_eq!(
            provision(&list, &mounts, false, false, None),
            Report {
                unchanged: 4,
                ..Default::default()
            }
        );

        // somebody changed owner, group and mode; a directory existed before the portal knew it
        let audio = mount.join("Code/Audio Tools");
        std::os::unix::fs::chown(&audio, Some(5001), Some(5001)).unwrap();
        std::process::Command::new("chmod")
            .arg("0700")
            .arg(&audio)
            .status()
            .unwrap();
        std::fs::create_dir(mount.join("Code/existing")).unwrap();
        std::fs::write(mount.join("Code/existing/data"), "kept").unwrap();
        let mut more = list.clone();
        more.storages[0].volumes.push(volume(5, "Code/existing", 6502, "2750"));
        let r = provision(&more, &mounts, false, false, None);
        assert_eq!((r.unchanged, r.corrected, r.created), (3, 2, 0), "{r:?}");
        assert_eq!(stat(&audio), (0, 6501, 0o2775));
        assert_eq!(stat(&mount.join("Code/existing")), (0, 6502, 0o2750));
        assert_eq!(std::fs::read(mount.join("Code/existing/data")).unwrap(), b"kept");

        // archived: locked, with everything still inside; one that never existed is left alone
        let mut later = more.clone();
        later.storages[0].volumes[2] = archived(3, "Dataset/imagenet/preprocessed/carol-224px");
        later.storages[0].volumes[4] = archived(5, "Code/existing");
        later.storages[0].volumes.push(archived(6, "Other/never-made"));
        let r = provision(&later, &mounts, false, false, None);
        assert_eq!((r.archived, r.unchanged, r.problems.len()), (2, 4, 0), "{r:?}");
        assert_eq!(stat(&mount.join("Code/existing")), (0, 0, 0));
        assert_eq!(std::fs::read(mount.join("Code/existing/data")).unwrap(), b"kept");
        assert!(!mount.join("Other").exists());
        assert_eq!(
            provision(&later, &mounts, false, false, None).archived,
            0,
            "already locked"
        );
    }

    #[test]
    fn links_and_strange_lists_are_refused() {
        if !crate::fsx::is_root() {
            return;
        }
        let tmp = Tmp::new("links");
        let mount = tmp.path("mnt");
        let victim = tmp.path("victim");
        std::fs::create_dir_all(mount.join("Dataset/imagenet")).unwrap();
        std::fs::create_dir(&victim).unwrap();
        let before = stat(&victim);
        let mounts = vec![Mount {
            addr: "10.0.0.7".parse().unwrap(),
            export: parts("/mnt/MainPool/Storage"),
            point: mount.clone(),
        }];
        // A member of the parent's group puts a link where a sub-volume is about to be made,
        // and another where a template directory should be.
        symlink(&victim, mount.join("Dataset/imagenet/evil")).unwrap();
        symlink(&victim, mount.join("Code")).unwrap();
        let list = nodes(vec![
            volume(1, "Dataset/imagenet", 6500, "3775"),
            volume(2, "Dataset/imagenet/evil", 5001, "2777"),
            volume(3, "Code/tool", 6500, "2775"),
            archived(4, "Dataset/imagenet/evil"),
            volume(5, "Dataset/../../etc", 6500, "2775"),
            volume(6, "Dataset/zero", 0, "2775"),
            volume(7, "Dataset/mode", 6500, "rwx"),
            volume(8, "", 6500, "2775"),
        ]);
        let r = provision(&list, &mounts, false, false, None);
        assert_eq!((r.unchanged + r.corrected, r.created), (1, 0), "{r:?}");
        assert_eq!(r.problems.len(), 7, "{:#?}", r.problems);
        assert_eq!(stat(&victim), before, "nothing reached the link's target");
        assert!(std::fs::read_dir(&victim).unwrap().next().is_none());
        assert!(!tmp.path("etc").exists() && !mount.join("Dataset/zero").exists());

        // a storage this node has not mounted is skipped, not an error
        let mut elsewhere = nodes(vec![volume(1, "Dataset/x", 6500, "2775")]);
        elsewhere.storages[0].nfs_host = "10.0.0.99".into();
        let r = provision(&elsewhere, &mounts, false, false, None);
        assert_eq!((r.not_mounted, r.problems.len()), (1, 0));
        // and with the NFS check on, a plain directory is not written to
        let r = provision(
            &nodes(vec![volume(1, "Dataset/y", 6500, "2775")]),
            &mounts,
            true,
            false,
            None,
        );
        assert!(r.problems[0].contains("not an NFS mount"), "{r:?}");
        assert!(!mount.join("Dataset/y").exists());
    }

    #[test]
    fn mounts_above_and_below_the_storage_root() {
        if !crate::fsx::is_root() {
            return;
        }
        let tmp = Tmp::new("above");
        // The node mounted /mnt/MainPool, one level above the storage.
        let pool = tmp.path("pool");
        std::fs::create_dir(&pool).unwrap();
        let above = vec![Mount {
            addr: "10.0.0.7".parse().unwrap(),
            export: parts("/mnt/MainPool"),
            point: pool.clone(),
        }];
        let list = nodes(vec![volume(1, "Dataset/x", 6500, "2775")]);
        // The storage root itself is the administrator's to create: without it, nothing is made.
        let r = provision(&list, &above, false, false, None);
        assert_eq!(r.problems.len(), 1, "{r:?}");
        assert!(std::fs::read_dir(&pool).unwrap().next().is_none());
        std::fs::create_dir(pool.join("Storage")).unwrap();
        assert_eq!(provision(&list, &above, false, false, None).created, 1);
        assert_eq!(stat(&pool.join("Storage/Dataset/x")), (0, 6500, 0o2775));

        // Another node mounted only the Dataset directory.
        let below = vec![Mount {
            addr: "10.0.0.7".parse().unwrap(),
            export: parts("/mnt/MainPool/Storage/Dataset"),
            point: pool.join("Storage/Dataset"),
        }];
        let list = nodes(vec![
            volume(1, "Dataset/x", 6500, "2775"),
            volume(2, "Code/y", 6500, "2775"),
        ]);
        let r = provision(&list, &below, false, false, None);
        assert_eq!((r.unchanged, r.not_mounted), (1, 1), "{r:?}");
    }

    #[test]
    fn module_list() {
        let tmp = Tmp::new("kmod");
        let path = tmp.path("nodes");
        let list = nodes(vec![
            volume(1, "Dataset/Audio", 6501, "2775"),
            archived(2, "Dataset/Old"),
            volume(3, "Code/Audio Tools", 6502, "2775"),
        ]);
        // not loaded
        assert_eq!(sync_kmod(&list, &path, KmodMode::Auto, false).unwrap(), Kmod::NotLoaded);
        assert!(sync_kmod(&list, &path, KmodMode::Required, false).is_err());
        assert_eq!(sync_kmod(&list, &path, KmodMode::Off, false).unwrap(), Kmod::Off);
        // loaded and empty, as after a reboot
        std::fs::write(&path, "").unwrap();
        assert_eq!(
            sync_kmod(&list, &path, KmodMode::Auto, true).unwrap(),
            Kmod::WouldWrite(2)
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        assert_eq!(
            sync_kmod(&list, &path, KmodMode::Auto, false).unwrap(),
            Kmod::Written(2)
        );
        // (a plain file keeps the `commit` line; the module does not echo it)
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "6501 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio\n\
             6502 rw ro 10.0.0.7:/mnt/MainPool/Storage/Code/Audio Tools\ncommit\n"
        );
        // the module prints the list in its own order: still the same list
        std::fs::write(
            &path,
            "6502 rw ro 10.0.0.7:/mnt/MainPool/Storage/Code/Audio Tools\n6501 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio\n",
        )
        .unwrap();
        assert_eq!(sync_kmod(&list, &path, KmodMode::Auto, false).unwrap(), Kmod::Unchanged);
        // a list that cannot be expressed is an error and leaves the old one in force
        let mut bad = list.clone();
        bad.storages[0].nfs_host = "nas07".into();
        assert!(sync_kmod(&bad, &path, KmodMode::Auto, false).is_err());
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("6502"));
    }
}
