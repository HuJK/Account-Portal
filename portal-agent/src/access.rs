//! Who may use which GPUs and mount points on this node (DESIGN §11.3).
//!
//! The agent tells the portal what the node is and which GPUs it has, fetches the node's
//! access plan (the rules and the data behind them), and works out from it what everybody
//! has right now. That goes into two files of the state directory, which whoever starts
//! containers reads (code-server-hub's `conf_gpu.py` and `conf_storage.py`):
//!
//! * `gpus.json`: `{"version", "users": {name: ["0", "3"]}}`, GPUs by their index on this node;
//! * `mounts.json`: the portal's mount points with where they are mounted here, and which of
//!   them each user may use.
//!
//! The agent never touches containers. Outside them it sets the same GPUs as device rules of
//! each user's systemd slice (`hostgpu`). The plan is kept on disk, so while the portal cannot
//! be reached requests still start and end on time with the last plan the node got.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use portal_types::access::{AccessPlan, FileGpu, GpuFile, LocalMount, MountFile, NodeReport, ReportedGpu};
use serde::{Deserialize, Serialize};

use crate::client::{Client, Pulled};
use crate::config::Config;
use crate::fsx::Meta;
use crate::state;
use crate::storage::{parse_mountinfo, Mount};

pub const GPU_FILE: &str = "gpus.json";
pub const MOUNT_FILE: &str = "mounts.json";
const PLAN_FILE: &str = "access-plan.json";
const MEMO_FILE: &str = "access-memo.json";
/// How often the node reports even when nothing changed.
const REPORT_EVERY: i64 = 3600;
/// How long `nvidia-smi` may take.
const SMI_PATIENCE: Duration = Duration::from_secs(30);

fn log(msg: impl AsRef<str>) {
    eprintln!("portal-agent: {}", msg.as_ref());
}

/// What this module remembers: the plan's tag, what was reported and when.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Memo {
    tag: Option<String>,
    report: Option<String>,
    reported_at: Option<i64>,
}

fn memo(dir: &Path) -> Memo {
    state::load_cache(dir, MEMO_FILE)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_memo(dir: &Path, m: &Memo) -> Result<()> {
    state::save_cache(dir, MEMO_FILE, &serde_json::to_vec(m)?)
}

/// The plan applied last.
pub fn cached_plan(config: &Config) -> Option<AccessPlan> {
    state::load_cache(&config.paths.state, PLAN_FILE).and_then(|raw| serde_json::from_slice(&raw).ok())
}

/// The tag of the plan applied last, for `/sync/v1/watch`.
pub fn tag(config: &Config) -> Option<String> {
    memo(&config.paths.state).tag
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default()
}

/// `nvidia-smi --query-gpu=index,uuid,name,memory.total` lines.
fn parse_smi(text: &str) -> Vec<ReportedGpu> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            if f.len() < 4 {
                return None;
            }
            Some(ReportedGpu {
                index: f[0].parse().ok()?,
                uuid: f[1].to_string(),
                model: f[2].to_string(),
                memory_mb: f[3].parse().unwrap_or(0),
            })
        })
        .collect()
}

/// What came of running `nvidia-smi`.
pub(crate) enum Smi {
    /// There is no such command.
    Missing,
    /// It failed or did not answer in time (logged).
    Failed,
    Out(String),
}

/// Runs `nvidia-smi` with `args`, for at most `SMI_PATIENCE`.
pub(crate) fn smi(args: &[&str]) -> Smi {
    let mut cmd = Command::new("nvidia-smi");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match crate::fsx::spawn(&mut cmd) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Smi::Missing,
        Err(e) => {
            log(format!("nvidia-smi: {e}"));
            return Smi::Failed;
        }
    };
    let out = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut p, &mut s);
            s
        })
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if started.elapsed() < SMI_PATIENCE => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                log("nvidia-smi did not answer in time");
                return Smi::Failed;
            }
        }
    };
    let text = out.and_then(|h| h.join().ok()).unwrap_or_default();
    if !status.success() {
        log(format!("nvidia-smi: {status}"));
        return Smi::Failed;
    }
    Smi::Out(text)
}

