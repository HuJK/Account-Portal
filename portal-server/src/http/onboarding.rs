//! Getting people in: bulk import (DESIGN §5) and self-registration (§2.7).

use std::collections::BTreeMap;

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use portal_core::entity::*;
use portal_core::service::*;
use portal_core::DomainError;
use portal_types::import::{CommitRequest, ImportInput};
use serde::Deserialize;
use serde_json::{json, Value};

use super::admin::session_cookie;
use super::{bearer_or_cookie, Api, AppRef, Body, Peer};

/// Pasted text may be up to 1 MiB (§5.1); the JSON around it adds a little.
pub fn body_limit() -> DefaultBodyLimit {
    DefaultBodyLimit::max(3 << 20)
}

// ---- import -----------------------------------------------------------------------------

pub async fn preview(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(input): Body<ImportInput>,
) -> Api {
    // Nothing is stored: the commit sends the same text again (§5.3).
    app.read_as(&headers, move |cx, who| {
        Ok(Json(json!(ImportService::preview(
            cx,
            &who.actor,
            TeamId(team),
            &input
        )?)))
    })
    .await
}

pub async fn commit(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(req): Body<CommitRequest>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(json!(ImportService::commit(cx, &who.actor, TeamId(team), &req)?)))
    })
    .await
}

// ---- registration -----------------------------------------------------------------------

/// Submissions one client address may make per window.
const REGISTER_PER_ADDRESS: u32 = 10;

fn mode(m: RegistrationMode) -> &'static str {
    match m {
        RegistrationMode::Closed => "closed",
        RegistrationMode::Approval => "approval",
        RegistrationMode::Open => "open",
    }
}

pub fn request_view(r: &RegistrationRequest, team_name: Option<&str>) -> Value {
    let (status, user_id, reason) = match &r.status {
        RegistrationStatus::Pending => ("pending", None, None),
        RegistrationStatus::Approved { user_id } => ("approved", user_id.map(|u| u.0), None),
        RegistrationStatus::Rejected { reason } => ("rejected", None, Some(reason.clone())),
    };
    let mut v = json!({
        "id": r.id.0, "team_id": r.team_id.0, "login": r.login, "username": r.username,
        "status": status, "user_id": user_id, "reason": reason,
        "created_at": r.created_at, "decided_at": r.decided_at,
    });
    if let Some(name) = team_name {
        v["team"] = json!(name);
    }
    v
}

