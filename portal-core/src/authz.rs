//! The single authorization decision point. The permission matrix of DESIGN §3 (and the
//! storage rows of §10.6) is the `match` in [`authorize`]: one cell, one arm, tested
//! table-driven.

use std::collections::BTreeSet;

use crate::entity::{AccountId, ChildPolicy, GroupId, IdentityId, OrgId, TeamId, UserId};
use crate::error::{DomainError, Result};

/// Who is asking. Built once per request from the session's Account (DESIGN §9.2).
#[derive(Debug, Clone, Default)]
pub struct Actor {
    pub account_id: Option<AccountId>,
    pub is_system_admin: bool,
    pub org_admin_of: BTreeSet<OrgId>,
    pub team_admin_of: BTreeSet<TeamId>,
    /// POSIX users linked to this account.
    pub posix_users: Vec<(TeamId, UserId)>,
    /// Group roles of those users. A user group counts as owned by its user.
    pub owner_of: BTreeSet<GroupId>,
    pub admin_of: BTreeSet<GroupId>,
    pub member_of: BTreeSet<GroupId>,
    /// Groups whose plans the account's users may ask for and look after besides their owner
    /// and admins: the entitlement `plans` (DESIGN §11.2).
    pub plans_of: BTreeSet<GroupId>,
    /// What the account's roles let it do, per team (DESIGN §3.1).
    pub team_perms: std::collections::BTreeMap<TeamId, BTreeSet<Permission>>,
    /// Identities the account holds, with the end of each membership (DESIGN §2.11).
    pub identities: std::collections::BTreeMap<IdentityId, Option<i64>>,
    /// Identities whose members the account manages.
    pub identity_admin_of: BTreeSet<IdentityId>,
    /// The default identities of the orgs the account is a member of: held without end.
    pub default_identities: BTreeSet<IdentityId>,
}

/// One thing that can be done in a team (DESIGN §3.1). Roles are sets of these; a team
/// admin has them all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Permission {
    UsersManage,
    UsersHostGroups,
    GroupsManage,
    GroupsApprove,
    RegistrationsDecide,
    TokensManage,
    ImportRun,
    AuditView,
    GpusApprove,
    /// Put somebody in a project group without asking them (DESIGN §2.4); everybody else
    /// who manages members invites.
    GroupsAddMembers,
}

impl Permission {
    pub const ALL: [Permission; 10] = [
        Permission::UsersManage,
        Permission::UsersHostGroups,
        Permission::GroupsManage,
        Permission::GroupsApprove,
        Permission::RegistrationsDecide,
        Permission::TokensManage,
        Permission::ImportRun,
        Permission::AuditView,
        Permission::GpusApprove,
        Permission::GroupsAddMembers,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Permission::UsersManage => "users.manage",
            Permission::UsersHostGroups => "users.host_groups",
            Permission::GroupsManage => "groups.manage",
            Permission::GroupsApprove => "groups.approve",
            Permission::RegistrationsDecide => "registrations.decide",
            Permission::TokensManage => "tokens.manage",
            Permission::ImportRun => "import.run",
            Permission::AuditView => "audit.view",
            Permission::GpusApprove => "gpus.approve",
            Permission::GroupsAddMembers => "groups.add_members",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == s)
    }
}

impl Actor {
    /// The actor's POSIX user in `team`, if any.
    pub fn user_in(&self, team: TeamId) -> Option<UserId> {
        self.posix_users.iter().find(|(t, _)| *t == team).map(|(_, u)| *u)
    }

    /// Whether the account holds `identity` at `now`.
    pub fn holds(&self, identity: IdentityId, now: i64) -> bool {
        self.default_identities.contains(&identity)
            || self
                .identities
                .get(&identity)
                .is_some_and(|until| until.is_none_or(|u| now < u))
    }