/// The GPUs `nvidia-smi` sees; none when there is no such command. `None` when it exists
/// but failed: then nothing is reported, rather than a node without GPUs.
fn gpus_seen() -> Option<Vec<ReportedGpu>> {
    match smi(&[
        "--query-gpu=index,uuid,name,memory.total",
        "--format=csv,noheader,nounits",
    ]) {
        Smi::Missing => Some(Vec::new()),
        Smi::Failed => None,
        Smi::Out(text) => Some(parse_smi(&text)),
    }
}

/// Tells the portal what the node is and has, when that changed or an hour went by.
fn report(client: &Client, dir: &Path, now: i64) -> Result<()> {
    let Some(gpus) = gpus_seen() else { return Ok(()) };
    let report = NodeReport {
        hostname: hostname(),
        gpus,
    };
    let text = serde_json::to_string(&report)?;
    let mut m = memo(dir);
    let due = m.report.as_deref() != Some(text.as_str()) || m.reported_at.is_none_or(|at| now - at >= REPORT_EVERY);
    if !due {
        return Ok(());
    }
    client.post::<_, serde_json::Value>("/sync/v1/node", &report)?;
    m.report = Some(text);
    m.reported_at = Some(now);
    save_memo(dir, &m)
}

/// `portal-agent report`: tells the portal what this machine is and has, now, and nothing
/// else. A machine installed without syncing yet shows up in the portal this way, so its
/// identity can be set before anybody's account lands on it (§2.11).
pub fn report_now(config: &Config) -> Result<()> {
    let client = Client::new(config)?;
    let gpus = gpus_seen().context("nvidia-smi failed; see above")?;
    let report = NodeReport {
        hostname: hostname(),
        gpus,
    };
    client.post::<_, serde_json::Value>("/sync/v1/node", &report)?;
    println!("reported {} with {} GPUs", report.hostname, report.gpus.len());
    let dir = &config.paths.state;
    let mut m = memo(dir);
    m.report = Some(serde_json::to_string(&report)?);
    m.reported_at = Some(now());
    save_memo(dir, &m)
}

/// Fetches the plan when it changed; `true` when there is a new one.
fn refresh(client: &Client, dir: &Path) -> Result<bool> {
    let mut m = memo(dir);
    match client.get::<AccessPlan>("/sync/v1/access", m.tag.as_deref())? {
        Pulled::NotModified => Ok(false),
        Pulled::Fresh { raw, tag, .. } => {
            state::save_cache(dir, PLAN_FILE, raw.as_bytes())?;
            m.tag = tag;
            save_memo(dir, &m)?;
            Ok(true)
        }
    }
}

fn components(p: &str) -> Vec<String> {
    p.split('/').filter(|c| !c.is_empty()).map(str::to_string).collect()
}

/// Where `host:path` is reachable on this node: through a mount of it or of a directory
/// above it, or a mount of something below it (then that is all of it there is here).
fn local_paths(mounts: &[Mount], host: &str, path: &str) -> Vec<String> {
    let Ok(addr) = host.parse::<IpAddr>() else {
        return Vec::new();
    };
    let want = components(path);
    let mut out = BTreeSet::new();
    for m in mounts.iter().filter(|m| m.addr == addr) {
        if want.starts_with(&m.export) {
            let mut p = m.point.clone();
            for c in &want[m.export.len()..] {
                p.push(c);
            }
            out.insert(p.display().to_string());
        } else if m.export.starts_with(&want) {
            out.insert(m.point.display().to_string());
        }
    }
    out.into_iter().collect()
}

