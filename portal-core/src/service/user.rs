//! POSIX users of a team and what their owners may do themselves (DESIGN §2.1, §2.6, §2.8).

use std::collections::BTreeSet;

use portal_types::quota::QuotaKind;
use portal_types::HostGroup;
use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::password::VerifyResult;
use crate::ports::UserRow;
use crate::vo::{check_passwd_path, check_password, check_text, CryptHash, Gid, SshPublicKey, Uid, Username};

use super::account::AccountService;
use super::quota::QuotaService;
use super::{authorize_any, AuditScope, Cx};

/// Keys one user may have; a typo-proof ceiling, not a policy.
const MAX_SSH_KEYS: usize = 50;

/// Users one bulk request may touch.
pub const MAX_BULK: usize = 5000;

/// What [`UserService::bulk`] does to each chosen user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkAction {
    Lock,
    Unlock,
    Delete,
    /// Give an unlinked user its portal account: login = username (DESIGN §2.1).
    LinkAccount,
}

/// The Account a new user is linked to.
pub enum AccountLink {
    None,
    /// An existing account, by login.
    Existing(String),
    /// Create the account as well. It gets the user's password (DESIGN §2.7 does the same
    /// for a registration), so the password given once works on the portal and on machines.
    New {
        login: String,
        display_name: String,
    },
}

pub struct NewUser {
    pub team: TeamId,
    pub username: String,
    /// `None` → lowest free uid in range.
    pub uid: Option<u32>,
    /// `None` → the user's own group (gid = uid).
    pub gid: Option<u32>,
    pub password: Option<String>,
    /// A ready crypt(3) hash instead of a password (import, registration).
    pub crypt_hash: Option<CryptHash>,
    pub locked: bool,
    pub home: Option<String>,
    pub shell: Option<String>,
    pub profile: ProfilePatch,
    pub admin_extra: Option<serde_json::Value>,
    pub account: AccountLink,
}

/// The user-editable whitelist (DESIGN §2.6). `None` leaves a field alone.
#[derive(Default, Clone)]
pub struct ProfilePatch {
    pub full_name: Option<String>,
    pub student_id: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub extra: Option<serde_json::Value>,
}

#[derive(Default)]
pub struct UserPatch {
    pub username: Option<String>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub locked: Option<bool>,
    /// `Some(None)` → back to the team default.
    pub home: Option<Option<String>>,
    pub shell: Option<Option<String>>,
    pub profile: ProfilePatch,
    pub admin_extra: Option<serde_json::Value>,
}

fn check_json_object(what: &str, v: &serde_json::Value, max: usize) -> Result<()> {
    let ok = v.is_object() && v.to_string().len() <= max;
    if !ok {
        return invalid(format!("{what} must be a JSON object of at most {max} bytes"));
    }
    Ok(())
}

/// The student / employee id a user of `team` may have (DESIGN §2.6): required, digits, inside
/// the team's uid ranges, and neither another user's id nor an id some other user or group
/// already has as uid / gid. The old roster used it as the uid, so it has to be able to be
/// one. `me` is the user it is for, when there is one. Returns it as a number.
pub fn check_student_id(cx: &Cx<'_>, team: TeamId, sid: &str, me: Option<UserId>) -> Result<u32> {
    let sid = sid.trim();
    if sid.is_empty() {
        return invalid("a student / employee id is required");
    }
    let n = sid
        .chars()
        .all(|c| c.is_ascii_digit())
        .then(|| sid.parse::<u32>().ok())
        .flatten()
        .filter(|n| *n != u32::MAX)
        .ok_or_else(|| DomainError::Invalid(format!("student / employee id {sid} must be a number")))?;
    let ranges = cx.store.team_ranges(team)?;
    if !ranges.contains_uid(Uid(n)) {
        let shown: Vec<String> = ranges
            .uid_ranges()
            .iter()
            .map(|r| format!("{}-{}", r.lo(), r.hi()))
            .collect();
        return invalid(format!(
            "student / employee id {sid} is outside this team's uid ranges ({})",
            shown.join(", ")
        ));
    }
    let taken = cx
        .store
        .user_list(team)?
        .into_iter()
        .any(|u| Some(u.id) != me && (u.uid.0 == n || u.profile.student_id.trim().parse::<u32>().ok() == Some(n)))
        || cx
            .store
            .group_list(team)?
            .into_iter()
            .any(|g| g.gid.0 == n && !matches!(g.kind, GroupKind::User { user_id } if Some(user_id) == me));
    if taken {
        return conflict(format!("student / employee id {sid} is already in use in this team"));
    }
    Ok(n)
}

