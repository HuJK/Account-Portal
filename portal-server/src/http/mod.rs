//! Route table (DESIGN §4, §10.6). Handlers stay thin: parse the DTO, find out who is
//! asking, call a service inside one transaction, turn the result into JSON. The mapping
//! from `DomainError` to a status code is written once, here (§9.3).
//!
//! Ids in paths are the numeric ids the API returned earlier. People are named by username
//! in request bodies, accounts by login.

mod access;
mod admin;
mod drafts;
mod files;
mod gate;
mod install;
mod notices;
mod onboarding;
mod passkeys;
mod people;
mod quota;
mod roles;
mod storage;
mod sync;
mod views;
mod web;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, FromRequest, FromRequestParts, Request};
use axum::http::header::{AUTHORIZATION, COOKIE, RETRY_AFTER};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post, put};
use axum::{Json, Router};
use portal_core::authz::Actor;
use portal_core::entity::Account;
use portal_core::service::{AuthService, Cx};
use portal_core::DomainError;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;

use crate::crypt::{Libxcrypt, OsRandom};
use crate::db::Db;
use crate::limiter::Limiter;
use crate::store::SqliteStore;

pub const SESSION_COOKIE: &str = "portal_session";

pub use gate::Networks;

pub struct Settings {
    /// `Secure` on the session cookie. Off only for plain-HTTP testing.
    pub secure_cookies: bool,
    /// Take the client address from `X-Forwarded-For` (the server sits behind a proxy).
    pub trust_proxy: bool,
    /// Where signing in is allowed; elsewhere only the registration form is open (§8).
    /// `None`: everywhere.
    pub trusted: Option<Networks>,
    /// `https://portal.example.edu`: where a browser notification leads (§2.10). `None`:
    /// where the page was when the browser was allowed.
    pub public_url: Option<String>,
    /// Where passkeys are used (DESIGN §8); `None`: not at all.
    pub passkeys: Option<portal_core::webauthn::Site>,
}

impl Settings {
    /// Whether a request from `ip` may do more than register.
    pub fn inside(&self, ip: Option<IpAddr>) -> bool {
        self.trusted.as_ref().is_none_or(|n| n.admit(ip))
    }
}

pub struct App {
    pub db: Db,
    pub crypt: Libxcrypt,
    pub random: OsRandom,
    pub limiter: Limiter,
    pub settings: Settings,
    /// Questions about directories of the NAS on their way to a machine (§10.10).
    pub files: files::FileDesk,
    /// What the machines fetch, built once per team serial (§6.2).
    pub pulls: sync::PullCache,
}

pub type AppRef = Arc<App>;
pub type Api<T = Json<serde_json::Value>> = Result<T, ApiError>;

/// The authenticated caller of a Management API request.
pub struct Who {
    pub actor: Actor,
    pub account: Account,
    /// The session token as presented.
    pub token: String,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl App {
    pub fn new(db: Db, settings: Settings) -> AppRef {
        Arc::new(Self {
            db,
            crypt: Libxcrypt::default(),
            random: OsRandom,
            limiter: Limiter::new(Duration::from_secs(300)),
            settings,
            files: files::FileDesk::default(),
            pulls: sync::PullCache::default(),
        })
    }

    pub fn cx<'a>(&'a self, store: &'a mut SqliteStore<'_>) -> Cx<'a> {
        Cx {
            store,
            hasher: &self.crypt,
            verifier: &self.crypt,
            signatures: &crate::passkey::RingSignatures,
            random: &self.random,
            now: now(),
        }
    }

    async fn blocking<T, F>(self: &Arc<Self>, f: F) -> Api<T>
    where
        T: Send + 'static,
        F: FnOnce(&App) -> Result<T, DomainError> + Send + 'static,
    {
        let app = self.clone();
        tokio::task::spawn_blocking(move || f(&app))
            .await
            .map_err(|e| ApiError(DomainError::Internal(format!("handler task: {e}"))))?
            .map_err(ApiError)
    }

    /// One write transaction without a session (login, machine endpoints).
    pub async fn write<T, F>(self: &Arc<Self>, f: F) -> Api<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Cx<'_>) -> Result<T, DomainError> + Send + 'static,
    {
        self.blocking(move |app| app.db.write(|store| f(&mut app.cx(store))))
            .await
    }

    pub async fn read<T, F>(self: &Arc<Self>, f: F) -> Api<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Cx<'_>) -> Result<T, DomainError> + Send + 'static,
    {
        self.blocking(move |app| app.db.read(|store| f(&mut app.cx(store))))
            .await
    }

    /// One write transaction on behalf of the session in `headers`. The caller's roles are
    /// read inside the same transaction they are used in.
    pub async fn write_as<T, F>(self: &Arc<Self>, headers: &HeaderMap, f: F) -> Api<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Cx<'_>, &Who) -> Result<T, DomainError> + Send + 'static,
    {
        let token = session_token(headers);
        self.write(move |cx| f(cx, &who(cx, token)?)).await
    }

    pub async fn read_as<T, F>(self: &Arc<Self>, headers: &HeaderMap, f: F) -> Api<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Cx<'_>, &Who) -> Result<T, DomainError> + Send + 'static,
    {
        let token = session_token(headers);
        self.read(move |cx| f(cx, &who(cx, token)?)).await
    }
}

