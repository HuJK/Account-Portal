//! Sync API for machines (DESIGN §4.2): Bearer team token, ETag = team serial.
//!
//! The poll that finds nothing new is the common case and costs two indexed reads.

use axum::extract::{Path, State};
use axum::http::header::{ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use portal_core::entity::{JobId, MachineToken, TeamId};
use portal_core::ports::Store;
use portal_core::service::{Cx, JobService, SyncService, TokenService};
use portal_core::DomainError;
use portal_types::jobs::{JobAck, JobClaim, JobReport};
use serde::Serialize;

use super::{bearer, Api, AppRef, Body};

enum Pulled<T> {
    NotModified,
    Fresh(T),
}

/// Checks the token, compares the serial with `If-None-Match`, and builds the body only
/// when it differs. All in one read transaction, so body and ETag belong together.
async fn pull<T, F>(app: &AppRef, headers: &HeaderMap, build: F) -> Api<Response>
where
    T: Serialize + Send + 'static,
    F: FnOnce(&dyn Store, TeamId) -> Result<T, DomainError> + Send + 'static,
{
    let token = bearer(headers).ok_or(DomainError::Unauthenticated)?;
    let known = headers
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().trim_start_matches("W/").trim_matches('"').to_string());
    let (machine, serial, pulled): (MachineToken, u64, Pulled<T>) = app
        .read(move |cx| {
            let machine = TokenService::verify(&*cx.store, &token)?;
            // A storage token is for the NAS daemon's endpoints only.
            if machine.resource_id.is_some() {
                return Err(DomainError::Forbidden);
            }
            let serial = SyncService::serial(&*cx.store, machine.team_id)?;
            let pulled = if known.as_deref() == Some(serial.to_string().as_str()) {
                Pulled::NotModified
            } else {
                Pulled::Fresh(build(&*cx.store, machine.team_id)?)
            };
            Ok((machine, serial, pulled))
        })
        .await?;
    if TokenService::needs_touch(&machine, super::now()) {
        // Best effort: a failed audit timestamp must not fail the sync.
        let _ = app.write(move |cx| TokenService::touch(cx, machine.id)).await;
    }
    let etag = [(ETAG, format!("\"{serial}\""))];
    Ok(match pulled {
        Pulled::NotModified => (StatusCode::NOT_MODIFIED, etag).into_response(),
        Pulled::Fresh(body) => (etag, Json(body)).into_response(),
    })
}

/// Users and groups of the token's team. Contains shadow hashes: TLS only (§8).
pub async fn snapshot(State(app): State<AppRef>, headers: HeaderMap) -> Api<Response> {
    pull(&app, &headers, SyncService::snapshot).await
}

/// Storages and volumes of the token's team, for directories and the kernel module (§10.6).
pub async fn nodes(State(app): State<AppRef>, headers: HeaderMap) -> Api<Response> {
    pull(&app, &headers, SyncService::nodes).await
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
pub async fn job_claim(State(app): State<AppRef>, headers: HeaderMap, Body(ask): Body<JobClaim>) -> Api<Response> {
    let token = bearer(&headers);
    let order = app
        .write(move |cx| {
            let machine = machine(cx, token)?;
            JobService::claim(cx, &machine, &ask)
        })
        .await?;
    Ok(match order {
        Some(order) => Json(order).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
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
