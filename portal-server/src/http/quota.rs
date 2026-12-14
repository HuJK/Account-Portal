//! Quotas per user and per project on the dataset behind a mount point (DESIGN §10.11).

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use portal_core::entity::*;
use portal_core::service::{Cx, Limit, QuotaService, QuotaSettings, QuotaView, TokenService};
use portal_core::DomainError;
use portal_types::quota::{QuotaKind, QuotaReport};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};

use super::{bearer, views, Api, AppRef, Body};

/// For a field where `null` means something else than leaving it out.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn view(v: &QuotaView) -> Value {
    json!({
        "mount": views::mount_point(&v.mount),
        "all": v.all,
        "rows": v.rows.iter().map(|r| json!({
            "kind": r.kind.as_str(), "id": r.subject, "name": r.name, "label": r.label, "xid": r.xid,
            "limit": r.limit, "own": r.own, "used": r.used, "on_nas": r.on_nas,
            "personal": r.personal.is_some(), "private": r.private,
        })).collect::<Vec<_>>(),
    })
}

pub async fn get(State(app): State<AppRef>, headers: HeaderMap, Path(mount): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(view(&QuotaService::view(cx, &who.actor, MountId(mount))?)))
    })
    .await
}

/// Every mount point of the team with the usage the asker may see (DESIGN §10.11).
pub async fn team(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(json!(QuotaService::team(cx, &who.actor, TeamId(team))?
            .iter()
            .map(view)
            .collect::<Vec<_>>())))
    })
    .await
}

/// My own usage and limits on every mount point that has quotas.
pub async fn mine(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, |cx, who| {
        Ok(Json(json!(QuotaService::mine(cx, &who.actor)?
            .iter()
            .map(view)
            .collect::<Vec<_>>())))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsReq {
    /// System admin: the ZFS dataset behind the mount point, e.g. `MainPool/DS`; `null`: none.
    #[serde(default, deserialize_with = "present")]
    dataset: Option<Option<String>>,
    /// `off`, `observe` (only read what is used) or `enforce` (set the quotas on the NAS).
    mode: Option<QuotaMode>,
    /// Bytes a user may use by default; `null`: no limit.
    #[serde(default, deserialize_with = "present")]
    user_default: Option<Option<u64>>,
    /// The same for a project group.
    #[serde(default, deserialize_with = "present")]
    group_default: Option<Option<u64>>,
    /// What the quotas here cover: users, project groups, people's own groups.
    users: Option<bool>,
    projects: Option<bool>,
    user_groups: Option<bool>,
}

pub async fn configure(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(mount): Path<i64>,
    Body(req): Body<SettingsReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let new = QuotaSettings {
            dataset: req.dataset,
            mode: req.mode,
            user_default: req.user_default,
            group_default: req.group_default,
            users: req.users,
            projects: req.projects,
            user_groups: req.user_groups,
        };
        Ok(Json(views::mount_point(&QuotaService::configure(
            cx,
            &who.actor,
            MountId(mount),
            new,
        )?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitReq {
    /// `user` (id is a user id) or `group` (a project group's id).
    kind: QuotaKind,
    id: i64,
    /// Bytes; `null`: no limit for this one. Left out: back to the mount point's default.
    #[serde(default, deserialize_with = "present")]
    limit: Option<Option<u64>>,
}

pub async fn set(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(mount): Path<i64>,
    Body(req): Body<LimitReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        let limit = match req.limit {
            None => Limit::Default,
            Some(None) => Limit::Unlimited,
            Some(Some(b)) => Limit::Bytes(b),
        };
        QuotaService::set(cx, &who.actor, MountId(mount), req.kind, req.id, limit)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ---- the machine's side ----------------------------------------------------------------------

fn machine(cx: &Cx<'_>, token: Option<String>) -> Result<MachineToken, DomainError> {
    let machine = TokenService::verify(&*cx.store, &token.ok_or(DomainError::Unauthenticated)?)?;
    if machine.resource_id.is_some() {
        return Err(DomainError::Forbidden);
    }
    Ok(machine)
}

/// What the team's datasets should be given.
pub async fn orders(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    let token = bearer(&headers);
    app.read(move |cx| {
        let machine = machine(cx, token)?;
        Ok(Json(json!(QuotaService::orders(cx, machine.team_id)?)))
    })
    .await
}

pub async fn report(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(mount): Path<i64>,
    Body(report): Body<QuotaReport>,
) -> Api<StatusCode> {
    let token = bearer(&headers);
    app.write(move |cx| {
        let machine = machine(cx, token)?;
        QuotaService::report(cx, &machine, MountId(mount), report)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
