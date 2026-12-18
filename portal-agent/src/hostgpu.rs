//! GPUs on the host itself (DESIGN §11.3, v0.33). Outside containers a portal user may open
//! only the GPUs the plans give them now, as inside one. Each user's slice
//! (`user-<uid>.slice`, where their logins run) gets systemd device rules that allow every
//! device but the NVIDIA ones, and of those only that user's GPUs; the sessions of the host's
//! JupyterHub, which all run in `jupyterhub.service`, get none. Root, local accounts the portal
//! does not list and containers (they have rules of their own) are left alone.
//!
//! The kernel checks the rules when a device is opened. So more GPUs are there at once, and
//! fewer stop new opens at once; five minutes after a GPU was taken away (time to save a
//! checkpoint, the user's terminals are told) the user's processes that still hold it are
//! stopped. Processes that held a GPU before the agent first set rules keep running.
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
/// From a GPU taken away to stopping what still holds it.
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
    /// What each user may open now, by GPU UUID.
    users: BTreeMap<String, BTreeSet<String>>,
    /// GPUs taken away, and when what still holds them is stopped.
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

/// What changed from `old` to `new`: GPUs taken away from each user, which start the grace
/// period; GPUs given back, which end it. Due entries are what to stop now.
fn schedule(old: &State, new_users: &BTreeMap<String, BTreeSet<String>>, now: i64) -> (State, Vec<Pending>) {
    let mut pending: Vec<Pending> = old
        .pending
        .iter()
        .filter(|p| !new_users.get(&p.user).is_some_and(|g| g.contains(&p.uuid)))
        .cloned()
        .collect();
    for (user, had) in &old.users {
        let has = new_users.get(user);
        for uuid in had {
            let taken = !has.is_some_and(|g| g.contains(uuid));
            if taken && !pending.iter().any(|p| &p.user == user && &p.uuid == uuid) {
                pending.push(Pending {
                    user: user.clone(),
                    uuid: uuid.clone(),
                    at: now + GRACE,
                });
            }
        }
    }
    let (due, later): (Vec<Pending>, Vec<Pending>) = pending.into_iter().partition(|p| p.at <= now);
    (
        State {
            users: new_users.clone(),
            pending: later,
        },
        due,
    )
}

/// Processes of `uid` outside containers (its slice, or the host's JupyterHub) that hold one
/// of `minors` open.
fn holders(proc: &Path, uid: u32, minors: &BTreeSet<u32>) -> Vec<i32> {
    let devices: BTreeSet<String> = minors.iter().map(|m| format!("/dev/nvidia{m}")).collect();
    let slice = format!("/user.slice/user-{uid}.slice/");
    let mut out = Vec::new();
    for e in std::fs::read_dir(proc).into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let status = std::fs::read_to_string(e.path().join("status")).unwrap_or_default();
        let real = status
            .lines()
            .find_map(|l| l.strip_prefix("Uid:"))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u32>().ok());
        if real != Some(uid) {
            continue;
        }
        let cgroup = std::fs::read_to_string(e.path().join("cgroup")).unwrap_or_default();
        if !cgroup.contains(&slice) && !cgroup.contains(&format!("/{JUPYTERHUB}")) {
            continue;
        }
        let holds = std::fs::read_dir(e.path().join("fd"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| devices.contains(&t.display().to_string())));
        if holds {
            out.push(pid);
        }
    }
    out.sort();
    out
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

/// One round: the rules for what the plan gives everybody at `now`, and stopping what still
/// holds a GPU taken away when its grace period is over. `reload` makes systemd read the
/// drop-ins again (`systemctl daemon-reload`), which applies them to running sessions too.
fn round(config: &Config, plan: &AccessPlan, now: i64, reload: &dyn Fn() -> Result<()>, kill: bool) -> Result<()> {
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
    // The first round only records: what held a GPU before there were rules keeps running.
    let Some(old) = old else {
        let first = State {
            users,
            pending: Vec::new(),
        };
        return state::save_cache(dir, STATE_FILE, &serde_json::to_vec(&first)?);
    };
    let (next, due) = schedule(&old, &users, now);
    for p_new in next.pending.iter().filter(|x| !old.pending.contains(x)) {
        if let Some(&uid) = uids.get(&p_new.user) {
            let when = indexes(plan, &BTreeSet::from([p_new.uuid.clone()]));
            tell(
                &p.dev,
                uid,
                &format!(
                    "GPU {when} on this server is no longer yours. Programs still using it outside \
                     containers will be stopped in {} minutes: save your work.",
                    GRACE / 60
                ),
            );
        }
    }
    let mut by_user: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for d in &due {
        by_user.entry(&d.user).or_default().insert(d.uuid.clone());
    }
    for (user, uuids) in by_user {
        let Some(&uid) = uids.get(user) else { continue };
        let gone: BTreeSet<u32> = uuids.iter().filter_map(|u| minors.get(u).copied()).collect();
        let pids = holders(&p.proc, uid, &gone);
        if pids.is_empty() {
            continue;
        }
        log(format!(
            "host GPUs: stopping {} process(es) of {user} that still hold GPU {}",
            pids.len(),
            indexes(plan, &uuids)
        ));
        tell(
            &p.dev,
            uid,
            &format!(
                "stopping programs that still use GPU {} outside containers.",
                indexes(plan, &uuids)
            ),
        );
        if kill {
            stop(&p.proc, &pids);
        }
    }
    if next != old {
        state::save_cache(dir, STATE_FILE, &serde_json::to_vec(&next)?)?;
    }
    Ok(())
}