/// A changed student / employee id is checked; an unchanged one (also an empty one that
/// import left behind) is not, so other fields can still be saved.
fn check_changed_student_id(cx: &Cx<'_>, user: &User, patch: &ProfilePatch) -> Result<()> {
    match &patch.student_id {
        Some(v) if v.trim() != user.profile.student_id.trim() => {
            check_student_id(cx, user.team_id, v, Some(user.id)).map(|_| ())
        }
        _ => Ok(()),
    }
}

pub(crate) fn apply_profile(profile: &mut Profile, patch: ProfilePatch) -> Result<()> {
    if let Some(v) = patch.full_name {
        check_text("full name", &v, 100)?;
        profile.full_name = v;
    }
    if let Some(v) = patch.student_id {
        let v = v.trim().to_string();
        check_text("student id", &v, 64)?;
        profile.student_id = v;
    }
    if let Some(v) = patch.email {
        check_text("email", &v, 254)?;
        if !v.is_empty() && (!v.contains('@') || v.contains(char::is_whitespace)) {
            return invalid("email is not an address");
        }
        profile.email = v;
    }
    if let Some(v) = patch.phone {
        check_text("phone", &v, 40)?;
        profile.phone = v;
    }
    if let Some(v) = patch.extra {
        check_json_object("extra", &v, 4096)?;
        profile.extra = v;
    }
    Ok(())
}

pub struct UserService;

impl UserService {
    fn target(team: &Team, username: &str) -> String {
        format!("team:{}/user:{username}", team.name)
    }

    /// Every id some user or group of the team already has. uids and gids share one number
    /// space because a user group's gid is the uid (DESIGN §2.3).
    pub(crate) fn ids_in_use(cx: &Cx<'_>, team: TeamId) -> Result<BTreeSet<u32>> {
        let mut ids: BTreeSet<u32> = cx.store.user_list(team)?.iter().map(|u| u.uid.0).collect();
        ids.extend(cx.store.group_list(team)?.iter().map(|g| g.gid.0));
        Ok(ids)
    }

    /// A primary gid is the user's own uid or the gid of a normal group (invariant 3).
    fn check_primary_gid(cx: &Cx<'_>, team: TeamId, uid: Uid, gid: Gid) -> Result<()> {
        if gid.0 == uid.0 {
            return Ok(());
        }
        match cx.store.group_find_by_gid(team, gid)? {
            Some(g) if matches!(g.kind, GroupKind::Normal { .. }) => Ok(()),
            _ => invalid(format!(
                "primary gid {} must be the user's own uid or the gid of a normal group",
                gid.0
            )),
        }
    }

    fn check_name_free(cx: &Cx<'_>, team: TeamId, name: &Username, except: Option<UserId>) -> Result<()> {
        if let Some(u) = cx.store.user_find_by_username(team, name.as_str())? {
            if Some(u.id) != except {
                return conflict(format!("username {} is taken", name.as_str()));
            }
        }
        if let Some(g) = cx.store.group_find_by_name(team, name.as_str())? {
            let own = matches!(g.kind, GroupKind::User { user_id } if Some(user_id) == except);
            if !own {
                return conflict(format!("a group is already named {}", name.as_str()));
            }
        }
        Ok(())
    }

