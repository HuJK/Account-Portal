//! Answers the portal's questions about what is in a directory of the NAS (DESIGN §10.10):
//! names, kinds, owners, modes, sizes. Nothing is opened for reading and nothing is changed.
//! The portal says whose eyes to look with; the answer is what that uid, with those
//! groups, could list on a node, decided on the mode bits the way the kernel does. ACLs of
//! the NAS beyond the mode bits are not seen from here.

use std::ffi::OsStr;
use std::io;
use std::net::IpAddr;
use std::time::Duration;

use portal_types::files::{permits, EntryKind, FileEntry, ListOrder, ListReply};

use crate::client::{Client, Posted};
use crate::config::Config;
use crate::fsx::{Dir, Kind};
use crate::storage::{components, parse_mountinfo, Mount};

fn refuse(code: &str, message: impl Into<String>) -> ListReply {
    ListReply {
        code: Some(code.into()),
        message: message.into(),
        ..Default::default()
    }
}

/// Lists one directory. Every level from the mount point down has to be searchable for the
/// asker and the directory itself readable; a symbolic link on the way is never followed.
pub fn list(order: &ListOrder, mounts: &[Mount], require_nfs: bool) -> ListReply {
    let Ok(host) = order.nfs_host.parse::<IpAddr>() else {
        return refuse("failed", format!("{} is not an address", order.nfs_host));
    };
    let full = components(&order.nfs_path);
    let covering = mounts
        .iter()
        .filter(|m| m.addr == host && full.starts_with(&m.export))
        .max_by_key(|m| m.export.len());
    let Some(mount) = covering else {
        return refuse(
            "not_mounted",
            format!(
                "{}:{} is not mounted on the machine that looks",
                order.nfs_host, order.nfs_path
            ),
        );
    };
    let may = |dir: &Dir, want: u32| -> io::Result<bool> {
        let m = dir.meta()?;
        Ok(order
            .uid
            .is_none_or(|uid| permits(uid, &order.gids, m.uid, m.gid, m.mode, want)))
    };
    let walk = || -> io::Result<Result<Dir, ListReply>> {
        let mut dir = Dir::open(&mount.point)?;
        if require_nfs && !dir.is_nfs()? {
            return Ok(Err(refuse("not_mounted", "the mount is gone")));
        }
        for part in &full[mount.export.len()..] {
            if !may(&dir, 1)? {
                return Ok(Err(refuse("denied", "you may not enter a directory on the way")));
            }
            dir = dir.child(OsStr::new(part))?;
        }
        if !may(&dir, 5)? {
            return Ok(Err(refuse("denied", "you may not list this directory")));
        }
        Ok(Ok(dir))
    };
    let dir = match walk() {
        Ok(Ok(dir)) => dir,
        Ok(Err(reply)) => return reply,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return refuse("not_found", "there is no such directory"),
        // ENOTDIR for a file, ELOOP for a link: neither is a directory to look into.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTDIR) | Some(libc::ELOOP)) => {
            return refuse("not_a_directory", "this is not a directory")
        }
        Err(e) => return refuse("failed", e.to_string()),
    };
    let names = match dir.names() {
        Ok(n) => n,
        Err(e) => return refuse("failed", e.to_string()),
    };
    let total = names.len() as u64;
    let mut entries: Vec<FileEntry> = names
        .iter()
        .filter_map(|name| {
            let e = dir.entry(name).ok()?;
            Some(FileEntry {
                name: name.to_string_lossy().into_owned(),
                kind: match e.kind {
                    Kind::Dir => EntryKind::Dir,
                    Kind::File => EntryKind::File,
                    Kind::Symlink => EntryKind::Link,
                    Kind::Other => EntryKind::Other,
                },
                size: e.size,
                mtime: e.mtime,
                uid: e.meta.uid,
                gid: e.meta.gid,
                mode: e.meta.mode,
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        (a.kind != EntryKind::Dir, a.name.to_lowercase(), &a.name).cmp(&(
            b.kind != EntryKind::Dir,
            b.name.to_lowercase(),
            &b.name,
        ))
    });
    entries.truncate(order.limit.max(1));
    ListReply {
        entries,
        total,
        ..Default::default()
    }
}

/// Waits for questions and answers them, forever. A thread of its own beside the jobs: a
/// repair that runs for an hour must not keep somebody from looking into a directory.
pub fn serve(config: &Config) {
    let client = match Client::new(config) {
        Ok(c) => c,
        Err(e) => return eprintln!("portal-agent: files: {e:#}"),
    };
    loop {
        // The portal keeps the request open until somebody asks, or for 25 seconds.
        match client.post::<_, ListOrder>("/sync/v1/files/claim?wait=25", &serde_json::json!({})) {
            Ok(Posted::Ok(order)) => {
                let reply = match std::fs::read_to_string(&config.paths.mountinfo) {
                    Ok(table) => list(&order, &parse_mountinfo(&table), config.storage.require_nfs),
                    Err(e) => refuse("failed", e.to_string()),
                };
                let _ = client.post::<_, serde_json::Value>(&format!("/sync/v1/files/{}", order.id), &reply);
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_secs(15)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;
    use crate::fsx::tests::Tmp;

    fn order(path: &str, uid: Option<u32>, gids: &[u32]) -> ListOrder {
        ListOrder {
            id: 1,
            nfs_host: "10.0.0.7".into(),
            nfs_path: path.into(),
            uid,
            gids: gids.to_vec(),
            limit: 100,
        }
    }

    #[test]
    fn a_listing_is_what_the_asker_could_ls() {
        if !crate::fsx::is_root() {
            return; // chown
        }
        let tmp = Tmp::new("files");
        let ds = tmp.path("ds");
        std::fs::create_dir_all(ds.join("Home/alice/notes")).unwrap();
        std::fs::create_dir_all(ds.join("Home/bob")).unwrap();
        std::fs::write(ds.join("Home/alice/b.txt"), b"12345").unwrap();
        std::fs::write(ds.join("Home/alice/A.txt"), b"1").unwrap();
        symlink("/etc", ds.join("Home/alice/etc")).unwrap();
        let own = |p: &str, uid: u32, gid: u32, mode: u32| {
            std::os::unix::fs::lchown(ds.join(p), Some(uid), Some(gid)).unwrap();
            if !p.ends_with("etc") {
                std::fs::set_permissions(ds.join(p), std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        own("Home", 0, 0, 0o755);
        own("Home/alice", 5000, 5000, 0o750);
        own("Home/alice/notes", 5000, 6500, 0o770);
        own("Home/bob", 5001, 5001, 0o700);
        own("Home/alice/etc", 5000, 5000, 0);
        let mounts = vec![Mount {
            addr: "10.0.0.7".parse().unwrap(),
            export: components("/mnt/pool/DS"),
            point: ds.clone(),
        }];
        let names = |r: &ListReply| r.entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>();

        // alice in her own directory: directories first, then names whatever the case
        let r = list(&order("/mnt/pool/DS/Home/alice", Some(5000), &[5000]), &mounts, false);
        assert_eq!(r.code, None);
        assert_eq!(names(&r), ["notes", "A.txt", "b.txt", "etc"]);
        assert_eq!(
            (r.entries[2].size, r.entries[2].uid, r.entries[2].kind),
            (5, 0, EntryKind::File)
        );
        assert_eq!((r.entries[3].kind, r.total), (EntryKind::Link, 4));
        // bob sees that it is there, and not what is in it
        let r = list(&order("/mnt/pool/DS/Home", Some(5001), &[5001]), &mounts, false);
        assert_eq!(names(&r), ["alice", "bob"]);
        let r = list(&order("/mnt/pool/DS/Home/alice", Some(5001), &[5001]), &mounts, false);
        assert_eq!(r.code.as_deref(), Some("denied"));
        // nor through a directory his group would open, behind one he cannot enter
        let r = list(
            &order("/mnt/pool/DS/Home/alice/notes", Some(5001), &[5001, 6500]),
            &mounts,
            false,
        );
        assert_eq!(r.code.as_deref(), Some("denied"));
        // an admin sees it all
        assert_eq!(
            list(&order("/mnt/pool/DS/Home/bob", None, &[]), &mounts, false).code,
            None
        );
        // a link is not a way in, a file is not a directory, and what is not there is not there
        let code = |p: &str| list(&order(p, None, &[]), &mounts, false).code;
        assert_eq!(code("/mnt/pool/DS/Home/alice/etc").as_deref(), Some("not_a_directory"));
        assert_eq!(
            code("/mnt/pool/DS/Home/alice/A.txt").as_deref(),
            Some("not_a_directory")
        );
        assert_eq!(code("/mnt/pool/DS/nope").as_deref(), Some("not_found"));
        assert_eq!(code("/mnt/other").as_deref(), Some("not_mounted"));
        // more than asked for is only counted
        let mut few = order("/mnt/pool/DS/Home/alice", None, &[]);
        few.limit = 2;
        let r = list(&few, &mounts, false);
        assert_eq!(
            (names(&r), r.total),
            (vec!["notes".to_string(), "A.txt".to_string()], 4)
        );
    }
}
