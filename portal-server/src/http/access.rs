//! Identities (DESIGN §2.11) and the GPUs of compute nodes (§11).

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use portal_core::entity::*;
use portal_core::gpu_rules::{Measure, ACCEPT_ITEMS, REJECT_ITEMS};
use portal_core::service::{
    Edited, GpuService, HolderView, IdentityPatch, IdentityService, MountService, NewIdentity, NodeService, NodeView,
    Outcome, PlanPatch, PlanSpec, RequestView,
};
use portal_core::tag::{Tags, TAGS};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{nullable, Api, AppRef, Body};

fn identity(i: &Identity) -> Value {
    json!({ "id": i.id.0, "org_id": i.org_id.0, "key": i.key, "gid": i.gid, "name_zh": i.name_zh,
            "name_en": i.name_en, "description": i.description, "public": i.public, "created_at": i.created_at })
}

/// Just enough to name it.
fn identity_ref(i: &Identity) -> Value {
    json!({ "id": i.id.0, "key": i.key, "name_zh": i.name_zh, "name_en": i.name_en })
}

fn member(m: &IdentityMember, now: i64) -> Value {
    json!({ "login": m.login, "display_name": m.display_name, "expires_at": m.expires_at, "note": m.note,
            "added_by": m.added_by, "added_at": m.added_at, "current": m.current(now) })
}

fn request(r: &IdentityRequest) -> Value {
    json!({ "id": r.id.0, "identity_id": r.identity.0, "login": r.login, "display_name": r.display_name,
            "note": r.note, "status": r.status.as_str(), "reason": r.reason, "created_at": r.created_at,
            "decided_at": r.decided_at, "registration": r.registration.map(|x| x.0) })
}

// ---- identities ------------------------------------------------------------------------------

