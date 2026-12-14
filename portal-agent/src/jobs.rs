//! Work on the NAS for the portal (DESIGN §10.8): move an old directory into a volume, and
//! bring group and modes of everything in a volume in line with its settings. One machine
//! that has the NAS mounted and keeps root there runs `portal-agent jobs`; it asks the
//! portal for work, does it through its own mount and reports how far it is. It does
//! several jobs at a time, and a repair walks its directories with several threads: the
//! time goes into waiting for the NAS.
//!
//! Like the rest of the agent this is root working where users can write, so every step is
//! relative to a held directory and nothing follows a symbolic link (see `fsx`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use portal_types::jobs::{rule_mode, ImportMode, JobAck, JobClaim, JobKind, JobOrder, JobReport, MAX_PROBLEMS};
use portal_types::nodes::{NodeVolume, NodesSnapshot, StorageNodes};
use portal_types::storage::{OtherMode, Rw, VolumeState};

use crate::client::{Client, Posted, Pulled};
use crate::config::Config;
use crate::fsx::{Dir, Kind};
use crate::storage::{components, parse_mountinfo, Mount};

/// How often the portal is asked for work when there is none.
const POLL: Duration = Duration::from_secs(5);
/// How long a thread of a repair waits for the others to find it a directory.
const TICK: Duration = Duration::from_millis(100);
/// After a request that failed altogether.
const BACKOFF: Duration = Duration::from_secs(30);
/// How often a running job says how far it is; also how soon it hears it should stop.
const REPORT_EVERY: Duration = Duration::from_secs(3);

fn log(msg: impl AsRef<str>) {
    eprintln!("portal-agent: {}", msg.as_ref());
}

/// What a job has done so far, and the way to tell the portal.
pub struct Progress<'a> {
    pub report: JobReport,
    /// Problems beyond the ones kept.
    more: u64,
    last: Instant,
    /// Sends the report; `false` means stop.
    tell: Box<dyn FnMut(&JobReport) -> bool + 'a>,
    stopped: bool,
}

impl<'a> Progress<'a> {
    pub fn new(tell: impl FnMut(&JobReport) -> bool + 'a) -> Self {
        Self {
            report: JobReport::default(),
            more: 0,
            last: Instant::now(),
            tell: Box::new(tell),
            stopped: false,
        }
    }

    fn problem(&mut self, msg: String) {
        if self.report.problems.len() < MAX_PROBLEMS {
            self.report.problems.push(msg);
        } else {
            self.more += 1;
        }
    }

    /// Reports when it is time to; `false` once the portal said stop.
    fn go_on(&mut self) -> bool {
        if !self.stopped && self.last.elapsed() >= REPORT_EVERY {
            self.last = Instant::now();
            self.stopped = !(self.tell)(&self.report);
        }
        !self.stopped
    }
}

#[derive(Clone, Copy)]
struct Rule {
    gid: u32,
    group_mode: Rw,
    other_mode: OtherMode,
}

impl Rule {
    fn of(v: &NodeVolume) -> Self {
        Self {
            gid: v.gid,
            group_mode: v.group_mode,
            other_mode: v.other_mode,
        }
    }
}

fn os(s: &str) -> &OsStr {
    OsStr::new(s)
}

fn host(storage: &StorageNodes) -> Result<IpAddr> {
    storage
        .nfs_host
        .parse()
        .map_err(|_| anyhow!("storage {}: {} is not an address", storage.name, storage.nfs_host))
}

fn spell(parts: &[String]) -> String {
    format!("/{}", parts.join("/"))
}

/// Goes down from `dir`, one real directory at a time.
pub(crate) fn descend(mut dir: Dir, parts: &[String]) -> io::Result<Dir> {
    for part in parts {
        dir = dir.child(os(part))?;
    }
    Ok(dir)
}

pub(crate) fn open_mount(mount: &Mount, require_nfs: bool) -> Result<Dir> {
    let dir = Dir::open(&mount.point).with_context(|| format!("open {}", mount.point.display()))?;
    if require_nfs && !dir.is_nfs()? {
        bail!("{} is not an NFS mount any more", mount.point.display());
    }
    Ok(dir)
}

/// Sets group and modes of everything below the volume to what the volume says, the way
/// the kernel module does for new files (§10.7): the group is the volume's, group and other
/// bits follow its settings, directories carry setgid, owners stay. A volume further down
/// has its own settings for what is in it; an archived one is left alone. Safe to run
/// again: what is right already is only looked at.
pub fn repair(
    storage: &StorageNodes,
    mounts: &[Mount],
    volume: &str,
    require_nfs: bool,
    threads: usize,
    p: &mut Progress<'_>,
) -> Result<()> {
    let host = host(storage)?;
    let rules: BTreeMap<Vec<String>, &NodeVolume> = storage.volumes.iter().map(|v| (components(&v.path), v)).collect();
    let rel = components(volume);
    let Some(top) = rules.get(&rel).filter(|v| v.state == VolumeState::Active) else {
        bail!("{volume} is not a live volume of storage {}", storage.name);
    };
    let full: Vec<String> = components(&storage.nfs_path)
        .into_iter()
        .chain(rel.iter().cloned())
        .collect();
    let Some((mount, rest)) = crate::storage::locate(mounts, host, &full) else {
        bail!("{}:{} is not mounted on this machine", storage.nfs_host, spell(&full));
    };
    let dir = descend(open_mount(mount, require_nfs)?, rest)
        .with_context(|| format!("open the volume's directory {}", spell(&full)))?;

    if !p.go_on() {
        bail!("stopped on request");
    }
    let walk = Walk {
        rules: &rules,
        queue: Mutex::new(vec![Task {
            at: At::Here(dir),
            rel,
            rule: Rule::of(top),
        }]),
        wake: Condvar::new(),
        pending: AtomicUsize::new(1),
        stop: AtomicBool::new(false),
        scanned: AtomicU64::new(0),
        changed: AtomicU64::new(0),
        problems: Mutex::new((Vec::new(), 0)),
        boss: std::thread::current(),
    };
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| walk.work());
        }
        // This thread tells the portal how far the others are, and hears when to stop.
        loop {
            p.report.scanned = walk.scanned.load(Ordering::Relaxed);
            p.report.changed = walk.changed.load(Ordering::Relaxed);
            if !p.go_on() {
                walk.stop.store(true, Ordering::SeqCst);
                walk.wake.notify_all();
                break;
            }
            if walk.pending.load(Ordering::SeqCst) == 0 {
                break;
            }
            std::thread::park_timeout(TICK);
        }
    });
    p.report.scanned = walk.scanned.load(Ordering::Relaxed);
    p.report.changed = walk.changed.load(Ordering::Relaxed);
    let stopped = walk.stop.load(Ordering::SeqCst);
    let (mut kept, more) = walk.problems.into_inner().unwrap_or_else(|e| e.into_inner());
    // The threads find them in no particular order.
    kept.sort();
    for msg in kept {
        p.problem(msg);
    }
    p.more += more;
    if stopped {
        bail!("stopped on request");
    }
    Ok(())
}

