//! One run (DESIGN §6.2, §6.3, §10.4): accounts first, then volumes.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use portal_types::nodes::NodesSnapshot;
use portal_types::snapshot::Snapshot;

use crate::client::{Client, Pulled};
use crate::config::{AuthorizedKeysMode, Config};
use crate::files::{self, Managed};
use crate::fsx::FileLock;
use crate::state::{self, State};
use crate::storage::{self, Kmod};
use crate::{etc, keys};

const NODES_CACHE: &str = "nodes.json";

fn log(msg: impl AsRef<str>) {
    eprintln!("portal-agent: {}", msg.as_ref());
}

pub fn sync(config: &Config, dry_run: bool) -> Result<()> {
    let client = Client::new(config)?;
    // A dry run writes nothing, not even the lock file.
    let _running = if dry_run {
        None
    } else {
        Some(state::lock(&config.paths.state)?)
    };
    let mut state = State::load(&config.paths.state);
    // An account problem stops the run: nothing below may act on half-applied accounts.
    accounts(config, &client, &mut state, dry_run)?;
    let volumes_ok = volumes(config, &client, &mut state, dry_run)?;
    if !dry_run {
        state.save(&config.paths.state)?;
    }
    if !volumes_ok {
        bail!("some volumes could not be set up; they are tried again on the next run");
    }
    Ok(())
}

fn ranges(state: &State) -> impl Iterator<Item = (u32, u32)> + '_ {
    state.uid_ranges.iter().chain(state.gid_ranges.iter()).copied()
}

fn accounts(config: &Config, client: &Client, state: &mut State, dry_run: bool) -> Result<()> {
    let etc_dir = &config.paths.etc;
    // Are the lines of the last run still there? If not, ask for the snapshot even though
    // the portal has nothing new, and put them back.
    let before = etc::read_local(etc_dir)?;
    let last = Managed::new(ranges(state)).context("the ranges in the state file")?;
    let intact = state.digest == Some(files::managed_digest(&before, &last, &state.host_members));
    if !intact && state.tag.is_some() {
        log("the managed lines in passwd / shadow / group were changed locally; applying the snapshot again");
    }
    let known = if intact { state.tag.clone() } else { None };
    let (mut snap, tag) = match client.get::<Snapshot>("/sync/v1/snapshot", known.as_deref())? {
        Pulled::NotModified => {
            log("accounts: up to date");
            return Ok(());
        }
        Pulled::Fresh { value, tag, .. } => (value, tag),
    };
    // docker / sudo of this machine when it has its own, the default otherwise (§2.8).
    snap.for_host(&crate::access::hostname());

    // From here on the files are read and written under the lock `passwd` and `useradd` use.
    let _lock = if dry_run {
        None
    } else {
        Some(FileLock::acquire(&etc_dir.join(".pwd.lock"), Duration::from_secs(15))?)
    };
    let local = etc::read_local(etc_dir)?;
    // M = the snapshot's ranges and those of the last run (§6.2 step 2).
    let current = snap.team.uid_ranges.iter().chain(snap.team.gid_ranges.iter()).copied();
    let managed = Managed::new(current.clone().chain(ranges(state)))?;
    let merged = files::merge(
        &local,
        &snap,
        &managed,
        &config.host_groups,
        &state.host_members,
        config.min_users_guard,
    )?;
    for note in &merged.notes {
        log(note);
    }
    if dry_run {
        let changes = files::describe(&local, &merged.files);
        if changes.is_empty() {
            println!("accounts: nothing to change (serial {})", snap.serial);
        }
        for line in changes {
            println!("{line}");
        }
        return Ok(());
    }
    let replaced = etc::apply(etc_dir, &local, &merged.files)?;

    match config.authorized_keys_mode {
        AuthorizedKeysMode::Central => {
            state.keys_written = keys::apply_central(&config.paths.authorized_keys, &snap, &state.keys_written, false)?;
        }
        AuthorizedKeysMode::Home => {
            let (written, notes) = keys::apply_home(&snap, &state.keys_written, false);
            notes.iter().for_each(log);
            state.keys_written = written;
        }
    }

    state.tag = tag;
    state.uid_ranges = snap.team.uid_ranges.clone();
    state.gid_ranges = snap.team.gid_ranges.clone();
    state.host_members = merged.host_members;
    state.digest = Some(files::managed_digest(
        &merged.files,
        &Managed::new(current)?,
        &state.host_members,
    ));
    // Saved before the volumes are looked at: a NAS that hangs must not undo this.
    state.save(&config.paths.state)?;
    log(format!(
        "accounts: serial {}, {} users, {} groups, replaced: {}",
        snap.serial,
        snap.users.len(),
        snap.groups.len(),
        if replaced.is_empty() {
            "nothing".to_string()
        } else {
            replaced.join(" ")
        }
    ));
    Ok(())
}