/// What the plan gives everybody at `now`, as the two files.
fn files(plan: &AccessPlan, mounts: &[Mount], now: i64) -> (GpuFile, MountFile) {
    let index: BTreeMap<&str, String> = plan
        .gpus
        .iter()
        .map(|g| (g.uuid.as_str(), g.index.to_string()))
        .collect();
    let mut gpus: BTreeMap<String, Vec<String>> = plan
        .gpus_at(now)
        .into_iter()
        .map(|(u, list)| (u, list.iter().filter_map(|x| index.get(x.as_str()).cloned()).collect()))
        .collect();
    let mut access = plan.mounts_at(now);
    for u in &plan.locked {
        gpus.insert(u.clone(), Vec::new());
        access.insert(u.clone(), Vec::new());
    }
    let local = plan
        .mounts
        .iter()
        .map(|m| LocalMount {
            id: m.id,
            server: format!("{}:{}", m.nfs_host, m.nfs_path),
            local: local_paths(mounts, &m.nfs_host, &m.nfs_path),
        })
        .collect();
    let mut table: Vec<FileGpu> = plan
        .gpus
        .iter()
        .map(|g| FileGpu {
            index: g.index,
            uuid: g.uuid.clone(),
        })
        .collect();
    table.sort_by_key(|g| g.index);
    (
        GpuFile {
            version: 0,
            users: gpus,
            gpus: table,
        },
        MountFile {
            version: 0,
            mounts: local,
            users: access,
        },
    )
}

/// Replaces `name` in `dir` when what it says changed, with the next version number.
fn write_if_changed<T, F>(
    dir: &Path,
    name: &str,
    mut value: T,
    same: F,
    version: fn(&mut T) -> &mut u64,
) -> Result<bool>
where
    T: Serialize + for<'de> Deserialize<'de>,
    F: Fn(&T, &T) -> bool,
{
    let old: Option<T> = std::fs::read(dir.join(name))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    if let Some(mut old) = old {
        if same(&old, &value) {
            return Ok(false);
        }
        *version(&mut value) = *version(&mut old) + 1;
    } else {
        *version(&mut value) = 1;
    }
    let d = state::open_dir(dir)?;
    let me = d.meta()?;
    d.replace(
        OsStr::new(name),
        &serde_json::to_vec_pretty(&value)?,
        Meta { mode: 0o600, ..me },
    )
    .with_context(|| format!("write {}", dir.join(name).display()))?;
    Ok(true)
}