    /// One account, one user per team: `Actor::user_in` relies on it.
    fn check_account_free(cx: &Cx<'_>, team: TeamId, account: AccountId, except: Option<UserId>) -> Result<()> {
        let taken = cx
            .store
            .users_of_account(account)?
            .iter()
            .any(|u| u.team_id == team && Some(u.id) != except);
        if taken {
            return conflict("the account already has a user in this team");
        }
        Ok(())
    }

    pub fn list(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<User>> {
        authorize(actor, Action::ViewTeam(cx.scope(team)?))?;
        cx.store.user_list(team)
    }

    pub fn get(cx: &Cx<'_>, actor: &Actor, id: UserId) -> Result<User> {
        let user = cx.store.user_get(id)?;
        authorize(actor, Action::ViewTeam(cx.scope(user.team_id)?))?;
        Ok(user)
    }

    pub fn create(cx: &mut Cx<'_>, actor: &Actor, new: NewUser) -> Result<User> {
        let team = cx.store.team_get(new.team)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize(actor, Action::ManageUsers(scope))?;

        let username = Username::new(new.username)?;
        Self::check_name_free(cx, team.id, &username, None)?;

        let ranges = cx.store.team_ranges(team.id)?;
        let in_use = Self::ids_in_use(cx, team.id)?;
        let uid = match new.uid {
            Some(uid) => {
                if !ranges.contains_uid(Uid(uid)) {
                    return invalid(format!("uid {uid} is outside the team's uid ranges"));
                }
                if in_use.contains(&uid) {
                    return conflict(format!("uid {uid} is taken"));
                }
                Uid(uid)
            }
            // A number somebody has as their student / employee id is kept for them: it is
            // the uid they would get (DESIGN §2.6).
            None => {
                let ids: BTreeSet<u32> = cx
                    .store
                    .user_list(team.id)?
                    .iter()
                    .filter_map(|u| u.profile.student_id.trim().parse().ok())
                    .collect();
                ranges
                    .lowest_free_uid(|id| in_use.contains(&id) || ids.contains(&id))
                    .ok_or_else(|| DomainError::Conflict("the team's uid ranges are used up".into()))?
            }
        };
        let gid = Gid(new.gid.unwrap_or(uid.0));
        Self::check_primary_gid(cx, team.id, uid, gid)?;

        if let Some(h) = &new.home {
            check_passwd_path("home", h)?;
        }
        if let Some(s) = &new.shell {
            check_passwd_path("shell", s)?;
        }
        let mut profile = Profile {
            extra: json!({}),
            ..Default::default()
        };
        apply_profile(&mut profile, new.profile)?;
        let admin_extra = new.admin_extra.unwrap_or_else(|| json!({}));
        check_json_object("admin_extra", &admin_extra, 16384)?;

        let crypt_hash = match (new.crypt_hash, &new.password) {
            (Some(h), _) => h,
            (None, Some(p)) => {
                check_password(p)?;
                cx.hasher.hash(p)?
            }
            (None, None) => CryptHash::none(),
        };
        let has_password = !crypt_hash.is_locked();

        let account_id = match new.account {
            AccountLink::None => None,
            AccountLink::Existing(login) => {
                let account = AccountService::resolve(cx, &[login])?.remove(0);
                Self::check_account_free(cx, team.id, account.id, None)?;
                Some(account.id)
            }
            AccountLink::New { login, display_name } => {
                let display = if display_name.is_empty() {
                    profile.full_name.clone()
                } else {
                    display_name
                };
                Some(AccountService::insert(cx, &login, &crypt_hash, &display, false)?)
            }
        };

        let id = cx.store.user_insert(&UserRow {
            team_id: team.id,
            account_id,
            username: username.as_str().to_string(),
            uid,
            gid,
            crypt_hash,
            locked: new.locked,
            home: new.home,
            shell: new.shell,
            password_changed_at: has_password.then_some(cx.now),
            profile,
            admin_extra,
        })?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "user.create",
            Self::target(&team, username.as_str()),
            json!({ "uid": uid.0, "gid": gid.0, "account": account_id.map(|a| a.0) }),
        )?;
        cx.store.user_get(id)
    }

