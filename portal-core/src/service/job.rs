//! Work on the NAS for a volume (DESIGN §10.8): moving an old directory into it, and
//! bringing group and modes of what is in it in line with the volume's settings. The portal
//! only keeps the queue; a machine running `portal-agent jobs` does the work through its
//! NFS mount and reports back.

use portal_types::jobs::{ImportMode, JobClaim, JobKind, JobOrder, JobReport, MAX_PROBLEMS};
use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::ports::NewJob;
use crate::storage::nfs_target;

use super::notice::{Notice, NoticeService};
use super::volume::{MountService, VolumeService};
use super::{AuditScope, Cx};

/// A running job whose machine has been silent this long may be taken by another machine,
/// or by the same one after a restart. Seconds.
pub const STALE_AFTER: i64 = 120;

pub struct NewJobRequest {
    pub kind: JobKind,
    /// Import: the old directory, an absolute path on the NAS of the volume's storage.
    pub source: Option<String>,
    pub mode: Option<ImportMode>,
    /// Import: repair group and modes of the volume right after.
    pub then_repair: bool,
}

pub struct JobService;

impl JobService {
    fn load(cx: &Cx<'_>, volume: VolumeId) -> Result<(Volume, Storage, TeamScope)> {
        let volume = cx.store.volume_get(volume)?;
        let storage = cx.store.storage_get(volume.storage)?;
        let scope = cx.scope(storage.team_id)?;
        Ok((volume, storage, scope))
    }

    /// The same for a person: 404 on a mount point of an identity they do not hold.
    fn load_for(cx: &Cx<'_>, actor: &Actor, volume: VolumeId) -> Result<(Volume, Storage, TeamScope)> {
        let (v, storage, scope) = Self::load(cx, volume)?;
        if MountService::hidden(cx, actor, &storage)? {
            return Err(DomainError::NotFound(format!("volume {}", volume.0)));
        }
        Ok((v, storage, scope))
    }

    fn parts(path: &str) -> Vec<&str> {
        path.split('/').filter(|p| !p.is_empty()).collect()
    }

    /// The old directory the way the storage's own path is spelled, and never the storage
    /// itself, something in it, or something it is in: those directories are the portal's.
    fn source(storage: &Storage, raw: &str) -> Result<String> {
        let target = nfs_target(&storage.nfs_host, raw.trim(), "")?;
        // "address:/path"; the address has no ":/" in it, a path may.
        let path = target
            .split_once(":/")
            .map(|(_, p)| format!("/{p}"))
            .unwrap_or_default();
        let (old, root) = (Self::parts(&path), Self::parts(&storage.nfs_path));
        if old.starts_with(&root) || root.starts_with(&old) {
            return invalid(format!(
                "{path} is inside the storage ({}) or contains it; only a directory outside it can be moved in",
                storage.nfs_path
            ));
        }
        Ok(path)
    }

    /// Fixing group and modes only makes the directory what the volume already says, so the
    /// volume's managers may ask for it. Moving an old directory in decides whose data it
    /// becomes. A team admin moves any directory outside the storage. The managers of a
    /// volume may move one in once a mount point covers the storage (the share it is in), and
    /// then only a directory in that share which is their own: the machine doing the job
    /// checks that it belongs to their uid.
    /// Queues a job for a volume whose request was checked by the caller; one at a time.
    pub fn enqueue(
        cx: &mut Cx<'_>,
        actor: &Actor,
        volume: &Volume,
        kind: JobKind,
        target: Option<String>,
    ) -> Result<Job> {
        if let Some(open) = cx.store.job_open_of_volume(volume.id)? {
            return conflict(format!(
                "this volume already has a job {} ({})",
                open.status.as_str(),
                open.kind.as_str()
            ));
        }
        let storage = cx.store.storage_get(volume.storage)?;
        let id = cx.store.job_insert(&NewJob {
            team: storage.team_id,
            volume: volume.id,
            kind,
            source: None,
            mode: None,
            owner_uid: None,
            then_repair: false,
            target,
            created_by: actor.account_id,
            now: cx.now,
        })?;
        cx.store.job_get(id)
    }

