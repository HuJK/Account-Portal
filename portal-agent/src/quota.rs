//! Quotas on the NAS (DESIGN §10.11): what each user and each project may use on a ZFS
//! dataset. They cannot be set through NFS, so this goes to the NAS over ssh as an account
//! that was delegated nothing but that (`zfs allow -u … userquota,groupquota,userused,
//! groupused`), runs `zfs get` to read what is used and, when the portal says to enforce,
//! `zfs set` where the quota in force differs from what it should be.

use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use portal_types::quota::{dataset_ok, DatasetSpace, QuotaKind, QuotaLimit, QuotaOrder, QuotaReport, QuotaUsage};

use crate::client::{Client, Posted, Pulled};
use crate::config::{Config, QuotaConfig};

/// How often the portal is asked what should be.
const EVERY: Duration = Duration::from_secs(60);
/// How often usage is read even when nothing changed.
const REFRESH: Duration = Duration::from_secs(300);
/// Properties on one command line.
const CHUNK: usize = 200;
/// How long one command on the NAS may take.
const PATIENCE: Duration = Duration::from_secs(120);

fn prefix(kind: QuotaKind) -> (&'static str, &'static str) {
    match kind {
        QuotaKind::User => ("userused", "userquota"),
        QuotaKind::Group => ("groupused", "groupquota"),
    }
}

/// Runs `zfs …` on the NAS and returns what it printed. `remote` is made of dataset names
/// and numbers checked here, so it can be handed to the remote shell as it is.
fn zfs(config: &QuotaConfig, host: &str, remote: &str) -> Result<String> {
    let mut cmd = match &config.command {
        Some(stand_in) => {
            let mut c = Command::new(stand_in);
            c.arg(host);
            c
        }
        None => {
            let user = config.ssh_user.as_deref().context("quota.ssh_user is not set")?;
            let mut c = Command::new("ssh");
            c.args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "StrictHostKeyChecking=accept-new",
            ]);
            c.arg("-o")
                .arg(format!("UserKnownHostsFile={}", config.known_hosts.display()));
            if let Some(key) = &config.ssh_key {
                c.arg("-i").arg(key);
            }
            c.arg(format!("{user}@{host}"));
            c
        }
    };
    let mut child = crate::fsx::spawn(
        cmd.arg(remote)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .context("run ssh")?;
    // Read both pipes on threads: a full pipe would otherwise stall the child.
    let out = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut p, &mut s);
            s
        })
    });
    let err = child.stderr.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut p, &mut s);
            s
        })
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if started.elapsed() < PATIENCE => std::thread::sleep(Duration::from_millis(100)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("the NAS did not answer within {} seconds", PATIENCE.as_secs());
            }
        }
    };
    let join = |h: Option<std::thread::JoinHandle<String>>| h.and_then(|h| h.join().ok()).unwrap_or_default();
    let (out, err) = (join(out), join(err));
    if !status.success() {
        bail!("{status}: {}", err.trim());
    }
    Ok(out)
}

/// What is used and what is in force for every id of the order.
fn read(config: &QuotaConfig, order: &QuotaOrder, kind: QuotaKind, ids: &[QuotaLimit]) -> Result<Vec<QuotaUsage>> {
    let (used, quota) = prefix(kind);
    let mut seen: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
    for chunk in ids.chunks(CHUNK) {
        let props: Vec<String> = chunk
            .iter()
            .flat_map(|l| [format!("{used}@{}", l.id), format!("{quota}@{}", l.id)])
            .collect();
        let text = zfs(
            config,
            &order.nfs_host,
            &format!("zfs get -H -p -o property,value {} {}", props.join(","), order.dataset),
        )?;
        for line in text.lines() {
            let Some((prop, value)) = line.split_once('\t') else {
                continue;
            };
            let Some((name, id)) = prop.split_once('@') else {
                continue;
            };
            let (Ok(id), value) = (id.parse::<u32>(), value.trim()) else {
                continue;
            };
            // "-" and "none" are how zfs says there is nothing.
            let n = value.parse::<u64>().unwrap_or(0);
            let entry = seen.entry(id).or_default();
            if name == used {
                entry.0 = n;
            } else if name == quota {
                entry.1 = n;
            }
        }
    }
    ids.iter()
        .map(|l| {
            let (used, quota) = seen
                .get(&l.id)
                .copied()
                .ok_or_else(|| anyhow!("the NAS said nothing about {} {}", kind.as_str(), l.id))?;
            Ok(QuotaUsage {
                kind,
                id: l.id,
                used,
                quota,
            })
        })
        .collect()
}

