//! Users, groups and machine tokens of a team.

use std::collections::BTreeSet;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use portal_core::authz::{authorize, Action, Actor};
use portal_core::entity::*;
use portal_core::service::*;
use portal_core::DomainError;
use portal_types::HostGroup;
use serde::Deserialize;
use serde_json::{json, Value};

use super::admin::{KeyReq, PasswordReq};
use super::views::{self, Detail};
use super::{nullable, Api, AppRef, Body};

/// How much of a user the caller may see.
fn detail_for(cx: &Cx<'_>, actor: &Actor, user: &User) -> Result<Detail, DomainError> {
    if authorize(actor, Action::ManageUsers(cx.scope(user.team_id)?)).is_ok() {
        Ok(Detail::Admin)
    } else if actor.posix_users.iter().any(|(_, u)| *u == user.id) {
        Ok(Detail::Own)
    } else {
        Ok(Detail::Public)
    }
}

/// `/teams/{team}/users/{user}`: the user must be in that team.
fn user_in(cx: &Cx<'_>, team: i64, user: i64) -> Result<UserId, DomainError> {
    match cx.store.user_get(UserId(user)) {
        Ok(u) if u.team_id.0 == team => Ok(u.id),
        _ => Err(DomainError::NotFound(format!("user {user} in team {team}"))),
    }
}

pub async fn users(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let users = UserService::list(cx, &who.actor, TeamId(team))?;
        let mut out = Vec::with_capacity(users.len());
        for u in &users {
            out.push(views::user(u, detail_for(cx, &who.actor, u)?));
        }
        Ok(Json(Value::Array(out)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewAccountReq {
    login: String,
    #[serde(default)]
    display_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserReq {
    username: String,
    uid: Option<u32>,
    gid: Option<u32>,
    password: Option<String>,
    #[serde(default)]
    locked: bool,
    home: Option<String>,
    shell: Option<String>,
    full_name: Option<String>,
    student_id: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    extra: Option<Value>,
    admin_extra: Option<Value>,
    /// Login of an existing account to link.
    account: Option<String>,
    /// Or create the account along with the user; it gets the same password.
    new_account: Option<NewAccountReq>,
}

pub async fn user_create(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(req): Body<UserReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let account = match (req.account, req.new_account) {
            (Some(_), Some(_)) => {
                return Err(DomainError::Invalid(
                    "give either account or new_account, not both".into(),
                ))
            }
            (Some(login), None) => AccountLink::Existing(login),
            (None, Some(n)) => AccountLink::New {
                login: n.login,
                display_name: n.display_name,
            },
            (None, None) => AccountLink::None,
        };
        // The student / employee id is the uid unless one is given, as the old roster did.
        let uid = req.uid.or_else(|| {
            req.student_id
                .as_deref()
                .map(str::trim)
                .filter(|s| s.chars().all(|c| c.is_ascii_digit()))
                .and_then(|s| s.parse().ok())
        });
        let user = UserService::create(
            cx,
            &who.actor,
            NewUser {
                team: TeamId(team),
                username: req.username,
                uid,
                gid: req.gid,
                password: req.password,
                crypt_hash: None,
                locked: req.locked,
                home: req.home,
                shell: req.shell,
                profile: ProfilePatch {
                    full_name: req.full_name,
                    student_id: req.student_id,
                    email: req.email,
                    phone: req.phone,
                    extra: req.extra,
                },
                admin_extra: req.admin_extra,
                account,
            },
        )?;
        // Required when an admin adds somebody by hand; import does not ask for it, the old
        // rosters do not have one for everybody. Checked after create, which authorized the
        // caller; an error rolls the whole request back.
        check_student_id(cx, TeamId(team), &user.profile.student_id, Some(user.id))?;
        Ok((StatusCode::CREATED, Json(views::user(&user, Detail::Admin))))
    })
    .await
}

pub async fn user_get(State(app): State<AppRef>, headers: HeaderMap, Path((team, user)): Path<(i64, i64)>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let user = UserService::get(cx, &who.actor, user_in(cx, team, user)?)?;
        let mut v = views::user(&user, detail_for(cx, &who.actor, &user)?);
        let (state, message) = cx.store.home_state(user.id)?;
        v["home_state"] = json!(state);
        v["home_message"] = json!(message);
        Ok(Json(v))
    })
    .await
}

