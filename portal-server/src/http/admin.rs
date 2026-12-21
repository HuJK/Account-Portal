//! Login, self service, accounts, orgs, teams and the audit log.

use axum::extract::{Path, Query, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use portal_core::authz::{authorize, Action, TeamScope};
use portal_core::entity::*;
use portal_core::ports::AuditFilter;
use portal_core::service::*;
use portal_core::DomainError;
use serde::Deserialize;
use serde_json::{json, Value};

use super::views::{self, Detail};
use super::{nullable, Api, AppRef, Body, Peer, Who, SESSION_COOKIE};
use crate::limiter::{PER_ADDRESS, PER_LOGIN};

// ---- auth -------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginReq {
    login: String,
    password: String,
}

/// A session cookie for a fresh login.
pub(super) fn session_cookie(app: &AppRef, token: &str) -> String {
    cookie(app, token, SESSION_TTL)
}

fn cookie(app: &AppRef, value: &str, max_age: i64) -> String {
    let secure = if app.settings.secure_cookies { "; Secure" } else { "" };
    format!("{SESSION_COOKIE}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}")
}

pub async fn login(State(app): State<AppRef>, peer: Peer, Body(req): Body<LoginReq>) -> Api<Response> {
    let by_address = peer.key();
    let by_login = format!("login:{}", req.login.trim().to_ascii_lowercase());
    app.limiter.check(&by_address, PER_ADDRESS)?;
    app.limiter.check(&by_login, PER_LOGIN)?;
    match app
        .write(move |cx| AuthService::login(cx, &req.login, &req.password))
        .await
    {
        Ok(login) => {
            app.limiter.clear(&by_login);
            let body = Json(json!({ "token": login.token, "account": views::account(&login.account) }));
            Ok(([(SET_COOKIE, cookie(&app, &login.token, SESSION_TTL))], body).into_response())
        }
        Err(e) => {
            if e.0 == DomainError::Unauthenticated {
                app.limiter.fail(&by_address);
                app.limiter.fail(&by_login);
            }
            Err(e)
        }
    }
}

pub async fn logout(State(app): State<AppRef>, headers: HeaderMap) -> Api<Response> {
    app.write_as(&headers, |cx, who| AuthService::logout(cx, &who.token))
        .await?;
    Ok(([(SET_COOKIE, cookie(&app, "", 0))], StatusCode::NO_CONTENT).into_response())
}

// ---- self service -----------------------------------------------------------------------

#[derive(Deserialize)]
pub struct UserQuery {
    /// Which of the caller's users; may be left out when there is exactly one.
    user: Option<i64>,
}

fn my_user(who: &Who, wanted: Option<i64>) -> Result<UserId, DomainError> {
    match (wanted, who.actor.posix_users.as_slice()) {
        (Some(id), users) if users.iter().any(|(_, u)| u.0 == id) => Ok(UserId(id)),
        (Some(id), _) => Err(DomainError::NotFound(format!("user {id}"))),
        (None, [(_, only)]) => Ok(*only),
        (None, []) => Err(DomainError::NotFound("this account has no user".into())),
        (None, _) => Err(DomainError::Invalid(
            "this account has several users: name one with ?user=<id>".into(),
        )),
    }
}

