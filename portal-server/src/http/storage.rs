//! Storages, templates and volumes (DESIGN §10.6).

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use portal_core::entity::*;
use portal_core::service::*;
use portal_core::storage::{OtherMode, Rw, TemplateSpec};
use portal_core::DomainError;
use portal_types::jobs::{ImportMode, JobKind};
use portal_types::storage::Visibility;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};

use super::people::{issued, TokenReq};
use super::views;
use super::{Api, AppRef, Body};

/// A storage with the mount point that covers it, if any: `mount_path`.
fn storage_view(cx: &Cx<'_>, s: &Storage) -> Result<Value, DomainError> {
    let mut v = views::storage(s);
    let mount = MountService::covering(cx, s)?;
    v["mount_id"] = json!(mount.as_ref().map(|m| m.id.0));
    v["mount_path"] = json!(mount.map(|m| m.nfs_path));
    Ok(v)
}

pub async fn storages(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let list = StorageService::list(cx, &who.actor, TeamId(team))?;
        Ok(Json(json!(list
            .iter()
            .map(|s| storage_view(cx, s))
            .collect::<Result<Vec<_>, _>>()?)))
    })
    .await
}

pub async fn mounts(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let list = MountService::list(cx, &who.actor, TeamId(team))?;
        Ok(Json(list.iter().map(views::mount_point).collect()))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountReq {
    /// Address of the NAS, numeric.
    nfs_host: String,
    /// The share's path on the NAS.
    nfs_path: String,
}

pub async fn mount_add(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(req): Body<MountReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let m = MountService::add(cx, &who.actor, TeamId(team), &req.nfs_host, &req.nfs_path)?;
        Ok((StatusCode::CREATED, Json(views::mount_point(&m))))
    })
    .await
}

pub async fn mount_remove(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        MountService::remove(cx, &who.actor, MountId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageReq {
    name: String,
    /// Address of the NAS, numeric.
    nfs_host: String,
    /// Path of the storage root on the NAS.
    nfs_path: String,
}

pub async fn storage_register(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(req): Body<StorageReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let s = StorageService::register(cx, &who.actor, TeamId(team), &req.name, &req.nfs_host, &req.nfs_path)?;
        Ok((StatusCode::CREATED, Json(views::storage(&s))))
    })
    .await
}

pub async fn storage_get(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let storage = StorageService::get(cx, &who.actor, ResourceId(id))?;
        let (live, archived) = cx.store.storage_counts(storage.id)?;
        let mut v = storage_view(cx, &storage)?;
        v["volume_count"] = json!(live);
        v["archived_count"] = json!(archived);
        Ok(Json(v))
    })
    .await
}

/// For a field where `null` means something else than leaving it out.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoragePatchReq {
    name: Option<String>,
    nfs_host: Option<String>,
    nfs_path: Option<String>,
    /// Where people find it on the servers, e.g. `/data/nas07`; `null` or empty: not said.
    #[serde(default, deserialize_with = "present")]
    server_path: Option<Option<String>>,
    /// `managers` (team admins) or `everyone`: who may create volumes directly in it.
    child_policy: Option<ChildPolicy>,
    /// Template key a volume created directly in it gets by default; `null`: none.
    #[serde(default, deserialize_with = "present")]
    child_template: Option<Option<String>>,
}

pub async fn storage_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<StoragePatchReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let id = ResourceId(id);
        // Where it is on the NAS is the org's to say; what goes for creating in it, the team's.
        if req.name.is_some() || req.nfs_host.is_some() || req.nfs_path.is_some() || req.server_path.is_some() {
            StorageService::update(
                cx,
                &who.actor,
                id,
                req.name.as_deref(),
                req.nfs_host.as_deref(),
                req.nfs_path.as_deref(),
                req.server_path.as_ref().map(|p| p.as_deref()),
            )?;
        }
        if req.child_policy.is_some() || req.child_template.is_some() {
            StorageService::set_children(cx, &who.actor, id, req.child_policy, req.child_template)?;
        }
        Ok(Json(views::storage(&StorageService::get(cx, &who.actor, id)?)))
    })
    .await
}