    /// The volume went to another group, and what is in it still carries the old one: a
    /// repair follows (DESIGN §10.2). Queued now, or after the job the volume has open. A
    /// queued repair reads the volume's settings when it starts, so it needs nothing; a
    /// removal or an archive takes the directory away. Asked for by whoever handed it over.
    pub fn repair_after_handover(cx: &mut Cx<'_>, actor: &Actor, volume: &Volume) -> Result<()> {
        match cx.store.job_open_of_volume(volume.id)? {
            None => {
                Self::enqueue(cx, actor, volume, JobKind::Repair, None)?;
            }
            Some(j) if j.kind == JobKind::Repair && j.status == JobStatus::Queued => {}
            Some(j) if matches!(j.kind, JobKind::Remove | JobKind::Archive | JobKind::Purge) => {}
            Some(j) => cx.store.job_then_repair(j.id)?,
        }
        Ok(())
    }

    pub fn request(cx: &mut Cx<'_>, actor: &Actor, volume: VolumeId, new: NewJobRequest) -> Result<Job> {
        let (volume, storage, scope) = Self::load_for(cx, actor, volume)?;
        let Some(group) = volume.group.filter(|_| !volume.is_archived()) else {
            return conflict("the volume is archived");
        };
        let (source, mode, owner_uid) = match new.kind {
            JobKind::Repair => {
                authorize(actor, Action::ManageVolumes { scope, group })?;
                if new.source.is_some() || new.mode.is_some() || new.then_repair {
                    return invalid("source and mode belong to an import");
                }
                (None, None, None)
            }
            JobKind::Import => {
                let admin = authorize(actor, Action::ManageGroups(scope)).is_ok();
                if !admin {
                    authorize(actor, Action::ManageVolumes { scope, group })?;
                }
                let Some(raw) = new.source.as_deref().filter(|s| !s.trim().is_empty()) else {
                    return invalid("an import needs source: the old directory's path on the NAS");
                };
                let source = Self::source(&storage, raw)?;
                let owner_uid = if admin {
                    None
                } else {
                    let Some(mount) = super::volume::MountService::covering(cx, &storage)? else {
                        return Err(DomainError::Forbidden);
                    };
                    let root = &mount.nfs_path;
                    let (old, root_parts) = (Self::parts(&source), Self::parts(root));
                    if old.len() <= root_parts.len() || !old.starts_with(&root_parts) {
                        return invalid(format!(
                            "only a directory in the same mount point ({root}) can be moved in"
                        ));
                    }
                    let me = actor.user_in(scope.team).ok_or(DomainError::Forbidden)?;
                    Some(cx.store.user_get(me)?.uid.0)
                };
                (Some(source), Some(new.mode.unwrap_or_default()), owner_uid)
            }
            _ => return invalid("rename, remove, archive, restore and purge have their own requests"),
        };
        if let Some(open) = cx.store.job_open_of_volume(volume.id)? {
            return conflict(format!(
                "this volume already has a job {} ({})",
                open.status.as_str(),
                open.kind.as_str()
            ));
        }
        let id = cx.store.job_insert(&NewJob {
            team: scope.team,
            volume: volume.id,
            kind: new.kind,
            source: source.clone(),
            mode,
            owner_uid,
            then_repair: new.kind == JobKind::Import && new.then_repair,
            target: None,
            created_by: actor.account_id,
            now: cx.now,
        })?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            &format!("volume.{}", new.kind.as_str()),
            format!("storage:{}/{}", storage.name, volume.path),
            json!({ "source": source, "mode": mode.map(ImportMode::as_str) }),
        )?;
        cx.store.job_get(id)
    }

    /// Newest first.
    pub fn list(cx: &Cx<'_>, actor: &Actor, volume: VolumeId) -> Result<Vec<Job>> {
        let (volume, _, scope) = Self::load_for(cx, actor, volume)?;
        super::volume::VolumeService::check_inside(cx, actor, scope, &volume)?;
        cx.store.jobs_of_volume(volume.id, 10)
    }

    /// A queued job is dropped; a running one is told to stop at its next report. What it
    /// did so far stays done.
    pub fn cancel(cx: &mut Cx<'_>, actor: &Actor, id: JobId) -> Result<Job> {
        let job = cx.store.job_get(id)?;
        let (volume, _, scope) = Self::load_for(cx, actor, job.volume)?;
        match (job.kind, volume.group) {
            // An import asked for by a manager of the volume is theirs to stop as well.
            (JobKind::Import, Some(group)) if job.owner_uid.is_some() => {
                authorize(actor, Action::ManageVolumes { scope, group })?
            }
            (JobKind::Import | JobKind::Measure | JobKind::Purge, _) => authorize(actor, Action::ManageGroups(scope))?,
            (_, Some(group)) => authorize(actor, Action::ManageVolumes { scope, group })?,
            _ => authorize(actor, Action::ManageGroups(scope))?,
        }
        match job.status {
            JobStatus::Queued => {
                let report = JobReport {
                    message: "cancelled before it started".into(),
                    ..Default::default()
                };
                cx.store.job_finish(id, JobStatus::Cancelled, &report, cx.now)?;
            }
            JobStatus::Running => cx.store.job_request_cancel(id)?,
            _ => return conflict("the job is already over"),
        }
        cx.store.job_get(id)
    }

    // ---- the machine's side -------------------------------------------------------------

    /// The next job for this machine, marked as running on it. A machine does several at a
    /// time and says which it has in hand.
    pub fn claim(cx: &mut Cx<'_>, machine: &MachineToken, ask: &JobClaim) -> Result<Option<JobOrder>> {
        loop {
            let next = cx.store.job_next(
                machine.team_id,
                machine.id,
                cx.now - STALE_AFTER,
                &ask.running,
                ask.imports_only,
            )?;
            let Some(job) = next else {
                return Ok(None);
            };
            let volume = cx.store.volume_get(job.volume)?;
            let below = cx.store.volume_children(volume.id)?;
            let gone = match (volume.is_archived(), job.kind) {
                (true, k) if !k.for_archived() => Some("the volume was archived before the job ran"),
                (false, k) if k.for_archived() => Some("the volume is not archived any more"),
                (_, JobKind::Archive) if below.iter().any(|c| !c.is_archived()) => {
                    Some("a volume was created below it before the job ran")
                }
                (_, JobKind::Remove) if !below.is_empty() => Some("a volume was created below it before the job ran"),
                // Where it was to go was renamed, moved or archived in the meantime.
                (false, JobKind::Rename)
                    if job
                        .target
                        .as_deref()
                        .is_some_and(|to| VolumeService::above(cx, volume.storage, to).is_err()) =>
                {
                    Some("the place it was to go is not there any more")
                }
                _ => None,
            };
            if let Some(why) = gone {
                let report = JobReport {
                    message: why.into(),
                    ..Default::default()
                };
                cx.store.job_finish(job.id, JobStatus::Cancelled, &report, cx.now)?;
                continue;
            }
            cx.store.job_start(job.id, machine.id, cx.now)?;
            return Ok(Some(JobOrder {
                id: job.id.0,
                kind: job.kind,
                storage_id: volume.storage.0,
                volume_id: volume.id.0,
                path: volume.path,
                source: job.source,
                mode: job.mode,
                owner_uid: job.owner_uid,
                target: job.target,
            }));
        }
    }

    fn mine(cx: &Cx<'_>, machine: &MachineToken, id: JobId) -> Result<Job> {
        let job = cx.store.job_get(id)?;
        if job.team_id != machine.team_id {
            return Err(DomainError::NotFound(format!("job {}", id.0)));
        }
        if job.status != JobStatus::Running || job.worker != Some(machine.id) {
            return conflict("the job is not running on this machine");
        }
        Ok(job)
    }

    /// Returns whether the job was asked to stop.
    pub fn progress(cx: &mut Cx<'_>, machine: &MachineToken, id: JobId, report: &JobReport) -> Result<bool> {
        let job = Self::mine(cx, machine, id)?;
        cx.store.job_progress(id, report.scanned, report.changed, cx.now)?;
        Ok(job.cancel_requested)
    }

    pub fn finish(cx: &mut Cx<'_>, machine: &MachineToken, id: JobId, mut report: JobReport) -> Result<()> {
        let job = Self::mine(cx, machine, id)?;
        report.problems.truncate(MAX_PROBLEMS);
        for p in &mut report.problems {
            if p.len() > 500 {
                let cut = (0..=500).rev().find(|i| p.is_char_boundary(*i)).unwrap_or(0);
                p.truncate(cut);
            }
        }
        let status = match (report.ok, job.cancel_requested) {
            (true, _) => JobStatus::Done,
            (false, true) => JobStatus::Cancelled,
            (false, false) => JobStatus::Failed,
        };
        cx.store.job_finish(id, status, &report, cx.now)?;
        // Whoever asked hears how it ended; measuring is the portal's own.
        if job.kind != JobKind::Measure {
            let volume = cx.store.volume_get(job.volume)?;
            let gone = status == JobStatus::Done && matches!(job.kind, JobKind::Remove | JobKind::Purge);
            NoticeService::send(
                cx,
                None,
                job.created_by,
                Notice {
                    kind: match status {
                        JobStatus::Done => "job.done",
                        JobStatus::Cancelled => "job.cancelled",
                        _ => "job.failed",
                    },
                    team: Some(job.team_id),
                    data: json!({ "job": job.kind.as_str(), "volume": volume.name, "path": volume.path,
                                  "target": job.target, "message": report.message, "problems": report.problems.len(),
                                  "scanned": report.scanned, "changed": report.changed }),
                    link: if gone {
                        format!("/browse/{}", volume.storage.0)
                    } else {
                        format!("/volumes/{}", job.volume.0)
                    },
                },
            )?;
        }
        if status != JobStatus::Done {
            return Ok(());
        }
        // The directory is where it was asked to go: the record follows (DESIGN §10.4).
        let target = || {
            job.target
                .clone()
                .ok_or_else(|| DomainError::Internal("the job has no target".into()))
        };
        let last = |path: &str| path.rsplit('/').next().unwrap_or(path).to_string();
        match job.kind {
            JobKind::Rename => {
                let to = target()?;
                // Into whatever volume now has the place it went to: the same one unless it
                // was moved (claiming checked that it is still there).
                let volume = cx.store.volume_get(job.volume)?;
                let parent = VolumeService::above(cx, volume.storage, &to)?;
                cx.store.volume_move(job.volume, parent, &last(&to), &to)?;
            }
            JobKind::Remove | JobKind::Purge => cx.store.volume_delete(job.volume)?,
            JobKind::Archive => {
                cx.store.volume_archive(job.volume, cx.now, &target()?)?;
                // How much it holds, for whoever decides what to purge.
                cx.store.job_insert(&NewJob {
                    team: job.team_id,
                    volume: job.volume,
                    kind: JobKind::Measure,
                    source: None,
                    mode: None,
                    owner_uid: None,
                    then_repair: false,
                    target: None,
                    created_by: job.created_by,
                    now: cx.now,
                })?;
            }
            JobKind::Restore => {
                let to = target()?;
                let volume = cx.store.volume_get(job.volume)?;
                let Some(group) = volume.group else {
                    return conflict("its group was deleted while it was being restored: give it a group");
                };
                cx.store.volume_restore(job.volume, group, &last(&to), &to)?;
            }
            JobKind::Measure => cx.store.volume_set_trash_bytes(job.volume, report.bytes)?,
            JobKind::Import | JobKind::Repair => {}
        }
        // What was moved in keeps its old group and modes; whoever asked wanted them set
        // right after. Not after a failure: somebody has to look at that first.
        if job.then_repair {
            cx.store.job_insert(&NewJob {
                team: job.team_id,
                volume: job.volume,
                kind: JobKind::Repair,
                source: None,
                mode: None,
                owner_uid: None,
                then_repair: false,
                target: None,
                created_by: job.created_by,
                now: cx.now,
            })?;
        }
        Ok(())
    }
}
