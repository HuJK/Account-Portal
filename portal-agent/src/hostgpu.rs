//! GPUs on the host itself (DESIGN §11.3, v0.33). Outside containers a portal user may open
//! only the GPUs the plans give them now, as inside one. Each user's slice
//! (`user-<uid>.slice`, where their logins run) gets systemd device rules that allow every
//! device but the NVIDIA ones, and of those only that user's GPUs; the sessions of the host's
//! JupyterHub, which all run in `jupyterhub.service`, get none. Root, local accounts the portal
//! does not list and containers (they have rules of their own) are left alone.
//!
//! The kernel checks the rules when a device is opened. So more GPUs are there at once, and
//! fewer stop new opens at once. What was opened before stays open, so every round also looks
//! at what the users' processes use: a GPU the user does not have now (taken away, or used
//! since before there were rules) is stopped five minutes after the agent first sees it (time
//! to save a checkpoint; the user's terminals are told). A CUDA program keeps every GPU it
//! could see open, whichever it computes on; so what a process holds open only says where to
//! look, and what it uses is what `nvidia-smi` lists it on.
//!
//! CUDA numbers the GPUs a process may open from 0, as in a container; `CUDA_VISIBLE_DEVICES`
//! picks among those, by that number or by UUID, and cannot reach the others.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use portal_types::access::AccessPlan;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::state;

const STATE_FILE: &str = "host-gpus.json";
/// The drop-in the agent owns in each unit's `.d` directory.
pub const DROP_IN: &str = "50-portal-gpu.conf";
/// From seeing a GPU used by a user who does not have it to stopping what uses it.
pub const GRACE: i64 = 300;
/// From SIGTERM to SIGKILL.
const TERM_PATIENCE: Duration = Duration::from_secs(10);
/// Portal users have uids of a team's range; nothing below this is touched.
const MIN_UID: u32 = 1000;
const JUPYTERHUB: &str = "jupyterhub.service";

fn log(msg: impl AsRef<str>) {
    eprintln!("portal-agent: {}", msg.as_ref());
}

/// What the agent remembers between rounds.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// GPUs used by users who do not have them, and when what uses them is stopped.
    pending: Vec<Pending>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Pending {
    user: String,
    uuid: String,
    at: i64,
}

/// UUID → device minor (`/dev/nvidia<minor>`), from the driver's own table.
fn minors(proc: &Path) -> BTreeMap<String, u32> {
    let mut out = BTreeMap::new();
    let Ok(dir) = std::fs::read_dir(proc.join("driver/nvidia/gpus")) else {
        return out;
    };
    for e in dir.flatten() {
        let Ok(text) = std::fs::read_to_string(e.path().join("information")) else {
            continue;
        };
        let field = |name: &str| {
            text.lines().find_map(|l| {
                l.strip_prefix(name)
                    .map(|v| v.trim_start_matches(':').trim().to_string())
            })
        };
        if let (Some(uuid), Some(minor)) = (field("GPU UUID"), field("Device Minor").and_then(|m| m.parse().ok())) {
            out.insert(uuid, minor);
        }
    }
    out
}

/// The character and block drivers of `/proc/devices`, by name.
fn drivers(text: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut chars, mut blocks) = (BTreeSet::new(), BTreeSet::new());
    let mut into = &mut chars;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("Character devices") {
            into = &mut chars;
        } else if line.starts_with("Block devices") {
            into = &mut blocks;
        } else if let Some((major, name)) = line.split_once(char::is_whitespace) {
            if major.parse::<u32>().is_ok() {
                into.insert(name.trim().to_string());
            }
        }
    }
    (chars, blocks)
}

