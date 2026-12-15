//! Sync API for machines (DESIGN §4.2): Bearer team token, ETag = a hash of the content.
//!
//! The poll that finds nothing new is the common case: it costs one indexed read, and with
//! `?wait=` it is held until something changed (a long poll).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::header::{CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use portal_core::entity::{JobId, MachineToken, TeamId, UserId};
use portal_core::ports::Store;
use portal_core::service::{Cx, GpuService, HomeService, JobService, SyncService, TokenService};
use portal_core::DomainError;
use portal_types::access::NodeReport;
use portal_types::homes::HomeReport;
use portal_types::jobs::{JobAck, JobClaim, JobReport};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use super::{bearer, Api, App, AppRef, Body};

/// The longest a machine is kept waiting for news; well below its own 60 s timeout, and
/// below what proxies put up with.
const MAX_WAIT: u64 = 30;

#[derive(Deserialize, Default)]
pub struct WaitQuery {
    /// Seconds to wait while nothing differs from what the machine has (`If-None-Match`).
    wait: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Accounts,
    Nodes,
}

/// One body as the machines get it, and its tag: a hash of the content without the serial.
/// The serial goes up on every change in the team; the tag only when this body changes, so
/// a new password does not send every machine after the volume list (DESIGN §6.2).
#[derive(Clone)]
struct Pulled {
    serial: u64,
    tag: String,
    body: Arc<Vec<u8>>,
}

#[derive(Default)]
pub struct PullCache(Mutex<HashMap<(i64, Kind), Pulled>>);

fn tagged<T: Serialize>(value: &T) -> Result<(String, Vec<u8>), DomainError> {
    let bad = |e: serde_json::Error| DomainError::Internal(format!("serialize: {e}"));
    let mut json = serde_json::to_value(value).map_err(bad)?;
    let body = serde_json::to_vec(&json).map_err(bad)?;
    if let Some(o) = json.as_object_mut() {
        o.remove("serial");
    }
    let digest = Sha256::digest(serde_json::to_vec(&json).map_err(bad)?);
    let tag = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
    Ok((tag, body))
}

/// The body of `kind` for `team` as of now; built only when the serial moved.
fn current(app: &App, store: &dyn Store, team: TeamId, kind: Kind) -> Result<Pulled, DomainError> {
    let serial = SyncService::serial(store, team)?;
    let lock = || app.pulls.0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = lock().get(&(team.0, kind)).filter(|p| p.serial == serial) {
        return Ok(p.clone());
    }
    let (tag, body) = match kind {
        Kind::Accounts => tagged(&SyncService::snapshot(store, team, super::now())?)?,
        Kind::Nodes => tagged(&SyncService::nodes(store, team)?)?,
    };
    let p = Pulled {
        serial,
        tag,
        body: Arc::new(body),
    };
    lock().insert((team.0, kind), p.clone());
    Ok(p)
}

/// The machine behind the token. A storage token is for the NAS daemon's endpoints only.
fn sync_machine(store: &dyn Store, token: &str) -> Result<MachineToken, DomainError> {
    let machine = TokenService::verify(store, token)?;
    if machine.resource_id.is_some() {
        return Err(DomainError::Forbidden);
    }
    Ok(machine)
}

fn known_tag(headers: &HeaderMap) -> Option<String> {
    headers
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().trim_start_matches("W/").trim_matches('"').to_string())
}

fn deadline(wait: Option<u64>) -> Instant {
    Instant::now() + Duration::from_secs(wait.unwrap_or(0).min(MAX_WAIT))
}

/// Waits for the next change anywhere until `until`; `false` when the time is up.
async fn changed(rx: &mut tokio::sync::watch::Receiver<u64>, until: Instant) -> bool {
    let left = until.saturating_duration_since(Instant::now());
    !left.is_zero() && matches!(tokio::time::timeout(left, rx.changed()).await, Ok(Ok(())))
}