fn who(cx: &Cx<'_>, token: Option<String>) -> Result<Who, DomainError> {
    let token = token.ok_or(DomainError::Unauthenticated)?;
    let (actor, account) = AuthService::actor(&*cx.store, &token, cx.now)?;
    Ok(Who { actor, account, token })
}

/// `Authorization: Bearer …`, if any.
pub fn bearer(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?;
    Some(token.trim().to_string()).filter(|t| !t.is_empty())
}

/// The session: a bearer token for scripts, the cookie for browsers.
pub(super) fn bearer_or_cookie(headers: &HeaderMap) -> Option<String> {
    session_token(headers)
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    bearer(headers).or_else(|| {
        headers
            .get_all(COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(name, _)| *name == SESSION_COOKIE)
            .map(|(_, value)| value.to_string())
    })
}

/// The address a request came from, for attempt counting.
pub struct Peer(pub Option<IpAddr>);

impl FromRequestParts<AppRef> for Peer {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, app: &AppRef) -> Result<Self, Self::Rejection> {
        let direct = parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
        if app.settings.trust_proxy {
            // The right-most entry is the one our own proxy appended.
            let forwarded = parts
                .headers
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit(',').next())
                .and_then(|v| v.trim().parse().ok());
            if forwarded.is_some() {
                return Ok(Peer(forwarded));
            }
        }
        Ok(Peer(direct))
    }
}

impl Peer {
    pub fn key(&self) -> String {
        match self.0 {
            Some(ip) => format!("ip:{ip}"),
            None => "ip:unknown".into(),
        }
    }
}

/// A JSON request body. Malformed input is reported in the same shape as every other error.
pub struct Body<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(Body(v)),
            Err(e) => Err(ApiError(DomainError::Invalid(match e {
                JsonRejection::MissingJsonContentType(_) => "expected Content-Type: application/json".into(),
                other => other.body_text(),
            }))),
        }
    }
}

/// For PATCH: tells "absent" (`None`) from "set to null" (`Some(None)`).
pub fn nullable<'de, T, D>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// The single `DomainError` → HTTP mapping.
#[derive(Debug)]
pub struct ApiError(pub DomainError);

impl From<DomainError> for ApiError {
    fn from(e: DomainError) -> Self {
        Self(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            DomainError::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            DomainError::Unauthenticated => StatusCode::UNAUTHORIZED,
            DomainError::Forbidden => StatusCode::FORBIDDEN,
            DomainError::NotFound(_) => StatusCode::NOT_FOUND,
            DomainError::Conflict(_) => StatusCode::CONFLICT,
            DomainError::TooManyRequests { .. } => StatusCode::TOO_MANY_REQUESTS,
            DomainError::Unimplemented(_) => StatusCode::NOT_IMPLEMENTED,
            DomainError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if let DomainError::Internal(detail) = &self.0 {
            // The cause stays on the server; the client only learns that it was our fault.
            eprintln!("portal-server: internal error: {detail}");
        }
        let body = Json(json!({ "error": self.0.to_string() }));
        match self.0 {
            DomainError::TooManyRequests { retry_after } => {
                (status, [(RETRY_AFTER, retry_after.to_string())], body).into_response()
            }
            _ => (status, body).into_response(),
        }
    }
}

async fn todo() -> Response {
    ApiError(DomainError::Unimplemented("this endpoint")).into_response()
}

pub fn router(app: AppRef) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(web::routes())
        .merge(install::routes())
        .nest("/api/v1", management())
        .nest("/sync/v1", machines())
        .with_state(app.clone())
        .layer(axum::middleware::from_fn_with_state(app, gate::gate))
}