    pub fn update(cx: &mut Cx<'_>, actor: &Actor, id: UserId, patch: UserPatch) -> Result<User> {
        let mut user = cx.store.user_get(id)?;
        let team = cx.store.team_get(user.team_id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize(actor, Action::ManageUsers(scope))?;
        let old_name = user.username.as_str().to_string();
        let mut changed = Vec::new();

        if let Some(name) = patch.username {
            let name = Username::new(name)?;
            if name != user.username {
                Self::check_name_free(cx, team.id, &name, Some(id))?;
                user.username = name;
                changed.push("username");
            }
        }
        let own_group = user.gid.0 == user.uid.0;
        if let Some(uid) = patch.uid {
            if uid != user.uid.0 {
                let ranges = cx.store.team_ranges(team.id)?;
                if !ranges.contains_uid(Uid(uid)) {
                    return invalid(format!("uid {uid} is outside the team's uid ranges"));
                }
                if Self::ids_in_use(cx, team.id)?.contains(&uid) {
                    return conflict(format!("uid {uid} is taken"));
                }
                user.uid = Uid(uid);
                if own_group {
                    // The user's own group moves with the uid (invariant 4).
                    user.gid = Gid(uid);
                }
                changed.push("uid");
            }
        }
        if let Some(gid) = patch.gid {
            if gid != user.gid.0 {
                Self::check_primary_gid(cx, team.id, user.uid, Gid(gid))?;
                user.gid = Gid(gid);
                changed.push("gid");
            }
        }
        if let Some(locked) = patch.locked {
            if locked != user.locked {
                user.locked = locked;
                changed.push("locked");
            }
        }
        if let Some(home) = patch.home {
            if let Some(h) = &home {
                check_passwd_path("home", h)?;
            }
            user.home = home;
            changed.push("home");
        }
        if let Some(shell) = patch.shell {
            if let Some(s) = &shell {
                check_passwd_path("shell", s)?;
            }
            user.shell = shell;
            changed.push("shell");
        }
        let p = &patch.profile;
        if p.full_name.is_some()
            || p.student_id.is_some()
            || p.email.is_some()
            || p.phone.is_some()
            || p.extra.is_some()
        {
            check_changed_student_id(cx, &user, &patch.profile)?;
            apply_profile(&mut user.profile, patch.profile)?;
            changed.push("profile");
        }
        if let Some(v) = patch.admin_extra {
            check_json_object("admin_extra", &v, 16384)?;
            user.admin_extra = v;
            changed.push("admin_extra");
        }
        cx.store.user_update(&user)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "user.update",
            Self::target(&team, &old_name),
            json!({ "changed": changed, "username": user.username.as_str(), "uid": user.uid.0, "gid": user.gid.0,
                    "locked": user.locked }),
        )?;
        cx.store.user_get(id)
    }