/// Compares the tag with `If-None-Match` and answers 304 or the body. With `?wait=N` a
/// machine that is up to date is answered only once something changed, or after N seconds:
/// a long poll, so a change reaches the machines within about a second (DESIGN §6.2).
async fn pull(app: &AppRef, headers: &HeaderMap, kind: Kind, wait: Option<u64>) -> Api<Response> {
    let token = bearer(headers).ok_or(DomainError::Unauthenticated)?;
    let known = known_tag(headers);
    let until = deadline(wait);
    let mut touched = false;
    loop {
        // Before looking, so a change made while looking is not missed.
        let mut rx = app.db.subscribe();
        let (app2, token2) = (app.clone(), token.clone());
        let (machine, now) = app
            .read(move |cx| {
                let machine = sync_machine(&*cx.store, &token2)?;
                let now = current(&app2, &*cx.store, machine.team_id, kind)?;
                Ok((machine, now))
            })
            .await?;
        if !touched && TokenService::needs_touch(&machine, super::now()) {
            touched = true;
            // Best effort: a failed audit timestamp must not fail the sync.
            let _ = app.write(move |cx| TokenService::touch(cx, machine.id)).await;
        }
        let etag = [(ETAG, format!("\"{}\"", now.tag))];
        if known.as_deref() != Some(now.tag.as_str()) {
            let body = (*now.body).clone();
            return Ok((etag, [(CONTENT_TYPE, "application/json")], body).into_response());
        }
        if !changed(&mut rx, until).await {
            return Ok((StatusCode::NOT_MODIFIED, etag).into_response());
        }
    }
}

/// Users and groups of the token's team. Contains shadow hashes: TLS only (§8).
pub async fn snapshot(State(app): State<AppRef>, headers: HeaderMap, Query(q): Query<WaitQuery>) -> Api<Response> {
    pull(&app, &headers, Kind::Accounts, q.wait).await
}

/// Storages and volumes of the token's team, for directories and the kernel module (§10.6).
pub async fn nodes(State(app): State<AppRef>, headers: HeaderMap, Query(q): Query<WaitQuery>) -> Api<Response> {
    pull(&app, &headers, Kind::Nodes, q.wait).await
}

#[derive(Deserialize, Default)]
pub struct WatchQuery {
    accounts: Option<String>,
    nodes: Option<String>,
    /// The tag of the access plan; agents that do not send it are not woken for it.
    access: Option<String>,
    wait: Option<u64>,
}

/// One connection for both lists: answers with the tags as soon as either differs from what
/// the machine says it has, 304 when nothing did within `wait` seconds. The machine then
/// fetches what changed (`portal-agent follow`, DESIGN §6.2).
pub async fn watch(State(app): State<AppRef>, headers: HeaderMap, Query(q): Query<WatchQuery>) -> Api<Response> {
    let token = bearer(&headers).ok_or(DomainError::Unauthenticated)?;
    let until = deadline(q.wait);
    loop {
        let mut rx = app.db.subscribe();
        let (app2, token2) = (app.clone(), token.clone());
        let asks_access = q.access.is_some();
        let (accounts, nodes, access) = app
            .read(move |cx| {
                let machine = sync_machine(&*cx.store, &token2)?;
                let a = current(&app2, &*cx.store, machine.team_id, Kind::Accounts)?;
                let n = current(&app2, &*cx.store, machine.team_id, Kind::Nodes)?;
                let access = if asks_access {
                    Some(tagged(&GpuService::plan(cx, &machine)?)?.0)
                } else {
                    None
                };
                Ok((a.tag, n.tag, access))
            })
            .await?;
        if q.accounts.as_deref() != Some(accounts.as_str())
            || q.nodes.as_deref() != Some(nodes.as_str())
            || (asks_access && q.access != access)
        {
            return Ok(Json(json!({ "accounts": accounts, "nodes": nodes, "access": access })).into_response());
        }
        if !changed(&mut rx, until).await {
            return Ok(StatusCode::NOT_MODIFIED.into_response());
        }
    }
}

// ---- homes: made when a user is made (DESIGN §6.4) ------------------------------------------