/// A drop-in that allows every device but the NVIDIA ones, and of those the GPUs `minors`
/// (with the control and memory devices CUDA needs once there is one).
fn rules(section: &str, chars: &BTreeSet<String>, blocks: &BTreeSet<String>, minors: &BTreeSet<u32>) -> String {
    let mut out = format!(
        "# Written by portal-agent (Account Portal, DESIGN §11.3): the GPUs that may be opened\n\
         # here outside containers, as the plans give them now. Replaced every round.\n[{section}]\n"
    );
    for name in chars.iter().filter(|n| !n.starts_with("nvidia")) {
        // Major 5 is listed as /dev/tty, /dev/console and /dev/ptmx: those go by path.
        if name.starts_with('/') {
            out.push_str(&format!("DeviceAllow={name} rwm\n"));
        } else {
            out.push_str(&format!("DeviceAllow=char-{name} rwm\n"));
        }
    }
    for name in blocks {
        out.push_str(&format!("DeviceAllow=block-{name} rwm\n"));
    }
    if !minors.is_empty() {
        // nvidiactl shares its major with the GPUs: by path, never by driver name.
        out.push_str("DeviceAllow=/dev/nvidiactl rw\n");
        if chars.contains("nvidia-uvm") {
            out.push_str("DeviceAllow=char-nvidia-uvm rw\n");
        }
        for m in minors {
            out.push_str(&format!("DeviceAllow=/dev/nvidia{m} rw\n"));
        }
    }
    out
}

/// username → uid, from the passwd file.
fn uids(etc: &Path) -> BTreeMap<String, u32> {
    std::fs::read_to_string(etc.join("passwd"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some((f.first()?.to_string(), f.get(2)?.parse().ok()?))
        })
        .collect()
}

/// What each user of the plan may open at `now`, by UUID; locked users nothing.
fn allowed(plan: &AccessPlan, now: i64) -> BTreeMap<String, BTreeSet<String>> {
    let at = plan.gpus_at(now);
    let mut out: BTreeMap<String, BTreeSet<String>> = plan
        .users
        .iter()
        .map(|u| (u.clone(), at.get(u).into_iter().flatten().cloned().collect()))
        .collect();
    for u in &plan.locked {
        out.insert(u.clone(), BTreeSet::new());
    }
    out
}

/// The drop-ins the agent should have: unit directory → content.
fn wanted(
    systemd: &Path,
    users: &BTreeMap<String, BTreeSet<String>>,
    uids: &BTreeMap<String, u32>,
    minors: &BTreeMap<String, u32>,
    devices: &str,
) -> BTreeMap<String, String> {
    let (mut chars, blocks) = drivers(devices);
    // Names that are paths (major 5's /dev/tty, /dev/console, /dev/ptmx) only where they exist:
    // /dev/vc/0 often does not, and major 4 comes in as char-tty anyway.
    chars.retain(|n| !n.starts_with('/') || Path::new(n).exists());
    let mut out = BTreeMap::new();
    for (user, gpus) in users {
        let Some(&uid) = uids.get(user) else { continue };
        if uid < MIN_UID {
            continue;
        }
        let mine: BTreeSet<u32> = gpus.iter().filter_map(|u| minors.get(u).copied()).collect();
        out.insert(format!("user-{uid}.slice.d"), rules("Slice", &chars, &blocks, &mine));
    }
    if systemd.join(JUPYTERHUB).exists() {
        out.insert(
            format!("{JUPYTERHUB}.d"),
            rules("Service", &chars, &blocks, &BTreeSet::new()),
        );
    }
    out
}

/// Writes the drop-ins that differ and removes the agent's that are no longer wanted;
/// `true` when anything changed.
fn write_dropins(systemd: &Path, want: &BTreeMap<String, String>) -> Result<bool> {
    let mut changed = false;
    for (dir, text) in want {
        let path = systemd.join(dir).join(DROP_IN);
        if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
            continue;
        }
        std::fs::create_dir_all(systemd.join(dir))
            .with_context(|| format!("create {}", systemd.join(dir).display()))?;
        let tmp = systemd.join(dir).join(format!(".{DROP_IN}.tmp"));
        std::fs::write(&tmp, text).with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("replace {}", path.display()))?;
        changed = true;
    }
    for e in std::fs::read_dir(systemd).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = (name.starts_with("user-") && name.ends_with(".slice.d")) || name == format!("{JUPYTERHUB}.d");
        let path = e.path().join(DROP_IN);
        if ours && !want.contains_key(&name) && path.exists() {
            std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
            let _ = std::fs::remove_dir(e.path());
            changed = true;
        }
    }
    Ok(changed)
}