/// Called after the GPU and mount files are written (`access::tick`).
pub fn apply(config: &Config, plan: &AccessPlan, now: i64) -> Result<()> {
    round(config, plan, now, &reload, true)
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

    fn rule(c: &Config, dir: &str) -> String {
        std::fs::read_to_string(c.paths.systemd.join(dir).join(DROP_IN)).unwrap_or_default()
    }

    #[test]
    fn each_user_gets_the_gpus_of_the_plan() {
        let tmp = Tmp::new("hostgpu");
        let c = machine(&tmp);
        let reloads = std::cell::Cell::new(0);
        let reload = || {
            reloads.set(reloads.get() + 1);
            Ok(())
        };
        round(&c, &plan(), 150, &reload, false).unwrap();
        assert_eq!(reloads.get(), 1);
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
        round(&c, &plan(), 160, &reload, false).unwrap();
        assert_eq!(reloads.get(), 1);
        // bob's GPU 1 ends: the rule follows at once, and the grace period starts
        round(&c, &plan(), 250, &reload, false).unwrap();
        assert_eq!(reloads.get(), 2);
        assert!(!rule(&c, "user-5002.slice.d").contains("/dev/nvidia1"));
        let s: State = serde_json::from_slice(&state::load_cache(&c.paths.state, STATE_FILE).unwrap()).unwrap();
        assert_eq!(
            s.pending,
            [Pending {
                user: "bob".into(),
                uuid: "GPU-b".into(),
                at: 250 + GRACE
            }]
        );
        // off: the rules go
        let mut off = c.clone();
        off.host_gpus = false;
        round(&off, &plan(), 260, &reload, false).unwrap();
        assert!(!c.paths.systemd.join("user-5002.slice.d").exists());
        assert!(c.paths.systemd.join(JUPYTERHUB).exists(), "the unit itself stays");
    }

    #[test]
    fn taken_away_waits_given_back_cancels() {
        let users = |b: &[&str]| -> BTreeMap<String, BTreeSet<String>> {
            BTreeMap::from([("bob".to_string(), b.iter().map(|s| s.to_string()).collect())])
        };
        let start = State {
            users: users(&["GPU-a", "GPU-b"]),
            pending: Vec::new(),
        };
        let (s, due) = schedule(&start, &users(&["GPU-a"]), 100);
        assert!(due.is_empty());
        assert_eq!(s.pending[0].at, 100 + GRACE);
        // still waiting a minute on; given back before the end, nothing to stop
        let (s2, due) = schedule(&s, &users(&["GPU-a"]), 160);
        assert!(due.is_empty() && s2.pending.len() == 1);
        let (back, due) = schedule(&s2, &users(&["GPU-a", "GPU-b"]), 200);
        assert!(due.is_empty() && back.pending.is_empty());
        // or not: due when the time is up
        let (done, due) = schedule(&s2, &users(&["GPU-a"]), 100 + GRACE);
        assert_eq!((due.len(), done.pending.len()), (1, 0));
    }

    #[test]
    fn holders_are_the_users_own_outside_containers() {
        let tmp = Tmp::new("hostgpu-proc");
        let proc = tmp.0.join("proc");
        let process = |pid: i32, uid: u32, cgroup: &str, fd: &str| {
            let d = proc.join(pid.to_string());
            std::fs::create_dir_all(d.join("fd")).unwrap();
            std::fs::write(
                d.join("status"),
                format!("Name:\tpython\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
            )
            .unwrap();
            std::fs::write(d.join("cgroup"), format!("0::{cgroup}\n")).unwrap();
            std::os::unix::fs::symlink(fd, d.join("fd/3")).unwrap();
        };
        process(10, 5002, "/user.slice/user-5002.slice/session-3.scope", "/dev/nvidia1");
        process(11, 5002, "/user.slice/user-5002.slice/session-3.scope", "/dev/nvidia0");
        process(12, 5002, "/libpod_parent/libpod-abc", "/dev/nvidia1");
        process(13, 5001, "/user.slice/user-5001.slice/session-4.scope", "/dev/nvidia1");
        process(14, 5002, "/system.slice/jupyterhub.service", "/dev/nvidia1");
        assert_eq!(holders(&proc, 5002, &BTreeSet::from([1])), [10, 14]);
    }
}
