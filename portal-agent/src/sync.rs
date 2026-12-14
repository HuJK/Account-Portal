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
    if !intact && state.serial.is_some() {
        log("the managed lines in passwd / shadow / group were changed locally; applying the snapshot again");
    }
    let known = if intact { state.serial } else { None };
    let snap = match client.get::<Snapshot>("/sync/v1/snapshot", known)? {
        Pulled::NotModified => {
            log(format!("accounts: up to date (serial {})", known.unwrap_or_default()));
            return Ok(());
        }
        Pulled::Fresh { value, .. } => value,
    };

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

    state.serial = Some(snap.serial);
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
    let known = state.nodes_serial.filter(|_| cached().is_some());
    let (nodes, fresh) = match client.get::<NodesSnapshot>("/sync/v1/nodes", known)? {
        Pulled::NotModified => (cached().context("the cached volume list disappeared")?, false),
        Pulled::Fresh { value, raw } => {
            if !dry_run {
                state::save_cache(dir, NODES_CACHE, raw.as_bytes())?;
            }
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
        let r = storage::provision(&nodes, &mounts, config.storage.require_nfs, dry_run);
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
    state.nodes_serial = Some(nodes.serial);
    Ok(ok)
}