/// Where a directory still to be walked is.
enum At {
    /// The volume's own directory, already open.
    Here(Dir),
    /// By name in its parent. Kept by name, not open: a directory with very many
    /// directories in it would otherwise hold as many descriptors.
    Below(Arc<Dir>, OsString),
}

struct Task {
    at: At,
    /// Relative to the storage root.
    rel: Vec<String>,
    /// What goes for everything in it.
    rule: Rule,
}

/// One repair, shared by its threads. The directories still to do are a stack, so the walk
/// goes deep first and few directories stay open at a time.
struct Walk<'a> {
    rules: &'a BTreeMap<Vec<String>, &'a NodeVolume>,
    queue: Mutex<Vec<Task>>,
    wake: Condvar,
    /// Directories waiting or being walked; none left means done.
    pending: AtomicUsize,
    stop: AtomicBool,
    scanned: AtomicU64,
    changed: AtomicU64,
    /// The ones kept, and how many more there were.
    problems: Mutex<(Vec<String>, u64)>,
    /// The thread that reports, to be woken when the walk is over.
    boss: std::thread::Thread,
}

impl Walk<'_> {
    fn problem(&self, msg: String) {
        let mut p = self.problems.lock().unwrap_or_else(|e| e.into_inner());
        if p.0.len() < MAX_PROBLEMS {
            p.0.push(msg);
        } else {
            p.1 += 1;
        }
    }

    fn push(&self, task: Task) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push(task);
        self.wake.notify_one();
    }

    /// One thread: takes directories until there are none left or the job is to stop.
    fn work(&self) {
        loop {
            let task = {
                let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if self.stop.load(Ordering::SeqCst) || self.pending.load(Ordering::SeqCst) == 0 {
                        return;
                    }
                    if let Some(task) = queue.pop() {
                        break task;
                    }
                    queue = self.wake.wait_timeout(queue, TICK).unwrap_or_else(|e| e.into_inner()).0;
                }
            };
            self.directory(task);
            if self.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
                self.wake.notify_all();
                self.boss.unpark();
            }
        }
    }

    /// Everything in one directory; the directories in it go onto the stack.
    fn directory(&self, task: Task) {
        let opened = match task.at {
            At::Here(dir) => Ok(dir),
            At::Below(parent, name) => parent.entry(&name).and_then(|e| e.into_dir()),
        };
        let (dir, names) = match opened.and_then(|d| d.names().map(|names| (Arc::new(d), names))) {
            Ok(listed) => listed,
            // Somebody removed it in the meantime.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => return self.problem(format!("{}: {e}", task.rel.join("/"))),
        };
        let rule = task.rule;
        for name in names {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let mut rel = task.rel.clone();
            rel.push(name.to_string_lossy().into_owned());
            let entry = match dir.entry(&name) {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    self.problem(format!("{}: {e}", rel.join("/")));
                    continue;
                }
            };
            self.scanned.fetch_add(1, Ordering::Relaxed);
            // A volume of its own: its directory is the portal's to set, what is in it follows it.
            let node = self.rules.get(&rel).filter(|_| entry.kind == Kind::Dir);
            let below = match node {
                Some(v) if v.state != VolumeState::Active => continue,
                Some(v) => Rule::of(v),
                None => {
                    let regrouped = entry.meta.gid != rule.gid;
                    let fixed = || -> io::Result<bool> {
                        if regrouped {
                            entry.chgrp(rule.gid)?;
                        }
                        if !matches!(entry.kind, Kind::Dir | Kind::File) {
                            return Ok(regrouped);
                        }
                        let want = rule_mode(
                            entry.meta.mode,
                            rule.group_mode,
                            rule.other_mode,
                            entry.kind == Kind::Dir,
                        );
                        // A change of group can take setuid and setgid away: set the mode after it.
                        if want != entry.meta.mode || regrouped {
                            entry.chmod(want)?;
                        }
                        Ok(regrouped || want != entry.meta.mode)
                    };
                    match fixed() {
                        Ok(true) => {
                            self.changed.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(false) => {}
                        Err(e) => self.problem(format!("{}: {e}", rel.join("/"))),
                    }
                    rule
                }
            };
            if entry.kind == Kind::Dir {
                self.push(Task {
                    at: At::Below(dir.clone(), name),
                    rel,
                    rule: below,
                });
            }
        }
    }
}

/// The storage's root directory, opened through this machine's mount.
fn storage_root(storage: &StorageNodes, mounts: &[Mount], require_nfs: bool) -> Result<Dir> {
    let host = host(storage)?;
    let full = components(&storage.nfs_path);
    let Some((mount, rest)) = crate::storage::locate(mounts, host, &full) else {
        bail!("{}:{} is not mounted on this machine", storage.nfs_host, spell(&full));
    };
    descend(open_mount(mount, require_nfs)?, rest).with_context(|| format!("open the storage root {}", spell(&full)))
}

/// The directory that holds `rel` (relative to the storage root), and the last name.
fn parent_of(storage: &StorageNodes, mounts: &[Mount], require_nfs: bool, rel: &str) -> Result<(Dir, OsString)> {
    let parts = components(rel);
    let Some((name, above)) = parts.split_last() else {
        bail!("an empty path");
    };
    let root = storage_root(storage, mounts, require_nfs)?;
    let dir = descend(root, above).with_context(|| format!("open the directory above {rel}"))?;
    Ok((dir, OsString::from(name)))
}

fn exists(dir: &Dir, name: &OsStr) -> Result<bool> {
    dir.has(name).context("look")
}

/// Moves a volume's directory from `from` to `to`, both relative to the storage root: one
/// rename, nothing is copied. Run again after it was done (the machine stopped before it
/// could tell the portal), it finds the work done.
fn move_volume(
    storage: &StorageNodes,
    mounts: &[Mount],
    require_nfs: bool,
    from: &str,
    to: &str,
    missing_is_fine: bool,
) -> Result<()> {
    let (src, a) = parent_of(storage, mounts, require_nfs, from)?;
    let (dst, b) = parent_of(storage, mounts, require_nfs, to)?;
    match (exists(&src, &a)?, exists(&dst, &b)?) {
        (true, false) => {
            if src.entry(&a)?.kind != Kind::Dir {
                bail!("{from} is not a directory");
            }
            // A rename replaces an empty directory it finds; nothing is there, as just seen.
            src.rename_into(&a, &dst, &b)
                .with_context(|| format!("rename {from} to {to}"))
        }
        (false, true) => Ok(()),
        (true, true) => bail!("{to} is already there on the NAS: somebody made it; move it away first"),
        (false, false) if missing_is_fine => Ok(()),
        (false, false) => bail!("{from} is not there on the NAS"),
    }
}