/// The dataset as a whole. Plain properties: reading them needs nothing delegated.
fn space(config: &QuotaConfig, order: &QuotaOrder) -> Result<DatasetSpace> {
    let text = zfs(
        config,
        &order.nfs_host,
        &format!(
            "zfs get -H -p -o property,value used,available,usedbysnapshots {}",
            order.dataset
        ),
    )?;
    let mut found = (None, None, None);
    for line in text.lines() {
        let Some((prop, value)) = line.split_once('\t') else {
            continue;
        };
        let n = value.trim().parse::<u64>().ok();
        match prop {
            "used" => found.0 = n,
            "available" => found.1 = n,
            "usedbysnapshots" => found.2 = n,
            _ => {}
        }
    }
    match found {
        (Some(used), Some(available), snapshots) => Ok(DatasetSpace {
            used,
            available,
            snapshots: snapshots.unwrap_or(0),
        }),
        _ => bail!("the NAS did not say how much of {} is used", order.dataset),
    }
}

/// One dataset: read, set what differs when told to enforce, and say what was found.
pub fn sync(config: &QuotaConfig, order: &QuotaOrder) -> QuotaReport {
    let mut report = QuotaReport::default();
    let done = (|| -> Result<()> {
        if !dataset_ok(&order.dataset) {
            bail!("{} is not a dataset name", order.dataset);
        }
        if order.nfs_host.parse::<std::net::IpAddr>().is_err() {
            bail!("{} is not an address", order.nfs_host);
        }
        for (kind, limits) in [(QuotaKind::User, &order.users), (QuotaKind::Group, &order.groups)] {
            let mut rows = read(config, order, kind, limits)?;
            if order.enforce {
                let want: BTreeMap<u32, u64> = limits.iter().map(|l| (l.id, l.bytes)).collect();
                let differ: Vec<&mut QuotaUsage> =
                    rows.iter_mut().filter(|r| want.get(&r.id) != Some(&r.quota)).collect();
                for chunk in differ.chunks(CHUNK / 2) {
                    let sets: Vec<String> = chunk
                        .iter()
                        .map(|r| match want[&r.id] {
                            0 => format!("{}@{}=none", prefix(kind).1, r.id),
                            b => format!("{}@{}={b}", prefix(kind).1, r.id),
                        })
                        .collect();
                    zfs(
                        config,
                        &order.nfs_host,
                        &format!("zfs set {} {}", sets.join(" "), order.dataset),
                    )?;
                    report.changed += chunk.len() as u64;
                }
                for r in rows.iter_mut() {
                    r.quota = want[&r.id];
                }
            }
            report.rows.extend(rows);
        }
        report.space = Some(space(config, order)?);
        Ok(())
    })();
    if let Err(e) = done {
        // What was read before the failure is not half a picture worth keeping.
        report.rows.clear();
        report.space = None;
        report.problem = format!("{e:#}");
    }
    report
}

