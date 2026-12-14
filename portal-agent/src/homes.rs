//! Home directories for new users (DESIGN §6.4), on the machine that runs `portal-agent jobs`.
//!
//! The portal lists the homes to make; for each one that is missing this makes the
//! directory (root's and closed while it is filled), copies the template in, then gives it
//! to the user with the team's mode. A home that is there is left alone, whatever is in it.
//! The template is a directory on this machine, trusted as root's.

use std::ffi::OsStr;
use std::net::IpAddr;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use portal_types::homes::{HomeOrder, HomeReport, HomesOrder};

use crate::client::{Client, Pulled};
use crate::config::Config;
use crate::fsx::{Dir, Meta};
use crate::jobs::{descend, open_mount};
use crate::storage::{components, locate, parse_mountinfo, Mount};

const WAIT: u64 = 25;
/// After a failure to ask, or while the NAS is not mounted here.
const BACKOFF: Duration = Duration::from_secs(60);

fn log(msg: impl AsRef<str>) {
    eprintln!("portal-agent: {}", msg.as_ref());
}

/// The home is not reachable from here yet: not reported, tried again later.
#[derive(Debug)]
struct NotMounted(String);

impl std::fmt::Display for NotMounted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is not mounted on this machine", self.0)
    }
}
impl std::error::Error for NotMounted {}

/// Makes one home; `true` when it was there already.
pub fn make(order: &HomesOrder, home: &HomeOrder, mounts: &[Mount], require_nfs: bool) -> Result<bool> {
    let name = OsStr::new(&home.dir);
    if home.dir.is_empty() || home.dir.contains('/') || home.dir == "." || home.dir == ".." {
        bail!("{:?} is not a directory name", home.dir);
    }
    let host: IpAddr = order
        .nfs_host
        .parse()
        .map_err(|_| anyhow!("{} is not an address", order.nfs_host))?;
    let full = components(&order.nfs_path);
    let Some((mount, rest)) = locate(mounts, host, &full) else {
        return Err(NotMounted(format!("{}:{}", order.nfs_host, order.nfs_path)).into());
    };
    let root = descend(open_mount(mount, require_nfs)?, rest)
        .with_context(|| format!("open {}:{}", order.nfs_host, order.nfs_path))?;
    if root.has(name)? {
        return Ok(true);
    }
    let mode = u32::from_str_radix(&order.mode, 8)
        .ok()
        .filter(|m| *m <= 0o777)
        .ok_or_else(|| anyhow!("bad mode {}", order.mode))?;
    // Root's and closed while it is filled: nobody gets in before it is the user's.
    root.mkdir(name, 0o700).context("make the directory")?;
    let dir = root.child(name).context("open it")?;
    if !order.skel.is_empty() {
        let skel = Path::new(&order.skel);
        if skel.is_dir() {
            copy(skel, &dir, home.uid, home.gid).with_context(|| format!("copy {}", skel.display()))?;
        } else {
            log(format!("home of {}: no template at {}", home.username, skel.display()));
        }
    }
    dir.chown(home.uid, home.gid)?;
    dir.chmod(mode)?;
    Ok(false)
}

/// Copies files and directories of `from` into `to`, owned by the user; links and anything
/// else are left out.
fn copy(from: &Path, to: &Dir, uid: u32, gid: u32) -> Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        let name = entry.file_name();
        let mode = meta.mode() & 0o777;
        if meta.is_dir() {
            to.mkdir(&name, 0o700)?;
            let sub = to.child(&name)?;
            copy(&entry.path(), &sub, uid, gid)?;
            sub.chown(uid, gid)?;
            sub.chmod(mode | 0o700)?;
        } else if meta.is_file() {
            let data = std::fs::read(entry.path())?;
            to.replace(&name, &data, Meta { uid, gid, mode })?;
        }
    }
    Ok(())
}

/// One round: makes what the order lists and tells the portal. Homes that cannot be reached
/// yet are not reported; `false` then, to come back to them.
pub fn round(config: &Config, client: &Client, order: &HomesOrder) -> bool {
    let mounts = match std::fs::read_to_string(&config.paths.mountinfo) {
        Ok(t) => parse_mountinfo(&t),
        Err(e) => {
            log(format!("read {}: {e}", config.paths.mountinfo.display()));
            return false;
        }
    };
    let mut all = true;
    for home in &order.homes {
        let report = match make(order, home, &mounts, config.storage.require_nfs) {
            Ok(existed) => {
                if !existed {
                    log(format!("home of {} made", home.username));
                }
                HomeReport {
                    ok: true,
                    existed,
                    message: String::new(),
                }
            }
            Err(e) if e.downcast_ref::<NotMounted>().is_some() => {
                log(format!("home of {}: {e}", home.username));
                all = false;
                continue;
            }
            Err(e) => {
                log(format!("home of {}: {e:#}", home.username));
                HomeReport {
                    ok: false,
                    existed: false,
                    message: format!("{e:#}"),
                }
            }
        };
        if let Err(e) = client.post::<_, serde_json::Value>(&format!("/sync/v1/homes/{}", home.user_id), &report) {
            log(format!("home of {}: telling the portal failed: {e:#}", home.username));
            all = false;
        }
    }
    all
}