pub async fn me(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, |cx, who| {
        let users = SelfService::users(cx, &who.actor)?;
        let mut registrations = Vec::new();
        for r in RegistrationService::mine(cx, &who.actor)? {
            let team = cx.store.team_get(r.team_id)?.name;
            registrations.push(super::onboarding::request_view(&r, Some(&team)));
        }
        Ok(Json(json!({
            "registrations": registrations,
            "account": views::account(&who.account),
            "org_admin_of": who.actor.org_admin_of.iter().map(|o| o.0).collect::<Vec<_>>(),
            "team_admin_of": who.actor.team_admin_of.iter().map(|t| t.0).collect::<Vec<_>>(),
            "users": users.iter().map(|u| views::user(u, Detail::Own)).collect::<Vec<_>>(),
            // Group roles of those users, so a client can tell what it may offer.
            "owner_of": who.actor.owner_of.iter().map(|g| g.0).collect::<Vec<_>>(),
            "admin_of": who.actor.admin_of.iter().map(|g| g.0).collect::<Vec<_>>(),
            "member_of": who.actor.member_of.iter().map(|g| g.0).collect::<Vec<_>>(),
            "plans_of": who.actor.plans_of.iter().map(|g| g.0).collect::<Vec<_>>(),
            // What the account's roles let it do, per team id (DESIGN §3.1).
            "team_perms": who.actor.team_perms.iter()
                .map(|(t, ps)| (t.0.to_string(), ps.iter().map(|p| p.as_str()).collect::<Vec<_>>()))
                .collect::<std::collections::BTreeMap<_, _>>(),
            // Identities held now, and those whose members the account manages (DESIGN §2.11).
            "identities": who.actor.identities.iter()
                .filter(|(_, until)| until.is_none_or(|u| cx.now < u))
                .map(|(i, _)| i.0)
                .chain(who.actor.default_identities.iter().map(|i| i.0))
                .collect::<std::collections::BTreeSet<_>>(),
            "identity_admin_of": who.actor.identity_admin_of.iter().map(|i| i.0).collect::<Vec<_>>(),
        })))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ProfileReq {
    full_name: Option<String>,
    student_id: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    extra: Option<Value>,
}

impl ProfileReq {
    pub fn patch(self) -> ProfilePatch {
        ProfilePatch {
            full_name: self.full_name,
            student_id: self.student_id,
            email: self.email,
            phone: self.phone,
            extra: self.extra,
        }
    }
}

pub async fn me_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Query(q): Query<UserQuery>,
    Body(req): Body<ProfileReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let user = SelfService::update_profile(cx, &who.actor, my_user(who, q.user)?, req.patch())?;
        Ok(Json(views::user(&user, Detail::Own)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangePasswordReq {
    old_password: String,
    new_password: String,
}

pub async fn me_password(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Body(req): Body<ChangePasswordReq>,
) -> Api<StatusCode> {
    // Counted per account: the session proves who is asking, the old password is what is guessed.
    let who_key = app
        .read_as(&headers, |_, who| Ok(format!("password:{}", who.account.id.0)))
        .await?;
    app.limiter.check(&who_key, PER_LOGIN)?;
    let result = app
        .write_as(&headers, move |cx, who| {
            SelfService::change_password(cx, &who.actor, &req.old_password, &req.new_password, Some(&who.token))
        })
        .await;
    match result {
        Ok(()) => {
            app.limiter.clear(&who_key);
            Ok(StatusCode::NO_CONTENT)
        }
        Err(e) => {
            if matches!(&e.0, DomainError::Invalid(m) if m.contains("current password")) {
                app.limiter.fail(&who_key);
            }
            Err(e)
        }
    }
}

pub async fn me_keys(State(app): State<AppRef>, headers: HeaderMap, Query(q): Query<UserQuery>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let keys = SelfService::ssh_keys(cx, &who.actor, my_user(who, q.user)?)?;
        Ok(Json(keys.iter().map(views::ssh_key).collect()))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyReq {
    pub key: String,
}

pub async fn me_key_add(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Query(q): Query<UserQuery>,
    Body(req): Body<KeyReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let key = SelfService::add_ssh_key(cx, &who.actor, my_user(who, q.user)?, &req.key)?;
        Ok((StatusCode::CREATED, Json(views::ssh_key(&key))))
    })
    .await
}

pub async fn me_key_delete(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(key): Path<i64>,
    Query(q): Query<UserQuery>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        SelfService::delete_ssh_key(cx, &who.actor, my_user(who, q.user)?, key)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ---- accounts ---------------------------------------------------------------------------

pub async fn accounts(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, |cx, who| {
        Ok(Json(views::accounts(&AccountService::list(cx, &who.actor)?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountReq {
    login: String,
    password: Option<String>,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    is_system_admin: bool,
}

pub async fn account_create(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Body(req): Body<AccountReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let account = AccountService::create(
            cx,
            &who.actor,
            NewAccount {
                login: req.login,
                password: req.password,
                display_name: req.display_name,
                is_system_admin: req.is_system_admin,
            },
        )?;
        Ok((StatusCode::CREATED, Json(views::account(&account))))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountPatchReq {
    display_name: Option<String>,
    is_system_admin: Option<bool>,
    /// Disable the account, or enable it again (DESIGN §2.1).
    disabled: Option<bool>,
}

pub async fn account_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<AccountPatchReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let mut a = AccountService::update(cx, &who.actor, AccountId(id), req.display_name, req.is_system_admin)?;
        if let Some(disabled) = req.disabled {
            a = AccountService::set_disabled(cx, &who.actor, AccountId(id), disabled)?;
        }
        Ok(Json(views::account(&a)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasswordReq {
    pub password: String,
    /// Remove the account's passkeys too (DESIGN §8).
    #[serde(default)]
    pub revoke_passkeys: bool,
}

pub async fn account_password(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<PasswordReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        AccountService::set_password(cx, &who.actor, AccountId(id), &req.password, req.revoke_passkeys)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn account_delete(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        AccountService::delete(cx, &who.actor, AccountId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ---- orgs -------------------------------------------------------------------------------

pub async fn orgs(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, |cx, who| {
        Ok(Json(OrgService::list(cx, &who.actor)?.iter().map(views::org).collect()))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NameReq {
    name: String,
}

pub async fn org_create(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Body(req): Body<NameReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let org = OrgService::create(cx, &who.actor, &req.name)?;
        Ok((StatusCode::CREATED, Json(views::org(&org))))
    })
    .await
}

pub async fn org_rename(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<NameReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::org(&OrgService::rename(
            cx,
            &who.actor,
            OrgId(id),
            &req.name,
        )?)))
    })
    .await
}

pub async fn org_delete(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        OrgService::delete(cx, &who.actor, OrgId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn org_admins(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(views::accounts(&OrgService::admins(cx, &who.actor, OrgId(id))?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminsReq {
    /// Logins of the accounts that hold the role from now on.
    accounts: Vec<String>,
}

pub async fn org_set_admins(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<AdminsReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::accounts(&OrgService::set_admins(
            cx,
            &who.actor,
            OrgId(id),
            &req.accounts,
        )?)))
    })
    .await
}

// ---- teams ------------------------------------------------------------------------------

fn is_team_admin(who: &Who, team: &Team) -> bool {
    let scope = TeamScope {
        org: team.org_id,
        team: team.id,
    };
    authorize(&who.actor, Action::ManageUsers(scope)).is_ok()
}

pub async fn teams(State(app): State<AppRef>, headers: HeaderMap, Path(org): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let teams = TeamService::list(cx, &who.actor, OrgId(org))?;
        let mut out = Vec::with_capacity(teams.len());
        for t in &teams {
            let ranges = cx.store.team_ranges(t.id)?;
            out.push(views::team(t, Some(&ranges), is_team_admin(who, t)));
        }
        Ok(Json(Value::Array(out)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamReq {
    name: String,
    uid_ranges: Vec<(u32, u32)>,
    #[serde(default)]
    gid_ranges: Vec<(u32, u32)>,
}

pub async fn team_create(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(org): Path<i64>,
    Body(req): Body<TeamReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let team = TeamService::create(
            cx,
            &who.actor,
            OrgId(org),
            NewTeam {
                name: req.name,
                uid_ranges: req.uid_ranges,
                gid_ranges: req.gid_ranges,
            },
        )?;
        let ranges = cx.store.team_ranges(team.id)?;
        Ok((StatusCode::CREATED, Json(views::team(&team, Some(&ranges), true))))
    })
    .await
}

pub async fn team_get(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let (team, ranges) = TeamService::get(cx, &who.actor, TeamId(id))?;
        Ok(Json(views::team(&team, Some(&ranges), is_team_admin(who, &team))))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
pub enum RegistrationModeReq {
    Closed,
    Approval,
    Open,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamPatchReq {
    name: Option<String>,
    uid_ranges: Option<Vec<(u32, u32)>>,
    gid_ranges: Option<Vec<(u32, u32)>>,
    home_pattern: Option<String>,
    default_shell: Option<String>,
    registration_mode: Option<RegistrationModeReq>,
    #[serde(default, deserialize_with = "nullable")]
    registration_code: Option<Option<String>>,
    max_owned_groups: Option<u32>,
    #[serde(default, deserialize_with = "nullable")]
    max_groups_per_user: Option<Option<u32>>,
    /// New project groups made by their owners wait for approval.
    group_approval: Option<bool>,
    /// Where homes are made on the NAS, `address:/path`; `null`: not made.
    #[serde(default, deserialize_with = "nullable")]
    home_nfs: Option<Option<String>>,
    home_skel: Option<String>,
    home_mode: Option<String>,
}

pub async fn team_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<TeamPatchReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let patch = TeamPatch {
            name: req.name,
            uid_ranges: req.uid_ranges,
            gid_ranges: req.gid_ranges,
            home_pattern: req.home_pattern,
            default_shell: req.default_shell,
            registration_mode: req.registration_mode.map(|m| match m {
                RegistrationModeReq::Closed => RegistrationMode::Closed,
                RegistrationModeReq::Approval => RegistrationMode::Approval,
                RegistrationModeReq::Open => RegistrationMode::Open,
            }),
            registration_code: req.registration_code,
            max_owned_groups: req.max_owned_groups,
            max_groups_per_user: req.max_groups_per_user,
            group_approval: req.group_approval,
            home_nfs: req.home_nfs,
            home_skel: req.home_skel,
            home_mode: req.home_mode,
        };
        let team = TeamService::update(cx, &who.actor, TeamId(id), patch)?;
        let ranges = cx.store.team_ranges(team.id)?;
        Ok(Json(views::team(&team, Some(&ranges), true)))
    })
    .await
}

/// What the team tells its people about projects: `{"zh": markdown, "en": markdown}`; the
/// whole set is replaced, an empty text takes a language away (DESIGN §2.9).
pub async fn team_notes(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(notes): Body<std::collections::BTreeMap<String, String>>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let team = TeamService::set_notes(cx, &who.actor, TeamId(id), notes)?;
        Ok(Json(json!(team.project_notes)))
    })
    .await
}

#[derive(Deserialize)]
pub struct ConfirmQuery {
    /// Must repeat the team's name.
    #[serde(default)]
    confirm: String,
}

pub async fn team_delete(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<ConfirmQuery>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        TeamService::delete(cx, &who.actor, TeamId(id), &q.confirm)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn team_admins(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(views::accounts(&TeamService::admins(cx, &who.actor, TeamId(id))?)))
    })
    .await
}

pub async fn team_set_admins(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<AdminsReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::accounts(&TeamService::set_admins(
            cx,
            &who.actor,
            TeamId(id),
            &req.accounts,
        )?)))
    })
    .await
}

// ---- audit ------------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct AuditQuery {
    /// Only rows of this team.
    team: Option<i64>,
    /// Rows older than this id (paging).
    before: Option<i64>,
    limit: Option<u32>,
}

/// Rows of the caller's own scope: everything for the system admin, their orgs for an org
/// admin, their teams for a team admin.
pub async fn audit(State(app): State<AppRef>, headers: HeaderMap, Query(q): Query<AuditQuery>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let actor = &who.actor;
        let mut filter = AuditFilter {
            before_id: q.before,
            limit: q.limit.unwrap_or(100),
            ..Default::default()
        };
        match q.team {
            Some(team) => {
                authorize(actor, Action::ViewAudit(cx.scope(TeamId(team))?))?;
                filter.orgs = Some(Vec::new());
                filter.teams = Some(vec![TeamId(team)]);
            }
            None if actor.is_system_admin => {}
            None => {
                if actor.org_admin_of.is_empty() && actor.team_admin_of.is_empty() {
                    return Err(DomainError::Forbidden);
                }
                filter.orgs = Some(actor.org_admin_of.iter().copied().collect());
                filter.teams = Some(actor.team_admin_of.iter().copied().collect());
            }
        }
        Ok(Json(cx.store.audit_list(&filter)?.iter().map(views::audit).collect()))
    })
    .await
}