    /// Whether a resource of `identity` (in `org`) is for this account: nobody's identity,
    /// one it holds, or the org admin (DESIGN §2.11). Team admins get no exception.
    pub fn fits(&self, org: OrgId, identity: Option<IdentityId>, now: i64) -> bool {
        match identity {
            None => true,
            Some(i) => self.is_system_admin || self.org_admin_of.contains(&org) || self.holds(i, now),
        }
    }
}

/// Where a team sits; services resolve this before calling `authorize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TeamScope {
    pub org: OrgId,
    pub team: TeamId,
}

#[derive(Debug, Clone, Copy)]
pub enum Action {
    // system only
    ManageOrgs,
    ManageAccounts,
    /// Which NFS shares the machine doing jobs mounts (DESIGN §10.8): that reaches into the
    /// system the portal runs on, so it is not a team's or an org's to decide.
    ManageMountPoints,
    // system, org admin
    ManageTeams {
        org: OrgId,
    },
    /// Add, change and delete identities, appoint their admins, give resources to them.
    ManageIdentities {
        org: OrgId,
    },
    /// Add and remove members of one identity, decide requests for it: its own admins too.
    ManageIdentityMembers {
        org: OrgId,
        identity: IdentityId,
    },
    SetRanges(TeamScope),
    RegisterStorage(TeamScope),
    ManageVolumeTemplates,
    // system, org admin, team admin
    ManageUsers(TeamScope),
    SetHostGroups(TeamScope),
    ManageGroups(TeamScope),
    ManageTokens(TeamScope),
    Import(TeamScope),
    DecideRegistration(TeamScope),
    ViewAudit(TeamScope),
    /// Decide on GPU requests (DESIGN §11.2).
    ApproveGpus(TeamScope),
    /// The settings of a team's nodes and GPUs; identities are checked by the service.
    ManageNodes(TeamScope),
    /// Decide on a project group that waits for approval.
    ApproveGroups(TeamScope),
    /// Give roles to accounts in the team: its admins only.
    ManageRoles(TeamScope),
    // group level
    EditGroupAdmins {
        scope: TeamScope,
        group: GroupId,
    },
    /// Invite into the group and take members out (DESIGN §2.4).
    EditMembers {
        scope: TeamScope,
        group: GroupId,
    },
    /// Put people in any project group of the team without asking them.
    AddMembers(TeamScope),
    /// Make subgroups of `group` and give them owners (DESIGN §2.12): its owner and admins.
    /// They then do for the subgroups what owners do, as `owner_of` says.
    ManageSubgroups {
        scope: TeamScope,
        group: GroupId,
    },
    ManageVolumes {
        scope: TeamScope,
        group: GroupId,
    },
    /// Ask for plans of `group` and change, withdraw and end them (DESIGN §11.2): its owner and
    /// admins, and members given the entitlement `plans`.
    ManagePlans {
        scope: TeamScope,
        group: GroupId,
    },
    /// Create, change, archive and restore volumes of `group`: its owner and admins.
    /// Handing a volume to another group is the owner's alone.
    TransferVolume {
        scope: TeamScope,
        group: GroupId,
    },
    /// Create a volume in a place whose `child_policy` is `policy`: below a volume of
    /// `group`, or directly in a storage (`None`).
    CreateChildVolume {
        scope: TeamScope,
        group: Option<GroupId>,
        policy: ChildPolicy,
    },
    // reading
    ViewOrg {
        org: OrgId,
    },
    /// What every member of the team may see: names, ids, groups. Not contact data.
    ViewTeam(TeamScope),
    // self service
    CreateOwnGroup {
        team: TeamId,
    },
    EditOwnUser {
        user: UserId,
    },
}