/// Keeps the quotas of the NAS as the portal says, forever. Does nothing on a machine that
/// was not told how to reach the NAS.
pub fn serve(config: &Config) {
    let Some(quota) = config
        .quota
        .clone()
        .filter(|q| q.ssh_user.is_some() || q.command.is_some())
    else {
        return;
    };
    let client = match Client::new(config) {
        Ok(c) => c,
        Err(e) => return eprintln!("portal-agent: quotas: {e:#}"),
    };
    let mut last: Option<(String, Instant)> = None;
    loop {
        if let Ok(Pulled::Fresh { value, raw, .. }) = client.get::<Vec<QuotaOrder>>("/sync/v1/quotas", None) {
            // At once when what should be changed, otherwise now and then for the usage.
            let due = last
                .as_ref()
                .is_none_or(|(seen, at)| *seen != raw || at.elapsed() >= REFRESH);
            if due {
                for order in &value {
                    let report = sync(&quota, order);
                    if report.changed > 0 || !report.problem.is_empty() {
                        eprintln!(
                            "portal-agent: quotas on {}: {} set{}",
                            order.dataset,
                            report.changed,
                            if report.problem.is_empty() {
                                String::new()
                            } else {
                                format!(", failed: {}", report.problem)
                            }
                        );
                    }
                    let _: Result<Posted<serde_json::Value>> =
                        client.post(&format!("/sync/v1/quotas/{}", order.mount_id), &report);
                }
                last = Some((raw, Instant::now()));
            }
        }
        std::thread::sleep(EVERY);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::fsx::tests::Tmp;

    /// A stand-in for `ssh user@host`: keeps the properties in a file the way zfs would.
    fn nas(tmp: &Tmp) -> QuotaConfig {
        let script = tmp.path("zfs-over-ssh");
        let state = tmp.path("props");
        std::fs::write(
            &state,
            "userused@5000=700\nuserused@5001=10\ngroupused@6500=42\nuserquota@5001=999\nused=900\navailable=100\n",
        )
        .unwrap();
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
# $1 = host, $2 = the command for the NAS
set -- $2
[ "$1" = zfs ] || exit 64
case $2 in
get) for p in $(echo "$7" | tr , ' '); do v=$(sed -n "s/^$p=//p" {state} | tail -1); printf '%s\t%s\n' "$p" "${{v:-0}}"; done ;;
set) shift 2; for a in "$@"; do case $a in *@*=none) echo "${{a%=none}}=0" >>{state} ;; *@*=*) echo "$a" >>{state} ;; esac; done ;;
*) exit 64 ;;
esac
"#,
                state = state.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        QuotaConfig {
            command: Some(script),
            ..Default::default()
        }
    }

    fn order(enforce: bool) -> QuotaOrder {
        let l = |id, bytes| QuotaLimit { id, bytes };
        QuotaOrder {
            mount_id: 1,
            nfs_host: "10.0.0.7".into(),
            dataset: "tank/DS".into(),
            enforce,
            users: vec![l(5000, 1 << 30), l(5001, 0), l(5002, 1 << 30)],
            groups: vec![l(6500, 0)],
        }
    }

    #[test]
    fn observing_reads_and_enforcing_sets_only_what_differs() {
        let tmp = Tmp::new("quota");
        let config = nas(&tmp);
        let row = |r: &QuotaReport, kind, id| {
            let u = r.rows.iter().find(|u| u.kind == kind && u.id == id).unwrap();
            (u.used, u.quota)
        };
        // only looking: what is used, and the quota somebody set by hand
        let r = sync(&config, &order(false));
        assert_eq!((r.problem.as_str(), r.changed, r.rows.len()), ("", 0, 4));
        assert_eq!(row(&r, QuotaKind::User, 5000), (700, 0));
        assert_eq!(row(&r, QuotaKind::User, 5001), (10, 999));
        assert_eq!(row(&r, QuotaKind::Group, 6500), (42, 0));
        // and the dataset as a whole
        assert_eq!(
            r.space,
            Some(DatasetSpace {
                used: 900,
                available: 100,
                snapshots: 0
            })
        );
        // enforcing: 5000 and 5002 get theirs, 5001 loses the stray one, the group had none
        let r = sync(&config, &order(true));
        assert_eq!((r.problem.as_str(), r.changed), ("", 3));
        assert_eq!(row(&r, QuotaKind::User, 5000), (700, 1 << 30));
        assert_eq!(row(&r, QuotaKind::User, 5001), (10, 0));
        // nothing left to do the next time
        let r = sync(&config, &order(true));
        assert_eq!((r.changed, row(&r, QuotaKind::User, 5002)), (0, (0, 1 << 30)));
        // a name that is not a dataset never reaches the NAS; a failing NAS is reported
        let mut bad = order(true);
        bad.dataset = "tank/DS; rm -rf /".into();
        let r = sync(&config, &bad);
        assert!(r.rows.is_empty() && r.space.is_none() && r.problem.contains("not a dataset name"));
        let broken = QuotaConfig {
            command: Some("/nonexistent/ssh".into()),
            ..Default::default()
        };
        assert!(!sync(&broken, &order(false)).problem.is_empty());
    }
}
