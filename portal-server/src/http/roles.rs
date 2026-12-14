//! Roles in a team, and deciding on project groups that wait for approval (DESIGN §2.9, §3.1).

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use portal_core::authz::Permission;
use portal_core::entity::*;
use portal_core::service::{GroupService, RoleService};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{views, Api, AppRef, Body};

fn role(r: &Role) -> Value {
    json!({ "key": r.key, "name": r.name, "description": r.description, "builtin": r.builtin,
            "permissions": r.permissions.iter().map(|p| p.as_str()).collect::<Vec<_>>() })
}

/// The roles there are, and every permission a role can be made of.
pub async fn list(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, |cx, who| {
        let roles = RoleService::list(cx, &who.actor)?;
        Ok(Json(json!({ "roles": roles.iter().map(role).collect::<Vec<_>>(),
                        "permissions": Permission::ALL.iter().map(|p| p.as_str()).collect::<Vec<_>>() })))
    })
    .await
}

/// Who holds which role in the team: `{role key: [logins]}`.
pub async fn bindings(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let mut out = serde_json::Map::new();
        for r in RoleService::list(cx, &who.actor)? {
            out.insert(r.key, json!([]));
        }
        for (role, login) in RoleService::bindings(cx, &who.actor, TeamId(team))? {
            if let Some(Value::Array(list)) = out.get_mut(&role) {
                list.push(json!(login));
            }
        }
        Ok(Json(Value::Object(out)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldersReq {
    /// Logins of the accounts that hold the role from now on.
    accounts: Vec<String>,
}

pub async fn set(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, key)): Path<(i64, String)>,
    Body(req): Body<HoldersReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let logins = RoleService::set(cx, &who.actor, TeamId(team), &key, &req.accounts)?;
        Ok(Json(json!({ "accounts": logins })))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DecideReq {
    /// Why not, for whoever asked.
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ApproveReq {
    /// Bytes the project gets instead of what was asked for; 0: no limit.
    quota: Option<u64>,
}

pub async fn group_approve(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(group): Path<i64>,
    Body(req): Body<ApproveReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group(&GroupService::decide(
            cx,
            &who.actor,
            GroupId(group),
            true,
            "",
            req.quota,
        )?)))
    })
    .await
}

pub async fn group_reject(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(group): Path<i64>,
    Body(req): Body<DecideReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group(&GroupService::decide(
            cx,
            &who.actor,
            GroupId(group),
            false,
            &req.reason,
            None,
        )?)))
    })
    .await
}
