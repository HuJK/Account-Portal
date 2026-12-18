//! Passkeys (DESIGN §8): signing in with one, and an account's own list. Binary values go
//! as base64url both ways. Like the password, only from the internal network (the gate).

use axum::extract::{Path, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use portal_core::entity::Passkey;
use portal_core::service::{Assertion, NewPasskey, PasskeyService, CHALLENGE_TTL};
use portal_core::webauthn::{b64url, unb64url, Site, ALGORITHMS};
use portal_core::DomainError;
use serde::Deserialize;
use serde_json::{json, Value};

use super::admin::session_cookie;
use super::{views, Api, AppRef, Body, Peer};
use crate::limiter::{PER_ADDRESS, PER_LOGIN};

fn site(app: &AppRef) -> Result<Site, DomainError> {
    app.settings
        .passkeys
        .clone()
        .ok_or_else(|| DomainError::NotFound("passkeys are not set up on this portal".into()))
}

fn bytes(what: &str, s: &str) -> Result<Vec<u8>, DomainError> {
    unb64url(s).ok_or_else(|| DomainError::Invalid(format!("{what} is not base64url")))
}

fn passkey(p: &Passkey) -> Value {
    json!({ "id": p.id, "name": p.name, "alg": p.alg, "transports": p.transports, "synced": p.backed_up,
            "created_at": p.created_at, "last_used_at": p.last_used_at })
}

// ---- signing in ---------------------------------------------------------------------------------

/// A challenge to sign in with: `{challenge, rp_id, origins, timeout}` (milliseconds). The
/// browser offers whichever passkeys it has for the site; `origins` are where they work.
pub async fn login_options(State(app): State<AppRef>, peer: Peer) -> Api {
    let site = site(&app)?;
    app.limiter.check(&peer.key(), PER_ADDRESS)?;
    let challenge = app.write(PasskeyService::request_options).await?;
    Ok(Json(
        json!({ "challenge": b64url(&challenge), "rp_id": site.rp_id, "origins": site.origins,
                    "timeout": CHALLENGE_TTL * 1000, "user_verification": "required" }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginReq {
    /// The credential id.
    id: String,
    client_data_json: String,
    authenticator_data: String,
    signature: String,
    #[serde(default)]
    user_handle: Option<String>,
}

/// Signs in with a passkey, as `/auth/login` with a password: the session cookie and
/// `{token, account}`. Failures count against the address as wrong passwords do.
pub async fn login(State(app): State<AppRef>, peer: Peer, Body(req): Body<LoginReq>) -> Api<Response> {
    let site = site(&app)?;
    let by_address = peer.key();
    app.limiter.check(&by_address, PER_ADDRESS)?;
    let a = Assertion {
        credential_id: bytes("id", &req.id)?,
        client_data_json: bytes("client_data_json", &req.client_data_json)?,
        authenticator_data: bytes("authenticator_data", &req.authenticator_data)?,
        signature: bytes("signature", &req.signature)?,
        user_handle: req
            .user_handle
            .filter(|h| !h.is_empty())
            .map(|h| bytes("user_handle", &h))
            .transpose()?,
    };
    match app.write(move |cx| PasskeyService::login(cx, &site, a)).await {
        Ok(login) => {
            let body = Json(json!({ "token": login.token, "account": views::account(&login.account) }));
            Ok(([(SET_COOKIE, session_cookie(&app, &login.token))], body).into_response())
        }
        Err(e) => {
            if e.0 == DomainError::Unauthenticated {
                app.limiter.fail(&by_address);
            }
            Err(e)
        }
    }
}

// ---- the account's own --------------------------------------------------------------------------

/// `{enabled, rp_id, origins, passkeys: [...]}`: `origins` are where they work, so a page
/// opened anywhere else can say where to go.
pub async fn list(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    let site = app.settings.passkeys.clone();
    app.read_as(&headers, move |cx, who| {
        let list = PasskeyService::list(cx, &who.actor)?;
        Ok(Json(json!({
            "enabled": site.is_some(),
            "rp_id": site.as_ref().map(|s| s.rp_id.clone()),
            "origins": site.as_ref().map(|s| s.origins.clone()).unwrap_or_default(),
            "passkeys": list.iter().map(passkey).collect::<Vec<_>>(),
        })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionsReq {
    password: String,
}

/// What the browser needs to make a passkey, once the password is given again: the challenge,
/// the site, the account's user handle and names, the algorithms, the passkeys it has. Wrong
/// passwords count against the account, as when changing it.
pub async fn create_options(State(app): State<AppRef>, headers: HeaderMap, Body(req): Body<OptionsReq>) -> Api {
    let site = site(&app)?;
    let who_key = app
        .read_as(&headers, |_, who| Ok(format!("password:{}", who.account.id.0)))
        .await?;
    app.limiter.check(&who_key, PER_LOGIN)?;
    let result = app
        .write_as(&headers, move |cx, who| {
            PasskeyService::creation_options(cx, &who.actor, &req.password)
        })
        .await;
    let o = match result {
        Ok(o) => {
            app.limiter.clear(&who_key);
            o
        }
        Err(e) => {
            if matches!(&e.0, DomainError::Invalid(m) if m.contains("current password")) {
                app.limiter.fail(&who_key);
            }
            return Err(e);
        }
    };
    Ok(Json(json!({
        "challenge": b64url(&o.challenge),
        "rp": { "id": site.rp_id, "name": "Account Portal" },
        "user": { "id": b64url(&o.user_id), "name": o.user_name, "display_name": o.display_name },
        "algorithms": ALGORITHMS,
        "exclude": o.exclude.iter().map(|c| b64url(c)).collect::<Vec<_>>(),
        "timeout": CHALLENGE_TTL * 1000,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateReq {
    client_data_json: String,
    attestation_object: String,
    #[serde(default)]
    transports: Vec<String>,
    #[serde(default)]
    name: String,
}

pub async fn create(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Body(req): Body<CreateReq>,
) -> Api<(StatusCode, Json<Value>)> {
    let site = site(&app)?;
    let new = NewPasskey {
        client_data_json: bytes("client_data_json", &req.client_data_json)?,
        attestation_object: bytes("attestation_object", &req.attestation_object)?,
        transports: req.transports,
        name: req.name,
    };
    app.write_as(&headers, move |cx, who| {
        let p = PasskeyService::register(cx, &who.actor, &site, new)?;
        Ok((StatusCode::CREATED, Json(passkey(&p))))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameReq {
    name: String,
}

pub async fn rename(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<RenameReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        PasskeyService::rename(cx, &who.actor, id, &req.name)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn delete(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        PasskeyService::delete(cx, &who.actor, id)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