pub fn authorize(actor: &Actor, action: Action) -> Result<()> {
    if actor.is_system_admin {
        return Ok(());
    }
    let org_admin = |org: &OrgId| actor.org_admin_of.contains(org);
    let team_admin = |s: &TeamScope| org_admin(&s.org) || actor.team_admin_of.contains(&s.team);
    let in_team = |team: &TeamId| actor.posix_users.iter().any(|(t, _)| t == team);
    let owner = |g: &GroupId| actor.owner_of.contains(g);
    let role = |team: &TeamId, p: Permission| actor.team_perms.get(team).is_some_and(|ps| ps.contains(&p));
    let may = |s: &TeamScope, p: Permission| team_admin(s) || role(&s.team, p);

    let allowed = match action {
        Action::ManageOrgs | Action::ManageAccounts | Action::ManageMountPoints => false,
        Action::ManageTeams { org } | Action::ManageIdentities { org } => org_admin(&org),
        Action::ManageIdentityMembers { org, identity } => {
            org_admin(&org) || actor.identity_admin_of.contains(&identity)
        }
        // Templates are global rows: any org admin maintains them (§10.3).
        Action::ManageVolumeTemplates => !actor.org_admin_of.is_empty(),
        Action::SetRanges(s) | Action::RegisterStorage(s) => org_admin(&s.org),
        // A team admin may do all of these; so may an account with a role that names it.
        Action::ManageUsers(s) => may(&s, Permission::UsersManage),
        Action::SetHostGroups(s) => may(&s, Permission::UsersHostGroups),
        Action::ManageGroups(s) => may(&s, Permission::GroupsManage),
        Action::ManageTokens(s) => may(&s, Permission::TokensManage),
        Action::Import(s) => may(&s, Permission::ImportRun),
        Action::DecideRegistration(s) => may(&s, Permission::RegistrationsDecide),
        Action::ViewAudit(s) => may(&s, Permission::AuditView),
        Action::ApproveGpus(s) => may(&s, Permission::GpusApprove),
        Action::AddMembers(s) => may(&s, Permission::GroupsAddMembers),
        Action::ManageNodes(s) => team_admin(&s),
        Action::ApproveGroups(s) => may(&s, Permission::GroupsApprove),
        Action::ManageRoles(s) => team_admin(&s),
        Action::EditGroupAdmins { scope, group } => team_admin(&scope) || owner(&group),
        Action::EditMembers { scope, group } | Action::ManageSubgroups { scope, group } => {
            team_admin(&scope) || owner(&group) || actor.admin_of.contains(&group)
        }
        Action::ManageVolumes { scope, group } => {
            team_admin(&scope) || owner(&group) || actor.admin_of.contains(&group)
        }
        Action::ManagePlans { scope, group } => {
            team_admin(&scope) || owner(&group) || actor.admin_of.contains(&group) || actor.plans_of.contains(&group)
        }
        Action::TransferVolume { scope, group } => team_admin(&scope) || owner(&group),
        Action::CreateChildVolume { scope, group, policy } => {
            let of = |f: fn(&Actor) -> &BTreeSet<GroupId>| group.is_some_and(|g| f(actor).contains(&g));
            team_admin(&scope)
                || of(|a| &a.owner_of)
                || of(|a| &a.admin_of)
                || match policy {
                    ChildPolicy::Managers => false,
                    ChildPolicy::Members => of(|a| &a.member_of),
                    ChildPolicy::Everyone => in_team(&scope.team),
                }
        }
        Action::ViewOrg { org } => org_admin(&org),
        // Whoever has a role in the team has to see what it is about.
        Action::ViewTeam(s) => team_admin(&s) || in_team(&s.team) || actor.team_perms.contains_key(&s.team),
        Action::CreateOwnGroup { team } => in_team(&team),
        Action::EditOwnUser { user } => actor.posix_users.iter().any(|(_, u)| *u == user),
    };
    if allowed {
        Ok(())
    } else {
        Err(DomainError::Forbidden)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix() {
        let scope = TeamScope {
            org: OrgId(1),
            team: TeamId(10),
        };
        let other = TeamScope {
            org: OrgId(2),
            team: TeamId(20),
        };
        let g = GroupId(100);
        let system = Actor {
            is_system_admin: true,
            ..Default::default()
        };
        let org_admin = Actor {
            org_admin_of: [OrgId(1)].into(),
            ..Default::default()
        };
        let team_admin = Actor {
            team_admin_of: [TeamId(10)].into(),
            ..Default::default()
        };
        let user = Actor {
            posix_users: vec![(TeamId(10), UserId(7))],
            ..Default::default()
        };
        let group_owner = Actor {
            owner_of: [g].into(),
            ..user.clone()
        };
        let group_admin = Actor {
            admin_of: [g].into(),
            ..user.clone()
        };
        let member = Actor {
            member_of: [g].into(),
            ..user.clone()
        };
        let planner = Actor {
            plans_of: [g].into(),
            ..member.clone()
        };
        let reviewer = Actor {
            team_perms: [(
                TeamId(10),
                [Permission::RegistrationsDecide, Permission::GroupsApprove].into(),
            )]
            .into(),
            ..Default::default()
        };
        assert_eq!(Permission::parse("groups.approve"), Some(Permission::GroupsApprove));
        assert!(Permission::ALL
            .iter()
            .all(|p| Permission::parse(p.as_str()) == Some(*p)));
        let child = |policy| Action::CreateChildVolume {
            scope,
            group: Some(g),
            policy,
        };
        let in_storage = |policy| Action::CreateChildVolume {
            scope,
            group: None,
            policy,
        };

        // (actor, action, expected)
        let table = [
            (&system, Action::ManageOrgs, true),
            (&org_admin, Action::ManageOrgs, false),
            (&org_admin, Action::ManageAccounts, false),
            (&system, Action::ManageMountPoints, true),
            (&org_admin, Action::ManageMountPoints, false),
            (&team_admin, Action::ManageMountPoints, false),
            (&org_admin, Action::ManageTeams { org: OrgId(1) }, true),
            (&org_admin, Action::ManageTeams { org: OrgId(2) }, false),
            (&org_admin, Action::SetRanges(scope), true),
            (&org_admin, Action::SetRanges(other), false),
            (&org_admin, Action::ManageVolumeTemplates, true),
            (&team_admin, Action::ManageVolumeTemplates, false),
            (&team_admin, Action::SetRanges(scope), false),
            (&team_admin, Action::ManageUsers(scope), true),
            (&team_admin, Action::SetHostGroups(scope), true),
            (&team_admin, Action::SetHostGroups(other), false),
            (&team_admin, Action::RegisterStorage(scope), false),
            (&team_admin, Action::ManageTokens(scope), true),
            (&team_admin, Action::ViewAudit(scope), true),
            (&org_admin, Action::ManageGroups(scope), true),
            (&user, Action::SetHostGroups(scope), false),
            (&user, Action::Import(scope), false),
            (&user, Action::ManageUsers(scope), false),
            (&user, Action::ViewAudit(scope), false),
            // group owner: admins list, members, volumes
            (&group_owner, Action::EditGroupAdmins { scope, group: g }, true),
            (&group_owner, Action::EditMembers { scope, group: g }, true),
            (&group_owner, Action::ManageVolumes { scope, group: g }, true),
            (
                &group_owner,
                Action::EditMembers {
                    scope,
                    group: GroupId(101),
                },
                false,
            ),
            (&group_owner, Action::ManageGroups(scope), false),
            (&group_owner, Action::TransferVolume { scope, group: g }, true),
            // group admin: members and volumes, not the admins list, not handing volumes over
            (&group_admin, Action::EditGroupAdmins { scope, group: g }, false),
            (&group_admin, Action::EditMembers { scope, group: g }, true),
            (&group_admin, Action::ManageVolumes { scope, group: g }, true),
            (&group_admin, Action::TransferVolume { scope, group: g }, false),
            (&member, Action::ManageVolumes { scope, group: g }, false),
            (&member, Action::EditMembers { scope, group: g }, false),
            // subgroups: whoever manages the group (§2.12)
            (&group_owner, Action::ManageSubgroups { scope, group: g }, true),
            (&group_admin, Action::ManageSubgroups { scope, group: g }, true),
            (&team_admin, Action::ManageSubgroups { scope, group: g }, true),
            (&member, Action::ManageSubgroups { scope, group: g }, false),
            (
                &group_owner,
                Action::ManageSubgroups {
                    scope,
                    group: GroupId(101),
                },
                false,
            ),
            // adding without asking: team admins, not the group's own managers (§2.4)
            (&team_admin, Action::AddMembers(scope), true),
            (&team_admin, Action::AddMembers(other), false),
            (&group_owner, Action::AddMembers(scope), false),
            (&group_admin, Action::AddMembers(scope), false),
            // plans: owner, admins, team admins, and a member given the entitlement
            (&group_owner, Action::ManagePlans { scope, group: g }, true),
            (&group_admin, Action::ManagePlans { scope, group: g }, true),
            (&team_admin, Action::ManagePlans { scope, group: g }, true),
            (&member, Action::ManagePlans { scope, group: g }, false),
            (&planner, Action::ManagePlans { scope, group: g }, true),
            (&planner, Action::ManageVolumes { scope, group: g }, false),
            (&planner, Action::EditMembers { scope, group: g }, false),
            (
                &planner,
                Action::ManagePlans {
                    scope,
                    group: GroupId(101),
                },
                false,
            ),
            (&team_admin, Action::EditGroupAdmins { scope, group: g }, true),
            (&team_admin, Action::ManageVolumes { scope, group: g }, true),
            // sub-volumes by child_policy
            (&group_owner, child(ChildPolicy::Managers), true),
            (&group_admin, child(ChildPolicy::Managers), true),
            (&member, child(ChildPolicy::Managers), false),
            (&member, child(ChildPolicy::Members), true),
            (&group_admin, child(ChildPolicy::Members), true),
            (&user, child(ChildPolicy::Members), false),
            (&user, child(ChildPolicy::Everyone), true),
            (&team_admin, child(ChildPolicy::Managers), true),
            (&org_admin, child(ChildPolicy::Everyone), true),
            // directly in a storage: team admins, or everyone once it is opened
            (&team_admin, in_storage(ChildPolicy::Managers), true),
            (&group_owner, in_storage(ChildPolicy::Managers), false),
            (&user, in_storage(ChildPolicy::Members), false),
            (&user, in_storage(ChildPolicy::Everyone), true),
            // roles: a reviewer decides registrations and new groups, and nothing else
            (&reviewer, Action::DecideRegistration(scope), true),
            (&reviewer, Action::ApproveGroups(scope), true),
            (&reviewer, Action::ViewTeam(scope), true),
            (&reviewer, Action::ManageUsers(scope), false),
            (&reviewer, Action::ManageGroups(scope), false),
            (&reviewer, Action::ManageRoles(scope), false),
            (&reviewer, Action::DecideRegistration(other), false),
            (&team_admin, Action::ApproveGroups(scope), true),
            (&team_admin, Action::ManageRoles(scope), true),
            (&user, Action::ApproveGroups(scope), false),
            (&group_owner, Action::ApproveGroups(scope), false),
            // reading
            (&user, Action::ViewTeam(scope), true),
            (&user, Action::ViewTeam(other), false),
            (&team_admin, Action::ViewTeam(scope), true),
            (&team_admin, Action::ViewOrg { org: OrgId(1) }, false),
            (&org_admin, Action::ViewOrg { org: OrgId(1) }, true),
            // self service
            (&user, Action::CreateOwnGroup { team: TeamId(10) }, true),
            (&user, Action::CreateOwnGroup { team: TeamId(20) }, false),
            (&user, Action::EditOwnUser { user: UserId(7) }, true),
            (&user, Action::EditOwnUser { user: UserId(8) }, false),
        ];
        for (i, (actor, action, expected)) in table.into_iter().enumerate() {
            assert_eq!(authorize(actor, action).is_ok(), expected, "row {i}: {action:?}");
        }
        let nobody = Actor::default();
        assert!(authorize(&nobody, Action::ViewTeam(scope)).is_err());
        assert_eq!(user.user_in(TeamId(10)), Some(UserId(7)));
        assert_eq!(user.user_in(TeamId(20)), None);
    }
}