/// The org's identities the asker may know of; its range for the org admin.
pub async fn list(State(app): State<AppRef>, headers: HeaderMap, Path(org): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let views = IdentityService::list(cx, &who.actor, OrgId(org))?;
        let range = IdentityService::range(cx, &who.actor, OrgId(org)).ok().flatten();
        let default = cx.store.org_get(OrgId(org))?.default_identity;
        Ok(Json(json!({
            "range": range.map(|(lo, hi)| [lo, hi]),
            "default": default.map(|d| d.0),
            "may_manage": IdentityService::range(cx, &who.actor, OrgId(org)).is_ok(),
            "identities": views.iter().map(|v| {
                let mut x = identity(&v.identity);
                x["admin"] = json!(v.admin);
                x["member"] = json!(v.member.is_some());
                x["expires_at"] = json!(v.member.flatten());
                x["requested"] = json!(v.requested);
                x["default"] = json!(Some(v.identity.id) == default);
                x
            }).collect::<Vec<_>>(),
        })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateReq {
    key: String,
    name_zh: String,
    name_en: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    public: bool,
}

pub async fn create(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(org): Path<i64>,
    Body(req): Body<CreateReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let i = IdentityService::create(
            cx,
            &who.actor,
            OrgId(org),
            NewIdentity {
                key: req.key,
                name_zh: req.name_zh,
                name_en: req.name_en,
                description: req.description,
                public: req.public,
            },
        )?;
        Ok((StatusCode::CREATED, Json(identity(&i))))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RangeReq {
    /// `null`: none (only while the org has no identities).
    range: Option<(u32, u32)>,
}

pub async fn set_range(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(org): Path<i64>,
    Body(req): Body<RangeReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        IdentityService::set_range(cx, &who.actor, OrgId(org), req.range)?;
        Ok(Json(json!({ "range": req.range.map(|(lo, hi)| [lo, hi]) })))
    })
    .await
}

/// One identity; its admins, members and waiting requests for whoever manages them.
pub async fn get(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let i = IdentityService::get(cx, &who.actor, IdentityId(id))?;
        let mut out = identity(&i);
        if let Ok(members) = IdentityService::members(cx, &who.actor, i.id) {
            out["members"] = json!(members.iter().map(|m| member(m, cx.now)).collect::<Vec<_>>());
            out["admins"] = json!(IdentityService::admins(cx, &who.actor, i.id)?
                .iter()
                .map(|a| a.login.clone())
                .collect::<Vec<_>>());
            out["requests"] = json!(IdentityService::requests(cx, &who.actor, i.id)?
                .iter()
                .map(request)
                .collect::<Vec<_>>());
            out["may_manage_members"] = json!(true);
        }
        out["may_manage"] = json!(IdentityService::range(cx, &who.actor, i.org_id).is_ok());
        out["default"] = json!(IdentityService::is_default(cx, &i)?);
        Ok(Json(out))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultReq {
    /// `null`: no default identity.
    identity: Option<i64>,
}

/// The identity every member of the org holds (§2.11): the org admin.
pub async fn set_default(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(org): Path<i64>,
    Body(req): Body<DefaultReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        IdentityService::set_default(cx, &who.actor, OrgId(org), req.identity.map(IdentityId))?;
        Ok(Json(json!({ "default": req.identity })))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PatchReq {
    name_zh: Option<String>,
    name_en: Option<String>,
    description: Option<String>,
    public: Option<bool>,
}

pub async fn update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<PatchReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let i = IdentityService::update(
            cx,
            &who.actor,
            IdentityId(id),
            IdentityPatch {
                name_zh: req.name_zh,
                name_en: req.name_en,
                description: req.description,
                public: req.public,
            },
        )?;
        Ok(Json(identity(&i)))
    })
    .await
}

pub async fn delete(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        IdentityService::delete(cx, &who.actor, IdentityId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminsReq {
    accounts: Vec<String>,
}

pub async fn set_admins(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<AdminsReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let logins = IdentityService::set_admins(cx, &who.actor, IdentityId(id), &req.accounts)?;
        Ok(Json(json!({ "accounts": logins })))
    })
    .await
}

pub async fn members(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let list = IdentityService::members(cx, &who.actor, IdentityId(id))?;
        Ok(Json(json!(list.iter().map(|m| member(m, cx.now)).collect::<Vec<_>>())))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MemberReq {
    expires_at: Option<i64>,
    #[serde(default)]
    note: String,
}

pub async fn put_member(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((id, login)): Path<(i64, String)>,
    Body(req): Body<MemberReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        IdentityService::put_member(cx, &who.actor, IdentityId(id), &login, req.expires_at, &req.note)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn remove_member(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((id, login)): Path<(i64, String)>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        IdentityService::remove_member(cx, &who.actor, IdentityId(id), &login)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AskReq {
    #[serde(default)]
    note: String,
}

pub async fn ask(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<AskReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let r = IdentityService::request(cx, &who.actor, IdentityId(id), &req.note)?;
        Ok((StatusCode::CREATED, Json(json!({ "id": r.0 }))))
    })
    .await
}

pub async fn requests(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let list = IdentityService::requests(cx, &who.actor, IdentityId(id))?;
        Ok(Json(json!(list.iter().map(request).collect::<Vec<_>>())))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DecideReq {
    expires_at: Option<i64>,
    #[serde(default)]
    reason: String,
}

pub async fn approve(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<DecideReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        IdentityService::approve(cx, &who.actor, IdentityRequestId(id), req.expires_at)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn reject(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<DecideReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        IdentityService::reject(cx, &who.actor, IdentityRequestId(id), &req.reason)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn withdraw(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        IdentityService::withdraw(cx, &who.actor, IdentityRequestId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// The asker's identities, their requests, and the public ones they may ask for.
pub async fn mine(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, move |cx, who| {
        let m = IdentityService::mine(cx, &who.actor)?;
        Ok(Json(json!({
            "managed": m.managed.iter().map(identity_ref).collect::<Vec<_>>(),
            "held": m.held.iter().map(|(i, x)| {
                let mut v = identity_ref(i);
                v["expires_at"] = json!(x.expires_at);
                v["description"] = json!(i.description);
                v
            }).collect::<Vec<_>>(),
            "requests": m.requests.iter().map(|(i, r)| {
                let mut v = request(r);
                v["identity"] = identity_ref(i);
                v
            }).collect::<Vec<_>>(),
            "open": m.open.iter().map(|i| {
                let mut v = identity_ref(i);
                v["description"] = json!(i.description);
                v
            }).collect::<Vec<_>>(),
        })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountReq {
    #[serde(deserialize_with = "nullable")]
    identity: Option<Option<i64>>,
}

/// Gives a mount point to an identity, or to nobody (`null`): the org admin.
pub async fn mount_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<MountReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let m = match req.identity {
            Some(i) => MountService::set_identity(cx, &who.actor, MountId(id), i.map(IdentityId))?,
            None => MountService::get_for(cx, &who.actor, MountId(id))?,
        };
        Ok(Json(json!({ "id": m.id.0, "identity": m.identity.map(|i| i.0) })))
    })
    .await
}

// ---- nodes and GPUs --------------------------------------------------------------------------

/// What no identity means on a node, a GPU's node or a mount point: the org's default.
fn default_identity(cx: &portal_core::service::Cx<'_>, org: OrgId) -> Result<Value, portal_core::DomainError> {
    Ok(match cx.store.org_get(org)?.default_identity {
        Some(i) => identity_ref(&cx.store.identity_get(i)?),
        None => Value::Null,
    })
}

fn node(v: &NodeView) -> Value {
    json!({
        "id": v.node.id.0, "team_id": v.node.team_id.0, "hostname": v.node.hostname, "seen_at": v.node.seen_at,
        "identity": v.identity.as_ref().map(identity_ref),
        "may_edit": v.may_edit,
        "gpus": v.gpus.iter().map(|g| json!({
            "id": g.gpu.id.0, "uuid": g.gpu.uuid, "index": g.gpu.index, "model": g.gpu.model,
            "memory_mb": g.gpu.memory_mb, "present": g.gpu.present,
            "identity": g.identity.as_ref().map(identity_ref), "own_identity": g.gpu.identity.is_some(),
            "may_edit": g.may_edit, "tags": tag_names(&g.gpu.tags),
        })).collect::<Vec<_>>(),
    })
}

fn tag_names(t: &Tags) -> Vec<&str> {
    t.names().collect()
}

/// The tags there may be (DESIGN §11.2), for pages to offer and explain.
fn tag_list() -> Vec<Value> {
    TAGS.iter()
        .map(|d| {
            json!({ "name": d.name, "on": d.on.as_str(), "set_by": d.set_by.as_str(),
                    "label": { "zh": d.label.0, "en": d.label.1 }, "about": { "zh": d.about.0, "en": d.about.1 } })
        })
        .collect()
}

/// `pending`, `scheduled`, `active`, `ended`, `rejected`, `withdrawn` or `released`.
fn state(r: &GpuRequest, now: i64) -> &'static str {
    match r.status {
        GpuRequestStatus::Approved if now < r.start_at => "scheduled",
        GpuRequestStatus::Approved if now < r.end_at => "active",
        GpuRequestStatus::Approved => "ended",
        other => other.as_str(),
    }
}

/// Null for an allocation with no end (§11.2).
fn end(r: &GpuRequest) -> Option<i64> {
    (!r.forever()).then_some(r.end_at)
}

/// `{kind: group, id, label, personal, everyone}`, or `{kind: hidden}` for a project the
/// viewer may not see; `everyone` marks the team's team-everyone.
fn holder(h: &HolderView) -> Value {
    match h {
        HolderView::Group {
            id,
            label,
            personal,
            everyone,
        } => {
            json!({ "kind": "group", "id": id.0, "label": label, "personal": personal, "everyone": everyone })
        }
        HolderView::Hidden => json!({ "kind": "hidden" }),
    }
}

/// A plan, or a change of one (`change_of`), as the viewer sees it (DESIGN §11.2): its servers,
/// its GPUs with their server, and a plan's change that waits (`change`) or a change's plan as
/// it is now (`plan`).
fn gpu_request(v: &RequestView, now: i64) -> Value {
    let r = &v.request;
    let host = |n: NodeId| {
        v.servers
            .iter()
            .find(|(id, _)| *id == n)
            .map(|(_, h)| h.clone())
            .unwrap_or_default()
    };
    json!({
        "id": r.id.0, "team_id": r.team_id.0,
        "holder": holder(&v.holder),
        "servers": v.servers.iter().map(|(id, h)| json!({ "id": id.0, "hostname": h })).collect::<Vec<_>>(),
        "gpus": v.gpus.iter().map(|(id, n, index)| json!({ "id": id.0, "node": n.0, "hostname": host(*n), "index": index }))
            .collect::<Vec<_>>(),
        "overlaps": v.overlaps.iter().map(|o| json!({
            "id": o.request.id.0, "holder": holder(&o.holder), "people": o.people,
            "gpus": o.gpus.iter().map(|(h, i)| json!({ "hostname": h, "index": i })).collect::<Vec<_>>(),
            "start_at": o.request.start_at, "end_at": end(&o.request), "state": state(&o.request, now),
        })).collect::<Vec<_>>(),
        "start_at": r.start_at, "end_at": end(r), "purpose": r.purpose, "tags": tag_names(&r.tags),
        "status": r.status.as_str(),
        "state": state(r, now), "requested_by": v.requested_by, "reason": r.reason,
        "created_at": r.created_at, "decided_at": r.decided_at, "change_of": r.change_of.map(|e| e.0),
        "change": v.change.as_ref().map(|c| gpu_request(c, now)),
        "plan": v.plan.as_ref().map(|p| gpu_request(p, now)),
    })
}

pub async fn nodes(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let list = GpuService::nodes(cx, &who.actor, TeamId(team))?;
        let t = cx.store.team_get(TeamId(team))?;
        Ok(Json(json!({
            "default_identity": default_identity(cx, t.org_id)?,
            "nodes": list.iter().map(node).collect::<Vec<_>>(),
            "rules": t.gpu_rules.to_json(),
            "rule_items": {
                "reject": REJECT_ITEMS.iter().map(|m| m.as_str()).collect::<Vec<_>>(),
                "accept": ACCEPT_ITEMS.iter().map(|m| m.as_str()).collect::<Vec<_>>(),
            },
            "tags": tag_list(),
        })))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct NodeReq {
    /// `null`: none, the org's default; left out: as it is.
    #[serde(default, deserialize_with = "nullable")]
    identity: Option<Option<i64>>,
}

pub async fn node_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<NodeReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let v = match req.identity {
            Some(i) => GpuService::set_node(cx, &who.actor, NodeId(id), i.map(IdentityId))?,
            None => GpuService::node(cx, &who.actor, NodeId(id))?,
        };
        Ok(Json(node(&v)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuReq {
    /// `null`: follow the node; left out: as it is.
    #[serde(default, deserialize_with = "nullable")]
    identity: Option<Option<i64>>,
    /// Left out: as they are.
    tags: Option<Vec<String>>,
}

pub async fn gpu_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<GpuReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        GpuService::set_gpu(
            cx,
            &who.actor,
            GpuId(id),
            req.identity.map(|i| i.map(IdentityId)),
            req.tags,
        )?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize, Default)]
pub struct WindowQuery {
    from: Option<i64>,
    to: Option<i64>,
}

/// The node's requests in a time window (default: now to 14 days on), and who has which
/// GPUs right now.
pub async fn schedule(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<WindowQuery>,
) -> Api {
    app.read_as(&headers, move |cx, who| {
        let from = q.from.unwrap_or(cx.now);
        let to = q.to.unwrap_or(from + 14 * 86_400);
        let list = GpuService::schedule(cx, &who.actor, NodeId(id), from, to)?;
        let now = GpuService::now_on(cx, &who.actor, NodeId(id))?;
        // What the viewer gets here now: logging in, and which GPUs.
        let you = GpuService::login_of(cx, &who.actor, NodeId(id))?.map(|(name, login)| {
            json!({ "username": name, "login": login, "gpus": now.get(&name).cloned().unwrap_or_default() })
        });
        Ok(Json(json!({
            "from": from, "to": to,
            "plans": list.iter().map(|v| gpu_request(v, cx.now)).collect::<Vec<_>>(),
            "now": now,
            "you": you,
        })))
    })
    .await
}

pub async fn group_requests(State(app): State<AppRef>, headers: HeaderMap, Path(group): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let list = GpuService::of_group(cx, &who.actor, GroupId(group))?;
        Ok(Json(json!(list
            .iter()
            .map(|v| gpu_request(v, cx.now))
            .collect::<Vec<_>>())))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanReq {
    /// The servers; a GPU's server comes with it.
    #[serde(default)]
    servers: Vec<i64>,
    #[serde(default)]
    gpus: Vec<i64>,
    start_at: i64,
    /// Null or left out: no end, which waits for whoever approves.
    #[serde(default)]
    end_at: Option<i64>,
    #[serde(default)]
    purpose: String,
    /// Its tags (§11.2); left out: none.
    #[serde(default)]
    tags: Vec<String>,
}

/// A new plan of the group: asked for, or given at once by whoever approves (§11.2).
pub async fn group_request(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(group): Path<i64>,
    Body(req): Body<PlanReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let r = GpuService::request(cx, &who.actor, GroupId(group), plan_spec(req))?;
        Ok((
            StatusCode::CREATED,
            Json(json!({ "id": r.id.0, "status": r.status.as_str(), "start_at": r.start_at, "end_at": end(&r) })),
        ))
    })
    .await
}

/// What sending it would do (§11.2), for the plan dialog as it is filled in:
/// `{outcome: unchanged|in_force|accept|review|reject, items: [{measure, limit, value}]}`, the
/// items being the reject items it is over, or the accept items it misses.
fn outcome(o: &Outcome) -> Value {
    let (name, items) = match o {
        Outcome::Unchanged => ("unchanged", &[][..]),
        Outcome::InForce => ("in_force", &[][..]),
        Outcome::Accept => ("accept", &[][..]),
        Outcome::Review(h) => ("review", &h[..]),
        Outcome::Reject(h) => ("reject", &h[..]),
    };
    json!({ "outcome": name, "items": items.iter().map(|h| json!({
        "measure": h.measure.as_str(), "limit": h.limit, "value": h.value,
    })).collect::<Vec<_>>() })
}

fn plan_spec(req: PlanReq) -> PlanSpec {
    PlanSpec {
        nodes: req.servers.into_iter().map(NodeId).collect(),
        gpus: req.gpus.into_iter().map(GpuId).collect(),
        start_at: req.start_at,
        end_at: req.end_at,
        purpose: req.purpose,
        tags: req.tags,
    }
}

/// What asking for this plan would do, without asking.
pub async fn group_request_check(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(group): Path<i64>,
    Body(req): Body<PlanReq>,
) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(outcome(&GpuService::check_request(
            cx,
            &who.actor,
            GroupId(group),
            plan_spec(req),
        )?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanPatchReq {
    servers: Option<Vec<i64>>,
    gpus: Option<Vec<i64>>,
    start_at: Option<i64>,
    /// `null`: no end.
    #[serde(default, deserialize_with = "nullable")]
    end_at: Option<Option<i64>>,
    purpose: Option<String>,
    tags: Option<Vec<String>>,
}

fn plan_patch(req: PlanPatchReq) -> PlanPatch {
    PlanPatch {
        nodes: req.servers.map(|v| v.into_iter().map(NodeId).collect()),
        gpus: req.gpus.map(|v| v.into_iter().map(GpuId).collect()),
        start_at: req.start_at,
        end_at: req.end_at,
        purpose: req.purpose,
        tags: req.tags,
    }
}

/// What saving this edit would do, without saving it.
pub async fn plan_update_check(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<PlanPatchReq>,
) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(outcome(&GpuService::check_edit(
            cx,
            &who.actor,
            GpuRequestId(id),
            plan_patch(req),
        )?)))
    })
    .await
}

/// Changes a plan: `{id, status, change}`, where `change` is the change that waits for approval
/// when it asked for more than it had (§11.2), and `status` the plan's.
pub async fn plan_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<PlanPatchReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let done = GpuService::edit(cx, &who.actor, GpuRequestId(id), plan_patch(req))?;
        Ok(Json(match done {
            Edited::Applied(r) => json!({ "id": r.id.0, "status": r.status.as_str(), "change": null }),
            // Approved on its own, the change is the plan now.
            Edited::Asked(c) if c.change_of.is_none() => {
                json!({ "id": c.id.0, "status": c.status.as_str(), "change": null })
            }
            Edited::Asked(c) => {
                json!({ "id": id, "status": "approved", "change": { "id": c.id.0, "status": c.status.as_str() } })
            }
        }))
    })
    .await
}

pub async fn gpu_approve(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        GpuService::approve(cx, &who.actor, GpuRequestId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ReasonReq {
    #[serde(default)]
    reason: String,
}

pub async fn gpu_reject(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<ReasonReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        GpuService::reject(cx, &who.actor, GpuRequestId(id), &req.reason)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn gpu_withdraw(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        GpuService::withdraw(cx, &who.actor, GpuRequestId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Ends a plan now, or calls off one that has not started.
pub async fn gpu_release(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        GpuService::release(cx, &who.actor, GpuRequestId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GpuRulesReq {
    /// The ticked items and their limits: `{"days": 28, "personal": 0, …}`.
    #[serde(default)]
    reject: std::collections::BTreeMap<String, u32>,
    #[serde(default)]
    accept: std::collections::BTreeMap<String, u32>,
}

/// The request rules (§11.2): team admins.
pub async fn settings(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(req): Body<GpuRulesReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let items = |m: std::collections::BTreeMap<String, u32>| {
            m.into_iter()
                .map(|(k, n)| {
                    Measure::parse(&k)
                        .map(|m| (m, n))
                        .ok_or_else(|| portal_core::DomainError::Invalid(format!("there is no item {k:?}")))
                })
                .collect::<Result<_, _>>()
        };
        let t = GpuService::set_rules(cx, &who.actor, TeamId(team), items(req.reject)?, items(req.accept)?)?;
        Ok(Json(t.gpu_rules.to_json()))
    })
    .await
}

// ---- machines: docker / sudo per machine (DESIGN §2.8) ---------------------------------------

/// The default machine and every node with its docker / sudo: for those who set them.
pub async fn servers(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let s = NodeService::servers(cx, &who.actor, TeamId(team))?;
        let org = cx.store.team_get(TeamId(team))?.org_id;
        Ok(Json(json!({
            "default_identity": default_identity(cx, org)?,
            "default": { "docker": s.docker, "sudo": s.sudo },
            "servers": s.servers.iter().map(|v| json!({
                "id": v.node.id.0, "hostname": v.node.hostname, "seen_at": v.node.seen_at,
                "identity": v.identity.as_ref().map(identity_ref), "gpus": v.gpus,
                "own_host_groups": v.node.own_host_groups, "docker": v.docker, "sudo": v.sudo,
            })).collect::<Vec<_>>(),
        })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnReq {
    own: bool,
}

pub async fn host_groups_own(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<OwnReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        NodeService::set_own(cx, &who.actor, NodeId(id), req.own)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsersReq {
    users: Vec<String>,
}

pub async fn host_group_set(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((id, key)): Path<(i64, String)>,
    Body(req): Body<UsersReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let group = match key.as_str() {
            "docker" => portal_types::HostGroup::Docker,
            "sudo" => portal_types::HostGroup::Sudo,
            _ => return Err(portal_core::DomainError::NotFound(format!("host group {key}"))),
        };
        let users = NodeService::set_group(cx, &who.actor, NodeId(id), group, &req.users)?;
        Ok(Json(json!({ "users": users })))
    })
    .await
}

/// What waits for the asker on identities and GPUs, in the shape of the to-do list.
pub fn todo_items(
    cx: &portal_core::service::Cx<'_>,
    actor: &portal_core::authz::Actor,
) -> Result<Vec<Value>, portal_core::DomainError> {
    let mut out = Vec::new();
    for (i, r) in IdentityService::pending(cx, actor)? {
        out.push(json!({
            "kind": "identity", "team_id": null, "team": null, "id": r.id.0, "name": r.login,
            "by": r.login, "at": r.created_at,
            "detail": { "identity": identity_ref(&i), "note": r.note, "display_name": r.display_name,
                        "registration": r.registration.map(|x| x.0) },
            "link": format!("/identities/{}", i.id.0),
        }));
    }
    for v in GpuService::pending(cx, actor)? {
        let team = cx.store.team_get(v.request.team_id)?;
        out.push(json!({
            "kind": "gpu", "team_id": team.id.0, "team": team.name, "id": v.request.id.0,
            "name": match &v.holder { HolderView::Group { label, .. } => label.clone(), HolderView::Hidden => String::new() },
            "by": v.requested_by, "at": v.request.created_at,
            "detail": gpu_request(&v, cx.now),
            "link": match &v.holder {
                HolderView::Group { id, .. } => format!("/groups/{}", id.0),
                HolderView::Hidden => format!("/teams/{}/gpus", team.id.0),
            },
        }));
    }
    Ok(out)
}