/// Keeps the grace period of each GPU still used by a user who does not have it, and starts
/// one for each seen for the first time; a GPU no longer used, or given back, ends it. Due
/// entries are what to stop now; they stay until nothing uses the GPU.
fn schedule(old: &State, wrong: &BTreeSet<(String, String)>, now: i64) -> (State, Vec<Pending>) {
    let mut pending: Vec<Pending> = old
        .pending
        .iter()
        .filter(|p| wrong.contains(&(p.user.clone(), p.uuid.clone())))
        .cloned()
        .collect();
    for (user, uuid) in wrong {
        if !pending.iter().any(|p| &p.user == user && &p.uuid == uuid) {
            pending.push(Pending {
                user: user.clone(),
                uuid: uuid.clone(),
                at: now + GRACE,
            });
        }
    }
    let due = pending.iter().filter(|p| p.at <= now).cloned().collect();
    (State { pending }, due)
}

/// A process outside containers (in its user's slice, or the host's JupyterHub) that holds
/// GPUs open.
#[derive(Debug, PartialEq)]
struct Holder {
    pid: i32,
    uid: u32,
    /// Device minors.
    gpus: BTreeSet<u32>,
}

/// The processes of `uids` that hold one of `minors` open outside containers.
fn holders(proc: &Path, uids: &BTreeSet<u32>, minors: &BTreeSet<u32>) -> Vec<Holder> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(proc).into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let status = std::fs::read_to_string(e.path().join("status")).unwrap_or_default();
        let Some(uid) = status
            .lines()
            .find_map(|l| l.strip_prefix("Uid:"))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|u| uids.contains(u))
        else {
            continue;
        };
        let cgroup = std::fs::read_to_string(e.path().join("cgroup")).unwrap_or_default();
        if !cgroup.contains(&format!("/user.slice/user-{uid}.slice/")) && !cgroup.contains(&format!("/{JUPYTERHUB}")) {
            continue;
        }
        let gpus: BTreeSet<u32> = std::fs::read_dir(e.path().join("fd"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|fd| {
                let target = std::fs::read_link(fd.path()).ok()?;
                target.to_str()?.strip_prefix("/dev/nvidia")?.parse::<u32>().ok()
            })
            .filter(|m| minors.contains(m))
            .collect();
        if !gpus.is_empty() {
            out.push(Holder { pid, uid, gpus });
        }
    }
    out.sort_by_key(|h| h.pid);
    out
}

/// The GPUs (UUIDs) each process has a CUDA context on.
type Contexts = BTreeMap<i32, BTreeSet<String>>;

/// `nvidia-smi --query-compute-apps=pid,gpu_uuid --format=csv,noheader` lines.
fn parse_contexts(text: &str) -> Contexts {
    let mut out = Contexts::new();
    for line in text.lines() {
        if let Some((pid, uuid)) = line.split_once(',') {
            if let Ok(pid) = pid.trim().parse() {
                out.entry(pid).or_default().insert(uuid.trim().to_string());
            }
        }
    }
    out
}

/// What `nvidia-smi` lists; `None` when it failed.
fn contexts() -> Option<Contexts> {
    match crate::access::smi(&["--query-compute-apps=pid,gpu_uuid", "--format=csv,noheader"]) {
        crate::access::Smi::Out(text) => Some(parse_contexts(&text)),
        _ => None,
    }
}

/// Tells the user's terminals.
fn tell(dev: &Path, uid: u32, text: &str) {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    for e in std::fs::read_dir(dev.join("pts")).into_iter().flatten().flatten() {
        if e.metadata().map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(e.path())
        {
            let _ = f.write_all(format!("\r\n\x07Account Portal: {text}\r\n").as_bytes());
        }
    }
}

/// SIGTERM, then SIGKILL for whatever is still there after a while.
fn stop(proc: &Path, pids: &[i32]) {
    for &p in pids {
        // SAFETY: kill(2) with a pid and a signal.
        unsafe { libc::kill(p, libc::SIGTERM) };
    }
    let started = Instant::now();
    while started.elapsed() < TERM_PATIENCE && pids.iter().any(|p| proc.join(p.to_string()).exists()) {
        std::thread::sleep(Duration::from_millis(250));
    }
    for &p in pids {
        if proc.join(p.to_string()).exists() {
            // SAFETY: as above.
            unsafe { libc::kill(p, libc::SIGKILL) };
        }
    }
}