pub async fn storage_delete(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        StorageService::delete(cx, &who.actor, ResourceId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// A storage token, for portal-nasd. Revoked like any other token of the team.
pub async fn storage_token(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<TokenReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let team = cx.store.storage_get(ResourceId(id))?.team_id;
        let t = TokenService::issue(cx, &who.actor, team, &req.name, Some(ResourceId(id)))?;
        Ok((StatusCode::CREATED, Json(issued(&t))))
    })
    .await
}

pub async fn templates(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, |cx, who| {
        Ok(Json(json!(TemplateService::list(cx, &who.actor)?)))
    })
    .await
}

pub async fn template_put(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Body(spec): Body<TemplateSpec>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        if spec.key != key {
            return Err(DomainError::Invalid("the key in the body must match the path".into()));
        }
        TemplateService::put(cx, &who.actor, &spec)?;
        Ok(Json(json!(spec)))
    })
    .await
}

pub async fn template_delete(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        TemplateService::delete(cx, &who.actor, &key)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn volumes(State(app): State<AppRef>, headers: HeaderMap, Path(group): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let list = VolumeService::list_for_group(cx, &who.actor, GroupId(group))?;
        Ok(Json(
            list.iter()
                .map(|(v, enters)| {
                    let mut v = views::volume(v);
                    v["enters"] = json!(enters);
                    v
                })
                .collect(),
        ))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewGroupReq {
    /// The id: the POSIX group name.
    name: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    visibility: Visibility,
    #[serde(default)]
    description: String,
    /// Bytes; 0: no limit; left out: 1 TiB.
    quota: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeReq {
    name: String,
    /// Id of the group it belongs to. Left out, with `new_group` left out too: the
    /// creator's own user group, where the place says so.
    group: Option<i64>,
    /// A project made on the spot, owned by the creator.
    new_group: Option<NewGroupReq>,
    /// Template key; `null`: none; left out: the place's default.
    #[serde(default, deserialize_with = "present")]
    template: Option<Option<String>>,
    group_mode: Option<Rw>,
    other_mode: Option<OtherMode>,
}

fn create(
    cx: &mut Cx<'_>,
    who: &super::Who,
    place: Place,
    req: VolumeReq,
) -> Result<(StatusCode, Json<Value>), DomainError> {
    let group = match (req.group, req.new_group) {
        (Some(_), Some(_)) => return Err(DomainError::Invalid("give group or new_group, not both".into())),
        (Some(g), None) => GroupChoice::Existing(GroupId(g)),
        (None, Some(g)) => GroupChoice::New(NewGroup {
            name: g.name,
            display_name: g.display_name,
            visibility: Some(g.visibility),
            gid: None,
            owner: None,
            description: g.description,
            quota: g.quota,
            parent: None,
        }),
        (None, None) => GroupChoice::Default,
    };
    let new = NewVolume {
        name: req.name,
        group,
        template: match req.template {
            None => TemplateChoice::Default,
            Some(None) => TemplateChoice::None,
            Some(Some(key)) => TemplateChoice::Key(key),
        },
        group_mode: req.group_mode,
        other_mode: req.other_mode,
    };
    let made = VolumeService::create(cx, &who.actor, place, new)?;
    Ok((StatusCode::CREATED, Json(made.iter().map(views::volume).collect())))
}

/// A volume directly in the storage, and what its template brings, the new volume first.
pub async fn volume_create(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(storage): Path<i64>,
    Body(req): Body<VolumeReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        create(cx, who, Place::Storage(ResourceId(storage)), req)
    })
    .await
}

/// The same, below another volume.
pub async fn volume_child(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<VolumeReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        create(cx, who, Place::Below(VolumeId(id)), req)
    })
    .await
}