/// Archives: the directory goes, with everything in it, to the storage's trash, which only
/// root can enter. Nothing is deleted.
fn archive_volume(storage: &StorageNodes, mounts: &[Mount], require_nfs: bool, from: &str, to: &str) -> Result<()> {
    let root = storage_root(storage, mounts, require_nfs)?;
    let trash = OsStr::new(".trash");
    root.mkdir(trash, 0o700).context("make .trash")?;
    let t = root.child(trash).context("open .trash")?;
    let m = t.meta()?;
    if (m.uid, m.gid, m.mode) != (0, 0, 0o700) {
        t.chown(0, 0)?;
        t.chmod(0o700)?;
    }
    let (src, a) = parent_of(storage, mounts, require_nfs, from)?;
    if exists(&src, &a)? && src.entry(&a)?.kind == Kind::Dir {
        // Its group and the others lose it at once, before it moves.
        let d = src.child(&a)?;
        d.chown(0, 0)?;
        d.chmod(0o700)?;
    }
    move_volume(storage, mounts, require_nfs, from, to, true)
}

/// Removes an empty volume's directory. One with anything in it stays: archive that.
fn remove_volume(storage: &StorageNodes, mounts: &[Mount], require_nfs: bool, path: &str) -> Result<()> {
    let (dir, name) = parent_of(storage, mounts, require_nfs, path)?;
    match dir.rmdir(&name) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) => {
            bail!("{path} is not empty: archive it instead")
        }
        Err(e) => Err(e).with_context(|| format!("remove {path}")),
    }
}

/// Counts what is below `path`: entries, and bytes on disk.
fn measure(
    storage: &StorageNodes,
    mounts: &[Mount],
    require_nfs: bool,
    path: &str,
    p: &mut Progress<'_>,
) -> Result<()> {
    let (dir, name) = parent_of(storage, mounts, require_nfs, path)?;
    let top = match dir.child(&name) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("open {path}")),
    };
    let mut stack = vec![top];
    while let Some(dir) = stack.pop() {
        let names = match dir.names() {
            Ok(n) => n,
            Err(e) => {
                p.problem(format!("{path}: {e}"));
                continue;
            }
        };
        for n in names {
            if !p.go_on() {
                bail!("stopped on request");
            }
            let Ok(entry) = dir.entry(&n) else { continue };
            p.report.scanned += 1;
            p.report.bytes += entry.blocks;
            if entry.kind == Kind::Dir {
                match entry.into_dir() {
                    Ok(d) => stack.push(d),
                    Err(e) => p.problem(format!("{}: {e}", n.to_string_lossy())),
                }
            }
        }
    }
    Ok(())
}

/// Deletes `name` of `parent` with everything below it; never follows a link.
fn remove_tree(parent: &Dir, name: &OsStr, shown: &str, p: &mut Progress<'_>) -> Result<()> {
    let dir = match parent.child(name) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("open {shown}")),
    };
    for n in dir.names().with_context(|| format!("list {shown}"))? {
        if !p.go_on() {
            bail!("stopped on request");
        }
        let here = format!("{shown}/{}", n.to_string_lossy());
        let entry = match dir.entry(&n) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                p.problem(format!("{here}: {e}"));
                continue;
            }
        };
        p.report.scanned += 1;
        let done = if entry.kind == Kind::Dir {
            remove_tree(&dir, &n, &here, p)
        } else {
            dir.unlink(&n).map_err(|e| anyhow!("{here}: {e}"))
        };
        match done {
            Ok(()) => p.report.changed += 1,
            Err(e) if e.to_string() == "stopped on request" => return Err(e),
            Err(e) => p.problem(format!("{e:#}")),
        }
    }
    drop(dir);
    parent.rmdir(name).with_context(|| format!("remove {shown}"))
}

/// Deletes an archived volume's directory in the trash, with everything in it.
fn purge(storage: &StorageNodes, mounts: &[Mount], require_nfs: bool, path: &str, p: &mut Progress<'_>) -> Result<()> {
    if !path.starts_with(".trash/") {
        bail!("only what is in the trash is purged, not {path}");
    }
    let (dir, name) = parent_of(storage, mounts, require_nfs, path)?;
    remove_tree(&dir, &name, path, p)
}

/// What an import moves.
#[derive(Debug, Clone, Copy)]
pub struct Import<'a> {
    /// The old directory, an absolute path on the NAS.
    pub source: &'a str,
    pub mode: ImportMode,
    /// Only if the old directory belongs to this uid.
    pub owner_uid: Option<u32>,
}

/// Moves the old directory `source` (an absolute path on the NAS) into the volume: its
/// contents, entry by entry, or the directory itself. Each move is one rename on the NAS,
/// so it takes no time whatever the size, which only works within one mount of this machine
/// and one file system of the NAS; anything else is refused rather than copied. Nothing in
/// the volume is replaced. Group and modes of what was moved stay as they were: that is
/// `repair`'s work.
pub fn import(
    storage: &StorageNodes,
    mounts: &[Mount],
    volume: &str,
    what: &Import<'_>,
    require_nfs: bool,
    p: &mut Progress<'_>,
) -> Result<()> {
    let Import {
        source,
        mode,
        owner_uid,
    } = *what;
    let host = host(storage)?;
    let root = components(&storage.nfs_path);
    let rel = components(volume);
    if !storage
        .volumes
        .iter()
        .any(|v| components(&v.path) == rel && v.state == VolumeState::Active)
    {
        bail!("{volume} is not a live volume of storage {}", storage.name);
    }
    let dest: Vec<String> = root.iter().chain(rel.iter()).cloned().collect();
    let src = components(source);
    if src.is_empty() || src.starts_with(&root) || root.starts_with(&src) {
        bail!("{source} is inside the storage or contains it");
    }
    // A rename cannot cross mounts, even two mounts of the same export.
    let both = |m: &&Mount| m.addr == host && dest.starts_with(&m.export) && src.starts_with(&m.export);
    let Some(mount) = mounts.iter().filter(both).max_by_key(|m| m.export.len()) else {
        let common: Vec<String> = dest
            .iter()
            .zip(&src)
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.clone())
            .collect();
        bail!(
            "the old directory and the volume are not inside one mount of this machine; mount a directory that \
             holds both, e.g. {}:{}",
            storage.nfs_host,
            spell(&common)
        );
    };
    open_mount(mount, require_nfs)?;
    let below = |parts: &[String]| descend(Dir::open(&mount.point)?, &parts[mount.export.len()..]);
    let dest_dir = below(&dest).with_context(|| {
        format!(
            "open the volume's directory {} (it is created at the next sync)",
            spell(&dest)
        )
    })?;
    let (name, parent) = src.split_last().expect("checked above");
    let parent_dir = below(parent).with_context(|| format!("open {}", spell(parent)))?;
    let src_dir = parent_dir
        .child(os(name))
        .with_context(|| format!("open the old directory {source}"))?;
    // Asked for by somebody who is not an admin: only their own directory, which they
    // could empty by hand as well.
    if let Some(uid) = owner_uid {
        let owner = src_dir.meta()?.uid;
        if owner != uid {
            bail!("{source} belongs to uid {owner}, not to who asked (uid {uid}): only your own directory can be moved in");
        }
    }
    if src_dir.dev()? != dest_dir.dev()? {
        bail!("{source} and the volume are on different file systems of the NAS (different datasets): moving would copy the data");
    }
    let moved = |from: &Dir, name: &OsStr, p: &mut Progress<'_>| {
        p.report.scanned += 1;
        let shown = name.to_string_lossy().into_owned();
        match dest_dir.has(name) {
            Ok(true) => p.problem(format!("{shown}: the volume already has this name; left where it was")),
            Ok(false) => match from.rename_into(name, &dest_dir, name) {
                Ok(()) => p.report.changed += 1,
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                    p.problem(format!("{shown}: on another file system of the NAS; left where it was"))
                }
                Err(e) => p.problem(format!("{shown}: {e}")),
            },
            Err(e) => p.problem(format!("{shown}: {e}")),
        }
    };
    match mode {
        ImportMode::Folder => moved(&parent_dir, os(name), p),
        ImportMode::Contents => {
            let mut names = src_dir.names().with_context(|| format!("list {source}"))?;
            names.sort();
            for name in names {
                if !p.go_on() {
                    bail!("stopped on request");
                }
                moved(&src_dir, &name, p);
            }
        }
    }
    Ok(())
}

