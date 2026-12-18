//! What a person is told and what waits for them (DESIGN §2.10).

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use portal_core::service::NoticeService;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{Api, AppRef, Body};

#[derive(Deserialize, Default)]
pub struct ListQuery {
    limit: Option<usize>,
    /// Only those older than this one, for the next page.
    before: Option<i64>,
}

/// The asker's notifications, newest first, and how many are unread.
pub async fn list(State(app): State<AppRef>, headers: HeaderMap, Query(q): Query<ListQuery>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let (items, unread) = NoticeService::list(cx, &who.actor, q.limit.unwrap_or(50), q.before)?;
        Ok(Json(json!({
            "unread": unread,
            "items": items.iter().map(|n| json!({
                "id": n.id, "kind": n.kind, "team_id": n.team_id.map(|t| t.0), "data": n.data,
                "link": n.link, "created_at": n.created_at, "read": n.read_at.is_some(),
            })).collect::<Vec<Value>>(),
        })))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ReadReq {
    /// Left out: all of them.
    ids: Option<Vec<i64>>,
}

pub async fn read(State(app): State<AppRef>, headers: HeaderMap, Body(req): Body<ReadReq>) -> Api {
    app.write_as(&headers, move |cx, who| {
        let unread = NoticeService::read(cx, &who.actor, req.ids.as_deref())?;
        Ok(Json(json!({ "unread": unread })))
    })
    .await
}

/// What waits for the asker's decision.
pub async fn todo(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, move |cx, who| {
        let items = NoticeService::todo(cx, &who.actor)?;
        let mut out: Vec<Value> = items
            .iter()
            .map(|t| {
                json!({
                    "kind": t.kind, "team_id": t.team_id.0, "team": t.team, "id": t.id, "name": t.name,
                    "by": t.by, "at": t.at, "detail": t.detail, "link": t.link,
                })
            })
            .collect();
        out.extend(super::access::todo_items(cx, &who.actor)?);
        Ok(Json(json!({ "items": out })))
    })
    .await
}

/// The two numbers for the sidebar.
pub async fn badges(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, move |cx, who| {
        let (_, unread) = NoticeService::list(cx, &who.actor, 1, None)?;
        let todo = NoticeService::todo(cx, &who.actor)?.len() + super::access::todo_items(cx, &who.actor)?.len();
        Ok(Json(json!({ "unread": unread, "todo": todo })))
    })
    .await
}

// ---- browser notifications (Web Push, DESIGN §2.10) ------------------------------------------

/// The server's public key, which a browser needs to allow its notifications.
pub async fn push_key(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    let key = crate::push::key(&app)
        .map_err(|e| super::ApiError::from(portal_core::DomainError::Internal(format!("{e:#}"))))?;
    app.read_as(&headers, move |_, _| Ok(Json(json!({ "key": key.public_key() }))))
        .await
}

#[derive(Deserialize)]
pub struct PushKeys {
    p256dh: String,
    auth: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribeReq {
    endpoint: String,
    keys: PushKeys,
    #[serde(default)]
    lang: Option<String>,
    #[serde(default)]
    origin: Option<String>,
    /// What `PushSubscription.toJSON()` also gives; not needed.
    #[serde(default, rename = "expirationTime")]
    _expiration: Option<serde_json::Value>,
}

/// This browser shows the asker's notifications from now on.
pub async fn push_subscribe(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Body(req): Body<SubscribeReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        let bad = || portal_core::DomainError::Invalid("the keys are not base64url".into());
        let p256dh = crate::push::unb64url(&req.keys.p256dh).ok_or_else(bad)?;
        let auth = crate::push::unb64url(&req.keys.auth).ok_or_else(bad)?;
        NoticeService::subscribe(
            cx,
            &who.actor,
            &req.endpoint,
            &p256dh,
            &auth,
            req.lang.as_deref().unwrap_or("zh"),
            req.origin.as_deref().unwrap_or(""),
        )?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeReq {
    endpoint: String,
}

pub async fn push_unsubscribe(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Body(req): Body<UnsubscribeReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        NoticeService::unsubscribe(cx, &who.actor, &req.endpoint)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
