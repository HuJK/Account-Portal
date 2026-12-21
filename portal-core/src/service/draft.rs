//! Projects drafted before they exist (DESIGN §2.9). A draft is what a project group is to
//! be, who is to be in it and the volumes it is to get. It holds nothing on the machines or
//! the NAS, not even its name or a gid: two drafts may want the same name or the same
//! place, and neither sees the other's volumes. It becomes a project group with its volumes
//! in one step: created by its owner where the team does not review new projects, or
//! submitted and then approved. Everything is checked again at that moment, and what is in
//! the way (the name taken meanwhile, the place taken, the volume above gone) stops it with
//! a list of problems, for whoever decides to fix or to send back.

use portal_types::storage::Visibility;
use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::vo::{check_text, GroupName};

use super::auth::AuthService;
use super::group::{self, GroupService, DEFAULT_GROUP_QUOTA};
use super::notice::{Notice, NoticeService};
use super::volume::{GroupChoice, NewVolume, Place, TemplateChoice, VolumeService};
use super::{AuditScope, Cx};

/// Drafts one person may keep in a team at a time.
const MAX_DRAFTS: usize = 20;
/// Volumes one draft may plan.
const MAX_VOLUMES: usize = 50;

pub struct NewDraft {
    pub name: String,
    pub display_name: String,
    pub visibility: Visibility,
    pub description: String,
    /// Bytes: `None` is the default ([`DEFAULT_GROUP_QUOTA`]), 0 no limit.
    pub quota: Option<u64>,
}

#[derive(Default)]
pub struct DraftPatch {
    pub name: Option<String>,
    pub display_name: Option<String>,
    pub visibility: Option<Visibility>,
    pub description: Option<String>,
    /// Bytes, 0 for no limit.
    pub quota: Option<u64>,
}

/// Something that keeps a draft from becoming a project as it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The planned volume it is about; `None`: the project itself.
    pub volume: Option<i64>,
    /// `name_invalid`, `name_taken`, `owner_limit`, `drafter_gone`, `storage_gone`,
    /// `parent_gone`, `parent_archived`, `not_allowed`, `closed_above`,
    /// `volume_name_invalid`, `volume_taken`, `volume_twice`.
    pub code: &'static str,
    pub detail: String,
}

/// What the asker may do with a draft.
#[derive(Debug, Clone, Copy, Default)]
pub struct Abilities {
    pub edit: bool,
    pub submit: bool,
    pub withdraw: bool,
    /// Create it right away, without review.
    pub create: bool,
    pub decide: bool,
    pub delete: bool,
}

/// A planned volume with where it would go: `storage:/path`.
pub struct PlannedVolume {
    pub volume: DraftVolume,
    pub storage: Option<Storage>,
    pub path: Option<String>,
}

pub struct DraftView {
    pub draft: Draft,
    pub owner: String,
    pub members: Vec<String>,
    pub volumes: Vec<PlannedVolume>,
    pub problems: Vec<Problem>,
    pub may: Abilities,
}

pub struct DraftService;

impl DraftService {
    fn load(cx: &Cx<'_>, id: DraftId) -> Result<(Draft, Team, TeamScope)> {
        let draft = cx.store.draft_get(id)?;
        let team = cx.store.team_get(draft.team_id)?;
        let scope = cx.scope(team.id)?;
        Ok((draft, team, scope))
    }

    fn owns(actor: &Actor, d: &Draft) -> bool {
        actor.user_in(d.team_id) == Some(d.owner)
    }

    fn abilities(actor: &Actor, team: &Team, scope: TeamScope, d: &Draft) -> Abilities {
        let own = Self::owns(actor, d);
        let manage = authorize(actor, Action::ManageGroups(scope)).is_ok();
        let approve = authorize(actor, Action::ApproveGroups(scope)).is_ok();
        let open = d.status != DraftStatus::Submitted;
        Abilities {
            // Whoever decides may mend a submitted draft rather than send it back.
            edit: (own && open) || manage || (approve && !open),
            submit: own && open && team.group_approval,
            withdraw: own && !open,
            create: own && open && (!team.group_approval || manage),
            decide: approve && d.status != DraftStatus::Draft,
            delete: own || manage,
        }
    }