fn storage_of(nodes: &NodesSnapshot, id: i64) -> Result<&StorageNodes> {
    nodes
        .storages
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| anyhow!("the portal has no storage {id} for this team any more"))
}

/// Does one job and tells the portal how it went.
fn execute(config: &Config, client: &Client, order: &JobOrder, layout: &Layout) {
    // Held until the portal has the result: see `Layout`.
    let _layout = order
        .kind
        .moves_volume()
        .then(|| layout.lock().unwrap_or_else(|e| e.into_inner()));
    let at = format!("/sync/v1/jobs/{}", order.id);
    log(format!(
        "job {}: {} {}{}",
        order.id,
        order.kind.as_str(),
        order.path,
        order
            .source
            .as_deref()
            .map(|s| format!(" from {s}"))
            .unwrap_or_default()
    ));
    let mut p = Progress::new(|report: &JobReport| {
        match client.post::<_, JobAck>(&format!("{at}/progress"), report) {
            Ok(Posted::Ok(ack)) => !ack.cancel,
            // Not this machine's job any more: somebody else's hands are on it.
            Ok(Posted::Conflict(_)) => false,
            // The portal is away for a moment; the work goes on.
            Ok(Posted::Empty) | Err(_) => true,
        }
    });
    let done = (|| -> Result<()> {
        let nodes = match client.get::<NodesSnapshot>("/sync/v1/nodes", None)? {
            Pulled::Fresh { value, .. } => value,
            Pulled::NotModified => bail!("the portal sent no volume list"),
        };
        let storage = storage_of(&nodes, order.storage_id)?;
        let table = std::fs::read_to_string(&config.paths.mountinfo)
            .with_context(|| format!("read {}", config.paths.mountinfo.display()))?;
        let mounts = parse_mountinfo(&table);
        let nfs = config.storage.require_nfs;
        match order.kind {
            JobKind::Repair => repair(storage, &mounts, &order.path, nfs, config.jobs.repair_threads, &mut p),
            JobKind::Rename | JobKind::Restore | JobKind::Archive => {
                let to = order.target.as_deref().context("the order names no target")?;
                match order.kind {
                    JobKind::Archive => archive_volume(storage, &mounts, nfs, &order.path, to),
                    JobKind::Restore => move_volume(storage, &mounts, nfs, &order.path, to, false),
                    _ => move_volume(storage, &mounts, nfs, &order.path, to, true),
                }
            }
            JobKind::Remove => remove_volume(storage, &mounts, nfs, &order.path),
            JobKind::Measure => measure(storage, &mounts, nfs, &order.path, &mut p),
            JobKind::Purge => purge(storage, &mounts, nfs, &order.path, &mut p),
            JobKind::Import => {
                let source = order.source.as_deref().context("the order names no source")?;
                {
                    let what = Import {
                        source,
                        mode: order.mode.unwrap_or_default(),
                        owner_uid: order.owner_uid,
                    };
                    import(storage, &mounts, &order.path, &what, nfs, &mut p)
                }
            }
        }
    })();
    let more = p.more;
    let mut report = std::mem::take(&mut p.report);
    drop(p);
    report.ok = done.is_ok() && report.problems.is_empty();
    report.message = match (&done, more) {
        (Err(e), _) => format!("{e:#}"),
        (Ok(()), 0) => String::new(),
        (Ok(()), n) => format!("and {n} more problems"),
    };
    log(format!(
        "job {}: {} ({} looked at, {} changed, {} problems) {}",
        order.id,
        if report.ok { "done" } else { "not done" },
        report.scanned,
        report.changed,
        report.problems.len() as u64 + more,
        report.message
    ));
    // Unsaid, the job would look alive until the portal gives up on this machine.
    for attempt in 0..5 {
        match client.post::<_, serde_json::Value>(&format!("{at}/finish"), &report) {
            Ok(Posted::Conflict(why)) => {
                return log(format!("job {}: the portal did not take the result: {why}", order.id))
            }
            Ok(_) => return,
            Err(e) => {
                log(format!(
                    "job {}: reporting the result failed ({e:#}), attempt {}",
                    order.id,
                    attempt + 1
                ));
                std::thread::sleep(POLL);
            }
        }
    }
}

/// How long one question to the portal waits for news.
const WAIT: u64 = 25;
/// Every volume is looked at again this often, in case somebody changed one on the NAS.
const FULL_EVERY: Duration = Duration::from_secs(24 * 3600);
/// A volume that could not be done is tried again after this.
const RETRY: Duration = Duration::from_secs(60);

/// How a volume was when it was last set right, with where its storage is.
type Seen = (String, String, NodeVolume);

/// Keeps the volumes' directories as the portal lists them (DESIGN §10.8). It hears of a
/// change through a long poll, at once, and touches only the volumes that changed: changes
/// only come from the portal, so there is no need to look at the others. All of them are
/// looked at when it starts (which is also how the mounts come back after a boot) and once
/// a day; a volume that could not be done is tried again a minute later.
pub struct Provisioner {
    tag: Option<String>,
    nodes: Option<NodesSnapshot>,
    /// Volumes as they were set right; `None` until the first pass.
    applied: Option<BTreeMap<i64, Seen>>,
    full_at: Instant,
    retry_at: Option<Instant>,
    /// What was said about mount points that are not mounted, so that it is said once.
    said: Vec<String>,
}

