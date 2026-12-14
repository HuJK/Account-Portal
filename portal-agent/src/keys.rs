//! authorized_keys (DESIGN §6.2 step 6).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::Path;

use anyhow::{Context, Result};
use portal_types::snapshot::{Snapshot, SnapshotUser};

use crate::fsx::{Dir, Meta};

/// A locked user gets no keys: `!` in shadow does not stop a key login by itself.
fn content(user: &SnapshotUser) -> Option<Vec<u8>> {
    if user.locked || user.ssh_keys.is_empty() {
        return None;
    }
    let mut out = String::new();
    for key in &user.ssh_keys {
        out.push_str(key.trim());
        out.push('\n');
    }
    Some(out.into_bytes())
}

/// Central mode: `<dir>/<username>`, owned by root, so users cannot break their own access
/// and the agent never writes into a home directory. Returns the users that have a file.
pub fn apply_central(
    dir: &Path,
    snap: &Snapshot,
    previously: &BTreeSet<String>,
    dry: bool,
) -> Result<BTreeSet<String>> {
    let mut written = BTreeSet::new();
    if dry {
        return Ok(snap
            .users
            .iter()
            .filter(|u| content(u).is_some())
            .map(|u| u.username.clone())
            .collect());
    }
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let d = Dir::open(dir).with_context(|| format!("open {}", dir.display()))?;
    let root_file = Meta {
        uid: 0,
        gid: 0,
        mode: 0o644,
    };
    for user in &snap.users {
        let name = OsStr::new(&user.username);
        match content(user) {
            Some(data) => {
                if d.read(name).ok().as_deref() != Some(&data[..]) {
                    d.replace(name, &data, root_file)
                        .with_context(|| format!("write {}", dir.join(name).display()))?;
                }
                written.insert(user.username.clone());
            }
            None if previously.contains(&user.username) => d.unlink(name)?,
            None => {}
        }
    }
    // Users that are gone from the portal: only files the agent wrote itself.
    for gone in previously.difference(&written) {
        d.unlink(OsStr::new(gone))
            .with_context(|| format!("remove {}", dir.join(gone).display()))?;
    }
    Ok(written)
}