    /// Takes the user group, keys and memberships with it; the Account stays (DESIGN §2.5).
    /// Refused while the user's own group still has live volumes (§10.6 invariant 2), and
    /// while files on the NAS still have the uid or the own group's gid: the next user or
    /// project given them would own those files (§2.5). Files of the uid count wherever they
    /// are, the home folder and archived volumes included.
    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: UserId) -> Result<()> {
        let user = cx.store.user_get(id)?;
        let team = cx.store.team_get(user.team_id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize(actor, Action::ManageUsers(scope))?;
        let own = cx.store.group_find_by_name(team.id, user.username.as_str())?;
        let volumes = match &own {
            Some(group) => cx.store.volumes_of_group(group.id)?,
            None => Vec::new(),
        };
        let live: Vec<&str> = volumes
            .iter()
            .filter(|v| !v.is_archived())
            .map(|v| v.path.as_str())
            .collect();
        if !live.is_empty() {
            return conflict(format!(
                "the user's own group still has volumes; hand them over or archive them first: {live:?}"
            ));
        }
        let uid = user.uid.0;
        let mut left: Vec<String> =
            QuotaService::files_left(cx, team.id, QuotaKind::User, uid, |m| m.quota_users, &[])?
                .into_iter()
                .map(|s| format!("uid {uid}: {s}"))
                .collect();
        if let Some(group) = &own {
            let gid = group.gid.0;
            left.extend(
                QuotaService::files_left(cx, team.id, QuotaKind::Group, gid, |m| m.quota_user_groups, &volumes)?
                    .into_iter()
                    .map(|s| format!("gid {gid}: {s}")),
            );
        }
        if !left.is_empty() {
            return conflict(format!(
                "files on the NAS still belong to this user: {}; move them away or give them to \
                 somebody else first, the home folder too, or lock the user instead (the NAS is \
                 read about every 5 minutes)",
                left.join("; ")
            ));
        }
        cx.store.user_delete(id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "user.delete",
            Self::target(&team, user.username.as_str()),
            json!({ "uid": user.uid.0 }),
        )
    }

    /// Locks, unlocks or deletes several users of one team, all in the caller's one
    /// transaction: one refusal leaves every user as it was. Each user goes through the
    /// same path as a single change, so the checks and audit rows are the same. Returns the
    /// usernames that changed; a user already in the wanted state is left out.
    pub fn bulk(
        cx: &mut Cx<'_>,
        actor: &Actor,
        team: TeamId,
        action: BulkAction,
        ids: &[UserId],
    ) -> Result<Vec<String>> {
        if ids.is_empty() {
            return invalid("choose at least one user");
        }
        if ids.len() > MAX_BULK {
            return invalid(format!("at most {MAX_BULK} users at a time"));
        }
        let t = cx.store.team_get(team)?;
        authorize(
            actor,
            Action::ManageUsers(TeamScope {
                org: t.org_id,
                team: t.id,
            }),
        )?;
        let mut seen = BTreeSet::new();
        let mut users = Vec::new();
        for id in ids {
            let user = cx.store.user_get(*id)?;
            if user.team_id != team {
                return Err(DomainError::NotFound(format!("user {} in team {}", id.0, team.0)));
            }
            if seen.insert(*id) {
                users.push(user);
            }
        }
        let mut changed = Vec::new();
        for user in users {
            let name = user.username.as_str().to_string();
            let done = match action {
                BulkAction::Lock | BulkAction::Unlock => {
                    let want = action == BulkAction::Lock;
                    if user.locked == want {
                        continue;
                    }
                    Self::update(
                        cx,
                        actor,
                        user.id,
                        UserPatch {
                            locked: Some(want),
                            ..Default::default()
                        },
                    )
                    .map(|_| ())
                }
                BulkAction::Delete => Self::delete(cx, actor, user.id),
                BulkAction::LinkAccount => {
                    if user.account_id.is_some() {
                        continue;
                    }
                    Self::link_by_username(cx, actor, &user)
                }
            };
            // Name the user that stopped the batch.
            done.map_err(|e| match e {
                DomainError::Invalid(m) => DomainError::Invalid(format!("{name}: {m}")),
                DomainError::Conflict(m) => DomainError::Conflict(format!("{name}: {m}")),
                other => other,
            })?;
            changed.push(name);
        }
        Ok(changed)
    }

    /// Links `user` to the account whose login is its username, creating the account when
    /// there is none. An existing account is taken only while nobody uses it: no password,
    /// no role, no user anywhere. That is what an import or a deleted user leaves behind;
    /// anything else may be somebody else's and is bound by hand (§5.2 point 7). The account
    /// gets the user's machine password, so one password works on both (§2.7).
    fn link_by_username(cx: &mut Cx<'_>, actor: &Actor, user: &User) -> Result<()> {
        let login = user.username.as_str().to_lowercase();
        match cx.store.account_find_by_login(&login)? {
            Some(account) => {
                let (orgs, teams) = cx.store.account_roles(account.id)?;
                let unused = account.password_hash.is_locked()
                    && !account.is_system_admin
                    && orgs.is_empty()
                    && teams.is_empty()
                    && cx.store.users_of_account(account.id)?.is_empty();
                if !unused {
                    return conflict(format!(
                        "portal account {login} is in use (it has a password, a role or a user); bind it by hand on the user page"
                    ));
                }
                if !user.crypt_hash.is_locked() {
                    cx.store.account_set_password(account.id, &user.crypt_hash)?;
                }
            }
            None => {
                AccountService::insert(cx, &login, &user.crypt_hash, &user.profile.full_name, false)?;
            }
        }
        Self::bind_account(cx, actor, user.id, Some(&login))?;
        Ok(())
    }

    /// The machine password. A linked Account keeps its own password: resetting a user
    /// must not be a way into somebody's portal login.
    pub fn reset_password(cx: &mut Cx<'_>, actor: &Actor, id: UserId, plain: &str) -> Result<()> {
        let user = cx.store.user_get(id)?;
        let team = cx.store.team_get(user.team_id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize(actor, Action::ManageUsers(scope))?;
        check_password(plain)?;
        let hash = cx.hasher.hash(plain)?;
        cx.store.user_set_password(id, &hash, cx.now)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "user.reset_password",
            Self::target(&team, user.username.as_str()),
            json!({}),
        )
    }

    /// Links the user to an Account ("claiming"), or unlinks it with `None`.
    pub fn bind_account(cx: &mut Cx<'_>, actor: &Actor, id: UserId, login: Option<&str>) -> Result<User> {
        let mut user = cx.store.user_get(id)?;
        let team = cx.store.team_get(user.team_id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize(actor, Action::ManageUsers(scope))?;
        user.account_id = match login {
            Some(login) => {
                let account = AccountService::resolve(cx, &[login.to_string()])?.remove(0);
                Self::check_account_free(cx, team.id, account.id, Some(id))?;
                Some(account.id)
            }
            None => None,
        };
        cx.store.user_update(&user)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "user.bind_account",
            Self::target(&team, user.username.as_str()),
            json!({ "login": login }),
        )?;
        cx.store.user_get(id)
    }

    /// docker / sudo attributes: root on every node of the team, so team admin and above
    /// only, and always audited (DESIGN §2.8).
    pub fn set_host_groups(cx: &mut Cx<'_>, actor: &Actor, id: UserId, groups: BTreeSet<HostGroup>) -> Result<User> {
        let user = cx.store.user_get(id)?;
        let team = cx.store.team_get(user.team_id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize(actor, Action::SetHostGroups(scope))?;
        cx.store.user_set_host_groups(id, &groups)?;
        let names = |s: &BTreeSet<HostGroup>| s.iter().map(|h| h.as_str()).collect::<Vec<_>>();
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "user.set_host_groups",
            Self::target(&team, user.username.as_str()),
            json!({ "before": names(&user.host_groups), "after": names(&groups) }),
        )?;
        cx.store.user_get(id)
    }
}