/// Waits for homes to make, on a thread of its own.
pub fn serve(config: &Config) {
    let mut tag: Option<String> = None;
    let mut client = None;
    loop {
        let c = match client.as_ref() {
            Some(c) => c,
            None => match Client::new(config) {
                Ok(c) => client.insert(c),
                Err(e) => {
                    log(format!("{e:#}"));
                    std::thread::sleep(BACKOFF);
                    continue;
                }
            },
        };
        match c.get::<HomesOrder>(&format!("/sync/v1/homes?wait={WAIT}"), tag.as_deref()) {
            Ok(Pulled::Fresh { value, tag: t, .. }) => {
                if round(config, c, &value) {
                    tag = t;
                } else {
                    // Asked again unconditionally after a pause.
                    tag = None;
                    std::thread::sleep(BACKOFF);
                }
            }
            Ok(Pulled::NotModified) => {}
            Err(e) => {
                log(format!("{e:#}"));
                std::thread::sleep(BACKOFF);
            }
        }
    }
}

/// `jobs --once`: one round without waiting.
pub fn once(config: &Config, client: &Client) -> Result<()> {
    if let Pulled::Fresh { value, .. } = client.get::<HomesOrder>("/sync/v1/homes", None)? {
        round(config, client, &value);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::fsx::tests::Tmp;

    fn st(p: &Path) -> (u32, u32, u32) {
        let m = std::fs::symlink_metadata(p).unwrap();
        (m.uid(), m.gid(), m.mode() & 0o7777)
    }

    #[test]
    fn a_new_home_gets_the_template_and_an_old_one_is_left_alone() {
        // Homes are given to their users: only root can.
        if !crate::fsx::is_root() {
            eprintln!("skipped: needs root");
            return;
        }
        let tmp = Tmp::new("homes");
        let root = tmp.path("ds/Home");
        std::fs::create_dir_all(&root).unwrap();
        let skel = tmp.path("skel");
        std::fs::create_dir_all(skel.join(".config/app")).unwrap();
        std::fs::write(skel.join(".bashrc"), "# hello\n").unwrap();
        std::fs::set_permissions(skel.join(".bashrc"), std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(skel.join(".config/app/x.conf"), "x=1\n").unwrap();
        std::os::unix::fs::symlink("/etc/shadow", skel.join("link")).unwrap();
        let mounts = vec![Mount {
            addr: "10.0.0.7".parse().unwrap(),
            export: components("/pool"),
            point: tmp.path("ds"),
        }];
        let order = HomesOrder {
            nfs_host: "10.0.0.7".into(),
            nfs_path: "/pool/Home".into(),
            skel: skel.display().to_string(),
            mode: "0770".into(),
            homes: vec![],
        };
        let alice = HomeOrder {
            user_id: 1,
            username: "alice".into(),
            dir: "Alice".into(),
            uid: 5000,
            gid: 5000,
        };
        assert!(!make(&order, &alice, &mounts, false).unwrap());
        let home = root.join("Alice");
        assert_eq!(st(&home), (5000, 5000, 0o770));
        assert_eq!(std::fs::read_to_string(home.join(".bashrc")).unwrap(), "# hello\n");
        assert_eq!(st(&home.join(".bashrc")), (5000, 5000, 0o644));
        assert_eq!(st(&home.join(".config/app")).0, 5000);
        assert_eq!(
            std::fs::read_to_string(home.join(".config/app/x.conf")).unwrap(),
            "x=1\n"
        );
        assert!(
            std::fs::symlink_metadata(home.join("link")).is_err(),
            "links are left out"
        );

        // there already: nothing is touched
        std::fs::write(home.join(".bashrc"), "mine\n").unwrap();
        assert!(make(&order, &alice, &mounts, false).unwrap());
        assert_eq!(std::fs::read_to_string(home.join(".bashrc")).unwrap(), "mine\n");

        // a name that is not one, a NAS that is not mounted
        let bad = HomeOrder {
            dir: "../etc".into(),
            ..alice.clone()
        };
        assert!(make(&order, &bad, &mounts, false).is_err());
        let elsewhere = HomesOrder {
            nfs_host: "10.0.0.8".into(),
            ..order.clone()
        };
        let e = make(&elsewhere, &alice, &mounts, false).unwrap_err();
        assert!(e.downcast_ref::<NotMounted>().is_some());
    }
}