/// A volume as one person sees it in a list: its group's names, what they may do in it,
/// how many volumes are directly below, whether they pinned it.
fn listed(l: &Listed) -> Value {
    let mut v = views::volume(&l.volume);
    v["group"] = json!(l.group.as_ref().map(|g| g.name.as_str()));
    v["group_label"] = json!(l.group.as_ref().map(|g| if g.display_name.is_empty() {
        g.name.as_str()
    } else {
        g.display_name.as_str()
    }));
    if l.group_hidden {
        // A private group they may not see (DESIGN §2.9): not even which one.
        v["group_id"] = Value::Null;
    }
    v["group_hidden"] = json!(l.group_hidden);
    v["access"] = json!(views::access(l.access));
    v["enters"] = json!(l.enters);
    v["child_count"] = json!(l.children);
    v["pinned"] = json!(l.pinned);
    v
}

#[derive(Deserialize)]
pub struct BrowseQuery {
    /// Volume id: look directly below it. Left out: the storage's top level.
    parent: Option<i64>,
    /// Name, path or group contains this; searches everything below `parent`.
    q: Option<String>,
    /// `1`: only volumes of groups I am in.
    mine: Option<String>,
    /// `1`: archived ones too.
    archived: Option<String>,
    /// `1`: only the places where a project's volume can be created by others than the
    /// managers (the categories), at any level.
    open: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

/// One level of a storage, or a search through it, a page at a time (§10.9).
pub async fn volume_list(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(storage): Path<i64>,
    Query(q): Query<BrowseQuery>,
) -> Api {
    app.read_as(&headers, move |cx, who| {
        let on = |v: &Option<String>| matches!(v.as_deref(), Some("1" | "true"));
        let limit = q.limit.unwrap_or(50).clamp(1, MAX_PAGE);
        let ask = Browse {
            parent: q.parent.map(VolumeId),
            mine: on(&q.mine),
            archived: on(&q.archived),
            open: on(&q.open),
            text: q.q,
            limit,
            offset: q.offset.unwrap_or(0),
        };
        let page = VolumeService::page(cx, &who.actor, ResourceId(storage), ask)?;
        Ok(Json(
            json!({ "items": page.items.iter().map(listed).collect::<Vec<_>>(),
                        "total": page.total, "limit": limit, "offset": q.offset.unwrap_or(0) }),
        ))
    })
    .await
}

pub async fn volume_get(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let (volume, storage, above) = VolumeService::one(cx, &who.actor, VolumeId(id))?;
        let mut v = listed(&volume);
        v["storage"] = storage_view(cx, &storage)?;
        // The levels above it, the storage's top level first.
        v["crumbs"] = json!(above
            .iter()
            .map(|a| json!({ "id": a.id.0, "name": a.name }))
            .collect::<Vec<_>>());
        Ok(Json(v))
    })
    .await
}

/// Keeps the volume on my overview.
pub async fn volume_pin(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        VolumeService::pin(cx, &who.actor, VolumeId(id), true)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn volume_unpin(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        VolumeService::pin(cx, &who.actor, VolumeId(id), false)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumePatchReq {
    /// Group id.
    group: Option<i64>,
    group_mode: Option<Rw>,
    other_mode: Option<OtherMode>,
    /// `managers`, `members` or `everyone`: who may create volumes below it in the portal.
    child_policy: Option<ChildPolicy>,
    /// `project` or `creator`: whose a volume created below it is by default.
    child_owner: Option<ChildOwner>,
    /// Template key a volume created below it gets by default; `null`: none.
    #[serde(default, deserialize_with = "present")]
    child_template: Option<Option<String>>,
}

pub async fn volume_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<VolumePatchReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let patch = VolumePatch {
            group: req.group.map(GroupId),
            group_mode: req.group_mode,
            other_mode: req.other_mode,
            child_policy: req.child_policy,
            child_owner: req.child_owner,
            child_template: req.child_template,
        };
        Ok(Json(views::volume(&VolumeService::update(
            cx,
            &who.actor,
            VolumeId(id),
            patch,
        )?)))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RestoreReq {
    /// Another group than the one it had: team admins only.
    group: Option<i64>,
    /// Another name than the one it had, when that is taken now.
    name: Option<String>,
}

/// The job that does it, answered with 202: the directories of volumes are only changed
/// by the machine that runs `portal-agent jobs` (DESIGN §10.4).
fn accepted(job: &portal_core::entity::Job) -> (StatusCode, Json<Value>) {
    (StatusCode::ACCEPTED, Json(views::job(job)))
}

/// Undoes an archive: moves the directory back from the trash.
pub async fn volume_restore(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<RestoreReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let job = VolumeService::restore(
            cx,
            &who.actor,
            VolumeId(id),
            req.group.map(GroupId),
            req.name.as_deref(),
        )?;
        Ok(accepted(&job))
    })
    .await
}