impl Provisioner {
    pub fn new() -> Self {
        Self {
            tag: None,
            nodes: None,
            applied: None,
            full_at: Instant::now(),
            retry_at: None,
            said: Vec::new(),
        }
    }

    /// When something is due even if nothing changes.
    fn next_due(&self) -> Instant {
        self.retry_at.map_or(self.full_at, |r| r.min(self.full_at))
    }

    /// Asks for the list, waiting up to `wait` seconds for a change; then does what is due.
    /// `layout` is held while directories are made, so that a job that renames or moves
    /// one never runs in between (see `layout`).
    pub fn look(&mut self, config: &Config, client: &Client, wait: u64, layout: &Mutex<()>) -> Result<()> {
        let path = format!("/sync/v1/nodes?wait={wait}");
        let fresh = self.fetch(client, &path)?;
        if !fresh && self.nodes.is_some() && Instant::now() < self.next_due() {
            return Ok(());
        }
        let _layout = layout.lock().unwrap_or_else(|e| e.into_inner());
        // A job may have moved something while we waited for the lock: the newest list.
        self.fetch(client, "/sync/v1/nodes")?;
        self.apply(config);
        Ok(())
    }

    fn fetch(&mut self, client: &Client, path: &str) -> Result<bool> {
        match client.get::<NodesSnapshot>(path, self.tag.as_deref())? {
            Pulled::Fresh { value, tag, .. } => {
                self.tag = tag;
                self.nodes = Some(value);
                Ok(true)
            }
            Pulled::NotModified => Ok(false),
        }
    }

    fn apply(&mut self, config: &Config) {
        let Some(nodes) = &self.nodes else { return };
        self.retry_at = None;
        let read = || std::fs::read_to_string(&config.paths.mountinfo).map(|t| parse_mountinfo(&t));
        let mut mounts = match read() {
            Ok(m) => m,
            Err(e) => {
                self.retry_at = Some(Instant::now() + RETRY);
                return log(format!("read {}: {e}", config.paths.mountinfo.display()));
            }
        };
        // The shares the portal lists, mounted here when this process may (§10.8).
        let mut newly_mounted = false;
        if config.storage.automount {
            let out = crate::mounts::ensure(&config.storage, &nodes.mounts, &mounts);
            for m in &out.mounted {
                log(format!("mounted {m}"));
            }
            for p in out.problems.iter().filter(|p| !self.said.contains(p)) {
                log(p);
            }
            if !out.problems.is_empty() {
                self.retry_at = Some(Instant::now() + RETRY);
            }
            self.said = out.problems;
            if !out.mounted.is_empty() {
                newly_mounted = true;
                mounts = read().unwrap_or(mounts);
            }
        }
        if !config.storage.provision {
            return;
        }
        let now: BTreeMap<i64, Seen> = nodes
            .storages
            .iter()
            .flat_map(|s| {
                s.volumes
                    .iter()
                    .map(|v| (v.id, (s.nfs_host.clone(), s.nfs_path.clone(), v.clone())))
            })
            .collect();
        let full = self.applied.is_none() || newly_mounted || Instant::now() >= self.full_at;
        let only: Option<BTreeSet<i64>> = match (&self.applied, full) {
            (Some(before), false) => Some(
                now.iter()
                    .filter(|(id, v)| before.get(id) != Some(v))
                    .map(|(id, _)| *id)
                    .collect(),
            ),
            _ => None,
        };
        if only.as_ref().is_some_and(BTreeSet::is_empty) {
            return;
        }
        if full {
            self.full_at = Instant::now() + FULL_EVERY;
        }
        let r = crate::storage::provision(nodes, &mounts, config.storage.require_nfs, false, only.as_ref());
        if r.created + r.corrected + r.archived > 0 || !r.problems.is_empty() {
            log(format!(
                "volumes{}: {} created, {} corrected, {} archived, {} failed",
                if full { " (all looked at)" } else { "" },
                r.created,
                r.corrected,
                r.archived,
                r.problems.len()
            ));
        }
        r.problems.iter().for_each(log);
        // What is not done stays out of `applied`, so the next pass takes it up again.
        let mut applied = now;
        applied.retain(|id, _| !r.pending.contains(id));
        if !r.pending.is_empty() {
            self.retry_at = Some(Instant::now() + RETRY);
        }
        self.applied = Some(applied);
    }
}

/// Held by whatever makes, renames or moves a volume's directory: the provisioner while it
/// works through the list, a job from before it moves a directory until the portal has the
/// result. Otherwise the provisioner, still holding the old list, would make the old
/// directory again right after a job moved it away.
pub type Layout = Arc<Mutex<()>>;

/// The provisioner on its own thread, waiting for changes of the list.
fn provision_forever(config: Config, layout: Layout) {
    let mut p = Provisioner::new();
    let mut client = None;
    loop {
        let c = match client.as_ref() {
            Some(c) => c,
            None => match Client::new(&config) {
                Ok(c) => client.insert(c),
                Err(e) => {
                    log(format!("{e:#}"));
                    std::thread::sleep(BACKOFF);
                    continue;
                }
            },
        };
        let wait = p
            .next_due()
            .saturating_duration_since(Instant::now())
            .as_secs()
            .clamp(1, WAIT);
        if let Err(e) = p.look(&config, c, wait, &layout) {
            log(format!("{e:#}"));
            std::thread::sleep(BACKOFF);
        }
    }
}

