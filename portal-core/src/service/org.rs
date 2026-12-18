//! Orgs and teams, including the id ranges of a team (DESIGN §2.3, §2.5, §3).

use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::vo::{check_home_pattern, check_label, check_passwd_path, check_text, IdRange, RangeSet};

use super::account::AccountService;
use super::{AuditScope, Cx};

pub struct OrgService;

impl OrgService {
    /// The orgs the actor has anything to do with.
    pub fn list(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<Org>> {
        let mut visible = actor.org_admin_of.clone();
        for team in actor
            .team_admin_of
            .iter()
            .chain(actor.posix_users.iter().map(|(t, _)| t))
        {
            visible.insert(cx.store.team_get(*team)?.org_id);
        }
        let orgs = cx.store.org_list()?;
        Ok(orgs
            .into_iter()
            .filter(|o| actor.is_system_admin || visible.contains(&o.id))
            .collect())
    }

    pub fn create(cx: &mut Cx<'_>, actor: &Actor, name: &str) -> Result<Org> {
        authorize(actor, Action::ManageOrgs)?;
        check_label("org name", name)?;
        let id = cx.store.org_insert(name)?;
        cx.audit(
            actor,
            AuditScope::Org(id),
            "org.create",
            format!("org:{name}"),
            json!({}),
        )?;
        cx.store.org_get(id)
    }

    pub fn rename(cx: &mut Cx<'_>, actor: &Actor, id: OrgId, name: &str) -> Result<Org> {
        authorize(actor, Action::ManageOrgs)?;
        check_label("org name", name)?;
        let old = cx.store.org_get(id)?;
        cx.store.org_rename(id, name)?;
        cx.audit(
            actor,
            AuditScope::Org(id),
            "org.rename",
            format!("org:{}", old.name),
            json!({ "name": name }),
        )?;
        cx.store.org_get(id)
    }

    /// Refused while the org still has teams (DESIGN §2.5).
    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: OrgId) -> Result<()> {
        authorize(actor, Action::ManageOrgs)?;
        let org = cx.store.org_get(id)?;
        if !cx.store.team_list(Some(id))?.is_empty() {
            return conflict("the org still has teams");
        }
        cx.store.org_delete(id)?;
        cx.audit(
            actor,
            AuditScope::Global,
            "org.delete",
            format!("org:{}", org.name),
            json!({}),
        )
    }

    pub fn admins(cx: &Cx<'_>, actor: &Actor, id: OrgId) -> Result<Vec<Account>> {
        authorize(actor, Action::ViewOrg { org: id })?;
        cx.store.org_admins(id)
    }

    pub fn set_admins(cx: &mut Cx<'_>, actor: &Actor, id: OrgId, logins: &[String]) -> Result<Vec<Account>> {
        authorize(actor, Action::ManageOrgs)?;
        let org = cx.store.org_get(id)?;
        let accounts = AccountService::resolve(cx, logins)?;
        cx.store
            .org_set_admins(id, &accounts.iter().map(|a| a.id).collect::<Vec<_>>())?;
        cx.audit(
            actor,
            AuditScope::Org(id),
            "org.set_admins",
            format!("org:{}", org.name),
            json!({ "admins": accounts.iter().map(|a| &a.login).collect::<Vec<_>>() }),
        )?;
        Ok(accounts)
    }
}

pub struct NewTeam {
    pub name: String,
    /// Inclusive `(lo, hi)` pairs.
    pub uid_ranges: Vec<(u32, u32)>,
    pub gid_ranges: Vec<(u32, u32)>,
}

#[derive(Default)]
pub struct TeamPatch {
    pub name: Option<String>,
    pub uid_ranges: Option<Vec<(u32, u32)>>,
    pub gid_ranges: Option<Vec<(u32, u32)>>,
    pub home_pattern: Option<String>,
    pub default_shell: Option<String>,
    pub registration_mode: Option<RegistrationMode>,
    pub registration_code: Option<Option<String>>,
    pub max_owned_groups: Option<u32>,
    pub max_groups_per_user: Option<Option<u32>>,
    /// Whether a project group somebody creates for themselves waits for approval.
    pub group_approval: Option<bool>,
    /// `Some(None)`: homes are not made.
    pub home_nfs: Option<Option<String>>,
    pub home_skel: Option<String>,
    pub home_mode: Option<String>,
    /// team-everyone (DESIGN §2.4): an approved project group of the team, which then has
    /// everybody of the team in it; `Some(None)`: none.
    pub everyone_group: Option<Option<GroupId>>,
}

pub struct TeamService;

impl TeamService {
    pub fn get(cx: &Cx<'_>, actor: &Actor, id: TeamId) -> Result<(Team, RangeSet)> {
        let team = cx.store.team_get(id)?;
        authorize(
            actor,
            Action::ViewTeam(TeamScope {
                org: team.org_id,
                team: id,
            }),
        )?;
        let ranges = cx.store.team_ranges(id)?;
        Ok((team, ranges))
    }