/// The homes the machine is to make; like the lists above, `?wait=N` holds a machine that has
/// them all until there are others.
pub async fn homes(State(app): State<AppRef>, headers: HeaderMap, Query(q): Query<WaitQuery>) -> Api<Response> {
    let token = bearer(&headers).ok_or(DomainError::Unauthenticated)?;
    let known = known_tag(&headers);
    let until = deadline(q.wait);
    loop {
        let mut rx = app.db.subscribe();
        let token2 = token.clone();
        let order = app
            .read(move |cx| {
                let machine = sync_machine(&*cx.store, &token2)?;
                HomeService::order(&*cx.store, machine.team_id)
            })
            .await?;
        let (tag, body) = tagged(&order)?;
        let etag = [(ETAG, format!("\"{tag}\""))];
        if known.as_deref() != Some(tag.as_str()) {
            return Ok((etag, [(CONTENT_TYPE, "application/json")], body).into_response());
        }
        if !changed(&mut rx, until).await {
            return Ok((StatusCode::NOT_MODIFIED, etag).into_response());
        }
    }
}

// ---- who may use which GPUs and mount points on the node (DESIGN §11.3) ---------------------

/// The node's access plan; `?wait=N` holds a machine that has it until it changes.
pub async fn access(State(app): State<AppRef>, headers: HeaderMap, Query(q): Query<WaitQuery>) -> Api<Response> {
    let token = bearer(&headers).ok_or(DomainError::Unauthenticated)?;
    let known = known_tag(&headers);
    let until = deadline(q.wait);
    loop {
        let mut rx = app.db.subscribe();
        let token2 = token.clone();
        let plan = app
            .read(move |cx| {
                let machine = sync_machine(&*cx.store, &token2)?;
                GpuService::plan(cx, &machine)
            })
            .await?;
        let (tag, body) = tagged(&plan)?;
        let etag = [(ETAG, format!("\"{tag}\""))];
        if known.as_deref() != Some(tag.as_str()) {
            return Ok((etag, [(CONTENT_TYPE, "application/json")], body).into_response());
        }
        if !changed(&mut rx, until).await {
            return Ok((StatusCode::NOT_MODIFIED, etag).into_response());
        }
    }
}

/// The node says what it is and which GPUs it has; the first report makes the node.
pub async fn node_report(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Body(report): Body<NodeReport>,
) -> Api<StatusCode> {
    let token = bearer(&headers);
    app.write(move |cx| {
        let machine = machine(cx, token)?;
        GpuService::report(cx, &machine, &report)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn home_report(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(user): Path<i64>,
    Body(report): Body<HomeReport>,
) -> Api<StatusCode> {
    let token = bearer(&headers);
    app.write(move |cx| {
        let machine = machine(cx, token)?;
        HomeService::report(cx, &machine, UserId(user), &report)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ---- jobs: work on the NAS a machine does for the portal (DESIGN §10.8) --------------------

fn machine(cx: &Cx<'_>, headers_token: Option<String>) -> Result<MachineToken, DomainError> {
    let token = headers_token.ok_or(DomainError::Unauthenticated)?;
    let machine = TokenService::verify(&*cx.store, &token)?;
    if machine.resource_id.is_some() {
        return Err(DomainError::Forbidden);
    }
    Ok(machine)
}

/// The next job for this machine, now running on it; 204 when there is none.
/// With `?wait=N` the machine is answered as soon as there is a job for it, or after N
/// seconds with 204.
pub async fn job_claim(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Query(q): Query<WaitQuery>,
    Body(ask): Body<JobClaim>,
) -> Api<Response> {
    let token = bearer(&headers);
    let until = deadline(q.wait);
    loop {
        let mut rx = app.db.subscribe();
        let (token, ask) = (token.clone(), ask.clone());
        let order = app
            .write(move |cx| {
                let machine = machine(cx, token)?;
                JobService::claim(cx, &machine, &ask)
            })
            .await?;
        if let Some(order) = order {
            return Ok(Json(order).into_response());
        }
        if !changed(&mut rx, until).await {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
    }
}

pub async fn job_progress(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(report): Body<JobReport>,
) -> Api<Json<JobAck>> {
    let token = bearer(&headers);
    app.write(move |cx| {
        let machine = machine(cx, token)?;
        let cancel = JobService::progress(cx, &machine, JobId(id), &report)?;
        Ok(Json(JobAck { cancel }))
    })
    .await
}

pub async fn job_finish(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(report): Body<JobReport>,
) -> Api<StatusCode> {
    let token = bearer(&headers);
    app.write(move |cx| {
        let machine = machine(cx, token)?;
        JobService::finish(cx, &machine, JobId(id), report)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