    /// The owner, and whoever looks after the team's groups or decides on them once it was
    /// submitted. For anybody else it is not there.
    fn check_visible(actor: &Actor, scope: TeamScope, d: &Draft) -> Result<()> {
        let decides = d.status != DraftStatus::Draft && authorize(actor, Action::ApproveGroups(scope)).is_ok();
        if Self::owns(actor, d) || authorize(actor, Action::ManageGroups(scope)).is_ok() || decides {
            Ok(())
        } else {
            Err(DomainError::NotFound(format!("draft {}", d.id.0)))
        }
    }

    fn label(d: &Draft) -> String {
        if d.display_name.is_empty() {
            d.name.clone()
        } else {
            d.display_name.clone()
        }
    }

    fn target(team: &Team, d: &Draft) -> String {
        format!("team:{}/draft:{}", team.name, d.name)
    }

    /// The quota as a form gives it: `None` the default, 0 no limit.
    fn limit(bytes: Option<u64>) -> Result<Option<u64>> {
        match bytes {
            None => Ok(Some(DEFAULT_GROUP_QUOTA)),
            Some(b) => group::quota(b),
        }
    }

    /// Anybody with a user in the team drafts a project of their own.
    pub fn create(cx: &mut Cx<'_>, actor: &Actor, team: TeamId, new: NewDraft) -> Result<Draft> {
        let team = cx.store.team_get(team)?;
        let scope = cx.scope(team.id)?;
        authorize(actor, Action::CreateOwnGroup { team: team.id })?;
        let me = actor.user_in(team.id).ok_or(DomainError::Forbidden)?;
        if cx.store.drafts_of_owner(me)?.len() >= MAX_DRAFTS {
            return conflict(format!(
                "at most {MAX_DRAFTS} drafts at a time: finish or delete one first"
            ));
        }
        let name = GroupName::new(new.name)?;
        let d = Draft {
            id: DraftId(0),
            team_id: team.id,
            owner: me,
            account: actor.account_id,
            name: name.as_str().to_string(),
            display_name: group::display_name(&new.display_name)?,
            visibility: new.visibility,
            description: group::description(&new.description)?,
            quota: Self::limit(new.quota)?,
            members: Vec::new(),
            status: DraftStatus::Draft,
            reason: String::new(),
            created_at: cx.now,
            submitted_at: None,
        };
        let id = cx.store.draft_insert(&d)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.create",
            Self::target(&team, &d),
            json!({ "display_name": d.display_name }),
        )?;
        cx.store.draft_get(id)
    }

    /// The drafts of the team the asker may see: their own, those waiting for them to decide,
    /// and all of them for whoever looks after the team's groups.
    pub fn list(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<Draft>> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::ViewTeam(scope))?;
        let mut all = cx.store.drafts_of_team(team)?;
        all.retain(|d| Self::check_visible(actor, scope, d).is_ok());
        Ok(all)
    }

    pub fn get(cx: &Cx<'_>, actor: &Actor, id: DraftId) -> Result<DraftView> {
        let (d, team, scope) = Self::load(cx, id)?;
        Self::check_visible(actor, scope, &d)?;
        let name = |u: UserId| cx.store.user_get(u).map(|u| u.username.as_str().to_string());
        let mut volumes = Vec::new();
        for v in cx.store.draft_volumes(id)? {
            let storage = cx.store.storage_get(v.storage).ok();
            let path = match v.parent {
                None => Some(v.name.clone()),
                Some(p) => cx.store.volume_get(p).ok().map(|p| format!("{}/{}", p.path, v.name)),
            };
            volumes.push(PlannedVolume {
                volume: v,
                storage,
                path,
            });
        }
        Ok(DraftView {
            owner: name(d.owner)?,
            members: d.members.iter().filter_map(|u| name(*u).ok()).collect(),
            volumes,
            problems: Self::problems(cx, &d)?,
            may: Self::abilities(actor, &team, scope, &d),
            draft: d,
        })
    }

    fn editable(cx: &Cx<'_>, actor: &Actor, id: DraftId) -> Result<(Draft, Team, TeamScope)> {
        let (d, team, scope) = Self::load(cx, id)?;
        Self::check_visible(actor, scope, &d)?;
        if !Self::abilities(actor, &team, scope, &d).edit {
            return Err(if d.status == DraftStatus::Submitted {
                DomainError::Conflict("it waits for approval: withdraw it to change it".into())
            } else {
                DomainError::Forbidden
            });
        }
        Ok((d, team, scope))
    }

    pub fn update(cx: &mut Cx<'_>, actor: &Actor, id: DraftId, patch: DraftPatch) -> Result<Draft> {
        let (mut d, team, scope) = Self::editable(cx, actor, id)?;
        if let Some(name) = patch.name {
            d.name = GroupName::new(name)?.as_str().to_string();
        }
        if let Some(shown) = patch.display_name {
            d.display_name = group::display_name(&shown)?;
        }
        if let Some(v) = patch.visibility {
            d.visibility = v;
        }
        if let Some(text) = patch.description {
            d.description = group::description(&text)?;
        }
        if let Some(bytes) = patch.quota {
            d.quota = group::quota(bytes)?;
        }
        cx.store.draft_update(&d)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.update",
            Self::target(&team, &d),
            json!({ "name": d.name, "display_name": d.display_name, "visibility": d.visibility.as_str(),
                    "quota": d.quota }),
        )?;
        Ok(d)
    }

    /// Who is to be in it besides its owner, by username.
    pub fn set_members(cx: &mut Cx<'_>, actor: &Actor, id: DraftId, usernames: &[String]) -> Result<Draft> {
        let (mut d, team, scope) = Self::editable(cx, actor, id)?;
        let mut members = Vec::new();
        for name in usernames {
            let u = cx
                .store
                .user_find_by_username(team.id, name)?
                .ok_or_else(|| DomainError::NotFound(format!("user {name}")))?;
            if u.id != d.owner && !members.contains(&u.id) {
                members.push(u.id);
            }
        }
        d.members = members;
        cx.store.draft_update(&d)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.members",
            Self::target(&team, &d),
            json!({ "members": usernames }),
        )?;
        Ok(d)
    }

    /// Plans a volume: checked now as its owner would create it, and again when the draft
    /// becomes a project.
    pub fn add_volume(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: DraftId,
        place: Place,
        name: &str,
        template: Option<String>,
    ) -> Result<DraftVolume> {
        let (d, team, scope) = Self::editable(cx, actor, id)?;
        let planned = cx.store.draft_volumes(id)?;
        if planned.len() >= MAX_VOLUMES {
            return conflict(format!("a draft plans at most {MAX_VOLUMES} volumes"));
        }
        let name = name.trim().to_string();
        let path =
            VolumeService::precheck(cx, actor, team.id, place, &name).map_err(|(_, why)| DomainError::Conflict(why))?;
        let (storage, parent) = match place {
            Place::Storage(s) => (s, None),
            Place::Below(v) => (cx.store.volume_get(v)?.storage, Some(v)),
        };
        if planned
            .iter()
            .any(|v| v.storage == storage && v.parent == parent && v.name == name)
        {
            return conflict(format!("{path} is planned already"));
        }
        if let Some(key) = template.as_deref().filter(|k| !k.is_empty()) {
            cx.store.template_get(key)?;
        }
        let v = DraftVolume {
            id: 0,
            draft: id,
            storage,
            parent,
            name,
            template,
        };
        let vid = cx.store.draft_volume_insert(&v)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.volume_add",
            Self::target(&team, &d),
            json!({ "path": path }),
        )?;
        Ok(DraftVolume { id: vid, ..v })
    }

    pub fn rename_volume(cx: &mut Cx<'_>, actor: &Actor, id: DraftId, volume: i64, name: &str) -> Result<()> {
        let (d, team, scope) = Self::editable(cx, actor, id)?;
        let name = name.trim();
        crate::storage::volume_path("", name)?;
        cx.store.draft_volume_rename(id, volume, name)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.volume_rename",
            Self::target(&team, &d),
            json!({ "volume": volume, "name": name }),
        )
    }

    pub fn remove_volume(cx: &mut Cx<'_>, actor: &Actor, id: DraftId, volume: i64) -> Result<()> {
        let (d, team, scope) = Self::editable(cx, actor, id)?;
        cx.store.draft_volume_delete(id, volume)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.volume_remove",
            Self::target(&team, &d),
            json!({ "volume": volume }),
        )
    }

    /// What keeps the draft from becoming a project right now. Nothing is reserved while it
    /// is a draft, so this can change by itself: somebody takes the name, a volume above is
    /// archived or removed, a place stops letting others create in it or enter it.
    pub fn problems(cx: &Cx<'_>, d: &Draft) -> Result<Vec<Problem>> {
        let mut out = Vec::new();
        let mut say =
            |volume: Option<i64>, code: &'static str, detail: String| out.push(Problem { volume, code, detail });
        match GroupName::new(d.name.clone()) {
            Err(e) => say(None, "name_invalid", e.to_string()),
            Ok(name) => {
                if cx.store.group_find_by_name(d.team_id, name.as_str())?.is_some() {
                    say(None, "name_taken", format!("the name {} is taken", name.as_str()));
                }
            }
        }
        let team = cx.store.team_get(d.team_id)?;
        if let Err(e) = GroupService::check_owner_limits(cx, &team, d.owner) {
            say(None, "owner_limit", e.to_string());
        }
        let volumes = cx.store.draft_volumes(d.id)?;
        if volumes.is_empty() {
            return Ok(out);
        }
        // Where its volumes go is decided with the eyes of whoever drafted it.
        let drafter = match d.account.map(|a| cx.store.account_get(a)).transpose() {
            Ok(Some(account)) => Some(AuthService::actor_of(&*cx.store, &account)?),
            _ => None,
        };
        let Some(drafter) = drafter else {
            say(None, "drafter_gone", "the account that drafted it is gone".into());
            return Ok(out);
        };
        let mut paths = std::collections::BTreeSet::new();
        for v in volumes {
            let place = match v.parent {
                None => Place::Storage(v.storage),
                Some(p) => Place::Below(p),
            };
            match VolumeService::precheck(cx, &drafter, d.team_id, place, &v.name) {
                Err((code, detail)) => say(Some(v.id), code, detail),
                Ok(path) => {
                    if !paths.insert((v.storage, path.clone())) {
                        say(Some(v.id), "volume_twice", format!("{path} is planned twice"));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Sends it to whoever approves project groups. It has to be sound now; it is checked
    /// again when approved.
    pub fn submit(cx: &mut Cx<'_>, actor: &Actor, id: DraftId) -> Result<Draft> {
        let (mut d, team, scope) = Self::load(cx, id)?;
        Self::check_visible(actor, scope, &d)?;
        if !Self::abilities(actor, &team, scope, &d).submit {
            return if !team.group_approval {
                conflict("this team does not review new projects: create it")
            } else {
                Err(DomainError::Forbidden)
            };
        }
        Self::sound(cx, &d)?;
        d.status = DraftStatus::Submitted;
        d.submitted_at = Some(cx.now);
        d.reason.clear();
        cx.store.draft_update(&d)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.submit",
            Self::target(&team, &d),
            json!({}),
        )?;
        let by = cx.store.user_get(d.owner)?.username.as_str().to_string();
        let label = if d.display_name.is_empty() {
            d.name.clone()
        } else {
            d.display_name.clone()
        };
        NoticeService::tell_deciders(
            cx,
            actor.account_id,
            &|_, a| authorize(a, Action::ApproveGroups(scope)).is_ok(),
            Notice {
                kind: "group.asked",
                team: Some(team.id),
                data: json!({ "team": team.name, "group": label, "by": by }),
                link: format!("/drafts/{}", d.id.0),
            },
        )?;
        Ok(d)
    }

    /// Takes a submitted draft back to change it.
    pub fn withdraw(cx: &mut Cx<'_>, actor: &Actor, id: DraftId) -> Result<Draft> {
        let (mut d, team, scope) = Self::load(cx, id)?;
        Self::check_visible(actor, scope, &d)?;
        if !Self::abilities(actor, &team, scope, &d).withdraw {
            return Err(DomainError::Forbidden);
        }
        d.status = DraftStatus::Draft;
        cx.store.draft_update(&d)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.withdraw",
            Self::target(&team, &d),
            json!({}),
        )?;
        Ok(d)
    }

    fn sound(cx: &Cx<'_>, d: &Draft) -> Result<()> {
        let problems = Self::problems(cx, d)?;
        if problems.is_empty() {
            return Ok(());
        }
        conflict(format!(
            "the draft cannot become a project as it stands: {}",
            problems
                .iter()
                .map(|p| p.detail.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        ))
    }

    /// Its owner creates it right away, where the team does not review new projects (or
    /// they look after the team's groups).
    pub fn create_now(cx: &mut Cx<'_>, actor: &Actor, id: DraftId) -> Result<Group> {
        let (d, team, scope) = Self::load(cx, id)?;
        Self::check_visible(actor, scope, &d)?;
        if !Self::abilities(actor, &team, scope, &d).create {
            return if team.group_approval {
                conflict("this team reviews new projects: submit it for review")
            } else {
                Err(DomainError::Forbidden)
            };
        }
        // More than everybody gets takes somebody else's yes.
        if authorize(actor, Action::ManageGroups(scope)).is_err() && d.quota.is_none_or(|b| b > DEFAULT_GROUP_QUOTA) {
            return invalid(
                "more than 1 TB (or no limit) is for a team admin to give: make it 1 TB and ask them to raise it later",
            );
        }
        Self::apply(cx, actor, &team, scope, d, None)
    }

    /// Approves a submitted draft (or one sent back): it becomes the project group with its
    /// volumes, or, if something is in the way, nothing changes and the problems are said.
    /// Whoever approves may give another quota than was asked for (bytes, 0 for no limit).
    pub fn approve(cx: &mut Cx<'_>, actor: &Actor, id: DraftId, grant: Option<u64>) -> Result<Group> {
        let (d, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::ApproveGroups(scope))?;
        if d.status == DraftStatus::Draft {
            return conflict("it has not been submitted");
        }
        let asked = d.quota;
        let quota = grant.map(group::quota).transpose()?;
        let g = Self::apply(cx, actor, &team, scope, d.clone(), quota)?;
        let to = NoticeService::account_of(cx, d.owner)?;
        NoticeService::send(
            cx,
            Some(actor),
            to,
            Notice {
                kind: "group.approved",
                team: Some(team.id),
                data: json!({ "team": team.name, "group": d.name, "label": Self::label(&d),
                              "quota": g.quota.unwrap_or(0), "asked": asked.unwrap_or(0) }),
                link: format!("/groups/{}", g.id.0),
            },
        )?;
        Ok(g)
    }

    /// Sends it back with a reason; its owner may change it and submit it again.
    pub fn reject(cx: &mut Cx<'_>, actor: &Actor, id: DraftId, reason: &str) -> Result<Draft> {
        let (mut d, team, scope) = Self::load(cx, id)?;
        authorize(actor, Action::ApproveGroups(scope))?;
        if d.status != DraftStatus::Submitted {
            return conflict("only a submitted draft is sent back");
        }
        let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        check_text("reason", &reason, 500)?;
        d.status = DraftStatus::Rejected;
        d.reason = reason.clone();
        cx.store.draft_update(&d)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.reject",
            Self::target(&team, &d),
            json!({ "reason": reason }),
        )?;
        let to = NoticeService::account_of(cx, d.owner)?;
        NoticeService::send(
            cx,
            Some(actor),
            to,
            Notice {
                kind: "group.rejected",
                team: Some(team.id),
                data: json!({ "team": team.name, "group": d.name, "label": Self::label(&d), "reason": reason }),
                link: format!("/drafts/{}", d.id.0),
            },
        )?;
        Ok(d)
    }

    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: DraftId) -> Result<()> {
        let (d, team, scope) = Self::load(cx, id)?;
        Self::check_visible(actor, scope, &d)?;
        if !Self::abilities(actor, &team, scope, &d).delete {
            return Err(DomainError::Forbidden);
        }
        cx.store.draft_delete(id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "draft.delete",
            Self::target(&team, &d),
            json!({}),
        )
    }

    /// The draft becomes the project group, its members and its volumes, all or nothing:
    /// whatever fails takes the rest back with it (one transaction).
    fn apply(
        cx: &mut Cx<'_>,
        actor: &Actor,
        team: &Team,
        scope: TeamScope,
        d: Draft,
        quota: Option<Option<u64>>,
    ) -> Result<Group> {
        Self::sound(cx, &d)?;
        let name = GroupName::new(d.name.clone())?;
        // The owner is its first member; the others the draft names are asked in and join
        // once they say yes (DESIGN §2.4). Somebody who left the team since is not asked.
        let members = vec![d.owner];
        let mut invited = Vec::new();
        for u in &d.members {
            if cx.store.user_get(*u).is_ok_and(|x| x.team_id == team.id) && *u != d.owner && !invited.contains(u) {
                invited.push(*u);
            }
        }
        let limit = quota.unwrap_or(d.quota);
        let id = GroupService::insert_project(
            cx,
            team,
            &name,
            &d.display_name,
            d.visibility,
            None,
            Some(d.owner),
            &members,
            &d.description,
            limit,
        )?;
        let made = cx.store.group_get(id)?;
        GroupService::send_invitations(cx, Some(actor), d.account, &made, team, &invited)?;
        let volumes = cx.store.draft_volumes(d.id)?;
        if !volumes.is_empty() {
            // As whoever drafted them, now that the group is theirs.
            let account = cx.store.account_get(d.account.ok_or(DomainError::Forbidden)?)?;
            let drafter = AuthService::actor_of(&*cx.store, &account)?;
            for v in &volumes {
                let place = match v.parent {
                    None => Place::Storage(v.storage),
                    Some(p) => Place::Below(p),
                };
                let template = match v.template.as_deref() {
                    None => TemplateChoice::Default,
                    Some("") => TemplateChoice::None,
                    Some(key) => TemplateChoice::Key(key.to_string()),
                };
                VolumeService::create(
                    cx,
                    &drafter,
                    place,
                    NewVolume {
                        name: v.name.clone(),
                        group: GroupChoice::Existing(id),
                        template,
                        group_mode: None,
                        other_mode: None,
                    },
                )
                .map_err(|e| DomainError::Conflict(format!("volume {}: {e}", v.name)))?;
            }
        }
        cx.store.draft_delete(d.id)?;
        let g = cx.store.group_get(id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "group.create",
            format!("team:{}/group:{}", team.name, name.as_str()),
            json!({ "gid": g.gid.0, "display_name": d.display_name, "visibility": d.visibility.as_str(),
                    "owner": d.owner.0, "from_draft": d.id.0, "volumes": volumes.len(),
                    "approved": d.status != DraftStatus::Draft, "quota": limit, "invited": invited.len() }),
        )?;
        Ok(g)
    }
}