/// Deletes an archived volume's directory in the trash, and then its record. Team admins.
pub async fn volume_purge(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        Ok(accepted(&VolumeService::purge(cx, &who.actor, VolumeId(id))?))
    })
    .await
}

/// Archives: the directory goes into the storage's trash; nothing is deleted.
pub async fn volume_archive(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        Ok(accepted(&VolumeService::archive(cx, &who.actor, VolumeId(id))?))
    })
    .await
}

/// Removes an empty volume, directory and record.
pub async fn volume_remove(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        Ok(accepted(&VolumeService::remove(cx, &who.actor, VolumeId(id))?))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameReq {
    name: Option<String>,
    /// The volume it goes below, in the same storage; `null`: directly in the storage.
    /// Left out: it stays where it is.
    #[serde(default, deserialize_with = "present")]
    parent: Option<Option<i64>>,
}

/// Another name, another place in the storage, or both; what is below it moves along.
pub async fn volume_rename(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<RenameReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        Ok(accepted(&VolumeService::rename(
            cx,
            &who.actor,
            VolumeId(id),
            req.name.as_deref(),
            req.parent.map(|p| p.map(VolumeId)),
        )?))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobReq {
    /// `repair`: set group and modes of everything in the volume. `import`: move an old
    /// directory of the NAS into it.
    kind: JobKind,
    /// Import: the old directory, an absolute path on the NAS.
    source: Option<String>,
    /// Import: `contents` (default) or `folder`.
    mode: Option<ImportMode>,
    /// Import: repair group and modes right after it.
    #[serde(default)]
    then_repair: bool,
}

pub async fn volume_jobs(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let list = JobService::list(cx, &who.actor, VolumeId(id))?;
        // What the page needs to say "nobody is taking this" or "still at it".
        Ok(Json(json!({ "now": cx.now, "stale_after": STALE_AFTER,
                        "jobs": list.iter().map(views::job).collect::<Vec<_>>() })))
    })
    .await
}

pub async fn volume_job_request(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<JobReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let new = NewJobRequest {
            kind: req.kind,
            source: req.source,
            mode: req.mode,
            then_repair: req.then_repair,
        };
        let job = JobService::request(cx, &who.actor, VolumeId(id), new)?;
        Ok((StatusCode::CREATED, Json(views::job(&job))))
    })
    .await
}

/// Drops a queued job, or asks a running one to stop.
pub async fn job_cancel(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::job(&JobService::cancel(cx, &who.actor, JobId(id))?)))
    })
    .await
}

/// The volumes of the groups I am in, and the ones I pinned.
pub async fn my_volumes(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, |cx, who| {
        let list = VolumeService::mine(cx, &who.actor)?;
        Ok(Json(
            list.iter()
                .map(|m| {
                    let mut v = listed(&m.listed);
                    v["storage"] = views::storage(&m.storage);
                    v
                })
                .collect(),
        ))
    })
    .await
}