    /// Teams of an org the actor may see.
    pub fn list(cx: &Cx<'_>, actor: &Actor, org: OrgId) -> Result<Vec<Team>> {
        cx.store.org_get(org)?;
        let teams = cx.store.team_list(Some(org))?;
        Ok(teams
            .into_iter()
            .filter(|t| authorize(actor, Action::ViewTeam(TeamScope { org, team: t.id })).is_ok())
            .collect())
    }

    pub fn create(cx: &mut Cx<'_>, actor: &Actor, org: OrgId, new: NewTeam) -> Result<Team> {
        authorize(actor, Action::ManageTeams { org })?;
        cx.store.org_get(org)?;
        check_label("team name", &new.name)?;
        let ranges = range_set(&new.uid_ranges, &new.gid_ranges)?;
        let id = cx.store.team_insert(org, &new.name)?;
        cx.store.team_set_ranges(id, &ranges)?;
        cx.audit(
            actor,
            AuditScope::Team(TeamScope { org, team: id }),
            "team.create",
            format!("team:{}", new.name),
            json!({ "uid_ranges": new.uid_ranges, "gid_ranges": new.gid_ranges }),
        )?;
        cx.store.team_get(id)
    }

    /// Ranges are a resource the org hands to the team, so every part of this belongs to
    /// the org admin (DESIGN §3).
    /// What the team tells its people about projects (DESIGN §2.9): Markdown per language,
    /// shown beside "Create project". Team admins write it; an empty text takes it away.
    pub fn set_notes(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: TeamId,
        notes: std::collections::BTreeMap<String, String>,
    ) -> Result<Team> {
        let mut team = cx.store.team_get(id)?;
        let scope = cx.scope(id)?;
        authorize(actor, Action::ManageGroups(scope))?;
        let mut kept = std::collections::BTreeMap::new();
        for (lang, text) in notes {
            if !["zh", "en"].contains(&lang.as_str()) {
                return invalid(format!("notes are in zh or en, not {lang}"));
            }
            let text = text.trim().replace("\r\n", "\n");
            if text.chars().count() > 20_000 {
                return invalid("notes are at most 20000 characters per language");
            }
            if !text.is_empty() {
                kept.insert(lang, text);
            }
        }
        team.project_notes = kept;
        cx.store.team_update(&team)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "team.notes",
            format!("team:{}", team.name),
            json!({ "languages": team.project_notes.keys().collect::<Vec<_>>() }),
        )?;
        cx.store.team_get(id)
    }

    pub fn update(cx: &mut Cx<'_>, actor: &Actor, id: TeamId, patch: TeamPatch) -> Result<Team> {
        let mut team = cx.store.team_get(id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: id,
        };
        authorize(actor, Action::ManageTeams { org: scope.org })?;
        let mut detail = serde_json::Map::new();

        if patch.uid_ranges.is_some() || patch.gid_ranges.is_some() {
            authorize(actor, Action::SetRanges(scope))?;
            let old = cx.store.team_ranges(id)?;
            let pairs = |r: &[IdRange]| r.iter().map(|r| (r.lo(), r.hi())).collect::<Vec<_>>();
            let uid = patch.uid_ranges.unwrap_or_else(|| pairs(old.uid_ranges()));
            let gid = patch.gid_ranges.unwrap_or_else(|| pairs(old.gid_ranges()));
            let ranges = range_set(&uid, &gid)?;
            // Shrinking must not leave a live id outside: clean up first (§2.3).
            let stray_users: Vec<String> = cx
                .store
                .user_list(id)?
                .iter()
                .filter(|u| !ranges.contains_uid(u.uid))
                .map(|u| u.username.as_str().to_string())
                .collect();
            let stray_groups: Vec<String> = cx
                .store
                .group_list(id)?
                .iter()
                .filter(|g| matches!(g.kind, GroupKind::Normal { .. }) && !ranges.contains_gid(g.gid))
                .map(|g| g.name.as_str().to_string())
                .collect();
            if !stray_users.is_empty() || !stray_groups.is_empty() {
                return conflict(format!(
                    "ids in use would fall outside the ranges: users {stray_users:?}, groups {stray_groups:?}"
                ));
            }
            cx.store.team_set_ranges(id, &ranges)?;
            detail.insert("uid_ranges".into(), json!(uid));
            detail.insert("gid_ranges".into(), json!(gid));
        }
        if let Some(name) = patch.name {
            check_label("team name", &name)?;
            detail.insert("name".into(), json!(name));
            team.name = name;
        }
        if let Some(nfs) = patch.home_nfs {
            let nfs = nfs.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            if let Some(n) = &nfs {
                let Some((host, path)) = n.split_once(':') else {
                    return invalid("where homes go is address:/path, e.g. 10.0.0.7:/pool/Home");
                };
                crate::storage::nfs_target(host, path, "")?;
            }
            detail.insert("home_nfs".into(), json!(nfs));
            team.home_nfs = nfs;
        }
        if let Some(skel) = patch.home_skel {
            let skel = skel.trim().to_string();
            if !skel.is_empty() && (!skel.starts_with('/') || skel.contains("..") || skel.chars().any(char::is_control))
            {
                return invalid("the template for new homes is an absolute path, or empty for none");
            }
            detail.insert("home_skel".into(), json!(skel));
            team.home_skel = skel;
        }
        if let Some(mode) = patch.home_mode {
            let mode = mode.trim().to_string();
            match u32::from_str_radix(&mode, 8) {
                Ok(m) if m <= 0o777 && m & 0o700 == 0o700 => {}
                _ => return invalid("a home's mode is octal like 0750, and its owner may do everything"),
            }
            detail.insert("home_mode".into(), json!(mode));
            team.home_mode = mode;
        }
        if let Some(p) = patch.home_pattern {
            check_home_pattern(&p)?;
            detail.insert("home_pattern".into(), json!(p));
            team.home_pattern = p;
        }
        if let Some(s) = patch.default_shell {
            check_passwd_path("default shell", &s)?;
            detail.insert("default_shell".into(), json!(s));
            team.default_shell = s;
        }
        if let Some(m) = patch.registration_mode {
            detail.insert("registration_mode".into(), json!(format!("{m:?}").to_lowercase()));
            team.registration_mode = m;
        }
        if let Some(code) = patch.registration_code {
            if let Some(c) = &code {
                check_text("registration code", c, 128)?;
                if c.is_empty() {
                    return invalid("registration code must not be empty; send null to remove it");
                }
            }
            // The code itself is a secret of the team: record only that it changed.
            detail.insert("registration_code".into(), json!(code.is_some()));
            team.registration_code = code;
        }
        if let Some(n) = patch.max_owned_groups {
            detail.insert("max_owned_groups".into(), json!(n));
            team.max_owned_groups = n;
        }
        if let Some(on) = patch.group_approval {
            detail.insert("group_approval".into(), json!(on));
            team.group_approval = on;
        }
        if let Some(n) = patch.max_groups_per_user {
            detail.insert("max_groups_per_user".into(), json!(n));
            team.max_groups_per_user = n;
        }
        if let Some(everyone) = patch.everyone_group {
            let name = match everyone {
                Some(g) => {
                    let group = cx.store.group_get(g)?;
                    let fits = group.team_id == id
                        && matches!(group.kind, GroupKind::Normal { .. })
                        && group.status == GroupStatus::Active;
                    if !fits {
                        return invalid("team-everyone is an approved project group of the team");
                    }
                    Some(group.name.as_str().to_string())
                }
                None => None,
            };
            detail.insert("everyone_group".into(), json!(name));
            team.everyone_group = everyone;
        }
        cx.store.team_update(&team)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "team.update",
            format!("team:{}", team.name),
            detail.into(),
        )?;
        cx.store.team_get(id)
    }

    /// Deletes every user, group, range and token of the team. `confirm` must repeat the
    /// team's name (DESIGN §2.5). A team that still has a storage cannot go (§10.6).
    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: TeamId, confirm: &str) -> Result<()> {
        let team = cx.store.team_get(id)?;
        authorize(actor, Action::ManageTeams { org: team.org_id })?;
        if confirm != team.name {
            return invalid("confirm must repeat the team's name");
        }
        if !cx.store.storage_list(id)?.is_empty() {
            return conflict("the team still has a storage");
        }
        cx.store.team_delete(id)?;
        cx.audit(
            actor,
            AuditScope::Org(team.org_id),
            "team.delete",
            format!("team:{}", team.name),
            json!({}),
        )
    }

    pub fn admins(cx: &Cx<'_>, actor: &Actor, id: TeamId) -> Result<Vec<Account>> {
        let scope = cx.scope(id)?;
        authorize(actor, Action::ManageUsers(scope))?;
        cx.store.team_admins(id)
    }

    pub fn set_admins(cx: &mut Cx<'_>, actor: &Actor, id: TeamId, logins: &[String]) -> Result<Vec<Account>> {
        let team = cx.store.team_get(id)?;
        authorize(actor, Action::ManageTeams { org: team.org_id })?;
        let accounts = AccountService::resolve(cx, logins)?;
        cx.store
            .team_set_admins(id, &accounts.iter().map(|a| a.id).collect::<Vec<_>>())?;
        cx.audit(
            actor,
            AuditScope::Team(TeamScope {
                org: team.org_id,
                team: id,
            }),
            "team.set_admins",
            format!("team:{}", team.name),
            json!({ "admins": accounts.iter().map(|a| &a.login).collect::<Vec<_>>() }),
        )?;
        Ok(accounts)
    }
}

fn range_set(uid: &[(u32, u32)], gid: &[(u32, u32)]) -> Result<RangeSet> {
    let build = |pairs: &[(u32, u32)]| {
        pairs
            .iter()
            .map(|(lo, hi)| IdRange::new(*lo, *hi))
            .collect::<Result<Vec<_>>>()
    };
    let uid = build(uid)?;
    if uid.is_empty() {
        return Err(DomainError::Invalid("a team needs at least one uid range".into()));
    }
    RangeSet::new(uid, build(gid)?)
}
