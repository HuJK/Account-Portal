//! Groups: normal groups (projects) and the user groups that follow their users. The rules
//! that differ between the two are a `match` on [`GroupKind`] (DESIGN §2.4, §9.2).

use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::vo::{check_text, Gid, GroupName};
use portal_types::storage::Visibility;

use super::notice::{Notice, NoticeService};
use super::user::UserService;
use super::volume::VolumeService;
use super::{AuditScope, Cx};

pub struct NewGroup {
    /// The POSIX group name (the id): `^[a-z_][a-z0-9_-]{0,31}$`.
    pub name: String,
    /// What people call it: free text, may be empty.
    pub display_name: String,
    /// Default `other_mode` of its volumes.
    pub visibility: Visibility,
    /// `None` → lowest free gid in range. Admins only.
    pub gid: Option<u32>,
    /// Username. Admins only; a user creating a project owns it.
    pub owner: Option<String>,
    /// What the project is for; whoever approves it reads this.
    pub description: String,
    /// Bytes the project may use: `None` is the default ([`DEFAULT_GROUP_QUOTA`]), 0 no
    /// limit. More than the default, or no limit, is for an admin to give, or for whoever
    /// approves the project to see and decide.
    pub quota: Option<u64>,
}

/// What a new project may use when nobody says: 1 TiB.
pub const DEFAULT_GROUP_QUOTA: u64 = 1 << 40;
/// What a person's own group gets (set by the database when the user is made): 100 GiB.
pub const DEFAULT_USER_GROUP_QUOTA: u64 = 100 << 30;
/// Longest description in bytes.
const MAX_DESCRIPTION: usize = 2000;

fn description(raw: &str) -> Result<String> {
    let v = raw.trim().to_string();
    if v.len() > MAX_DESCRIPTION || v.chars().any(|c| c.is_control() && c != '\n') {
        return invalid(format!(
            "the description may have at most {MAX_DESCRIPTION} bytes and no control characters"
        ));
    }
    Ok(v)
}

/// 0 is how a form says "no limit".
fn quota(bytes: u64) -> Result<Option<u64>> {
    match bytes {
        0 => Ok(None),
        b if b < (1 << 20) => invalid("a quota below 1 MiB would only lock the project out; 0 means no limit"),
        b => Ok(Some(b)),
    }
}

#[derive(Default)]
pub struct GroupPatch {
    pub name: Option<String>,
    pub gid: Option<u32>,
    /// The owner may change these as well; name and gid are admin only.
    pub display_name: Option<String>,
    pub visibility: Option<Visibility>,
    pub description: Option<String>,
    /// Bytes, 0 for no limit. Admins only: an owner does not raise their own quota.
    pub quota: Option<u64>,
}

/// Longest display name in bytes: 100 CJK characters.
const MAX_DISPLAY_NAME: usize = 300;

fn display_name(raw: &str) -> Result<String> {
    let v = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    check_text("display name", &v, MAX_DISPLAY_NAME)?;
    Ok(v)
}

/// A group with its role lists as usernames.
#[derive(Debug, Clone)]
pub struct GroupDetail {
    pub group: Group,
    pub owner: Option<String>,
    pub admins: Vec<String>,
    pub members: Vec<String>,
}

pub struct GroupService;

impl GroupService {
    fn target(team: &Team, name: &str) -> String {
        format!("team:{}/group:{name}", team.name)
    }

    fn load(cx: &Cx<'_>, id: GroupId) -> Result<(Group, Team, TeamScope)> {
        let group = cx.store.group_get(id)?;
        let team = cx.store.team_get(group.team_id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        Ok((group, team, scope))
    }

    /// Usernames → users of the team, in the order given, without duplicates.
    fn resolve(cx: &Cx<'_>, team: TeamId, usernames: &[String]) -> Result<Vec<User>> {
        let mut out: Vec<User> = Vec::new();
        for name in usernames {
            let user = cx
                .store
                .user_find_by_username(team, name)?
                .ok_or_else(|| DomainError::NotFound(format!("user {name}")))?;
            if !out.iter().any(|u| u.id == user.id) {
                out.push(user);
            }
        }
        Ok(out)
    }

    /// Whether the actor sees every group of the team, the private ones too: whoever
    /// manages the team's groups or decides on new ones.
    pub fn sees_all(actor: &Actor, scope: TeamScope) -> bool {
        authorize(actor, Action::ManageGroups(scope)).is_ok() || authorize(actor, Action::ApproveGroups(scope)).is_ok()
    }

    /// A private group is seen by whoever is in it (owner, admin, member) and by those who
    /// see every group; any other group by everybody in the team (DESIGN §2.9). `sees_all`
    /// is [`Self::sees_all`], asked once for a whole list.
    pub fn may_see(actor: &Actor, sees_all: bool, id: GroupId, private: bool) -> bool {
        !private
            || sees_all
            || actor.owner_of.contains(&id)
            || actor.admin_of.contains(&id)
            || actor.member_of.contains(&id)
    }

    /// The groups of the team the actor may see.
    pub fn list(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<Group>> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::ViewTeam(scope))?;
        let all = Self::sees_all(actor, scope);
        let mut groups = cx.store.group_list(team)?;
        groups.retain(|g| Self::may_see(actor, all, g.id, g.visibility == Visibility::Private));
        Ok(groups)
    }