/// The form: public, so that people without an account can find out what to fill in.
pub async fn form(State(app): State<AppRef>, peer: Peer, Path(team): Path<i64>) -> Api {
    // From outside the trusted networks the applicant has to sign in elsewhere later (§8).
    let inside = app.settings.inside(peer.0);
    app.read(move |cx| {
        let f = RegistrationService::form(cx, TeamId(team))?;
        // The student / employee id has to fall inside these (DESIGN §2.6).
        let uid_ranges: Vec<[u32; 2]> = cx
            .store
            .team_ranges(f.team.id)?
            .uid_ranges()
            .iter()
            .map(|r| [r.lo(), r.hi()])
            .collect();
        Ok(Json(json!({
            "uid_ranges": uid_ranges, "trusted_network": inside,
            "team_id": f.team.id.0, "team": f.team.name, "org": f.org_name,
            "mode": mode(f.team.registration_mode), "code_required": f.code_required,
            "required": ["username", "password", "full_name", "student_id", "email"],
            "contacts": portal_types::profile::CONTACT_KEYS,
            // Public identities only, and only what the form shows (DESIGN §2.11).
            "identities": f.identities.iter().map(|i| json!({ "key": i.key, "name_zh": i.name_zh,
                "name_en": i.name_en, "description": i.description })).collect::<Vec<_>>(),
        })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyReq {
    username: String,
    password: Option<String>,
    code: Option<String>,
    full_name: String,
    #[serde(default)]
    student_id: String,
    email: String,
    #[serde(default)]
    phone: String,
    /// `line_id`, `line_display_name`, `facebook_id`, `telegram_id`, `whatsapp_id`.
    #[serde(default)]
    contacts: BTreeMap<String, String>,
    #[serde(default)]
    note: String,
    /// Keys of public identities to ask for.
    #[serde(default)]
    identities: Vec<String>,
}

/// Applies. With a session the request is filed for that account; without one the account
/// is created (login = username) and the applicant is logged in to it. From outside the
/// trusted networks (§8) a session is neither used nor made: that applicant signs in later
/// from inside.
pub async fn apply(
    State(app): State<AppRef>,
    headers: HeaderMap,
    peer: Peer,
    Path(team): Path<i64>,
    Body(req): Body<ApplyReq>,
) -> Api<Response> {
    let key = format!("register:{}", peer.key());
    app.limiter.check(&key, REGISTER_PER_ADDRESS)?;
    app.limiter.fail(&key);
    let inside = app.settings.inside(peer.0);
    let token = bearer_or_cookie(&headers).filter(|_| inside);
    let password = req.password.clone();
    let submitted = app
        .write(move |cx| {
            let actor = match token {
                Some(t) => AuthService::actor(&*cx.store, &t, cx.now).ok().map(|(a, _)| a),
                None => None,
            };
            let application = Application {
                username: req.username,
                password: if actor.is_some() { None } else { req.password },
                code: req.code,
                full_name: req.full_name,
                student_id: req.student_id,
                email: req.email,
                phone: req.phone,
                contacts: req.contacts,
                note: req.note,
                identities: req.identities,
            };
            RegistrationService::submit(cx, actor.as_ref(), TeamId(team), application)
        })
        .await?;
    let body = json!({
        "request": request_view(&submitted.request, None),
        "user_id": submitted.user.as_ref().map(|u| u.id.0),
        "new_account": submitted.new_account,
    });
    if !submitted.new_account || !inside {
        return Ok((StatusCode::CREATED, Json(body)).into_response());
    }
    // Log the new account in, so the applicant can follow the request.
    let login = submitted.request.login.clone();
    let password = password.unwrap_or_default();
    let session = app.write(move |cx| AuthService::login(cx, &login, &password)).await?;
    Ok((
        StatusCode::CREATED,
        [(SET_COOKIE, session_cookie(&app, &session.token))],
        Json(body),
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct ListQuery {
    /// `pending` (default) or `all`.
    #[serde(default)]
    status: Option<String>,
}

pub async fn queue(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Query(q): Query<ListQuery>,
) -> Api {
    let pending_only = !matches!(q.status.as_deref(), Some("all"));
    app.read_as(&headers, move |cx, who| {
        let list = RegistrationService::list(cx, &who.actor, TeamId(team), pending_only)?;
        Ok(Json(Value::Array(
            list.iter()
                .map(|r| {
                    let mut v = request_view(r, None);
                    v["detail"] = r.detail.clone();
                    v
                })
                .collect(),
        )))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
pub enum Decision {
    Approve,
    Reject,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideReq {
    action: Decision,
    username: Option<String>,
    uid: Option<u32>,
    #[serde(default)]
    reason: String,
}

pub async fn decide(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, id)): Path<(i64, i64)>,
    Body(req): Body<DecideReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let request = cx.store.registration_get(RegistrationId(id))?;
        if request.team_id.0 != team {
            return Err(DomainError::NotFound(format!("registration request {id} in team {team}")));
        }
        match req.action {
            Decision::Approve => {
                let user = RegistrationService::approve(
                    cx,
                    &who.actor,
                    RegistrationId(id),
                    Approval {
                        username: req.username.filter(|u| !u.trim().is_empty()),
                        uid: req.uid,
                    },
                )?;
                Ok(Json(json!({ "status": "approved", "user_id": user.id.0, "username": user.username.as_str(), "uid": user.uid.0 })))
            }
            Decision::Reject => {
                RegistrationService::reject(cx, &who.actor, RegistrationId(id), &req.reason)?;
                Ok(Json(json!({ "status": "rejected" })))
            }
        }
    })
    .await
}