fn indexes(plan: &AccessPlan, uuids: &BTreeSet<String>) -> String {
    let mut i: Vec<u32> = plan
        .gpus
        .iter()
        .filter(|g| uuids.contains(&g.uuid))
        .map(|g| g.index)
        .collect();
    i.sort();
    i.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

fn reload() -> Result<()> {
    let status = Command::new("systemctl")
        .arg("daemon-reload")
        .stdin(Stdio::null())
        .status()
        .context("run systemctl daemon-reload")?;
    anyhow::ensure!(status.success(), "systemctl daemon-reload: {status}");
    Ok(())
}

/// GPU used by a user who does not have it → the processes that use it.
type Misuse = BTreeMap<(String, String), Vec<i32>>;

/// What the users' processes use outside containers that `users` (what the plan gives each
/// now) does not have: taken away, or used since before there were rules. Only the plan's
/// GPUs, and only the users the rules are for. `None` when `nvidia-smi` failed.
fn misuse(
    proc: &Path,
    plan: &AccessPlan,
    users: &BTreeMap<String, BTreeSet<String>>,
    uids: &BTreeMap<String, u32>,
    minors: &BTreeMap<String, u32>,
    contexts: &dyn Fn() -> Option<Contexts>,
) -> Option<Misuse> {
    let uuid_of: BTreeMap<u32, &str> = plan
        .gpus
        .iter()
        .filter_map(|g| Some((*minors.get(&g.uuid)?, g.uuid.as_str())))
        .collect();
    let user_of: BTreeMap<u32, &str> = users
        .keys()
        .filter_map(|u| Some((*uids.get(u).filter(|&&id| id >= MIN_UID)?, u.as_str())))
        .collect();
    let lacks = |uid: u32, uuid: &str| !users[user_of[&uid]].contains(uuid);
    let suspects: Vec<Holder> = holders(
        proc,
        &user_of.keys().copied().collect(),
        &uuid_of.keys().copied().collect(),
    )
    .into_iter()
    .filter(|h| h.gpus.iter().any(|m| lacks(h.uid, uuid_of[m])))
    .collect();
    let mut out = Misuse::new();
    if suspects.is_empty() {
        return Some(out);
    }
    let using = contexts()?;
    for h in &suspects {
        for uuid in using.get(&h.pid).into_iter().flatten() {
            if uuid_of.values().any(|u| u == uuid) && lacks(h.uid, uuid) {
                out.entry((user_of[&h.uid].to_string(), uuid.clone()))
                    .or_default()
                    .push(h.pid);
            }
        }
    }
    Some(out)
}

/// One round: the rules for what the plan gives everybody at `now`, and stopping what uses a
/// GPU its user does not have when its grace period is over. `reload` makes systemd read the
/// drop-ins again (`systemctl daemon-reload`), which applies them to running sessions too;
/// `contexts` asks `nvidia-smi`, only when a process holds open a GPU its user does not have.
fn round(
    config: &Config,
    plan: &AccessPlan,
    now: i64,
    reload: &dyn Fn() -> Result<()>,
    contexts: &dyn Fn() -> Option<Contexts>,
    kill: bool,
) -> Result<()> {
    let p = &config.paths;
    let dir = &p.state;
    let old: Option<State> = state::load_cache(dir, STATE_FILE).and_then(|b| serde_json::from_slice(&b).ok());
    if !config.host_gpus {
        if write_dropins(&p.systemd, &BTreeMap::new())? {
            reload()?;
            log("host GPUs: rules removed (host_gpus = false)");
        }
        if old.is_some() {
            let _ = std::fs::remove_file(dir.join(STATE_FILE));
        }
        return Ok(());
    }
    let minors = minors(&p.proc);
    // Without GPUs in the plan, or the driver's table, there is nothing to go by.
    if plan.gpus.is_empty() || minors.is_empty() {
        return Ok(());
    }
    let users = allowed(plan, now);
    let uids = uids(&p.etc);
    let devices = std::fs::read_to_string(p.proc.join("devices")).unwrap_or_default();
    if write_dropins(&p.systemd, &wanted(&p.systemd, &users, &uids, &minors, &devices))? {
        reload()?;
        log("host GPUs: rules updated");
    }

    let Some(wrong) = misuse(&p.proc, plan, &users, &uids, &minors, contexts) else {
        // Without nvidia-smi's answer nothing is known this round: start nothing, stop nothing.
        return Ok(());
    };
    let old = old.unwrap_or_default();
    let (next, due) = schedule(&old, &wrong.keys().cloned().collect(), now);

    let by_user = |list: &mut dyn Iterator<Item = &Pending>| {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for x in list {
            out.entry(x.user.clone()).or_default().insert(x.uuid.clone());
        }
        out
    };
    for (user, uuids) in by_user(&mut next.pending.iter().filter(|x| !old.pending.contains(x))) {
        let gpus = indexes(plan, &uuids);
        log(format!(
            "host GPUs: {user} uses GPU {gpus} without having it; stopping in {} minutes",
            GRACE / 60
        ));
        tell(
            &p.dev,
            uids[&user],
            &format!(
                "GPU {gpus} on this server is not yours now (no plan gives it to you). Programs \
                 using it outside containers will be stopped in {} minutes: save your work.",
                GRACE / 60
            ),
        );
    }
    for (user, uuids) in by_user(&mut due.iter()) {
        let pids: BTreeSet<i32> = wrong
            .iter()
            .filter(|((u, g), _)| *u == user && uuids.contains(g))
            .flat_map(|(_, pids)| pids.iter().copied())
            .collect();
        let gpus = indexes(plan, &uuids);
        log(format!(
            "host GPUs: stopping {} process(es) of {user} that still use GPU {gpus}",
            pids.len()
        ));
        tell(
            &p.dev,
            uids[&user],
            &format!("stopping programs that still use GPU {gpus} outside containers."),
        );
        if kill {
            stop(&p.proc, &pids.into_iter().collect::<Vec<_>>());
        }
    }
    if next != old {
        state::save_cache(dir, STATE_FILE, &serde_json::to_vec(&next)?)?;
    }
    Ok(())
}

/// `portal-agent host-gpus`: what the users' processes use outside containers that the plans
/// do not give them now, as the next round sees it. Changes nothing.
pub fn show(config: &Config) -> Result<()> {
    let plan = crate::access::cached_plan(config).context("no access plan here yet: run `portal-agent sync` first")?;
    let p = &config.paths;
    if !config.host_gpus {
        println!("host_gpus = false: GPUs outside containers are not limited here");
    }
    let minors = minors(&p.proc);
    if plan.gpus.is_empty() || minors.is_empty() {
        println!("no GPUs here");
        return Ok(());
    }
    let now = crate::access::now();
    let users = allowed(&plan, now);
    let found = misuse(&p.proc, &plan, &users, &uids(&p.etc), &minors, &contexts).context("nvidia-smi failed")?;
    let pending = state::load_cache(&p.state, STATE_FILE)
        .and_then(|b| serde_json::from_slice::<State>(&b).ok())
        .unwrap_or_default()
        .pending;
    if found.is_empty() {
        println!("nobody uses a GPU here that the plans do not give them");
    }
    let index = |uuid: &str| plan.gpus.iter().find(|g| g.uuid == uuid).map(|g| g.index);
    let mut found: Vec<_> = found.into_iter().collect();
    found.sort_by_key(|((user, uuid), _)| (user.clone(), index(uuid)));
    for ((user, uuid), pids) in found {
        let when = match pending.iter().find(|x| x.user == user && x.uuid == uuid) {
            Some(x) if x.at > now => format!("stopped in {} s", x.at - now),
            Some(_) => "being stopped".into(),
            None => format!("stopped {} minutes after the agent sees it", GRACE / 60),
        };
        let pids: Vec<String> = pids.iter().map(i32::to_string).collect();
        println!(
            "{user}: GPU {} (process {}): {when}",
            indexes(&plan, &BTreeSet::from([uuid])),
            pids.join(", ")
        );
    }
    Ok(())
}

/// Called after the GPU and mount files are written (`access::tick`).
pub fn apply(config: &Config, plan: &AccessPlan, now: i64) -> Result<()> {
    round(config, plan, now, &reload, &contexts, true)
}

#[cfg(test)]
mod tests {
    use portal_types::access::{GpuMode, Grant, PlanGpu};

    use super::*;
    use crate::fsx::tests::Tmp;

    const DEVICES: &str = "Character devices:\n  1 mem\n  4 /dev/vc/0\n  4 tty\n  5 /dev/tty\n  5 /dev/ptmx\n\
                           136 pts\n195 nvidia\n195 nvidiactl\n235 nvidia-uvm\n239 nvidia-caps\n\n\
                           Block devices:\n  7 loop\n259 blkext\n";

    #[test]
    fn rules_allow_all_but_other_gpus() {
        let (chars, blocks) = drivers(DEVICES);
        let none = rules("Slice", &chars, &blocks, &BTreeSet::new());
        assert!(none.contains("DeviceAllow=char-pts rwm\n") && none.contains("DeviceAllow=/dev/tty rwm\n"));
        assert!(none.contains("DeviceAllow=block-loop rwm\n") && none.contains("DeviceAllow=char-tty rwm\n"));
        assert!(!none.contains("nvidia"), "{none}");
        let one = rules("Slice", &chars, &blocks, &BTreeSet::from([1]));
        for line in [
            "DeviceAllow=/dev/nvidiactl rw\n",
            "DeviceAllow=char-nvidia-uvm rw\n",
            "DeviceAllow=/dev/nvidia1 rw\n",
        ] {
            assert!(one.contains(line), "{line}");
        }
        // never by the driver that every GPU shares
        assert!(!one.contains("char-nvidia ") && !one.contains("char-nvidiactl") && !one.contains("/dev/nvidia0"));
    }

    fn plan() -> AccessPlan {
        AccessPlan {
            users: vec!["alice".into(), "bob".into(), "carol".into()],
            locked: vec!["old".into()],
            mode: GpuMode::Reserved,
            gpus: vec![
                PlanGpu {
                    uuid: "GPU-a".into(),
                    index: 0,
                    identity: None,
                },
                PlanGpu {
                    uuid: "GPU-b".into(),
                    index: 1,
                    identity: None,
                },
            ],
            grants: vec![
                Grant {
                    id: 1,
                    gpus: vec!["GPU-b".into()],
                    from: 100,
                    until: 200,
                    users: vec!["bob".into()],
                },
                Grant {
                    id: 2,
                    gpus: vec!["GPU-a".into()],
                    from: 0,
                    until: 1000,
                    users: vec!["alice".into(), "bob".into()],
                },
            ],
            ..Default::default()
        }
    }

    /// A machine in a directory: passwd, the driver's table, /proc/devices, a systemd dir.
    fn machine(tmp: &Tmp) -> Config {
        let root = &tmp.0;
        for d in [
            "etc",
            "proc/driver/nvidia/gpus/0000:2f:00.0",
            "proc/driver/nvidia/gpus/0000:30:00.0",
            "systemd",
            "dev/pts",
            "state",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("etc/passwd"),
            "root:x:0:0::/root:/bin/bash\nalice:x:5001:5001::/home/alice:/bin/bash\nbob:x:5002:5002::/home/bob:/bin/bash\n\
             carol:x:5003:5003::/home/carol:/bin/bash\nold:x:5004:5004::/home/old:/bin/bash\n",
        )
        .unwrap();
        std::fs::write(
            root.join("proc/driver/nvidia/gpus/0000:2f:00.0/information"),
            "Model: \t X\nGPU UUID: \t GPU-a\nDevice Minor: \t 0\n",
        )
        .unwrap();
        std::fs::write(
            root.join("proc/driver/nvidia/gpus/0000:30:00.0/information"),
            "Model: \t X\nGPU UUID: \t GPU-b\nDevice Minor: \t 1\n",
        )
        .unwrap();
        std::fs::write(root.join("proc/devices"), DEVICES).unwrap();
        std::fs::write(root.join("systemd").join(JUPYTERHUB), "[Service]\n").unwrap();
        let mut c: Config =
            toml::from_str("server = \"https://portal.example.edu\"\ntoken_file = \"/dev/null\"\n").unwrap();
        c.paths.etc = root.join("etc");
        c.paths.proc = root.join("proc");
        c.paths.systemd = root.join("systemd");
        c.paths.dev = root.join("dev");
        c.paths.state = root.join("state");
        c
    }

    /// A process in `proc` with files open.
    fn process(proc: &Path, pid: i32, uid: u32, cgroup: &str, fds: &[&str]) {
        let d = proc.join(pid.to_string());
        std::fs::create_dir_all(d.join("fd")).unwrap();
        std::fs::write(
            d.join("status"),
            format!("Name:\tpython\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        std::fs::write(d.join("cgroup"), format!("0::{cgroup}\n")).unwrap();
        for (i, fd) in fds.iter().enumerate() {
            std::os::unix::fs::symlink(fd, d.join(format!("fd/{}", i + 3))).unwrap();
        }
    }

    /// nvidia-smi's answer, and how often it was asked.
    struct Smi(std::cell::Cell<u32>, Option<&'static str>);

    impl Smi {
        fn ask(&self) -> Option<Contexts> {
            self.0.set(self.0.get() + 1);
            self.1.map(parse_contexts)
        }
    }

    fn pending(c: &Config) -> Vec<Pending> {
        state::load_cache(&c.paths.state, STATE_FILE)
            .map(|b| serde_json::from_slice::<State>(&b).unwrap().pending)
            .unwrap_or_default()
    }

    fn rule(c: &Config, dir: &str) -> String {
        std::fs::read_to_string(c.paths.systemd.join(dir).join(DROP_IN)).unwrap_or_default()
    }

    const BOB: &str = "/user.slice/user-5002.slice/session-3.scope";

    #[test]
    fn each_user_gets_the_gpus_of_the_plan() {
        let tmp = Tmp::new("hostgpu");
        let c = machine(&tmp);
        let reloads = std::cell::Cell::new(0);
        let reload = || {
            reloads.set(reloads.get() + 1);
            Ok(())
        };
        // bob computes on GPU 1 while the plan gives it
        process(&c.paths.proc, 40, 5002, BOB, &["/dev/nvidia0", "/dev/nvidia1"]);
        let smi = Smi(Default::default(), Some("40, GPU-b\n"));
        let round = |c: &Config, now| round(c, &plan(), now, &reload, &|| smi.ask(), false).unwrap();
        round(&c, 150);
        assert_eq!(reloads.get(), 1);
        assert!(pending(&c).is_empty());
        assert_eq!(
            smi.0.get(),
            0,
            "bob holds nothing outside the plan: nvidia-smi is not asked"
        );
        assert!(
            rule(&c, "user-5001.slice.d").contains("/dev/nvidia0 rw")
                && !rule(&c, "user-5001.slice.d").contains("/dev/nvidia1")
        );
        assert!(
            rule(&c, "user-5002.slice.d").contains("/dev/nvidia0 rw")
                && rule(&c, "user-5002.slice.d").contains("/dev/nvidia1 rw")
        );
        for dir in ["user-5003.slice.d", "user-5004.slice.d", "jupyterhub.service.d"] {
            assert!(!rule(&c, dir).contains("nvidia"), "{dir}");
            assert!(rule(&c, dir).contains("char-pts"), "{dir}");
        }
        assert!(rule(&c, "jupyterhub.service.d").contains("[Service]"));
        assert!(!c.paths.systemd.join("user-0.slice.d").exists(), "root is left alone");
        // nothing changed, nothing written
        round(&c, 160);
        assert_eq!(reloads.get(), 1);
        // bob's GPU 1 ends: the rule follows at once, and the grace period starts
        round(&c, 250);
        assert_eq!(reloads.get(), 2);
        assert!(!rule(&c, "user-5002.slice.d").contains("/dev/nvidia1"));
        let waiting = [Pending {
            user: "bob".into(),
            uuid: "GPU-b".into(),
            at: 250 + GRACE,
        }];
        assert_eq!(pending(&c), waiting);
        // due, and kept until nothing uses it
        round(&c, 250 + GRACE);
        assert_eq!(pending(&c), waiting);
        std::fs::remove_dir_all(c.paths.proc.join("40")).unwrap();
        round(&c, 260 + GRACE);
        assert!(pending(&c).is_empty());
        // off: the rules go
        let mut off = c.clone();
        off.host_gpus = false;
        round(&off, 260);
        assert!(!c.paths.systemd.join("user-5002.slice.d").exists());
        assert!(c.paths.systemd.join(JUPYTERHUB).exists(), "the unit itself stays");
    }

    #[test]
    fn used_since_before_the_rules_is_stopped_too() {
        let tmp = Tmp::new("hostgpu-before");
        let c = machine(&tmp);
        let all = ["/dev/nvidia0", "/dev/nvidia1"];
        // Both started before there were rules, so both hold every GPU open. carol has no GPU
        // and computes on GPU 0; alice has GPU 0 and computes on it, which is hers.
        process(
            &c.paths.proc,
            50,
            5003,
            "/user.slice/user-5003.slice/session-9.scope",
            &all,
        );
        process(
            &c.paths.proc,
            51,
            5001,
            "/user.slice/user-5001.slice/session-2.scope",
            &all,
        );
        // and a local account the portal does not list, which is left alone
        std::fs::write(
            c.paths.etc.join("passwd"),
            std::fs::read_to_string(c.paths.etc.join("passwd")).unwrap() + "dave:x:5005:5005::/home/dave:/bin/bash\n",
        )
        .unwrap();
        process(
            &c.paths.proc,
            52,
            5005,
            "/user.slice/user-5005.slice/session-1.scope",
            &all,
        );
        // nvidia-smi failing: nothing is known, nothing starts
        let failing = Smi(Default::default(), None);
        round(&c, &plan(), 150, &|| Ok(()), &|| failing.ask(), false).unwrap();
        assert_eq!(failing.0.get(), 1);
        assert!(pending(&c).is_empty());
        let smi = Smi(Default::default(), Some("50, GPU-a\n51, GPU-a\n52, GPU-b\n"));
        round(&c, &plan(), 160, &|| Ok(()), &|| smi.ask(), false).unwrap();
        assert_eq!(
            pending(&c),
            [Pending {
                user: "carol".into(),
                uuid: "GPU-a".into(),
                at: 160 + GRACE
            }]
        );
    }

    #[test]
    fn used_waits_given_back_cancels() {
        let wrong = |w: &[(&str, &str)]| -> BTreeSet<(String, String)> {
            w.iter().map(|(u, g)| (u.to_string(), g.to_string())).collect()
        };
        let (s, due) = schedule(&State::default(), &wrong(&[("bob", "GPU-b")]), 100);
        assert!(due.is_empty());
        assert_eq!(s.pending[0].at, 100 + GRACE);
        // still used a minute on, the same deadline; given back (or let go), nothing to stop
        let (s2, due) = schedule(&s, &wrong(&[("bob", "GPU-b"), ("bob", "GPU-a")]), 160);
        assert!(due.is_empty());
        assert_eq!(
            s2.pending.iter().map(|p| p.at).collect::<Vec<_>>(),
            [100 + GRACE, 160 + GRACE]
        );
        let (back, due) = schedule(&s2, &wrong(&[]), 200);
        assert!(due.is_empty() && back.pending.is_empty());
        // or not: due when the time is up, and still there while used
        let (done, due) = schedule(&s2, &wrong(&[("bob", "GPU-b"), ("bob", "GPU-a")]), 100 + GRACE);
        assert_eq!((due.len(), done.pending.len()), (1, 2));
    }

    #[test]
    fn contexts_from_nvidia_smi() {
        let c = parse_contexts("1234, GPU-a\n1234, GPU-b\n77, GPU-b\n[N/A], GPU-c\n\n");
        assert_eq!(c[&1234], BTreeSet::from(["GPU-a".into(), "GPU-b".into()]));
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn holders_are_the_users_own_outside_containers() {
        let tmp = Tmp::new("hostgpu-proc");
        let proc = tmp.0.join("proc");
        let process = |pid, uid, cgroup, fd| process(&proc, pid, uid, cgroup, &[fd]);
        process(10, 5002, BOB, "/dev/nvidia1");
        process(11, 5002, BOB, "/dev/nvidia0");
        process(12, 5002, "/libpod_parent/libpod-abc", "/dev/nvidia1");
        process(13, 5001, "/user.slice/user-5001.slice/session-4.scope", "/dev/nvidia1");
        process(14, 5002, "/system.slice/jupyterhub.service", "/dev/nvidia1");
        process(15, 5002, BOB, "/dev/nvidiactl");
        process(16, 5003, BOB, "/dev/nvidia1");
        process(17, 5002, BOB, "/dev/nvidia2");
        let held = |pid, uid, gpu| Holder {
            pid,
            uid,
            gpus: BTreeSet::from([gpu]),
        };
        assert_eq!(
            holders(&proc, &BTreeSet::from([5002]), &BTreeSet::from([0, 1])),
            [held(10, 5002, 1), held(11, 5002, 0), held(14, 5002, 1)]
        );
    }
}
