//! Mounting the NFS shares the portal lists as mount points (DESIGN §10.8), so the machine
//! that does the portal's jobs needs no fstab entry for them. Done only when this process
//! may mount at all; otherwise the shares are left to whoever administers the machine.
//! Nothing is ever unmounted: a share taken off the list stays until somebody removes it.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use portal_types::nodes::NodeMount;

use crate::config::StorageConfig;
use crate::storage::{components, Mount};

/// How long one `mount` may take before it is given up on.
const PATIENCE: Duration = Duration::from_secs(90);
/// `CAP_SYS_ADMIN`, which mounting takes.
const CAP_SYS_ADMIN: u32 = 21;

#[derive(Debug, PartialEq, Eq)]
pub struct Wanted {
    /// `address:/path`, as `mount` takes it.
    pub source: String,
    pub target: PathBuf,
}

/// The listed shares this machine does not show yet, and where each goes:
/// `{base}/{address}/{path on the NAS}`. A mount of the share itself or of a directory
/// above it shows it already, wherever that is mounted. Entries that are not an address
/// and a clean absolute path are reported and left out.
pub fn plan(listed: &[NodeMount], mounts: &[Mount], base: &Path) -> (Vec<Wanted>, Vec<String>) {
    let (mut todo, mut problems) = (Vec::new(), Vec::new());
    for m in listed {
        let parts = components(&m.nfs_path);
        let clean = m.nfs_path.starts_with('/')
            && !parts.is_empty()
            && parts
                .iter()
                .all(|p| p != "." && p != ".." && !p.chars().any(char::is_control));
        let (Ok(addr), true) = (m.nfs_host.parse::<IpAddr>(), clean) else {
            problems.push(format!(
                "mount point {}:{}: not an address and an absolute path",
                m.nfs_host, m.nfs_path
            ));
            continue;
        };
        if mounts.iter().any(|x| x.addr == addr && parts.starts_with(&x.export)) {
            continue;
        }
        let host = match addr {
            IpAddr::V4(a) => a.to_string(),
            IpAddr::V6(a) => format!("[{a}]"),
        };
        let mut target = base.join(addr.to_string());
        target.extend(&parts);
        todo.push(Wanted {
            source: format!("{host}:/{}", parts.join("/")),
            target,
        });
    }
    (todo, problems)
}

/// Whether this process may mount: root, with `CAP_SYS_ADMIN` in effect (a container or a
/// hardened unit can be root without it).
pub fn may_mount() -> bool {
    let effective = std::fs::read_to_string("/proc/self/status").ok().and_then(|s| {
        let line = s.lines().find_map(|l| l.strip_prefix("CapEff:"))?;
        u64::from_str_radix(line.trim(), 16).ok()
    });
    crate::fsx::is_root() && effective.is_some_and(|caps| caps & (1 << CAP_SYS_ADMIN) != 0)
}

/// `mount -t nfs` needs the helper of nfs-common / nfs-utils.
fn helper_installed() -> bool {
    [
        "/sbin/mount.nfs",
        "/usr/sbin/mount.nfs",
        "/usr/bin/mount.nfs",
        "/bin/mount.nfs",
    ]
    .iter()
    .any(|p| Path::new(p).exists())
}