/// What the owner of a user may do through the linked Account; team admins may do the same
/// for users nobody has claimed (DESIGN §2.1).
pub struct SelfService;

impl SelfService {
    fn authorize(cx: &Cx<'_>, actor: &Actor, user: &User) -> Result<(Team, TeamScope)> {
        let team = cx.store.team_get(user.team_id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize_any(
            actor,
            &[Action::EditOwnUser { user: user.id }, Action::ManageUsers(scope)],
        )?;
        Ok((team, scope))
    }

    /// The users linked to the actor's account.
    pub fn users(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<User>> {
        match actor.account_id {
            Some(a) => cx.store.users_of_account(a),
            None => Ok(Vec::new()),
        }
    }

    pub fn update_profile(cx: &mut Cx<'_>, actor: &Actor, id: UserId, patch: ProfilePatch) -> Result<User> {
        let mut user = cx.store.user_get(id)?;
        authorize(actor, Action::EditOwnUser { user: id })?;
        let team = cx.store.team_get(user.team_id)?;
        check_changed_student_id(cx, &user, &patch)?;
        apply_profile(&mut user.profile, patch)?;
        cx.store.user_update(&user)?;
        cx.audit(
            actor,
            AuditScope::Team(TeamScope {
                org: team.org_id,
                team: team.id,
            }),
            "self.update_profile",
            UserService::target(&team, user.username.as_str()),
            json!({}),
        )?;
        cx.store.user_get(id)
    }

    /// Needs the current password. The new one becomes the portal password and the machine
    /// password of every user linked to the account; other sessions end.
    pub fn change_password(
        cx: &mut Cx<'_>,
        actor: &Actor,
        old: &str,
        new: &str,
        keep_session: Option<&str>,
    ) -> Result<()> {
        let account_id = actor.account_id.ok_or(DomainError::Unauthenticated)?;
        let account = cx.store.account_get(account_id)?;
        match cx.verifier.verify(&account.password_hash, old) {
            VerifyResult::Ok | VerifyResult::OkNeedsRehash => {}
            VerifyResult::Wrong | VerifyResult::Refused => return invalid("the current password is wrong"),
        }
        check_password(new)?;
        let hash = cx.hasher.hash(new)?;
        cx.store.account_set_password(account_id, &hash)?;
        let users = cx.store.users_of_account(account_id)?;
        for user in &users {
            cx.store.user_set_password(user.id, &hash, cx.now)?;
            let team = cx.store.team_get(user.team_id)?;
            cx.audit(
                actor,
                AuditScope::Team(TeamScope {
                    org: team.org_id,
                    team: team.id,
                }),
                "self.change_password",
                UserService::target(&team, user.username.as_str()),
                json!({}),
            )?;
        }
        let keep = keep_session.map(super::secret_hash);
        cx.store.session_delete_others(account_id, keep.as_ref(), cx.now)?;
        cx.audit(
            actor,
            AuditScope::Global,
            "self.change_password",
            format!("account:{}", account.login),
            json!({ "users": users.len() }),
        )
    }

    pub fn ssh_keys(cx: &Cx<'_>, actor: &Actor, id: UserId) -> Result<Vec<SshKey>> {
        let user = cx.store.user_get(id)?;
        Self::authorize(cx, actor, &user)?;
        cx.store.ssh_keys(id)
    }

    pub fn add_ssh_key(cx: &mut Cx<'_>, actor: &Actor, id: UserId, line: &str) -> Result<SshKey> {
        let user = cx.store.user_get(id)?;
        let (team, scope) = Self::authorize(cx, actor, &user)?;
        let key = SshPublicKey::parse(line)?;
        check_text("ssh key comment", key.comment(), 200)?;
        let existing = cx.store.ssh_keys(id)?;
        if existing.iter().any(|k| k.key == key.key()) {
            return conflict("this key is already there");
        }
        if existing.len() >= MAX_SSH_KEYS {
            return conflict(format!("at most {MAX_SSH_KEYS} keys per user"));
        }
        let key_id = cx.store.ssh_key_insert(id, key.key(), key.comment())?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "user.add_ssh_key",
            UserService::target(&team, user.username.as_str()),
            json!({ "comment": key.comment() }),
        )?;
        Ok(SshKey {
            id: key_id,
            user_id: id,
            key: key.key().to_string(),
            comment: key.comment().to_string(),
        })
    }

    pub fn delete_ssh_key(cx: &mut Cx<'_>, actor: &Actor, id: UserId, key_id: i64) -> Result<()> {
        let user = cx.store.user_get(id)?;
        let (team, scope) = Self::authorize(cx, actor, &user)?;
        let key = cx
            .store
            .ssh_keys(id)?
            .into_iter()
            .find(|k| k.id == key_id)
            .ok_or_else(|| DomainError::NotFound(format!("ssh key {key_id}")))?;
        cx.store.ssh_key_delete(id, key_id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "user.delete_ssh_key",
            UserService::target(&team, user.username.as_str()),
            json!({ "comment": key.comment }),
        )
    }
}