/// Home mode: `~user/.ssh/authorized_keys`. The home directory belongs to the user, so
/// every step holds a descriptor and refuses links; a home that does not exist or is not
/// the user's own is skipped. Returns the users that have a file, and what was skipped.
pub fn apply_home(snap: &Snapshot, previously: &BTreeSet<String>, dry: bool) -> (BTreeSet<String>, Vec<String>) {
    let mut written = BTreeSet::new();
    let mut notes = Vec::new();
    for user in &snap.users {
        let data = content(user);
        if data.is_none() && !previously.contains(&user.username) {
            continue;
        }
        let home = match &user.home {
            Some(h) => h.clone(),
            None => snap.team.home_pattern.replace("{username}", &user.username),
        };
        if dry {
            if data.is_some() {
                written.insert(user.username.clone());
            }
            continue;
        }
        let result = (|| -> io::Result<bool> {
            let home = match Dir::open_nofollow(Path::new(&home)) {
                Ok(d) => d,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            };
            if home.meta()?.uid != user.uid {
                return Err(io::Error::other("the home directory is not owned by the user"));
            }
            let Some(data) = &data else {
                if let Ok(ssh) = home.child(OsStr::new(".ssh")) {
                    ssh.unlink(OsStr::new("authorized_keys"))?;
                }
                return Ok(false);
            };
            let created = home.mkdir(OsStr::new(".ssh"), 0o700)?;
            let ssh = home.child(OsStr::new(".ssh"))?;
            if created {
                ssh.chown(user.uid, user.gid)?;
                ssh.chmod(0o700)?;
            }
            if ssh.meta()?.uid != user.uid {
                return Err(io::Error::other("~/.ssh is not owned by the user"));
            }
            let meta = Meta {
                uid: user.uid,
                gid: user.gid,
                mode: 0o600,
            };
            if ssh.read(OsStr::new("authorized_keys")).ok().as_deref() != Some(&data[..]) {
                ssh.replace(OsStr::new("authorized_keys"), data, meta)?;
            }
            Ok(true)
        })();
        match result {
            Ok(true) => {
                written.insert(user.username.clone());
            }
            Ok(false) => {}
            Err(e) => notes.push(format!("authorized_keys of {} not written: {e}", user.username)),
        }
    }
    (written, notes)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;
    use crate::files::tests as fixture;
    use crate::fsx::tests::Tmp;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPortalTestKey alice@laptop";

    fn snap() -> Snapshot {
        let mut s = fixture::snapshot();
        s.users[1].ssh_keys = vec![KEY.into(), "ssh-rsa AAAAB3NzaC1yc2E second".into()];
        s
    }

    #[test]
    fn central_files_follow_the_snapshot() {
        if !crate::fsx::is_root() {
            return; // the files are root's
        }
        let tmp = Tmp::new("keys");
        let dir = tmp.path("authorized_keys.d");
        let none = BTreeSet::new();
        assert_eq!(apply_central(&dir, &snap(), &none, true).unwrap().len(), 1);
        assert!(!dir.exists(), "a dry run writes nothing");

        let written = apply_central(&dir, &snap(), &none, false).unwrap();
        assert_eq!(written, BTreeSet::from(["alice".to_string()]));
        assert_eq!(
            std::fs::read_to_string(dir.join("alice")).unwrap(),
            format!("{KEY}\nssh-rsa AAAAB3NzaC1yc2E second\n")
        );
        assert_eq!(
            std::fs::metadata(dir.join("alice")).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(!dir.join("bob").exists(), "no keys, no file");
        // a file the agent did not write is not its to remove
        std::fs::write(dir.join("localadmin"), "ssh-ed25519 AAAA local\n").unwrap();

        // locked: the keys go away, and come back when the lock does
        let mut locked = snap();
        locked.users[1].locked = true;
        let after = apply_central(&dir, &locked, &written, false).unwrap();
        assert!(after.is_empty() && !dir.join("alice").exists());
        let written = apply_central(&dir, &snap(), &after, false).unwrap();
        assert!(dir.join("alice").exists());
        // deleted on the portal
        let mut gone = snap();
        gone.users.remove(1);
        gone.groups.remove(2);
        assert!(apply_central(&dir, &gone, &written, false).unwrap().is_empty());
        assert!(!dir.join("alice").exists());
        assert!(dir.join("localadmin").exists());
    }

    #[test]
    fn home_mode_refuses_links_and_foreign_homes() {
        if !crate::fsx::is_root() {
            return; // needs chown
        }
        let tmp = Tmp::new("home");
        std::fs::set_permissions(&tmp.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut s = snap();
        s.team.home_pattern = format!("{}/{{username}}", tmp.0.display());
        s.users[0].home = None; // bob, no keys
        let alice = tmp.path("alice");
        let none = BTreeSet::new();

        // no home directory: skipped without complaint
        let (written, notes) = apply_home(&s, &none, false);
        assert!(written.is_empty() && notes.is_empty());

        // a home owned by somebody else is not touched
        std::fs::create_dir(&alice).unwrap();
        let (written, notes) = apply_home(&s, &none, false);
        assert!(written.is_empty());
        assert!(notes[0].contains("not owned by the user"), "{notes:?}");
        assert!(!alice.join(".ssh").exists());

        std::os::unix::fs::chown(&alice, Some(5001), Some(5001)).unwrap();
        let (written, notes) = apply_home(&s, &none, false);
        assert_eq!((written.len(), notes.len()), (1, 0));
        let file = alice.join(".ssh/authorized_keys");
        assert!(std::fs::read_to_string(&file).unwrap().starts_with(KEY));
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!((meta.uid(), meta.gid(), meta.mode() & 0o777), (5001, 5001, 0o600));
        let meta = std::fs::metadata(alice.join(".ssh")).unwrap();
        assert_eq!((meta.uid(), meta.mode() & 0o777), (5001, 0o700));

        // the user replaces ~/.ssh by a link to somewhere root should not write
        let victim = tmp.path("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::remove_dir_all(alice.join(".ssh")).unwrap();
        symlink(&victim, alice.join(".ssh")).unwrap();
        let (written2, notes) = apply_home(&s, &written, false);
        assert!(written2.is_empty() && notes.len() == 1, "{notes:?}");
        assert!(
            std::fs::read_dir(&victim).unwrap().next().is_none(),
            "nothing was written through the link"
        );
        // a home that is itself a link is refused as well
        std::fs::remove_file(alice.join(".ssh")).unwrap();
        std::fs::remove_dir(&alice).unwrap();
        symlink(&victim, &alice).unwrap();
        let (written3, _) = apply_home(&s, &written, false);
        assert!(written3.is_empty());
        assert!(std::fs::read_dir(&victim).unwrap().next().is_none());
    }
}