/// Asks the portal for work and does it, forever; with `once`, until there is none left.
/// Between jobs it keeps the volumes' directories as the portal says (unless
/// `storage.provision` is off). Accounts are not this command's business: the machine that
/// runs it need not be one people log in to.
pub fn run(config: &Config, once: bool) -> Result<()> {
    if !crate::fsx::is_root() {
        log("not running as root: changing groups on the NAS will fail");
    }
    let client = Client::new(config)?;
    let layout: Layout = Arc::default();
    let tend = config.storage.provision || config.storage.automount;
    if once {
        if tend {
            Provisioner::new().look(config, &client, 0, &layout)?;
        }
        if config.storage.provision {
            crate::homes::once(config, &client)?;
        }
    } else {
        // Looking into directories for the portal's file browser, beside the jobs.
        let c = config.clone();
        std::thread::spawn(move || crate::listing::serve(&c));
        // And the quotas of the NAS, when this machine was told how to reach it.
        let c = config.clone();
        std::thread::spawn(move || crate::quota::serve(&c));
        // And the homes of new users, where this machine makes directories.
        if config.storage.provision {
            let c = config.clone();
            std::thread::spawn(move || crate::homes::serve(&c));
        }
        // And the volumes' directories, as soon as the list changes.
        if tend {
            let (c, l) = (config.clone(), layout.clone());
            std::thread::spawn(move || provision_forever(c, l));
        }
    }
    // The jobs in hand, each on a thread of its own.
    let mut running: Vec<(i64, JobKind, std::thread::JoinHandle<()>)> = Vec::new();
    loop {
        running.retain(|(_, _, thread)| !thread.is_finished());
        let long = running.iter().filter(|(_, kind, _)| !kind.quick()).count();
        let ask = JobClaim {
            running: running.iter().map(|(id, _, _)| *id).collect(),
            // An import is a rename and never waits behind the repairs.
            imports_only: long >= config.jobs.parallel.max(1),
        };
        // The portal answers as soon as there is work. A repair slot that frees up is only
        // noticed when the question comes back, so ask more often while they are all taken.
        let wait = match (once, ask.imports_only) {
            (true, _) => 0,
            (false, true) => 5,
            (false, false) => WAIT,
        };
        match client.post::<_, JobOrder>(&format!("/sync/v1/jobs/claim?wait={wait}"), &ask) {
            Ok(Posted::Ok(order)) if once => execute(config, &client, &order, &layout),
            Ok(Posted::Ok(order)) => {
                let (id, kind) = (order.id, order.kind);
                let (config, layout) = (config.clone(), layout.clone());
                let thread = std::thread::spawn(move || match Client::new(&config) {
                    Ok(client) => execute(&config, &client, &order, &layout),
                    Err(e) => {
                        log(format!("job {}: {e:#}", order.id));
                        // Unstarted, it is handed out again; not at once.
                        std::thread::sleep(BACKOFF);
                    }
                });
                running.push((id, kind, thread));
            }
            Ok(_) if once => return Ok(()),
            // The wait was the pause.
            Ok(_) => {}
            Err(e) if once => return Err(e),
            Err(e) => {
                log(format!("{e:#}"));
                std::thread::sleep(BACKOFF);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::path::Path;

    use super::*;
    use crate::fsx::tests::Tmp;

    fn volume(id: i64, path: &str, gid: u32, group_mode: Rw, other_mode: OtherMode, state: VolumeState) -> NodeVolume {
        NodeVolume {
            id,
            path: path.into(),
            state,
            gid,
            group_mode,
            other_mode,
            mode: "2775".into(),
        }
    }

    fn storage(volumes: Vec<NodeVolume>) -> StorageNodes {
        StorageNodes {
            id: 1,
            name: "nas07".into(),
            nfs_host: "10.0.0.7".into(),
            nfs_path: "/mnt/pool/DS/Managed".into(),
            volumes,
        }
    }

    /// One mount of `10.0.0.7:/mnt/pool/DS`, which holds the storage and the old data.
    fn mounts(tmp: &Tmp) -> Vec<Mount> {
        vec![Mount {
            addr: "10.0.0.7".parse().unwrap(),
            export: components("/mnt/pool/DS"),
            point: tmp.path("ds"),
        }]
    }

    fn put(path: &Path, mode: u32, gid: u32) {
        if path.to_string_lossy().ends_with('/') {
            std::fs::create_dir_all(path).unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"data").unwrap();
        }
        // Only root gives files away; the tests that look at groups skip themselves otherwise.
        if crate::fsx::is_root() {
            std::os::unix::fs::chown(path, None, Some(gid)).unwrap();
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn imp(
        storage: &StorageNodes,
        mounts: &[Mount],
        volume: &str,
        source: &str,
        mode: ImportMode,
        owner_uid: Option<u32>,
        p: &mut Progress<'_>,
    ) -> Result<()> {
        let what = Import {
            source,
            mode,
            owner_uid,
        };
        import(storage, mounts, volume, &what, false, p)
    }

    fn st(path: &Path) -> (u32, u32, u32) {
        let m = std::fs::symlink_metadata(path).unwrap();
        (m.uid(), m.gid(), m.mode() & 0o7777)
    }

    #[test]
    fn repair_sets_group_and_modes_like_the_module() {
        if !crate::fsx::is_root() {
            return; // chown to other groups
        }
        let tmp = Tmp::new("repair");
        let vol = tmp.path("ds/Managed/Dataset/Audio/AVSR");
        put(&vol.join("old/"), 0o700, 4000);
        put(&vol.join("old/clip.wav"), 0o600, 4000);
        put(&vol.join("old/run.sh"), 0o755, 4000);
        put(&vol.join("old/open.txt"), 0o666, 4000);
        put(&vol.join("fine.txt"), 0o664, 6501);
        std::os::unix::fs::chown(vol.join("old/clip.wav"), Some(5000), None).unwrap();
        // a link out of the volume: its target is never touched
        put(&tmp.path("outside/secret"), 0o600, 0);
        symlink(tmp.path("outside/secret"), vol.join("old/link")).unwrap();
        symlink(tmp.path("outside"), vol.join("old/dirlink")).unwrap();
        // a volume of its own inside, and an archived one
        put(&vol.join("preprocessed/"), 0o3775, 6501);
        put(&vol.join("preprocessed/alice/"), 0o2775, 5000);
        put(&vol.join("preprocessed/alice/x.npy"), 0o600, 4000);
        put(&vol.join("gone/"), 0, 0);
        let list = storage(vec![
            volume(
                1,
                "Dataset/Audio/AVSR",
                6501,
                Rw::Rw,
                OtherMode::Ro,
                VolumeState::Active,
            ),
            volume(
                2,
                "Dataset/Audio/AVSR/preprocessed",
                6501,
                Rw::Rw,
                OtherMode::Ro,
                VolumeState::Active,
            ),
            volume(
                3,
                "Dataset/Audio/AVSR/preprocessed/alice",
                5000,
                Rw::Rw,
                OtherMode::None,
                VolumeState::Active,
            ),
            volume(
                4,
                "Dataset/Audio/AVSR/gone",
                0,
                Rw::Rw,
                OtherMode::None,
                VolumeState::Archived,
            ),
        ]);
        let mut p = Progress::new(|_| true);
        repair(&list, &mounts(&tmp), "Dataset/Audio/AVSR", false, 4, &mut p).unwrap();
        assert_eq!(p.report.problems, Vec::<String>::new());
        assert_eq!(st(&vol.join("old")), (0, 6501, 0o2775));
        assert_eq!(st(&vol.join("old/clip.wav")), (5000, 6501, 0o664), "the owner stays");
        assert_eq!(st(&vol.join("old/run.sh")), (0, 6501, 0o775));
        assert_eq!(st(&vol.join("old/open.txt")), (0, 6501, 0o664), "others only read");
        assert_eq!(st(&vol.join("old/link")).1, 6501, "the link itself");
        assert_eq!(st(&tmp.path("outside/secret")), (0, 0, 0o600));
        assert_eq!(st(&tmp.path("outside")).1, 0);
        // the directories of volumes are the portal's; what is in them follows their own rule
        assert_eq!(st(&vol.join("preprocessed")), (0, 6501, 0o3775));
        assert_eq!(st(&vol.join("preprocessed/alice")), (0, 5000, 0o2775));
        assert_eq!(st(&vol.join("preprocessed/alice/x.npy")), (0, 5000, 0o660));
        assert_eq!(st(&vol.join("gone")), (0, 0, 0));
        // old, clip.wav, run.sh, open.txt, link, dirlink, x.npy changed; fine.txt and the volumes did not
        assert_eq!((p.report.scanned, p.report.changed), (11, 7));

        // again: everything is right already
        let mut p = Progress::new(|_| true);
        repair(&list, &mounts(&tmp), "Dataset/Audio/AVSR", false, 4, &mut p).unwrap();
        assert_eq!((p.report.scanned, p.report.changed), (11, 0));
        // not a volume, or an archived one
        let mut p = Progress::new(|_| true);
        assert!(repair(&list, &mounts(&tmp), "Dataset/Audio", false, 4, &mut p).is_err());
        assert!(repair(&list, &mounts(&tmp), "Dataset/Audio/AVSR/gone", false, 4, &mut p).is_err());
    }

    #[test]
    fn import_renames_and_replaces_nothing() {
        let tmp = Tmp::new("import");
        let vol = tmp.path("ds/Managed/Code/AVSR");
        put(&vol.join("README"), 0o664, 0);
        put(&tmp.path("ds/old/avsr/train.py"), 0o600, 0);
        put(&tmp.path("ds/old/avsr/data/a.wav"), 0o600, 0);
        put(&tmp.path("ds/old/avsr/README"), 0o600, 0);
        put(&tmp.path("ds/old/whole/x"), 0o600, 0);
        let list = storage(vec![volume(
            1,
            "Code/AVSR",
            6501,
            Rw::Rw,
            OtherMode::Ro,
            VolumeState::Active,
        )]);
        let m = mounts(&tmp);

        // the contents, each under its own name; what would replace something stays behind
        let mut p = Progress::new(|_| true);
        imp(
            &list,
            &m,
            "Code/AVSR",
            "/mnt/pool/DS/old/avsr",
            ImportMode::Contents,
            None,
            &mut p,
        )
        .unwrap();
        assert!(vol.join("train.py").exists() && vol.join("data/a.wav").exists());
        assert_eq!(std::fs::read(vol.join("README")).unwrap(), b"data");
        assert!(tmp.path("ds/old/avsr/README").exists());
        assert_eq!((p.report.scanned, p.report.changed, p.report.problems.len()), (3, 2, 1));
        assert!(p.report.problems[0].starts_with("README: "), "{:?}", p.report.problems);
        assert_eq!(st(&vol.join("train.py")).2, 0o600, "modes are repair's work");

        // the directory itself
        let mut p = Progress::new(|_| true);
        imp(
            &list,
            &m,
            "Code/AVSR",
            "/mnt/pool/DS/old/whole",
            ImportMode::Folder,
            None,
            &mut p,
        )
        .unwrap();
        assert!(vol.join("whole/x").exists() && !tmp.path("ds/old/whole").exists());
        assert_eq!((p.report.changed, p.report.problems.len()), (1, 0));

        // refused: inside the storage, not there, or not inside one mount with the volume
        let mut p = Progress::new(|_| true);
        for bad in [
            "/mnt/pool/DS/Managed/Code",
            "/mnt/pool/DS",
            "/mnt/pool/DS/old/nope",
            "/mnt/other/x",
        ] {
            assert!(
                imp(&list, &m, "Code/AVSR", bad, ImportMode::Contents, None, &mut p).is_err(),
                "{bad}"
            );
        }
        let apart = vec![
            Mount {
                addr: "10.0.0.7".parse().unwrap(),
                export: components("/mnt/pool/DS/Managed"),
                point: tmp.path("ds/Managed"),
            },
            Mount {
                addr: "10.0.0.7".parse().unwrap(),
                export: components("/mnt/pool/DS/old"),
                point: tmp.path("ds/old"),
            },
        ];
        let e = imp(
            &list,
            &apart,
            "Code/AVSR",
            "/mnt/pool/DS/old/avsr",
            ImportMode::Contents,
            None,
            &mut p,
        );
        assert!(format!("{:#}", e.unwrap_err()).contains("10.0.0.7:/mnt/pool/DS"));
        // asked for by somebody who is not an admin: only a directory that is theirs
        put(&tmp.path("ds/old/bobs/y"), 0o600, 0);
        if crate::fsx::is_root() {
            std::os::unix::fs::chown(tmp.path("ds/old/bobs"), Some(5001), None).unwrap();
            let bobs = "/mnt/pool/DS/old/bobs";
            let e = imp(&list, &m, "Code/AVSR", bobs, ImportMode::Contents, Some(5000), &mut p);
            assert!(format!("{:#}", e.unwrap_err()).contains("belongs to uid 5001"));
            assert!(tmp.path("ds/old/bobs/y").exists());
            let mut p = Progress::new(|_| true);
            imp(&list, &m, "Code/AVSR", bobs, ImportMode::Contents, Some(5001), &mut p).unwrap();
            assert!(vol.join("y").exists());
        }
        // a link where the old directory should be is not followed
        symlink(tmp.path("ds/Managed"), tmp.path("ds/old/trap")).unwrap();
        assert!(imp(
            &list,
            &m,
            "Code/AVSR",
            "/mnt/pool/DS/old/trap",
            ImportMode::Contents,
            None,
            &mut p
        )
        .is_err());
    }

    /// Renaming, archiving into the trash and back, measuring, removing and purging, the
    /// way the portal's jobs ask for them (DESIGN §10.4).
    #[test]
    fn volumes_move_into_the_trash_and_back() {
        // Volume directories are root's; only root can make them so.
        if !crate::fsx::is_root() {
            eprintln!("skipped: needs root");
            return;
        }
        let tmp = Tmp::new("moves");
        let sn = storage(vec![]);
        let m = mounts(&tmp);
        let managed = tmp.path("ds/Managed");
        put(&managed.join("Code/A/data/model.bin"), 0o640, 4242);
        std::fs::write(managed.join("Code/A/data/model.bin"), vec![7u8; 100_000]).unwrap();

        // rename, twice: the second time finds it done; a name somebody made is not replaced
        move_volume(&sn, &m, false, "Code/A", "Code/B", true).unwrap();
        assert!(managed.join("Code/B/data/model.bin").exists() && !managed.join("Code/A").exists());
        move_volume(&sn, &m, false, "Code/A", "Code/B", true).unwrap();
        std::fs::create_dir(managed.join("Code/Taken")).unwrap();
        let e = move_volume(&sn, &m, false, "Code/B", "Code/Taken", true).unwrap_err();
        assert!(e.to_string().contains("already there"), "{e}");

        // archive: into the trash, which only root enters; everything still in it
        archive_volume(&sn, &m, false, "Code/B", ".trash/5-B").unwrap();
        assert_eq!(st(&managed.join(".trash")), (0, 0, 0o700));
        assert_eq!(st(&managed.join(".trash/5-B")), (0, 0, 0o700));
        assert!(managed.join(".trash/5-B/data/model.bin").exists() && !managed.join("Code/B").exists());

        // measured
        let mut p = Progress::new(|_| true);
        measure(&sn, &m, false, ".trash/5-B", &mut p).unwrap();
        assert_eq!(p.report.scanned, 2);
        assert!(p.report.bytes >= 100_000, "{}", p.report.bytes);

        // restored under another name; from a trash that has nothing, an error
        move_volume(&sn, &m, false, ".trash/5-B", "Code/C", false).unwrap();
        assert!(managed.join("Code/C/data/model.bin").exists());
        assert!(move_volume(&sn, &m, false, ".trash/9-gone", "Code/D", false).is_err());

        // removing: only an empty one
        let e = remove_volume(&sn, &m, false, "Code/C").unwrap_err();
        assert!(e.to_string().contains("not empty"), "{e}");
        remove_volume(&sn, &m, false, "Code/Taken").unwrap();
        assert!(!managed.join("Code/Taken").exists());
        remove_volume(&sn, &m, false, "Code/Taken").unwrap();

        // purging: everything below, never what a link points to, only in the trash
        archive_volume(&sn, &m, false, "Code/C", ".trash/6-C").unwrap();
        let outside = tmp.path("ds/precious.txt");
        std::fs::write(&outside, "keep").unwrap();
        std::os::unix::fs::symlink(&outside, managed.join(".trash/6-C/data/link")).unwrap();
        std::os::unix::fs::symlink(tmp.path("ds"), managed.join(".trash/6-C/dirlink")).unwrap();
        assert!(purge(&sn, &m, false, "Code", &mut Progress::new(|_| true)).is_err());
        let mut p = Progress::new(|_| true);
        purge(&sn, &m, false, ".trash/6-C", &mut p).unwrap();
        assert!(!managed.join(".trash/6-C").exists());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(p.report.changed, 4, "{:?}", p.report);
        purge(&sn, &m, false, ".trash/6-C", &mut Progress::new(|_| true)).unwrap();
    }

    /// The provisioner touches what changed in the list, and leaves the rest alone until
    /// the daily look at everything.
    #[test]
    fn only_what_changed_is_touched() {
        // Volume directories are root's; only root can make them so.
        if !crate::fsx::is_root() {
            eprintln!("skipped: needs root");
            return;
        }
        let tmp = Tmp::new("diff");
        std::fs::create_dir_all(tmp.path("ds/Managed")).unwrap();
        let info = tmp.path("mountinfo");
        std::fs::write(
            &info,
            format!(
                "36 35 0:50 / {} rw - nfs4 10.0.0.7:/mnt/pool/DS rw,addr=10.0.0.7\n",
                tmp.path("ds").display()
            ),
        )
        .unwrap();
        let toml = format!(
            "server = \"https://p\"\ntoken_file = \"/t\"\n[storage]\nprovision = true\nautomount = false\nrequire_nfs = false\n[paths]\nmountinfo = \"{}\"\n",
            info.display()
        );
        let config: Config = toml::from_str(&toml).unwrap();
        // Any group but 0, which no volume may have.
        let gid = 4242;
        let list = |vols: Vec<NodeVolume>| NodesSnapshot {
            serial: 1,
            storages: vec![storage(vols)],
            mounts: vec![],
        };
        let a = volume(1, "Code", gid, Rw::Rw, OtherMode::Ro, VolumeState::Active);
        let b = volume(2, "Data", gid, Rw::Rw, OtherMode::Ro, VolumeState::Active);
        let mut p = Provisioner::new();
        p.nodes = Some(list(vec![a.clone(), b.clone()]));
        p.apply(&config);
        let (code, data) = (tmp.path("ds/Managed/Code"), tmp.path("ds/Managed/Data"));
        let mode = |v: &NodeVolume| u32::from_str_radix(&v.mode, 8).unwrap();
        assert_eq!((st(&code).2, st(&data).2), (mode(&a), mode(&b)));

        // somebody changes both on the NAS; the list changes only for Data
        std::fs::set_permissions(&code, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        let b2 = NodeVolume {
            other_mode: OtherMode::None,
            mode: "2750".into(),
            ..b.clone()
        };
        p.nodes = Some(list(vec![a.clone(), b2.clone()]));
        p.apply(&config);
        assert_eq!((st(&code).2, st(&data).2), (0o700, 0o2750), "only Data was looked at");

        // nothing changed: nothing is looked at; the daily look sets Code right
        p.apply(&config);
        assert_eq!(st(&code).2, 0o700);
        p.full_at = Instant::now();
        p.apply(&config);
        assert_eq!(st(&code).2, mode(&a));
    }

    /// Many directories, several threads: everything is looked at once and set right.
    #[test]
    fn a_repair_walks_wide_and_deep() {
        let tmp = Tmp::new("wide");
        let vol = tmp.path("ds/Managed/Code/Wide");
        // SAFETY: plain system call.
        let gid = unsafe { libc::getegid() };
        let mut files = Vec::new();
        for a in 0..7 {
            for b in 0..6 {
                for f in 0..5 {
                    let file = vol.join(format!("d{a}/s{b}/deeper/f{f}"));
                    put(&file, 0o600, gid);
                    files.push(file);
                }
            }
        }
        let list = storage(vec![volume(
            1,
            "Code/Wide",
            gid,
            Rw::Rw,
            OtherMode::Ro,
            VolumeState::Active,
        )]);
        for threads in [1, 8] {
            let mut p = Progress::new(|_| true);
            repair(&list, &mounts(&tmp), "Code/Wide", false, threads, &mut p).unwrap();
            // 7 + 7 * 6 directories twice over (s*, deeper), and the files
            assert_eq!(p.report.scanned, 7 + 42 + 42 + 210);
            assert_eq!(p.report.problems, Vec::<String>::new());
            // the second time round there is nothing left to change
            assert_eq!(p.report.changed == 0, threads == 8);
        }
        for file in &files {
            assert_eq!(st(file).2 & 0o777, 0o664, "{}", file.display());
        }
    }

    #[test]
    fn a_job_stops_when_told() {
        let tmp = Tmp::new("stop");
        let vol = tmp.path("ds/Managed/Code/AVSR");
        for i in 0..5 {
            put(&vol.join(format!("f{i}")), 0o600, 0);
        }
        let list = storage(vec![volume(
            1,
            "Code/AVSR",
            0,
            Rw::Rw,
            OtherMode::Ro,
            VolumeState::Active,
        )]);
        let mut p = Progress::new(|_| false);
        p.last = Instant::now() - REPORT_EVERY;
        let e = repair(&list, &mounts(&tmp), "Code/AVSR", false, 4, &mut p).unwrap_err();
        assert_eq!(e.to_string(), "stopped on request");
        assert_eq!(p.report.scanned, 0);
    }
}