/// Asks for the user's home to be made (DESIGN §6.4): if it is missing; one that is there is
/// left alone.
pub async fn user_home(State(app): State<AppRef>, headers: HeaderMap, Path((team, user)): Path<(i64, i64)>) -> Api {
    app.write_as(&headers, move |cx, who| {
        let (state, message) = HomeService::request(cx, &who.actor, user_in(cx, team, user)?)?;
        Ok(Json(json!({ "home_state": state, "home_message": message })))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserPatchReq {
    username: Option<String>,
    uid: Option<u32>,
    gid: Option<u32>,
    locked: Option<bool>,
    #[serde(default, deserialize_with = "nullable")]
    home: Option<Option<String>>,
    #[serde(default, deserialize_with = "nullable")]
    shell: Option<Option<String>>,
    full_name: Option<String>,
    student_id: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    extra: Option<Value>,
    admin_extra: Option<Value>,
}

pub async fn user_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, user)): Path<(i64, i64)>,
    Body(req): Body<UserPatchReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let id = user_in(cx, team, user)?;
        let patch = UserPatch {
            username: req.username,
            uid: req.uid,
            gid: req.gid,
            locked: req.locked,
            home: req.home,
            shell: req.shell,
            profile: ProfilePatch {
                full_name: req.full_name,
                student_id: req.student_id,
                email: req.email,
                phone: req.phone,
                extra: req.extra,
            },
            admin_extra: req.admin_extra,
        };
        Ok(Json(views::user(
            &UserService::update(cx, &who.actor, id, patch)?,
            Detail::Admin,
        )))
    })
    .await
}

pub async fn user_delete(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, user)): Path<(i64, i64)>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        UserService::delete(cx, &who.actor, user_in(cx, team, user)?)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
pub enum BulkOp {
    Lock,
    Unlock,
    Delete,
    /// Create or bind each user's portal account (login = username).
    Link,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BulkReq {
    action: BulkOp,
    /// User ids of this team.
    users: Vec<i64>,
}

/// Lock, unlock or delete several users at once; all or none.
pub async fn users_bulk(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(req): Body<BulkReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let action = match req.action {
            BulkOp::Lock => BulkAction::Lock,
            BulkOp::Unlock => BulkAction::Unlock,
            BulkOp::Delete => BulkAction::Delete,
            BulkOp::Link => BulkAction::LinkAccount,
        };
        let ids: Vec<UserId> = req.users.into_iter().map(UserId).collect();
        let changed = UserService::bulk(cx, &who.actor, TeamId(team), action, &ids)?;
        Ok(Json(json!({ "changed": changed })))
    })
    .await
}

pub async fn user_password(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, user)): Path<(i64, i64)>,
    Body(req): Body<PasswordReq>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        UserService::reset_password(cx, &who.actor, user_in(cx, team, user)?, &req.password)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostGroupsReq {
    host_groups: BTreeSet<HostGroup>,
}

pub async fn user_host_groups(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, user)): Path<(i64, i64)>,
    Body(req): Body<HostGroupsReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let user = UserService::set_host_groups(cx, &who.actor, user_in(cx, team, user)?, req.host_groups)?;
        Ok(Json(views::user(&user, Detail::Admin)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindReq {
    /// Login of the account, or null to unlink.
    login: Option<String>,
}

pub async fn user_account(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, user)): Path<(i64, i64)>,
    Body(req): Body<BindReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let user = UserService::bind_account(cx, &who.actor, user_in(cx, team, user)?, req.login.as_deref())?;
        Ok(Json(views::user(&user, Detail::Admin)))
    })
    .await
}

pub async fn user_keys(State(app): State<AppRef>, headers: HeaderMap, Path((team, user)): Path<(i64, i64)>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let keys = SelfService::ssh_keys(cx, &who.actor, user_in(cx, team, user)?)?;
        Ok(Json(keys.iter().map(views::ssh_key).collect()))
    })
    .await
}

