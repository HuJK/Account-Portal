//! Groups: normal groups (projects), the user groups that follow their users, and the team's
//! team-everyone. The rules that differ between them are a `match` on [`GroupKind`]; for the
//! two special ones they are all about who is in it and who owns it (DESIGN §2.4, §9.2).

use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::vo::{check_text, Gid, GroupName};
use portal_types::quota::QuotaKind;
use portal_types::storage::Visibility;

use super::notice::{Notice, NoticeService};
use super::quota::QuotaService;
use super::user::UserService;
use super::volume::VolumeService;
use super::{AuditScope, Cx};

pub struct NewGroup {
    /// The POSIX group name (the id): `^[a-z_][a-z0-9_-]{0,31}$`.
    pub name: String,
    /// What people call it: free text, may be empty.
    pub display_name: String,
    /// Default `other_mode` of its volumes. `None`: that of the group above, or public_read.
    pub visibility: Option<Visibility>,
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
    /// Make it a subgroup of this project group (DESIGN §2.12): whoever manages that one may,
    /// and it is not reviewed.
    pub parent: Option<GroupId>,
}

/// What a new project may use when nobody says: 1 TiB.
pub const DEFAULT_GROUP_QUOTA: u64 = 1 << 40;
/// What a person's own group gets (set by the database when the user is made): 100 GiB.
pub const DEFAULT_USER_GROUP_QUOTA: u64 = 100 << 30;
/// Longest description in bytes.
const MAX_DESCRIPTION: usize = 2000;

pub(super) fn description(raw: &str) -> Result<String> {
    let v = raw.trim().to_string();
    if v.len() > MAX_DESCRIPTION || v.chars().any(|c| c.is_control() && c != '\n') {
        return invalid(format!(
            "the description may have at most {MAX_DESCRIPTION} bytes and no control characters"
        ));
    }
    Ok(v)
}