/// Returns `false` when something could not be done and should be tried again.
fn volumes(config: &Config, client: &Client, state: &mut State, dry_run: bool) -> Result<bool> {
    let dir = &config.paths.state;
    let cached = || -> Option<NodesSnapshot> { serde_json::from_slice(&state::load_cache(dir, NODES_CACHE)?).ok() };
    let known = state.nodes_tag.clone().filter(|_| cached().is_some());
    let (nodes, fresh) = match client.get::<NodesSnapshot>("/sync/v1/nodes", known.as_deref())? {
        Pulled::NotModified => (cached().context("the cached volume list disappeared")?, false),
        Pulled::Fresh { value, raw, tag } => {
            if !dry_run {
                state::save_cache(dir, NODES_CACHE, raw.as_bytes())?;
            }
            state.nodes_tag = tag;
            (value, true)
        }
    };
    let count: usize = nodes.storages.iter().map(|s| s.volumes.len()).sum();
    let mut ok = true;

    // Directories: when the list changed, or when the last run left something undone.
    if config.storage.provision && count > 0 && (fresh || state.nodes_pending || dry_run) {
        let table = std::fs::read_to_string(&config.paths.mountinfo)
            .with_context(|| format!("read {}", config.paths.mountinfo.display()))?;
        let mounts = storage::parse_mountinfo(&table);
        let r = storage::provision(&nodes, &mounts, config.storage.require_nfs, dry_run, None);
        let verb = if dry_run { "would be " } else { "" };
        log(format!(
            "volumes: {} unchanged, {} {verb}created, {} {verb}corrected, {} {verb}archived, {} on storages not mounted here, {} failed",
            r.unchanged, r.created, r.corrected, r.archived, r.not_mounted, r.problems.len()
        ));
        r.problems.iter().for_each(log);
        ok = r.problems.is_empty();
        state.nodes_pending = !ok;
    }

    // The module's list: every run, because the module forgets it when it is reloaded.
    match storage::sync_kmod(&nodes, &config.paths.kmod_nodes, config.storage.kmod, dry_run) {
        Ok(Kmod::Written(n)) => log(format!("portal_nfs: list replaced, {n} directories")),
        Ok(Kmod::WouldWrite(n)) => log(format!("portal_nfs: the list would be replaced, {n} directories")),
        Ok(Kmod::NotLoaded) if count > 0 => {
            log("portal_nfs is not loaded: group and mode of new files are not enforced on this node")
        }
        Ok(_) => {}
        Err(e) => {
            log(format!("{e:#}"));
            ok = false;
        }
    }
    Ok(ok)
}

/// How long one question to the portal waits for news.
const FOLLOW_WAIT: u64 = 25;
/// After a run or a question that failed.
const FOLLOW_BACKOFF: Duration = Duration::from_secs(30);

/// Stays connected to the portal and runs `sync` as soon as the accounts or the volume list
/// changed (DESIGN §6.2): a long poll, so a change reaches this machine within about a
/// second. The timer's `sync` keeps running as a safety net (it also puts the kernel
/// module's list back after the module was reloaded); the two never overlap.
pub fn follow(config: &Config) -> Result<()> {
    let client = Client::new(config)?;
    let mut due = true;
    loop {
        if due {
            if let Err(e) = sync(config, false) {
                log(format!("{e:#}"));
                std::thread::sleep(FOLLOW_BACKOFF);
            }
        }
        let state = State::load(&config.paths.state);
        let path = format!(
            "/sync/v1/watch?accounts={}&nodes={}&access={}&wait={FOLLOW_WAIT}",
            state.tag.clone().unwrap_or_default(),
            state.nodes_tag.clone().unwrap_or_default(),
            crate::access::tag(config).unwrap_or_default()
        );
        due = match client.get::<serde_json::Value>(&path, None) {
            // Only the accounts and the volume list call for a run; the access plan is
            // fetched below either way.
            Ok(Pulled::Fresh { value, .. }) => {
                value["accounts"].as_str() != state.tag.as_deref()
                    || value["nodes"].as_str() != state.nodes_tag.as_deref()
            }
            Ok(Pulled::NotModified) => false,
            Err(e) => {
                log(format!("{e:#}"));
                std::thread::sleep(FOLLOW_BACKOFF);
                false
            }
        };
        // At least every half minute: requests start and end on time on this node.
        crate::access::tick(&client, config);
    }
}