fn run(config: &StorageConfig, w: &Wanted) -> Result<(), String> {
    std::fs::create_dir_all(&w.target).map_err(|e| format!("create {}: {e}", w.target.display()))?;
    let mut child = crate::fsx::spawn(
        Command::new(&config.mount_command)
            .args(["-t", "nfs", "-o", &config.mount_options, &w.source])
            .arg(&w.target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    )
    .map_err(|e| format!("run {}: {e}", config.mount_command.display()))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < PATIENCE => std::thread::sleep(Duration::from_millis(200)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer after {} seconds", PATIENCE.as_secs()));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut said = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut err, &mut said);
    }
    Err(format!("{status}: {}", said.trim()))
}

/// What one look at the list did.
#[derive(Debug, Default)]
pub struct Outcome {
    /// `source on target` of what was mounted just now.
    pub mounted: Vec<String>,
    /// Why the rest is not mounted; the caller tries again later.
    pub problems: Vec<String>,
}

/// Mounts what is listed and not there yet. Without the right to mount, or with automount
/// turned off, this does nothing and says why once in `problems`.
pub fn ensure(config: &StorageConfig, listed: &[NodeMount], mounts: &[Mount]) -> Outcome {
    let mut out = Outcome::default();
    let (todo, problems) = plan(listed, mounts, &config.mount_dir);
    out.problems = problems;
    if todo.is_empty() {
        return out;
    }
    let sources = || todo.iter().map(|w| w.source.as_str()).collect::<Vec<_>>().join(", ");
    if !may_mount() {
        out.problems.push(format!(
            "not mounting {}: this process may not mount (it takes root with CAP_SYS_ADMIN); mount it by hand",
            sources()
        ));
        return out;
    }
    if config.mount_command == Path::new("mount") && !helper_installed() {
        out.problems.push(format!(
            "not mounting {}: mount.nfs is not installed (package nfs-common or nfs-utils)",
            sources()
        ));
        return out;
    }
    for w in &todo {
        match run(config, w) {
            Ok(()) => out.mounted.push(format!("{} on {}", w.source, w.target.display())),
            Err(e) => out
                .problems
                .push(format!("mount {} on {}: {e}", w.source, w.target.display())),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(host: &str, path: &str) -> NodeMount {
        NodeMount {
            nfs_host: host.into(),
            nfs_path: path.into(),
        }
    }

    fn mounted(addr: &str, export: &str, point: &str) -> Mount {
        Mount {
            addr: addr.parse().unwrap(),
            export: components(export),
            point: point.into(),
        }
    }

    #[test]
    fn only_what_is_not_shown_yet_is_planned() {
        let have = [
            mounted("10.0.0.7", "/mnt/pool/DS", "/data/ds"),
            mounted("10.0.0.7", "/mnt/tank", "/data/tank"),
        ];
        let listed = [
            share("10.0.0.7", "/mnt/pool/DS"),       // there, under another name
            share("10.0.0.7", "/mnt/tank/projects"), // inside a mount of the level above
            share("10.0.0.7", "/mnt/pool"),          // a level above a mount: not shown by it
            share("10.0.0.8", "/mnt/pool/DS"),       // another NAS
            share("2001:db8::7", "/pool/My Data"),
            share("nas07", "/mnt/pool"),
            share("10.0.0.7", "relative"),
            share("10.0.0.7", "/a/../b"),
            share("10.0.0.7", "/"),
        ];
        let (todo, problems) = plan(&listed, &have, Path::new("/mnt/account-portal"));
        assert_eq!(
            todo,
            [
                Wanted {
                    source: "10.0.0.7:/mnt/pool".into(),
                    target: "/mnt/account-portal/10.0.0.7/mnt/pool".into()
                },
                Wanted {
                    source: "10.0.0.8:/mnt/pool/DS".into(),
                    target: "/mnt/account-portal/10.0.0.8/mnt/pool/DS".into()
                },
                Wanted {
                    source: "[2001:db8::7]:/pool/My Data".into(),
                    target: "/mnt/account-portal/2001:db8::7/pool/My Data".into()
                },
            ]
        );
        assert_eq!(problems.len(), 4, "{problems:?}");
    }

    #[test]
    fn nothing_to_do_is_nothing_said() {
        let have = [mounted("10.0.0.7", "/mnt/pool/DS", "/data/ds")];
        let out = ensure(&StorageConfig::default(), &[share("10.0.0.7", "/mnt/pool/DS")], &have);
        assert!(out.mounted.is_empty() && out.problems.is_empty());
    }
}