/// Management API: session cookie or bearer session token, RBAC enforced by the services.
fn management() -> Router<AppRef> {
    Router::new()
        // auth and self service
        .route("/auth/login", post(admin::login))
        .route("/auth/logout", post(admin::logout))
        .route("/auth/passkey/options", post(passkeys::login_options))
        .route("/auth/passkey/login", post(passkeys::login))
        .route("/me/passkeys", get(passkeys::list).post(passkeys::create))
        .route("/me/passkeys/options", post(passkeys::create_options))
        .route(
            "/me/passkeys/{passkey}",
            axum::routing::patch(passkeys::rename).delete(passkeys::delete),
        )
        .route("/me", get(admin::me).patch(admin::me_update))
        .route("/install", get(install::info))
        .route("/me/password", put(admin::me_password))
        .route("/me/ssh-keys", get(admin::me_keys).post(admin::me_key_add))
        .route("/me/ssh-keys/{key}", axum::routing::delete(admin::me_key_delete))
        .route("/me/volumes", get(storage::my_volumes))
        .route("/me/notifications", get(notices::list))
        .route("/push/key", get(notices::push_key))
        .route(
            "/me/push",
            put(notices::push_subscribe).delete(notices::push_unsubscribe),
        )
        .route("/me/notifications/read", post(notices::read))
        .route("/me/todo", get(notices::todo))
        .route("/me/badges", get(notices::badges))
        .route("/me/identities", get(access::mine))
        // identities (DESIGN §2.11)
        .route("/orgs/{org}/identities", get(access::list).post(access::create))
        .route("/orgs/{org}/identity-range", put(access::set_range))
        .route("/orgs/{org}/default-identity", put(access::set_default))
        .route(
            "/identities/{identity}",
            get(access::get).patch(access::update).delete(access::delete),
        )
        .route("/identities/{identity}/admins", put(access::set_admins))
        .route("/identities/{identity}/members", get(access::members))
        .route(
            "/identities/{identity}/members/{login}",
            put(access::put_member).delete(access::remove_member),
        )
        .route(
            "/identities/{identity}/requests",
            get(access::requests).post(access::ask),
        )
        .route("/identity-requests/{request}", axum::routing::delete(access::withdraw))
        .route("/identity-requests/{request}/approve", post(access::approve))
        .route("/identity-requests/{request}/reject", post(access::reject))
        // compute nodes and GPUs (DESIGN §11)
        .route("/teams/{team}/nodes", get(access::nodes))
        .route("/teams/{team}/gpu-settings", put(access::settings))
        .route("/nodes/{node}", axum::routing::patch(access::node_update))
        .route("/nodes/{node}/schedule", get(access::schedule))
        .route("/teams/{team}/servers", get(access::servers))
        .route("/nodes/{node}/host-groups", put(access::host_groups_own))
        .route("/nodes/{node}/host-groups/{key}", put(access::host_group_set))
        .route("/gpus/{gpu}", axum::routing::patch(access::gpu_update))
        .route(
            "/groups/{group}/plans",
            get(access::group_requests).post(access::group_request),
        )
        .route("/groups/{group}/plans/check", post(access::group_request_check))
        .route("/plans/{plan}", axum::routing::patch(access::plan_update))
        .route("/plans/{plan}/check", post(access::plan_update_check))
        .route("/plans/{plan}/approve", post(access::gpu_approve))
        .route("/plans/{plan}/reject", post(access::gpu_reject))
        .route("/plans/{plan}/withdraw", post(access::gpu_withdraw))
        .route("/plans/{plan}/end", post(access::gpu_release))
        // accounts (system admin)
        .route("/accounts", get(admin::accounts).post(admin::account_create))
        .route(
            "/accounts/{account}",
            axum::routing::patch(admin::account_update).delete(admin::account_delete),
        )
        .route("/accounts/{account}/password", put(admin::account_password))
        // self registration (§2.7)
        .route("/register/{team}", get(onboarding::form).post(onboarding::apply))
        .route("/teams/{team}/registrations", get(onboarding::queue))
        .route("/teams/{team}/registrations/{id}", post(onboarding::decide))
        // orgs and teams
        .route("/orgs", get(admin::orgs).post(admin::org_create))
        .route(
            "/orgs/{org}",
            axum::routing::patch(admin::org_rename).delete(admin::org_delete),
        )
        .route("/orgs/{org}/admins", get(admin::org_admins).put(admin::org_set_admins))
        .route("/orgs/{org}/teams", get(admin::teams).post(admin::team_create))
        .route(
            "/teams/{team}",
            get(admin::team_get)
                .patch(admin::team_update)
                .delete(admin::team_delete),
        )
        .route("/teams/{team}/notes", put(admin::team_notes))
        .route(
            "/teams/{team}/admins",
            get(admin::team_admins).put(admin::team_set_admins),
        )
        // users
        .route("/teams/{team}/users", get(people::users).post(people::user_create))
        .route("/teams/{team}/users/bulk", post(people::users_bulk))
        .route(
            "/teams/{team}/users/{user}",
            get(people::user_get)
                .patch(people::user_update)
                .delete(people::user_delete),
        )
        .route("/teams/{team}/users/{user}/home", post(people::user_home))
        .route("/teams/{team}/users/{user}/password", put(people::user_password))
        .route("/teams/{team}/users/{user}/host-groups", put(people::user_host_groups))
        .route("/teams/{team}/users/{user}/account", put(people::user_account))
        .route(
            "/teams/{team}/users/{user}/ssh-keys",
            get(people::user_keys).post(people::user_key_add),
        )
        .route(
            "/teams/{team}/users/{user}/ssh-keys/{key}",
            axum::routing::delete(people::user_key_delete),
        )
        // groups
        .route("/teams/{team}/groups", get(people::groups).post(people::group_create))
        .route(
            "/groups/{group}",
            get(people::group_get)
                .patch(people::group_update)
                .delete(people::group_delete),
        )
        // project drafts (DESIGN §2.9)
        .route("/teams/{team}/drafts", get(drafts::list).post(drafts::create))
        .route(
            "/drafts/{draft}",
            get(drafts::get).patch(drafts::update).delete(drafts::delete),
        )
        .route("/drafts/{draft}/members", put(drafts::members))
        .route("/drafts/{draft}/volumes", post(drafts::add_volume))
        .route(
            "/drafts/{draft}/volumes/{volume}",
            axum::routing::patch(drafts::rename_volume).delete(drafts::remove_volume),
        )
        .route("/drafts/{draft}/submit", post(drafts::submit))
        .route("/drafts/{draft}/withdraw", post(drafts::withdraw))
        .route("/drafts/{draft}/create", post(drafts::create_now))
        .route("/drafts/{draft}/approve", post(drafts::approve))
        .route("/drafts/{draft}/reject", post(drafts::reject))
        .route("/roles", get(roles::list))
        .route("/teams/{team}/roles", get(roles::bindings))
        .route("/teams/{team}/roles/{role}", put(roles::set))
        .route("/groups/{group}/members", put(people::group_members))
        .route("/groups/{group}/invitations", post(people::group_invite))
        .route(
            "/groups/{group}/invitations/{username}",
            axum::routing::delete(people::group_uninvite),
        )
        .route("/me/invitations", get(people::my_invitations))
        .route("/me/invitations/{group}/accept", post(people::invitation_accept))
        .route("/me/invitations/{group}/decline", post(people::invitation_decline))
        .route("/groups/{group}/admins", put(people::group_admins))
        .route("/groups/{group}/planners", put(people::group_planners))
        .route("/groups/{group}/owner", put(people::group_owner))
        .route("/groups/{group}/parent", put(people::group_parent))
        // generic resources (§2.4 invariant 8): not started
        .route("/resources", any(todo))
        // machine tokens
        .route("/teams/{team}/tokens", get(people::tokens).post(people::token_issue))
        .route(
            "/teams/{team}/tokens/{token}",
            axum::routing::delete(people::token_revoke),
        )
        // bulk import (§5)
        .route(
            "/teams/{team}/import/preview",
            post(onboarding::preview).layer(onboarding::body_limit()),
        )
        .route(
            "/teams/{team}/import/commit",
            post(onboarding::commit).layer(onboarding::body_limit()),
        )
        // storage (§10.6)
        .route(
            "/teams/{team}/storages",
            get(storage::storages).post(storage::storage_register),
        )
        .route(
            "/storages/{storage}",
            get(storage::storage_get)
                .patch(storage::storage_update)
                .delete(storage::storage_delete),
        )
        .route("/storages/{storage}/tokens", post(storage::storage_token))
        .route("/teams/{team}/mounts", get(storage::mounts).post(storage::mount_add))
        .route(
            "/mounts/{mount}",
            axum::routing::delete(storage::mount_remove).patch(access::mount_update),
        )
        .route("/mounts/{mount}/files", get(files::list))
        .route(
            "/mounts/{mount}/quotas",
            get(quota::get).patch(quota::configure).put(quota::set),
        )
        .route("/me/quotas", get(quota::mine))
        .route("/teams/{team}/usage", get(quota::team))
        .route("/mounts/{mount}/usage", get(quota::mount_usage))
        .route("/mounts/{mount}/usage/rows", get(quota::usage_rows))
        .route("/groups/{group}/usage", get(quota::group_usage))
        .route("/volume-templates", get(storage::templates))
        .route(
            "/volume-templates/{key}",
            put(storage::template_put).delete(storage::template_delete),
        )
        .route(
            "/storages/{storage}/volumes",
            get(storage::volume_list).post(storage::volume_create),
        )
        .route(
            "/volumes/{volume}/pin",
            put(storage::volume_pin).delete(storage::volume_unpin),
        )
        .route("/groups/{group}/volumes", get(storage::volumes))
        .route(
            "/volumes/{volume}",
            get(storage::volume_get)
                .patch(storage::volume_update)
                .delete(storage::volume_archive),
        )
        .route("/volumes/{volume}/children", post(storage::volume_child))
        .route("/volumes/{volume}/restore", post(storage::volume_restore))
        .route("/volumes/{volume}/rename", post(storage::volume_rename))
        .route("/volumes/{volume}/remove", post(storage::volume_remove))
        .route("/volumes/{volume}/purge", post(storage::volume_purge))
        .route(
            "/volumes/{volume}/jobs",
            get(storage::volume_jobs).post(storage::volume_job_request),
        )
        .route("/jobs/{job}", axum::routing::delete(storage::job_cancel))
        .route("/audit", get(admin::audit))
}

/// Sync API: machines, Bearer token, ETag = team serial.
fn machines() -> Router<AppRef> {
    Router::new()
        .route("/snapshot", get(sync::snapshot))
        .route("/nodes", get(sync::nodes))
        .route("/watch", get(sync::watch))
        .route("/homes", get(sync::homes))
        .route("/access", get(sync::access))
        .route("/node", post(sync::node_report))
        .route("/homes/{user}", post(sync::home_report))
        .route("/quotas", get(quota::orders))
        .route("/quotas/{mount}", post(quota::report))
        .route("/files/claim", post(files::claim))
        .route("/files/{id}", post(files::answer))
        .route("/jobs/claim", post(sync::job_claim))
        .route("/jobs/{job}/progress", post(sync::job_progress))
        .route("/jobs/{job}/finish", post(sync::job_finish))
        // for portal-nasd: work item STO-05
        .route("/storage", get(todo))
        .route("/storage/status", post(todo))
}
