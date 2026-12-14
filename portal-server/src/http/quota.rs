//! Quotas per user and per project on the dataset behind a mount point (DESIGN §10.11).

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use portal_core::entity::*;
use portal_core::service::{
    Cx, Limit, QuotaRow, QuotaService, QuotaSettings, QuotaView, Tally, TokenService, UsageAsk, UsageSummary, MAX_PAGE,
};
use portal_core::DomainError;
use portal_types::quota::{QuotaKind, QuotaReport};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};

use super::{bearer, views, Api, AppRef, Body};

/// For a field where `null` means something else than leaving it out.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn row(r: &QuotaRow) -> Value {
    json!({
        "kind": r.kind.as_str(), "id": r.subject, "name": r.name, "label": r.label, "xid": r.xid,
        "limit": r.limit, "own": r.own, "used": r.used, "on_nas": r.on_nas,
        "personal": r.personal.is_some(), "private": r.private,
    })
}

fn view(v: &QuotaView) -> Value {
    json!({
        "mount": views::mount_point(&v.mount),
        "all": v.all,
        "rows": v.rows.iter().map(row).collect::<Vec<_>>(),
    })
}

fn tally(t: &Tally) -> Value {
    json!({ "count": t.count, "others": t.others, "used": t.used })
}

fn summary(s: &UsageSummary) -> Value {
    json!({
        "mount": views::mount_point(&s.mount),
        "all": s.all,
        "users": tally(&s.users),
        "groups": tally(&s.groups),
    })
}

pub async fn get(State(app): State<AppRef>, headers: HeaderMap, Path(mount): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(view(&QuotaService::view(cx, &who.actor, MountId(mount))?)))
    })
    .await
}

/// Every mount point of the team, with how many rows the asker may see there and what they
/// use together; the rows come a page at a time (DESIGN §10.11).
pub async fn team(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(json!(QuotaService::team(cx, &who.actor, TeamId(team))?
            .iter()
            .map(summary)
            .collect::<Vec<_>>())))
    })
    .await
}

/// One mount point the same way.
pub async fn mount_usage(State(app): State<AppRef>, headers: HeaderMap, Path(mount): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(summary(&QuotaService::mount_summary(
            cx,
            &who.actor,
            MountId(mount),
        )?)))
    })
    .await
}

#[derive(Deserialize)]
pub struct RowsQuery {
    /// `user` or `group`.
    kind: QuotaKind,
    /// In the name or the label, or the uid / gid itself.
    q: Option<String>,
    /// `1`: other people's own groups too.
    others: Option<String>,
    /// Bytes: only those above it by the default (no limit of their own).
    above: Option<u64>,
    limit: Option<usize>,
    offset: Option<usize>,
}

/// A page of a mount point's users or groups, largest first.
pub async fn usage_rows(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(mount): Path<i64>,
    Query(q): Query<RowsQuery>,
) -> Api {
    app.read_as(&headers, move |cx, who| {
        let limit = q.limit.unwrap_or(50).clamp(1, MAX_PAGE);
        let offset = q.offset.unwrap_or(0);
        let ask = UsageAsk {
            kind: q.kind,
            text: q.q,
            others: matches!(q.others.as_deref(), Some("1" | "true")),
            above: q.above,
            limit,
            offset,
        };
        let page = QuotaService::page(cx, &who.actor, MountId(mount), ask)?;
        Ok(Json(json!({
            "rows": page.rows.iter().map(row).collect::<Vec<_>>(),
            "total": page.total, "limit": limit, "offset": offset,
        })))
    })
    .await
}

/// One group on every mount point that measures it: the project page's usage.
pub async fn group_usage(State(app): State<AppRef>, headers: HeaderMap, Path(group): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(json!(QuotaService::group(cx, &who.actor, GroupId(group))?
            .iter()
            .map(|(m, r)| json!({ "mount": views::mount_point(m), "row": row(r) }))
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