    /// One the actor may not see is not there for them.
    pub fn check_visible(actor: &Actor, scope: TeamScope, g: &Group) -> Result<()> {
        if Self::may_see(
            actor,
            Self::sees_all(actor, scope),
            g.id,
            g.visibility == Visibility::Private,
        ) {
            Ok(())
        } else {
            Err(DomainError::NotFound(format!("group {}", g.id.0)))
        }
    }

    pub fn get(cx: &Cx<'_>, actor: &Actor, id: GroupId) -> Result<GroupDetail> {
        let (group, _, scope) = Self::load(cx, id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        Self::check_visible(actor, scope, &group)?;
        let name = |id: UserId| cx.store.user_get(id).map(|u| u.username.as_str().to_string());
        let owner = match group.kind {
            GroupKind::User { user_id } => Some(name(user_id)?),
            GroupKind::Normal { owner } => owner.map(name).transpose()?,
        };
        let names = |ids: Vec<UserId>| ids.into_iter().map(name).collect::<Result<Vec<_>>>();
        Ok(GroupDetail {
            owner,
            admins: names(cx.store.group_admins(id)?)?,
            members: names(cx.store.group_members(id)?)?,
            group,
        })
    }

    /// Team admins create any group. Everybody else creates a project of their own: they
    /// become the owner and the first member, the gid is allocated, and `max_owned_groups`
    /// caps how many they may hold so the gid range cannot be drained (DESIGN §10.1).
    pub fn create(cx: &mut Cx<'_>, actor: &Actor, team: TeamId, new: NewGroup) -> Result<Group> {
        let team = cx.store.team_get(team)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        let mut join = None;
        let owner = if authorize(actor, Action::ManageGroups(scope)).is_ok() {
            match &new.owner {
                Some(name) => Some(Self::resolve(cx, team.id, std::slice::from_ref(name))?.remove(0).id),
                None => None,
            }
        } else {
            authorize(actor, Action::CreateOwnGroup { team: team.id })?;
            let me = actor.user_in(team.id).ok_or(DomainError::Forbidden)?;
            if new.gid.is_some() || new.owner.is_some() {
                return Err(DomainError::Forbidden);
            }
            if cx.store.groups_owned_count(me)? >= team.max_owned_groups {
                return conflict(format!(
                    "a user may own at most {} groups in this team",
                    team.max_owned_groups
                ));
            }
            // Owning a group is a portal role; being in it is what counts on the machines.
            // Somebody who starts a project means to use it.
            if team
                .max_groups_per_user
                .is_some_and(|limit| cx.store.memberships_count(me).is_ok_and(|n| n >= limit))
            {
                return conflict("you are already in as many groups as this team allows");
            }
            join = Some(me);
            Some(me)
        };

        let name = GroupName::new(new.name)?;
        let shown = display_name(&new.display_name)?;
        if cx.store.group_find_by_name(team.id, name.as_str())?.is_some() {
            return conflict(format!("group name {} is taken", name.as_str()));
        }
        let ranges = cx.store.team_ranges(team.id)?;
        let in_use = UserService::ids_in_use(cx, team.id)?;
        let gid = match new.gid {
            Some(gid) => {
                if !ranges.contains_gid(Gid(gid)) {
                    return invalid(format!("gid {gid} is outside the team's gid ranges"));
                }
                if in_use.contains(&gid) {
                    return conflict(format!("gid {gid} is taken"));
                }
                Gid(gid)
            }
            None => ranges
                .lowest_free_gid(|id| in_use.contains(&id))
                .ok_or_else(|| DomainError::Conflict("the team's gid ranges are used up".into()))?,
        };
        let id = cx
            .store
            .group_insert(team.id, name.as_str(), &shown, new.visibility, gid, owner)?;
        if let Some(me) = join {
            cx.store.group_set_members(id, &[me])?;
        }
        // Somebody's own project waits for approval where the team asks for that; one an
        // admin creates is approved by being created (DESIGN §2.9).
        let waits = join.is_some() && team.group_approval;
        if waits {
            cx.store.group_set_status(id, GroupStatus::Pending, "")?;
        }
        let limit = match new.quota {
            None => Some(DEFAULT_GROUP_QUOTA),
            Some(bytes) => quota(bytes)?,
        };
        // More than everybody gets takes somebody to say yes: an admin creating it, or
        // whoever approves it.
        if join.is_some() && !waits && limit.is_none_or(|b| b > DEFAULT_GROUP_QUOTA) {
            return invalid(
                "more than 1 TB (or no limit) is for a team admin to give: create the project with 1 TB and ask them to raise it",
            );
        }
        cx.store.group_set_details(id, &description(&new.description)?, limit)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.create",
            Self::target(&team, name.as_str()),
            json!({ "gid": gid.0, "display_name": shown, "visibility": new.visibility.as_str(),
                    "owner": owner.map(|o| o.0), "joined": join.is_some() }),
        )?;
        cx.store.group_get(id)
    }

