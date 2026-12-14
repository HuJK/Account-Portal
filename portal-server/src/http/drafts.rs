//! Projects drafted before they exist (DESIGN §2.9): settings, members and the volumes
//! they are to get; created right away or submitted for review.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use portal_core::entity::*;
use portal_core::service::{DraftPatch, DraftService, DraftView, NewDraft, Place};
use portal_types::storage::Visibility;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{views, Api, AppRef, Body};

fn draft(d: &Draft) -> Value {
    json!({
        "id": d.id.0, "team_id": d.team_id.0, "owner_user_id": d.owner.0, "name": d.name,
        "display_name": d.display_name, "visibility": d.visibility.as_str(), "description": d.description,
        // 0: no limit
        "quota": d.quota.unwrap_or(0), "status": d.status.as_str(), "reason": d.reason,
        "created_at": d.created_at, "submitted_at": d.submitted_at,
    })
}

fn view(v: &DraftView) -> Value {
    let mut out = draft(&v.draft);
    out["owner"] = json!(v.owner);
    out["members"] = json!(v.members);
    out["volumes"] = json!(v
        .volumes
        .iter()
        .map(|p| json!({
            "id": p.volume.id, "storage_id": p.volume.storage.0, "parent_id": p.volume.parent.map(|x| x.0),
            "name": p.volume.name, "template": p.volume.template,
            "storage": p.storage.as_ref().map(|s| json!({ "id": s.id.0, "name": s.name, "nfs_host": s.nfs_host, "nfs_path": s.nfs_path })),
            "path": p.path,
        }))
        .collect::<Vec<_>>());
    out["problems"] = json!(v
        .problems
        .iter()
        .map(|p| json!({ "volume": p.volume, "code": p.code, "detail": p.detail }))
        .collect::<Vec<_>>());
    let m = v.may;
    out["may"] = json!({ "edit": m.edit, "submit": m.submit, "withdraw": m.withdraw, "create": m.create,
                         "decide": m.decide, "delete": m.delete });
    out
}

pub async fn list(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let list = DraftService::list(cx, &who.actor, TeamId(team))?;
        Ok(Json(json!(list.iter().map(draft).collect::<Vec<_>>())))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewReq {
    /// The group name it is to get.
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

pub async fn create(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(req): Body<NewReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let d = DraftService::create(
            cx,
            &who.actor,
            TeamId(team),
            NewDraft {
                name: req.name,
                display_name: req.display_name,
                visibility: req.visibility,
                description: req.description,
                quota: req.quota,
            },
        )?;
        Ok((StatusCode::CREATED, Json(draft(&d))))
    })
    .await
}

pub async fn get(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(view(&DraftService::get(cx, &who.actor, DraftId(id))?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchReq {
    name: Option<String>,
    display_name: Option<String>,
    visibility: Option<Visibility>,
    description: Option<String>,
    /// Bytes; 0: no limit.
    quota: Option<u64>,
}

pub async fn update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<PatchReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let patch = DraftPatch {
            name: req.name,
            display_name: req.display_name,
            visibility: req.visibility,
            description: req.description,
            quota: req.quota,
        };
        DraftService::update(cx, &who.actor, DraftId(id), patch)?;
        Ok(Json(view(&DraftService::get(cx, &who.actor, DraftId(id))?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembersReq {
    /// Usernames besides the owner.
    users: Vec<String>,
}

pub async fn members(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<MembersReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        DraftService::set_members(cx, &who.actor, DraftId(id), &req.users)?;
        Ok(Json(view(&DraftService::get(cx, &who.actor, DraftId(id))?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeReq {
    /// The storage, for its top level; or the volume below which it goes.
    storage: Option<i64>,
    parent: Option<i64>,
    name: String,
    /// Left out or `null`: the place's default; `""`: none; otherwise a template's key.
    template: Option<String>,
}

pub async fn add_volume(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<VolumeReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let place = match (req.parent, req.storage) {
            (Some(p), _) => Place::Below(VolumeId(p)),
            (None, Some(s)) => Place::Storage(ResourceId(s)),
            (None, None) => return Err(portal_core::DomainError::Invalid("say where: storage or parent".into())),
        };
        DraftService::add_volume(cx, &who.actor, DraftId(id), place, &req.name, req.template)?;
        Ok(Json(view(&DraftService::get(cx, &who.actor, DraftId(id))?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameReq {
    name: String,
}

pub async fn rename_volume(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((id, volume)): Path<(i64, i64)>,
    Body(req): Body<RenameReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        DraftService::rename_volume(cx, &who.actor, DraftId(id), volume, &req.name)?;
        Ok(Json(view(&DraftService::get(cx, &who.actor, DraftId(id))?)))
    })
    .await
}

pub async fn remove_volume(State(app): State<AppRef>, headers: HeaderMap, Path((id, volume)): Path<(i64, i64)>) -> Api {
    app.write_as(&headers, move |cx, who| {
        DraftService::remove_volume(cx, &who.actor, DraftId(id), volume)?;
        Ok(Json(view(&DraftService::get(cx, &who.actor, DraftId(id))?)))
    })
    .await
}

pub async fn submit(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.write_as(&headers, move |cx, who| {
        DraftService::submit(cx, &who.actor, DraftId(id))?;
        Ok(Json(view(&DraftService::get(cx, &who.actor, DraftId(id))?)))
    })
    .await
}

pub async fn withdraw(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.write_as(&headers, move |cx, who| {
        DraftService::withdraw(cx, &who.actor, DraftId(id))?;
        Ok(Json(view(&DraftService::get(cx, &who.actor, DraftId(id))?)))
    })
    .await
}

/// Creates the project right away (no review): the project group it became.
pub async fn create_now(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group(&DraftService::create_now(
            cx,
            &who.actor,
            DraftId(id),
        )?)))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ApproveReq {
    /// Bytes the project gets instead of what was asked for; 0: no limit.
    quota: Option<u64>,
}

/// The project group it became.
pub async fn approve(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<ApproveReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group(&DraftService::approve(
            cx,
            &who.actor,
            DraftId(id),
            req.quota,
        )?)))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RejectReq {
    /// Why not, for whoever asked.
    #[serde(default)]
    reason: String,
}

pub async fn reject(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<RejectReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(draft(&DraftService::reject(
            cx,
            &who.actor,
            DraftId(id),
            &req.reason,
        )?)))
    })
    .await
}

pub async fn delete(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        DraftService::delete(cx, &who.actor, DraftId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