pub async fn user_key_add(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, user)): Path<(i64, i64)>,
    Body(req): Body<KeyReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let key = SelfService::add_ssh_key(cx, &who.actor, user_in(cx, team, user)?, &req.key)?;
        Ok((StatusCode::CREATED, Json(views::ssh_key(&key))))
    })
    .await
}

pub async fn user_key_delete(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, user, key)): Path<(i64, i64, i64)>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        SelfService::delete_ssh_key(cx, &who.actor, user_in(cx, team, user)?, key)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ---- groups -----------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct GroupsQuery {
    /// `1`: only the groups I own, administer or am a member of.
    mine: Option<String>,
}

pub async fn groups(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Query(q): Query<GroupsQuery>,
) -> Api {
    app.read_as(&headers, move |cx, who| {
        let a = &who.actor;
        let groups = if matches!(q.mine.as_deref(), Some("1" | "true")) {
            // Read by id: the team's whole list can be very long.
            authorize(a, Action::ViewTeam(cx.scope(TeamId(team))?))?;
            let mut ids: Vec<GroupId> = a
                .owner_of
                .iter()
                .chain(&a.admin_of)
                .chain(&a.member_of)
                .copied()
                .collect();
            ids.sort();
            ids.dedup();
            let mut mine = Vec::new();
            for id in ids {
                let g = cx.store.group_get(id)?;
                if g.team_id == TeamId(team) {
                    mine.push(g);
                }
            }
            mine
        } else {
            GroupService::list(cx, a, TeamId(team))?
        };
        Ok(Json(groups.iter().map(views::group).collect()))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupReq {
    /// The id: the POSIX group name.
    name: String,
    /// Free text; may be left out.
    #[serde(default)]
    display_name: String,
    /// `public`, `public_read` or `private`; left out: that of `parent`, or public_read.
    visibility: Option<portal_types::storage::Visibility>,
    gid: Option<u32>,
    /// Username of the owner.
    owner: Option<String>,
    /// What the project is for.
    #[serde(default)]
    description: String,
    /// Bytes it may use; 0: no limit; left out: 1 TiB.
    quota: Option<u64>,
    /// Id of the project group it is to be a subgroup of (DESIGN §2.12).
    parent: Option<i64>,
}

pub async fn group_create(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(req): Body<GroupReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let new = NewGroup {
            name: req.name,
            display_name: req.display_name,
            visibility: req.visibility,
            gid: req.gid,
            owner: req.owner,
            description: req.description,
            quota: req.quota,
            parent: req.parent.map(GroupId),
        };
        let group = GroupService::create(cx, &who.actor, TeamId(team), new)?;
        Ok((StatusCode::CREATED, Json(views::group(&group))))
    })
    .await
}

pub async fn group_get(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        Ok(Json(views::group_detail(&GroupService::get(
            cx,
            &who.actor,
            GroupId(id),
        )?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupPatchReq {
    name: Option<String>,
    gid: Option<u32>,
    display_name: Option<String>,
    visibility: Option<portal_types::storage::Visibility>,
    description: Option<String>,
    /// Bytes; 0: no limit. Team admins only.
    quota: Option<u64>,
}

pub async fn group_update(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<GroupPatchReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        let patch = GroupPatch {
            name: req.name,
            gid: req.gid,
            display_name: req.display_name,
            visibility: req.visibility,
            description: req.description,
            quota: req.quota,
        };
        Ok(Json(views::group(&GroupService::update(
            cx,
            &who.actor,
            GroupId(id),
            patch,
        )?)))
    })
    .await
}

#[derive(Deserialize)]
pub struct ForceQuery {
    #[serde(default)]
    force: bool,
}

pub async fn group_delete(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<ForceQuery>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        GroupService::delete(cx, &who.actor, GroupId(id), q.force)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsersReq {
    /// Usernames; the list replaces the current one.
    users: Vec<String>,
}

pub async fn group_members(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<UsersReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group_detail(&GroupService::set_members(
            cx,
            &who.actor,
            GroupId(id),
            &req.users,
        )?)))
    })
    .await
}