/// 0 is how a form says "no limit".
pub(super) fn quota(bytes: u64) -> Result<Option<u64>> {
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

pub(super) fn display_name(raw: &str) -> Result<String> {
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
    /// Members given the entitlement `plans` (DESIGN §11.2); the owner and admins have it anyway.
    pub planners: Vec<String>,
    /// Asked in, not yet answered (DESIGN §2.4).
    pub invited: Vec<String>,
    /// Everybody in it: `members` and the members of its subgroups (DESIGN §2.12).
    pub all_members: Vec<String>,
    /// The group above, when the asker may see it.
    pub parent: Option<Group>,
    /// Its subgroups one level down that the asker may see.
    pub subgroups: Vec<Group>,
}

/// An invitation as the person asked sees it.
#[derive(Debug, Clone)]
pub struct MyInvitation {
    pub group: Group,
    pub team: Team,
    /// The login of whoever asked.
    pub by: Option<String>,
    pub at: i64,
}

/// The entitlement to ask for a group's plans and look after them (DESIGN §11.2).
pub const PLANS: &str = "plans";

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
        let (group, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        // Whoever is asked in sees what they are asked into, a private group too.
        let asked = || -> Result<bool> {
            Ok(match actor.user_in(team.id) {
                Some(me) => cx.store.invitation_get(id, me)?.is_some(),
                None => false,
            })
        };
        if Self::check_visible(actor, scope, &group).is_err() && !asked()? {
            return Err(DomainError::NotFound(format!("group {}", id.0)));
        }
        let name = |id: UserId| cx.store.user_get(id).map(|u| u.username.as_str().to_string());
        // team-everyone's owner is root, nobody of the team: none here, `kind` says which.
        let owner = match group.kind {
            GroupKind::User { user_id } => Some(name(user_id)?),
            GroupKind::Everyone => None,
            GroupKind::Normal { owner } => owner.map(name).transpose()?,
        };
        let names = |ids: Vec<UserId>| ids.into_iter().map(name).collect::<Result<Vec<_>>>();
        let all = Self::sees_all(actor, scope);
        let seen = |g: &Group| Self::may_see(actor, all, g.id, g.visibility == Visibility::Private);
        let parent = match group.parent {
            Some(p) => Some(cx.store.group_get(p)?).filter(seen),
            None => None,
        };
        let mut subgroups = cx.store.group_children(id)?;
        subgroups.retain(seen);
        Ok(GroupDetail {
            owner,
            admins: names(cx.store.group_admins(id)?)?,
            members: names(cx.store.group_members(id)?)?,
            planners: names(cx.store.group_entitled(id, PLANS)?)?,
            invited: names(cx.store.invitations_of_group(id)?.into_iter().map(|i| i.user).collect())?,
            all_members: names(cx.store.group_members_all(id)?)?,
            parent,
            subgroups,
            group,
        })
    }

    /// Team admins create any group. Everybody else creates a project of their own: they
    /// become the owner and the first member, the gid is allocated, and `max_owned_groups`
    /// caps how many they may hold so the gid range cannot be drained (DESIGN §10.1).
    /// With `parent` it is a subgroup, made by whoever manages that group and not reviewed
    /// (DESIGN §2.12).
    pub fn create(cx: &mut Cx<'_>, actor: &Actor, team: TeamId, new: NewGroup) -> Result<Group> {
        let team = cx.store.team_get(team)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        let parent = match new.parent {
            Some(p) => Some(Self::check_parent(cx, actor, &team, scope, p)?),
            None => None,
        };
        let mut join = None;
        let owner = if authorize(actor, Action::ManageGroups(scope)).is_ok() {
            match &new.owner {
                Some(name) => Some(Self::resolve(cx, team.id, std::slice::from_ref(name))?.remove(0).id),
                None => None,
            }
        } else {
            if parent.is_none() {
                authorize(actor, Action::CreateOwnGroup { team: team.id })?;
            }
            let me = actor.user_in(team.id).ok_or(DomainError::Forbidden)?;
            if new.gid.is_some() || new.owner.is_some() {
                return Err(DomainError::Forbidden);
            }
            // Where new projects are reviewed they are drafted and submitted (DESIGN §2.9); a
            // subgroup is part of a project that was.
            if team.group_approval && parent.is_none() {
                return conflict("this team reviews new projects: draft the project and submit it for review");
            }
            Self::check_owner_limits(cx, &team, me)?;
            join = Some(me);
            Some(me)
        };

        let name = GroupName::new(new.name)?;
        let shown = display_name(&new.display_name)?;
        let visibility = new
            .visibility
            .unwrap_or_else(|| parent.as_ref().map(|p| p.visibility).unwrap_or_default());
        let limit = match new.quota {
            None => Some(DEFAULT_GROUP_QUOTA),
            Some(bytes) => quota(bytes)?,
        };
        // More than everybody gets takes an admin to say yes.
        if join.is_some() && limit.is_none_or(|b| b > DEFAULT_GROUP_QUOTA) {
            return invalid(
                "more than 1 TB (or no limit) is for a team admin to give: create the project with 1 TB and ask them to raise it",
            );
        }
        let id = Self::insert_project(
            cx,
            &team,
            &name,
            &shown,
            visibility,
            new.gid,
            owner,
            join.as_slice(),
            &description(&new.description)?,
            limit,
        )?;
        if let Some(p) = &parent {
            cx.store.group_set_parent(id, Some(p.id))?;
        }
        let made = cx.store.group_get(id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.create",
            Self::target(&team, name.as_str()),
            json!({ "gid": made.gid.0, "display_name": shown, "visibility": visibility.as_str(),
                    "owner": owner.map(|o| o.0), "joined": join.is_some(),
                    "parent": parent.as_ref().map(|p| p.name.as_str()) }),
        )?;
        Ok(made)
    }

    /// A group that may get a subgroup from the actor: a live project group of the team
    /// they see and manage.
    fn check_parent(cx: &Cx<'_>, actor: &Actor, team: &Team, scope: TeamScope, id: GroupId) -> Result<Group> {
        let p = cx.store.group_get(id)?;
        if p.team_id != team.id {
            return Err(DomainError::NotFound(format!("group {}", id.0)));
        }
        Self::check_visible(actor, scope, &p)?;
        authorize(actor, Action::ManageSubgroups { scope, group: id })?;
        if !matches!(p.kind, GroupKind::Normal { .. }) {
            return invalid("only a project group has subgroups: not a user group, not team-everyone");
        }
        match p.status {
            GroupStatus::Active => Ok(p),
            GroupStatus::Pending => conflict(format!("project group {} is waiting for approval", p.name.as_str())),
            GroupStatus::Rejected => conflict(format!("project group {} was not approved", p.name.as_str())),
        }
    }

    /// Puts a project group below another one, or (`None`) at the top (DESIGN §2.12). Going
    /// below a group takes both sides: the group's owner, since the managers above will do what
    /// its owner does, and whoever manages the group above (checked in [`Self::check_parent`]),
    /// which gets its members. Leaving takes either side, and the managers above already count
    /// as its owners. Whoever manages the team's groups does either alone. Refused when it would
    /// end up below itself, or when a volume would become unreachable because its group's
    /// members are no longer in the group of the volume above.
    pub fn set_parent(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, parent: Option<GroupId>) -> Result<GroupDetail> {
        let (group, team, scope) = Self::load(cx, id)?;
        if authorize(actor, Action::ManageGroups(scope)).is_err() {
            authorize(actor, Action::EditGroupAdmins { scope, group: id })?;
        }
        Self::check_not_special(&group)?;
        if group.parent == parent {
            return Self::get(cx, actor, id);
        }
        let above = match parent {
            Some(p) => {
                let p = Self::check_parent(cx, actor, &team, scope, p)?;
                if cx.store.group_below(id)?.contains(&p.id) {
                    return invalid("a group cannot go below itself or one of its subgroups");
                }
                Some(p)
            }
            None => None,
        };
        cx.store.group_set_parent(id, parent)?;
        VolumeService::check_all_reachable(cx, team.id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.set_parent",
            Self::target(&team, group.name.as_str()),
            json!({ "parent": above.as_ref().map(|p| p.name.as_str()),
                    "was": group.parent.map(|p| cx.store.group_get(p).map(|g| g.name.as_str().to_string())).transpose()? }),
        )?;
        Self::get(cx, actor, id)
    }

    /// What keeps `user` from owning one more project: `max_owned_groups`, so the gid range
    /// cannot be drained, and `max_groups_per_user`, since its owner is its first member.
    pub(super) fn check_owner_limits(cx: &Cx<'_>, team: &Team, user: UserId) -> Result<()> {
        if cx.store.groups_owned_count(user)? >= team.max_owned_groups {
            return conflict(format!(
                "a user may own at most {} groups in this team",
                team.max_owned_groups
            ));
        }
        if team
            .max_groups_per_user
            .is_some_and(|limit| cx.store.memberships_count(user).is_ok_and(|n| n >= limit))
        {
            return conflict("already in as many groups as this team allows");
        }
        Ok(())
    }

    /// A new, active project group: the name checked free, the gid given or the lowest free
    /// one, its members and its details set.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn insert_project(
        cx: &mut Cx<'_>,
        team: &Team,
        name: &GroupName,
        shown: &str,
        visibility: Visibility,
        gid: Option<u32>,
        owner: Option<UserId>,
        members: &[UserId],
        description: &str,
        limit: Option<u64>,
    ) -> Result<GroupId> {
        if cx.store.group_find_by_name(team.id, name.as_str())?.is_some() {
            return conflict(format!("group name {} is taken", name.as_str()));
        }
        let ranges = cx.store.team_ranges(team.id)?;
        let in_use = UserService::ids_in_use(cx, team.id)?;
        let gid = match gid {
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
            .group_insert(team.id, name.as_str(), shown, visibility, gid, owner)?;
        if !members.is_empty() {
            cx.store.group_set_members(id, members)?;
        }
        cx.store.group_set_details(id, description, limit)?;
        Ok(id)
    }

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
        if group.kind == GroupKind::Everyone && patch.name.as_deref().is_some_and(|n| n != group.name.as_str()) {
            return invalid("team-everyone keeps its name");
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

    /// Team admins give any project an owner. Whoever manages the group above a subgroup
    /// gives it one of the team's users, within that user's `max_owned_groups` (DESIGN §2.12).
    pub fn set_owner(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, owner: Option<&str>) -> Result<GroupDetail> {
        let (group, team, scope) = Self::load(cx, id)?;
        let admin = authorize(actor, Action::ManageGroups(scope)).is_ok();
        if !admin {
            let parent = group.parent.ok_or(DomainError::Forbidden)?;
            authorize(actor, Action::ManageSubgroups { scope, group: parent })?;
        }
        Self::check_not_special(&group)?;
        let owner_id = match owner {
            Some(name) => Some(Self::resolve(cx, team.id, &[name.to_string()])?.remove(0).id),
            None if admin => None,
            None => return invalid("a subgroup keeps an owner: name who takes it over"),
        };
        if !admin {
            if let Some(o) = owner_id.filter(|o| group.kind != GroupKind::Normal { owner: Some(*o) }) {
                if cx.store.groups_owned_count(o)? >= team.max_owned_groups {
                    return conflict(format!(
                        "a user may own at most {} groups in this team",
                        team.max_owned_groups
                    ));
                }
            }
        }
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
        Self::check_not_special(&group)?;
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

    /// Which members may ask for the group's plans and look after them besides its owner and
    /// admins (the entitlement `plans`, DESIGN §11.2): whoever edits the members. Only members;
    /// leaving the group takes it away. Not for the special groups, whose members are fixed.
    pub fn set_planners(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, usernames: &[String]) -> Result<GroupDetail> {
        let (group, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::EditMembers { scope, group: id })?;
        Self::check_not_special(&group)?;
        let users = Self::resolve(cx, team.id, usernames)?;
        let members = cx.store.group_members(id)?;
        let outside: Vec<&str> = users
            .iter()
            .filter(|u| !members.contains(&u.id))
            .map(|u| u.username.as_str())
            .collect();
        if !outside.is_empty() {
            return invalid(format!("only members may be given it: {outside:?}"));
        }
        cx.store
            .group_set_entitled(id, PLANS, &users.iter().map(|u| u.id).collect::<Vec<_>>())?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.set_planners",
            Self::target(&team, group.name.as_str()),
            json!({ "planners": users.iter().map(|u| u.username.as_str()).collect::<Vec<_>>() }),
        )?;
        Self::get(cx, actor, id)
    }

    /// Replaces the member list. Taking people out is for whoever manages the members;
    /// putting people in without asking them takes `groups.add_members` (team admins), the
    /// others invite (DESIGN §2.4). With `max_groups_per_user` set, nobody is added past it
    /// (the fallback for NFS servers that only see 16 groups, DESIGN §10.5).
    pub fn set_members(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, usernames: &[String]) -> Result<GroupDetail> {
        let (group, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::EditMembers { scope, group: id })?;
        Self::check_not_special(&group)?;
        let users = Self::resolve(cx, team.id, usernames)?;
        let before = cx.store.group_members(id)?;
        let adds: Vec<&str> = users
            .iter()
            .filter(|u| !before.contains(&u.id))
            .map(|u| u.username.as_str())
            .collect();
        if !adds.is_empty() && authorize(actor, Action::AddMembers(scope)).is_err() {
            return Err(DomainError::Conflict(format!(
                "joining takes their yes: invite them instead (POST /groups/{}/invitations): {adds:?}",
                id.0
            )));
        }
        Self::write_members(cx, actor, &group, &team, scope, &users)?;
        Self::get(cx, actor, id)
    }

    /// The members a bulk import gives a group: whoever may import puts them in (DESIGN §5).
    pub(super) fn import_members(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, usernames: &[String]) -> Result<()> {
        let (group, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::Import(scope))?;
        Self::check_not_special(&group)?;
        let users = Self::resolve(cx, team.id, usernames)?;
        Self::write_members(cx, actor, &group, &team, scope, &users)
    }

    /// Joining a subgroup is joining the groups above it as well (DESIGN §2.12), so those
    /// count too.
    fn check_room(cx: &Cx<'_>, team: &Team, group: &Group, users: &[&User]) -> Result<()> {
        let Some(limit) = team.max_groups_per_user else {
            return Ok(());
        };
        let mut chain = vec![group.id];
        let mut at = group.parent;
        while let Some(p) = at.filter(|p| !chain.contains(p)) {
            chain.push(p);
            at = cx.store.group_get(p)?.parent;
        }
        let mut over = Vec::new();
        for user in users {
            let mut gained = 0;
            for g in &chain {
                if !cx.store.group_members_all(*g)?.contains(&user.id) {
                    gained += 1;
                }
            }
            if gained > 0 && cx.store.memberships_count(user.id)? + gained > limit {
                over.push(user.username.as_str().to_string());
            }
        }
        if !over.is_empty() {
            return conflict(format!(
                "a user may be in at most {limit} groups in this team; already there: {over:?}"
            ));
        }
        Ok(())
    }

    fn write_members(
        cx: &mut Cx<'_>,
        actor: &Actor,
        group: &Group,
        team: &Team,
        scope: TeamScope,
        users: &[User],
    ) -> Result<()> {
        let id = group.id;
        let before = cx.store.group_members(id)?;
        Self::check_room(
            cx,
            team,
            group,
            &users.iter().filter(|u| !before.contains(&u.id)).collect::<Vec<_>>(),
        )?;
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
        let by = Self::login_of(cx, actor.account_id);
        for (user, kind) in changes {
            let to = NoticeService::account_of(cx, user)?;
            NoticeService::send(
                cx,
                Some(actor),
                to,
                Notice {
                    kind,
                    team: Some(team.id),
                    data: json!({ "team": team.name, "group": group.name.as_str(), "label": Self::label(group),
                                  "by": by }),
                    link: format!("/groups/{}", id.0),
                },
            )?;
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.set_members",
            Self::target(team, group.name.as_str()),
            json!({ "added": added, "removed": removed }),
        )
    }

    fn login_of(cx: &Cx<'_>, account: Option<AccountId>) -> String {
        account
            .and_then(|a| cx.store.account_get(a).ok())
            .map(|a| a.login)
            .unwrap_or_default()
    }

    /// Asks people into the group (DESIGN §2.4): whoever manages its members, or may put
    /// people in anyway. They join once they say yes; somebody already asked stays asked.
    pub fn invite(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, usernames: &[String]) -> Result<GroupDetail> {
        let (group, team, scope) = Self::load(cx, id)?;
        if authorize(actor, Action::AddMembers(scope)).is_err() {
            authorize(actor, Action::EditMembers { scope, group: id })?;
        }
        Self::check_not_special(&group)?;
        let users = Self::resolve(cx, team.id, usernames)?;
        let members = cx.store.group_members(id)?;
        let already: Vec<&str> = users
            .iter()
            .filter(|u| members.contains(&u.id))
            .map(|u| u.username.as_str())
            .collect();
        if !already.is_empty() {
            return conflict(format!("already members: {already:?}"));
        }
        let ids: Vec<UserId> = users.iter().map(|u| u.id).collect();
        Self::send_invitations(cx, Some(actor), actor.account_id, &group, &team, &ids)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.invite",
            Self::target(&team, group.name.as_str()),
            json!({ "users": users.iter().map(|u| u.username.as_str()).collect::<Vec<_>>() }),
        )?;
        Self::get(cx, actor, id)
    }

    /// Writes the invitations and tells each person, once: asking again changes nothing.
    pub(super) fn send_invitations(
        cx: &mut Cx<'_>,
        actor: Option<&Actor>,
        by: Option<AccountId>,
        group: &Group,
        team: &Team,
        users: &[UserId],
    ) -> Result<()> {
        let login = Self::login_of(cx, by);
        for user in users {
            if cx.store.invitation_get(group.id, *user)?.is_some() {
                continue;
            }
            cx.store.invitation_insert(group.id, *user, by, cx.now)?;
            let to = NoticeService::account_of(cx, *user)?;
            NoticeService::send(
                cx,
                actor,
                to,
                Notice {
                    kind: "group.invited",
                    team: Some(team.id),
                    data: json!({ "team": team.name, "group": group.name.as_str(), "label": Self::label(group),
                                  "by": login }),
                    link: "/todo".into(),
                },
            )?;
        }
        Ok(())
    }

    /// Takes an invitation back, before it is answered.
    pub fn cancel_invitation(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, username: &str) -> Result<GroupDetail> {
        let (group, team, scope) = Self::load(cx, id)?;
        if authorize(actor, Action::AddMembers(scope)).is_err() {
            authorize(actor, Action::EditMembers { scope, group: id })?;
        }
        let user = Self::resolve(cx, team.id, &[username.to_string()])?.remove(0);
        if !cx.store.invitation_delete(id, user.id)? {
            return Err(DomainError::NotFound(format!("invitation of {username}")));
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.uninvite",
            Self::target(&team, group.name.as_str()),
            json!({ "user": username }),
        )?;
        Self::get(cx, actor, id)
    }

    /// What the asker's users are asked into, oldest first.
    pub fn my_invitations(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<MyInvitation>> {
        let mut out = Vec::new();
        for (team, user) in &actor.posix_users {
            let team = cx.store.team_get(*team)?;
            for i in cx.store.invitations_of_user(*user)? {
                out.push(MyInvitation {
                    group: cx.store.group_get(i.group)?,
                    team: team.clone(),
                    by: i.invited_by.map(|a| Self::login_of(cx, Some(a))),
                    at: i.created_at,
                });
            }
        }
        out.sort_by_key(|i| i.at);
        Ok(out)
    }

    /// The asker's own invitation into `id`, and their user it is for.
    fn my_invitation(cx: &Cx<'_>, actor: &Actor, id: GroupId) -> Result<(Group, Team, TeamScope, User, Invitation)> {
        let (group, team, scope) = Self::load(cx, id)?;
        let missing = || DomainError::NotFound(format!("invitation into group {}", id.0));
        let me = actor.user_in(team.id).ok_or_else(missing)?;
        let invitation = cx.store.invitation_get(id, me)?.ok_or_else(missing)?;
        Ok((group, team, scope, cx.store.user_get(me)?, invitation))
    }

    /// Says yes: the asker joins (DESIGN §2.4). Their running containers restart to take the
    /// group's gid (§11.3); the page says so before they press it.
    pub fn accept(cx: &mut Cx<'_>, actor: &Actor, id: GroupId) -> Result<Group> {
        let (group, team, scope, me, invitation) = Self::my_invitation(cx, actor, id)?;
        Self::check_not_special(&group)?;
        Self::check_room(cx, &team, &group, &[&me])?;
        let mut members = cx.store.group_members(id)?;
        members.push(me.id);
        cx.store.group_set_members(id, &members)?;
        Self::answered(cx, actor, &group, &team, &me, &invitation, "invitation.accepted")?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.join",
            Self::target(&team, group.name.as_str()),
            json!({ "user": me.username.as_str(), "invited_by": invitation.invited_by.map(|a| a.0) }),
        )?;
        cx.store.group_get(id)
    }

    /// Says no: the invitation goes, and whoever asked hears of it.
    pub fn decline(cx: &mut Cx<'_>, actor: &Actor, id: GroupId) -> Result<()> {
        let (group, team, scope, me, invitation) = Self::my_invitation(cx, actor, id)?;
        cx.store.invitation_delete(id, me.id)?;
        Self::answered(cx, actor, &group, &team, &me, &invitation, "invitation.declined")?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.decline",
            Self::target(&team, group.name.as_str()),
            json!({ "user": me.username.as_str() }),
        )
    }

    fn answered(
        cx: &mut Cx<'_>,
        actor: &Actor,
        group: &Group,
        team: &Team,
        me: &User,
        invitation: &Invitation,
        kind: &'static str,
    ) -> Result<()> {
        NoticeService::send(
            cx,
            Some(actor),
            invitation.invited_by,
            Notice {
                kind,
                team: Some(team.id),
                data: json!({ "team": team.name, "group": group.name.as_str(), "label": Self::label(group),
                              "user": me.username.as_str() }),
                link: format!("/groups/{}", group.id.0),
            },
        )
    }

    /// Who is in a special group, and who owns it, nobody changes (DESIGN §2.4): a user group
    /// is its user's alone, team-everyone has everybody of the team and is owned by root.
    fn check_not_special(group: &Group) -> Result<()> {
        match group.kind {
            GroupKind::User { .. } => {
                invalid("a user group is its user's alone: no owner, admins or members to change")
            }
            GroupKind::Everyone => invalid(
                "team-everyone has everybody of the team in it and is owned by root: no owner, admins or members to change",
            ),
            GroupKind::Normal { .. } => Ok(()),
        }
    }

    /// What people call it: its display name, or its name.
    fn label(g: &Group) -> String {
        if g.display_name.is_empty() {
            g.name.as_str().to_string()
        } else {
            g.display_name.clone()
        }
    }

    /// A group that is somebody's primary gid is kept unless `force`, which first moves
    /// those users back to their own group (invariant 7). Live volumes always block
    /// (§10.6 invariant 2), and so do files on the NAS that still have its gid (§2.5).
    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: GroupId, force: bool) -> Result<()> {
        let (group, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::ManageGroups(scope))?;
        match group.kind {
            GroupKind::User { .. } => return invalid("a user group goes away with its user"),
            GroupKind::Everyone => return invalid("team-everyone lives as long as its team"),
            GroupKind::Normal { .. } => {}
        }
        let below = cx.store.group_children(id)?;
        if !below.is_empty() {
            return conflict(format!(
                "the group has subgroups; delete them or move them elsewhere first: {:?}",
                below.iter().map(|g| g.name.as_str()).collect::<Vec<_>>()
            ));
        }
        // Archived ones do not block: their records stay and lose the group.
        let volumes = cx.store.volumes_of_group(id)?;
        let live: Vec<&str> = volumes
            .iter()
            .filter(|v| !v.is_archived())
            .map(|v| v.path.as_str())
            .collect();
        if !live.is_empty() {
            return conflict(format!(
                "the group still has volumes; hand them over or archive them first: {live:?}"
            ));
        }
        if super::gpu::GpuService::holds_group(cx, id)? {
            return conflict("the group has GPU requests that have not ended; release them first");
        }
        let left = QuotaService::files_left(
            cx,
            team.id,
            QuotaKind::Group,
            group.gid.0,
            |m| m.quota_projects,
            &volumes,
        )?;
        if !left.is_empty() {
            return conflict(format!(
                "files on the NAS still have this group's gid {}: {}; move them away or give them \
                 another group first (the NAS is read about every 5 minutes)",
                group.gid.0,
                left.join("; ")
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