    /// Name and gid of a normal group. Users whose primary gid it is follow the new gid.
    pub fn update(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, patch: GroupPatch) -> Result<Group> {
        let (group, team, scope) = Self::load(cx, id)?;
        // Of a person's own group only the quota can be set, and only by an admin (below):
        // they must not give themselves room without limit.
        if matches!(group.kind, GroupKind::User { .. })
            && (patch.name.is_some()
                || patch.gid.is_some()
                || patch.display_name.is_some()
                || patch.visibility.is_some()
                || patch.description.is_some())
        {
            return invalid("a user group takes its name and gid from its user; only an admin sets its quota");
        }
        if let Some(raw) = &patch.description {
            authorize(actor, Action::EditGroupAdmins { scope, group: id })?;
            let text = description(raw)?;
            if text != group.description {
                cx.store.group_set_details(id, &text, group.quota)?;
            }
        }
        if let Some(bytes) = patch.quota {
            authorize(actor, Action::ManageGroups(scope))?;
            let limit = quota(bytes)?;
            if limit != group.quota {
                let text = cx.store.group_get(id)?.description;
                cx.store.group_set_details(id, &text, limit)?;
                cx.audit(
                    actor,
                    AuditScope::Team(scope),
                    "group.set_quota",
                    Self::target(&team, group.name.as_str()),
                    json!({ "quota": limit }),
                )?;
            }
        }
        // Only those two: done. A patch that names nothing goes on to where it is refused
        // or allowed like a rename.
        if (patch.description.is_some() || patch.quota.is_some())
            && patch.name.is_none()
            && patch.gid.is_none()
            && patch.display_name.is_none()
            && patch.visibility.is_none()
        {
            return cx.store.group_get(id);
        }
        // Display name and visibility are the owner's to choose; renaming on the machines is not.
        if patch.display_name.is_some() || patch.visibility.is_some() {
            authorize(actor, Action::EditGroupAdmins { scope, group: id })?;
            let shown = match &patch.display_name {
                Some(raw) => display_name(raw)?,
                None => group.display_name.clone(),
            };
            let visibility = patch.visibility.unwrap_or(group.visibility);
            if shown != group.display_name || visibility != group.visibility {
                cx.store.group_set_profile(id, &shown, visibility)?;
                // Stricter now: what others could reach so far comes down with it.
                let lowered = if visibility.max_other() < group.visibility.max_other() {
                    VolumeService::lower_to(cx, id, visibility.max_other())?
                } else {
                    0
                };
                cx.audit(
                    actor,
                    AuditScope::Team(scope),
                    "group.set_profile",
                    Self::target(&team, group.name.as_str()),
                    json!({ "display_name": shown, "visibility": visibility.as_str(), "volumes_lowered": lowered }),
                )?;
            }
            if patch.name.is_none() && patch.gid.is_none() {
                return cx.store.group_get(id);
            }
        }
        authorize(actor, Action::ManageGroups(scope))?;
        let name = match patch.name {
            Some(n) => GroupName::new(n)?,
            None => group.name.clone(),
        };
        if name != group.name && cx.store.group_find_by_name(team.id, name.as_str())?.is_some() {
            return conflict(format!("group name {} is taken", name.as_str()));
        }
        let gid = Gid(patch.gid.unwrap_or(group.gid.0));
        let followers = if gid != group.gid {
            if !cx.store.team_ranges(team.id)?.contains_gid(gid) {
                return invalid(format!("gid {} is outside the team's gid ranges", gid.0));
            }
            if UserService::ids_in_use(cx, team.id)?.contains(&gid.0) {
                return conflict(format!("gid {} is taken", gid.0));
            }
            cx.store.users_with_primary_gid(team.id, group.gid)?
        } else {
            Vec::new()
        };
        cx.store.group_update(id, name.as_str(), gid)?;
        for user in &followers {
            cx.store.user_set_primary_gid(*user, gid)?;
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.update",
            Self::target(&team, group.name.as_str()),
            json!({ "name": name.as_str(), "gid": gid.0, "primary_gid_of": followers.len() }),
        )?;
        cx.store.group_get(id)
    }