/// Asks people into the group; they join once they say yes (DESIGN §2.4).
pub async fn group_invite(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<UsersReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group_detail(&GroupService::invite(
            cx,
            &who.actor,
            GroupId(id),
            &req.users,
        )?)))
    })
    .await
}

pub async fn group_uninvite(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((id, username)): Path<(i64, String)>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group_detail(&GroupService::cancel_invitation(
            cx,
            &who.actor,
            GroupId(id),
            &username,
        )?)))
    })
    .await
}

/// The project groups the asker is invited into.
pub async fn my_invitations(State(app): State<AppRef>, headers: HeaderMap) -> Api {
    app.read_as(&headers, move |cx, who| {
        let items: Vec<Value> = GroupService::my_invitations(cx, &who.actor)?
            .iter()
            .map(|i| {
                let mut g = views::group(&i.group);
                g["team"] = json!(i.team.name);
                json!({ "group": g, "by": i.by, "at": i.at })
            })
            .collect();
        Ok(Json(json!({ "invitations": items })))
    })
    .await
}

pub async fn invitation_accept(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group(&GroupService::accept(cx, &who.actor, GroupId(id))?)))
    })
    .await
}

pub async fn invitation_decline(State(app): State<AppRef>, headers: HeaderMap, Path(id): Path<i64>) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        GroupService::decline(cx, &who.actor, GroupId(id))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Members who may ask for the group's plans besides its owner and admins (§11.2).
pub async fn group_planners(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<UsersReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group_detail(&GroupService::set_planners(
            cx,
            &who.actor,
            GroupId(id),
            &req.users,
        )?)))
    })
    .await
}

pub async fn group_admins(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<UsersReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group_detail(&GroupService::set_admins(
            cx,
            &who.actor,
            GroupId(id),
            &req.users,
        )?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerReq {
    /// Username, or null for no owner.
    user: Option<String>,
}

pub async fn group_owner(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<OwnerReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group_detail(&GroupService::set_owner(
            cx,
            &who.actor,
            GroupId(id),
            req.user.as_deref(),
        )?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParentReq {
    /// Id of the project group to go below, or null for the top (DESIGN §2.12).
    parent: Option<i64>,
}

pub async fn group_parent(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Body(req): Body<ParentReq>,
) -> Api {
    app.write_as(&headers, move |cx, who| {
        Ok(Json(views::group_detail(&GroupService::set_parent(
            cx,
            &who.actor,
            GroupId(id),
            req.parent.map(GroupId),
        )?)))
    })
    .await
}

// ---- machine tokens ---------------------------------------------------------------------

pub async fn tokens(State(app): State<AppRef>, headers: HeaderMap, Path(team): Path<i64>) -> Api {
    app.read_as(&headers, move |cx, who| {
        let tokens = TokenService::list(cx, &who.actor, TeamId(team))?;
        Ok(Json(tokens.iter().map(views::token).collect()))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenReq {
    /// One token per machine: name it after the machine.
    pub name: String,
}

/// The plaintext is in this response and nowhere else.
pub fn issued(t: &IssuedToken) -> Value {
    let mut v = views::token(&t.token);
    v["token"] = json!(t.plaintext);
    v
}

pub async fn token_issue(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(team): Path<i64>,
    Body(req): Body<TokenReq>,
) -> Api<(StatusCode, Json<Value>)> {
    app.write_as(&headers, move |cx, who| {
        let t = TokenService::issue(cx, &who.actor, TeamId(team), &req.name, None)?;
        Ok((StatusCode::CREATED, Json(issued(&t))))
    })
    .await
}

pub async fn token_revoke(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path((team, token)): Path<(i64, i64)>,
) -> Api<StatusCode> {
    app.write_as(&headers, move |cx, who| {
        if cx.store.token_get(TokenId(token))?.team_id.0 != team {
            return Err(DomainError::NotFound(format!("token {token} in team {team}")));
        }
        TokenService::revoke(cx, &who.actor, TokenId(token))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