/// Writes what the last plan gives everybody now. Nothing before the first plan came.
pub fn apply(dir: &Path, now: i64) -> Result<()> {
    let Some(raw) = state::load_cache(dir, PLAN_FILE) else {
        return Ok(());
    };
    let plan: AccessPlan = serde_json::from_slice(&raw).context("parse the cached access plan")?;
    let mounts = parse_mountinfo(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
    let (gpus, mount_file) = files(&plan, &mounts, now);
    // Without GPUs in the plan (none here, or the node has not been able to report them)
    // there is nothing to say; an empty list for everybody would take GPUs away.
    if !plan.gpus.is_empty()
        && write_if_changed(
            dir,
            GPU_FILE,
            gpus,
            |a, b| a.users == b.users && a.gpus == b.gpus,
            |f| &mut f.version,
        )?
    {
        log("GPU allocations changed");
    }
    write_if_changed(
        dir,
        MOUNT_FILE,
        mount_file,
        |a, b| a.users == b.users && a.mounts == b.mounts,
        |f| &mut f.version,
    )?;
    Ok(())
}

static OLD_PORTAL: AtomicBool = AtomicBool::new(false);

/// One round: report, fetch the plan if it changed, write the files. Called by `follow`
/// after every long poll (at least every half minute), so a request that starts or ends
/// is applied within that, and by `sync`.
pub fn tick(client: &Client, config: &Config) {
    let dir: PathBuf = config.paths.state.clone();
    let now = now();
    for (what, result) in [
        ("report the node", report(client, &dir, now)),
        ("fetch the access plan", refresh(client, &dir).map(|_| ())),
    ] {
        if let Err(e) = result {
            let text = format!("{e:#}");
            // A portal from before §11 answers 404; say so once.
            if text.contains("HTTP 404") || text.contains("HTTP 405") {
                if !OLD_PORTAL.swap(true, Ordering::Relaxed) {
                    log(format!("{what}: the portal does not know about GPUs yet ({text})"));
                }
            } else {
                log(format!("{what}: {text}"));
            }
        }
    }
    if let Err(e) = apply(&dir, now) {
        log(format!("write the GPU and mount files: {e:#}"));
    }
    // The same allocations outside containers (DESIGN §11.3).
    if let Some(plan) = cached_plan(config) {
        if let Err(e) = crate::hostgpu::apply(config, &plan, now) {
            log(format!("host GPUs: {e:#}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use portal_types::access::{GpuMode, Grant, PlanGpu, PlanMount};

    use super::*;
    use crate::fsx::tests::Tmp;

    #[test]
    fn reads_nvidia_smi() {
        let g = parse_smi("0, GPU-aa11, NVIDIA GeForce RTX 2080 Ti, 11264\n1, GPU-bb22, NVIDIA A100, 81920\n\n");
        assert_eq!(g.len(), 2);
        assert_eq!((g[1].index, g[1].uuid.as_str(), g[1].memory_mb), (1, "GPU-bb22", 81920));
        assert_eq!(g[0].model, "NVIDIA GeForce RTX 2080 Ti");
    }

    fn plan() -> AccessPlan {
        AccessPlan {
            users: vec!["alice".into(), "bob".into()],
            locked: vec!["old".into()],
            mode: GpuMode::Mixed,
            gpus: vec![
                PlanGpu {
                    uuid: "GPU-a".into(),
                    index: 0,
                    identity: None,
                },
                PlanGpu {
                    uuid: "GPU-b".into(),
                    index: 3,
                    identity: None,
                },
            ],
            grants: vec![Grant {
                id: 1,
                gpus: vec!["GPU-b".into()],
                from: 100,
                until: 200,
                users: vec!["bob".into()],
            }],
            mounts: vec![
                PlanMount {
                    id: 1,
                    nfs_host: "10.0.0.7".into(),
                    nfs_path: "/mnt/Pool2/DS".into(),
                    identity: None,
                },
                PlanMount {
                    id: 2,
                    nfs_host: "10.0.0.7".into(),
                    nfs_path: "/mnt/Pool/DS".into(),
                    identity: Some("phd".into()),
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn files_name_gpus_by_index_and_mounts_by_local_path() {
        let mounts = parse_mountinfo(
            "36 1 0:50 / /data/.pool2 rw - nfs4 10.0.0.7:/mnt/Pool2/DS rw,addr=10.0.0.7\n\
             37 1 0:51 /DS/Home /home rw - nfs 10.0.0.7:/mnt/Pool rw,addr=10.0.0.7\n",
        );
        let (g, m) = files(&plan(), &mounts, 150);
        assert_eq!(g.users["alice"], ["0"]);
        assert_eq!(g.gpus[1].uuid, "GPU-b");
        assert_eq!(g.gpus[1].index, 3);
        assert_eq!(g.users["bob"], ["0", "3"]);
        assert!(g.users["old"].is_empty());
        assert_eq!(m.mounts[0].local, ["/data/.pool2"]);
        assert_eq!(m.mounts[0].server, "10.0.0.7:/mnt/Pool2/DS");
        // only a directory below the second one is mounted here
        assert_eq!(m.mounts[1].local, ["/home"]);
        assert_eq!(m.users["alice"], [1]);
        assert!(m.users["old"].is_empty());
        assert_eq!(files(&plan(), &mounts, 250).0.users["alice"], ["0", "3"]);
    }

    #[test]
    fn writes_only_what_changed() {
        let tmp = Tmp::new("access");
        let dir = tmp.0.clone();
        state::save_cache(&dir, PLAN_FILE, &serde_json::to_vec(&plan()).unwrap()).unwrap();
        apply(&dir, 150).unwrap();
        let read = || -> GpuFile { serde_json::from_slice(&std::fs::read(dir.join(GPU_FILE)).unwrap()).unwrap() };
        assert_eq!(read().version, 1);
        apply(&dir, 160).unwrap();
        assert_eq!(read().version, 1);
        apply(&dir, 250).unwrap();
        let after = read();
        assert_eq!(after.version, 2);
        assert_eq!(after.users["alice"], ["0", "3"]);
    }
}