    pub fn set_owner(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, owner: Option<&str>) -> Result<GroupDetail> {
        let (group, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::ManageGroups(scope))?;
        if matches!(group.kind, GroupKind::User { .. }) {
            return invalid("a user group is owned by its user");
        }
        let owner_id = match owner {
            Some(name) => Some(Self::resolve(cx, team.id, &[name.to_string()])?.remove(0).id),
            None => None,
        };
        cx.store.group_set_owner(id, owner_id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.set_owner",
            Self::target(&team, group.name.as_str()),
            json!({ "owner": owner }),
        )?;
        Self::get(cx, actor, id)
    }

    pub fn set_admins(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, usernames: &[String]) -> Result<GroupDetail> {
        let (group, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::EditGroupAdmins { scope, group: id })?;
        let users = Self::resolve(cx, team.id, usernames)?;
        cx.store
            .group_set_admins(id, &users.iter().map(|u| u.id).collect::<Vec<_>>())?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.set_admins",
            Self::target(&team, group.name.as_str()),
            json!({ "admins": users.iter().map(|u| u.username.as_str()).collect::<Vec<_>>() }),
        )?;
        Self::get(cx, actor, id)
    }

    /// Replaces the member list. With `max_groups_per_user` set, nobody is added past it
    /// (the fallback for NFS servers that only see 16 groups, DESIGN §10.5).
    pub fn set_members(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, usernames: &[String]) -> Result<GroupDetail> {
        let (group, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::EditMembers { scope, group: id })?;
        let users = Self::resolve(cx, team.id, usernames)?;
        let before = cx.store.group_members(id)?;
        if let Some(limit) = team.max_groups_per_user {
            let mut over = Vec::new();
            for user in users.iter().filter(|u| !before.contains(&u.id)) {
                if cx.store.memberships_count(user.id)? >= limit {
                    over.push(user.username.as_str().to_string());
                }
            }
            if !over.is_empty() {
                return conflict(format!(
                    "a user may be in at most {limit} groups in this team; already there: {over:?}"
                ));
            }
        }
        let ids: Vec<UserId> = users.iter().map(|u| u.id).collect();
        cx.store.group_set_members(id, &ids)?;
        let names = |pick: &dyn Fn(&UserId) -> bool| -> Result<Vec<String>> {
            let mut out = Vec::new();
            for uid in before.iter().chain(ids.iter()).filter(|u| pick(u)) {
                let name = cx.store.user_get(*uid)?.username.as_str().to_string();
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            Ok(out)
        };
        let added = names(&|u| !before.contains(u))?;
        let removed = names(&|u| !ids.contains(u))?;
        // Those added or taken out hear of it, not the one who did it.
        let changes: Vec<(UserId, &'static str)> = ids
            .iter()
            .filter(|u| !before.contains(u))
            .map(|u| (*u, "member.added"))
            .chain(
                before
                    .iter()
                    .filter(|u| !ids.contains(u))
                    .map(|u| (*u, "member.removed")),
            )
            .collect();
        let by = match actor.account_id {
            Some(a) => cx.store.account_get(a).map(|a| a.login).unwrap_or_default(),
            None => String::new(),
        };
        for (user, kind) in changes {
            let to = NoticeService::account_of(cx, user)?;
            NoticeService::send(
                cx,
                Some(actor),
                to,
                Notice {
                    kind,
                    team: Some(team.id),
                    data: json!({ "team": team.name, "group": group.name.as_str(), "label": Self::label(&group),
                                  "by": by }),
                    link: format!("/groups/{}", id.0),
                },
            )?;
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.set_members",
            Self::target(&team, group.name.as_str()),
            json!({ "added": added, "removed": removed }),
        )?;
        Self::get(cx, actor, id)
    }

    /// A group that is somebody's primary gid is kept unless `force`, which first moves
    /// those users back to their own group (invariant 7). Live volumes always block
    /// (§10.6 invariant 2).
    /// Approves or rejects a project group that waits for approval (DESIGN §2.9). A
    /// rejected one can still be approved; an active one is not taken back this way.
    pub fn decide(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: GroupId,
        approve: bool,
        reason: &str,
        grant: Option<u64>,
    ) -> Result<Group> {
        let (group, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::ApproveGroups(scope))?;
        let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        check_text("reason", &reason, 500)?;
        match (group.status, approve) {
            (GroupStatus::Pending | GroupStatus::Rejected, true) => {
                // Whoever approves may give another quota than was asked for.
                if let Some(bytes) = grant {
                    cx.store.group_set_details(id, &group.description, quota(bytes)?)?;
                }
                cx.store.group_set_status(id, GroupStatus::Active, "")?
            }
            (GroupStatus::Pending, false) => cx.store.group_set_status(id, GroupStatus::Rejected, &reason)?,
            _ => return conflict(format!("the group is {}", group.status.as_str())),
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            if approve { "group.approve" } else { "group.reject" },
            Self::target(&team, group.name.as_str()),
            json!({ "reason": reason, "quota": grant }),
        )?;
        let now = cx.store.group_get(id)?;
        // Whoever asked for it hears how it went.
        if let GroupKind::Normal { owner: Some(owner) } = now.kind {
            let to = NoticeService::account_of(cx, owner)?;
            NoticeService::send(
                cx,
                Some(actor),
                to,
                Notice {
                    kind: if approve { "group.approved" } else { "group.rejected" },
                    team: Some(team.id),
                    data: json!({ "team": team.name, "group": now.name.as_str(), "label": Self::label(&now),
                                  "reason": reason, "quota": now.quota.unwrap_or(0), "asked": group.quota.unwrap_or(0) }),
                    link: format!("/groups/{}", id.0),
                },
            )?;
        }
        Ok(now)
    }

    fn label(g: &Group) -> String {
        if g.display_name.is_empty() {
            g.name.as_str().to_string()
        } else {
            g.display_name.clone()
        }
    }

    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, force: bool) -> Result<()> {
        let (group, team, scope) = Self::load(cx, id)?;
        // Its owner may withdraw a project that was never approved.
        let withdrawn = group.status != GroupStatus::Active && actor.owner_of.contains(&id);
        if !withdrawn {
            authorize(actor, Action::ManageGroups(scope))?;
        }
        if matches!(group.kind, GroupKind::User { .. }) {
            return invalid("a user group goes away with its user");
        }
        // Archived ones do not block: their records stay and lose the group.
        let live: Vec<String> = cx
            .store
            .volumes_of_group(id)?
            .into_iter()
            .filter(|v| !v.is_archived())
            .map(|v| v.path)
            .collect();
        if !live.is_empty() {
            return conflict(format!(
                "the group still has volumes; hand them over or archive them first: {live:?}"
            ));
        }
        let primary = cx.store.users_with_primary_gid(team.id, group.gid)?;
        if !primary.is_empty() {
            if !force {
                return conflict(format!(
                    "{} users have this group as their primary gid; use force to move them back to their own group",
                    primary.len()
                ));
            }
            for user in &primary {
                let uid = cx.store.user_get(*user)?.uid;
                cx.store.user_set_primary_gid(*user, Gid(uid.0))?;
            }
        }
        cx.store.group_delete(id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.delete",
            Self::target(&team, group.name.as_str()),
            json!({ "gid": group.gid.0, "primary_gid_reset": primary.len() }),
        )
    }
}
