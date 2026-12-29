//! Bulk import (DESIGN §5; work items IMP-05, IMP-06). Preview plans and stores nothing;
//! commit plans again from the resent text, compares the digest, and runs every chosen item
//! through the same services as manual creation, all inside the caller's one transaction.

use std::collections::{BTreeMap, BTreeSet};

use portal_types::import::{CommitRequest, CommitResult, ImportInput, ImportPlan, ImportTarget, ItemAction};
use portal_types::storage::Visibility;
use serde_json::{json, Map, Value};

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::import::{self, ExistingGroup, ExistingUser, Op, TeamView, UserOp};
use crate::vo::CryptHash;

use super::account::AccountService;
use super::group::{GroupService, NewGroup};
use super::user::{AccountLink, NewUser, ProfilePatch, UserPatch, UserService};
use super::{AuditScope, Cx};

pub struct ImportService;

fn target_of(input: &ImportInput) -> ImportTarget {
    match input {
        ImportInput::Posix { target, .. } | ImportInput::Sheet { target, .. } => *target,
    }
}

/// `base` with the keys of `add` laid over it.
fn merged(base: &Value, add: &Map<String, Value>) -> Value {
    let mut out = base.as_object().cloned().unwrap_or_default();
    for (k, v) in add {
        out.insert(k.clone(), v.clone());
    }
    Value::Object(out)
}

impl ImportService {
    fn scope(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<(Team, TeamScope)> {
        let team = cx.store.team_get(team)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize(actor, Action::Import(scope))?;
        Ok((team, scope))
    }

    fn view(cx: &Cx<'_>, team: &Team) -> Result<TeamView> {
        let mut users = Vec::new();
        for u in cx.store.user_list(team.id)? {
            let account = match u.account_id {
                Some(a) => Some(cx.store.account_get(a)?.login),
                None => None,
            };
            users.push(ExistingUser {
                username: u.username.as_str().to_string(),
                uid: u.uid.0,
                gid: u.gid.0,
                full_name: u.profile.full_name,
                student_id: u.profile.student_id,
                email: u.profile.email,
                phone: u.profile.phone,
                extra: u.profile.extra,
                admin_extra: u.admin_extra,
                home: u.home,
                shell: u.shell,
                has_password: !u.crypt_hash.is_locked(),
                locked: u.locked,
                account,
            });
        }
        let groups = cx
            .store
            .group_list(team.id)?
            .into_iter()
            .map(|g| ExistingGroup {
                name: g.name.as_str().to_string(),
                gid: g.gid.0,
                user_group: matches!(g.kind, GroupKind::User { .. }),
            })
            .collect();
        Ok(TeamView {
            serial: team.serial,
            ranges: cx.store.team_ranges(team.id)?,
            home_pattern: team.home_pattern.clone(),
            default_shell: team.default_shell.clone(),
            users,
            groups,
            logins: cx
                .store
                .account_list()?
                .into_iter()
                .map(|a| a.login.to_lowercase())
                .collect(),
        })
    }

    pub fn preview(cx: &Cx<'_>, actor: &Actor, team: TeamId, input: &ImportInput) -> Result<ImportPlan> {
        let (team, _) = Self::scope(cx, actor, team)?;
        Ok(import::plan(input, &Self::view(cx, &team)?)?.public)
    }

    pub fn commit(cx: &mut Cx<'_>, actor: &Actor, team: TeamId, req: &CommitRequest) -> Result<CommitResult> {
        let (team, scope) = Self::scope(cx, actor, team)?;
        let plan = import::plan(&req.input, &Self::view(cx, &team)?)?;
        if plan.public.plan_digest != req.plan_digest {
            return conflict("the pasted text or the team changed after the preview: preview again");
        }
        let mut chosen: BTreeMap<String, ItemAction> = BTreeMap::new();
        for d in &req.decisions {
            let Some(item) = plan.item(&d.id) else {
                return invalid(format!("no item {} in this import", d.id));
            };
            if !item.options.contains(&d.action) {
                return invalid(format!("{}: {:?} is not one of its options", d.id, d.action));
            }
            if chosen.insert(d.id.clone(), d.action).is_some() {
                return invalid(format!("{} is decided twice", d.id));
            }
        }
        chosen.retain(|_, a| *a != ItemAction::Skip);
        for id in chosen.keys() {
            let item = plan.item(id).expect("checked above");
            if let Some(other) = item.exclusive_with.iter().find(|o| chosen.contains_key(*o)) {
                return invalid(format!(
                    "{id} and {other} name the same user or the same uid: choose one of them"
                ));
            }
        }
        let accounts = target_of(&req.input) == ImportTarget::AccountAndUser;
        let mut out = CommitResult::default();

        let user_ops: Vec<(&String, ItemAction, &UserOp)> = chosen
            .iter()
            .filter_map(|(id, a)| match plan.ops.get(id) {
                Some(Op::User(u)) => Some((id, *a, u.as_ref())),
                _ => None,
            })
            .collect();

        // 1. New groups first: a new user's primary gid may point at one.
        for (id, action) in &chosen {
            if let (Some(Op::Group(g)), ItemAction::Create) = (plan.ops.get(id), action) {
                GroupService::create(
                    cx,
                    actor,
                    team.id,
                    NewGroup {
                        name: g.name.clone(),
                        display_name: String::new(),
                        // What a node already has stays visible, as it was before v0.42.
                        visibility: Some(Visibility::PublicRead),
                        gid: Some(g.gid),
                        owner: None,
                        description: String::new(),
                        quota: None,
                        parent: None,
                    },
                )?;
                out.created_groups.push(g.name.clone());
            }
        }

        // 2. uid changes, through a free uid so that two users may swap (§5.5).
        let moves: Vec<(UserId, u32)> = user_ops
            .iter()
            .filter(|(_, a, _)| *a == ItemAction::UpdateAll)
            .filter_map(|(_, _, op)| {
                let user = cx.store.user_find_by_username(team.id, &op.username).ok()??;
                let to = op.uid?;
                (user.uid.0 != to).then_some((user.id, to))
            })
            .collect();
        if !moves.is_empty() {
            let moving: BTreeSet<UserId> = moves.iter().map(|(id, _)| *id).collect();
            for (id, to) in &moves {
                let held = cx
                    .store
                    .user_list(team.id)?
                    .into_iter()
                    .find(|u| u.uid.0 == *to && !moving.contains(&u.id));
                if let Some(h) = held {
                    let me = cx.store.user_get(*id)?;
                    return invalid(format!(
                        "{}: uid {to} belongs to {}, who is not moving; choose update_all for {} too, or update_password for {}",
                        me.username.as_str(),
                        h.username.as_str(),
                        h.username.as_str(),
                        me.username.as_str()
                    ));
                }
            }
            let ranges = cx.store.team_ranges(team.id)?;
            let finals: BTreeSet<u32> = moves.iter().map(|(_, to)| *to).collect();
            for (id, _) in &moves {
                let in_use = UserService::ids_in_use(cx, team.id)?;
                let parked = ranges
                    .lowest_free_uid(|x| in_use.contains(&x) || finals.contains(&x))
                    .ok_or_else(|| DomainError::Conflict("no free uid to move users through".into()))?;
                UserService::update(
                    cx,
                    actor,
                    *id,
                    UserPatch {
                        uid: Some(parked.0),
                        ..Default::default()
                    },
                )?;
            }
            for (id, to) in &moves {
                UserService::update(
                    cx,
                    actor,
                    *id,
                    UserPatch {
                        uid: Some(*to),
                        ..Default::default()
                    },
                )?;
            }
        }

        // 3. New users.
        for (id, action, op) in &user_ops {
            if !matches!(action, ItemAction::Create | ItemAction::RemapToUid) {
                continue;
            }
            let gid = match (action, op.uid, op.gid) {
                (ItemAction::RemapToUid, _, _) => None,
                (_, Some(uid), Some(gid)) if gid != uid => {
                    if cx.store.group_find_by_gid(team.id, crate::vo::Gid(gid))?.is_none() {
                        return invalid(format!(
                            "{id} ({}): primary group gid {gid} does not exist; select that group too, or choose remap_to_uid",
                            op.username
                        ));
                    }
                    Some(gid)
                }
                _ => None,
            };
            let v = &op.values;
            let user = UserService::create(
                cx,
                actor,
                NewUser {
                    team: team.id,
                    username: op.username.clone(),
                    uid: op.uid,
                    gid,
                    password: None,
                    crypt_hash: op.hash.clone(),
                    locked: op.locked,
                    home: op.home.clone(),
                    shell: op.shell.clone(),
                    profile: ProfilePatch {
                        full_name: v.full_name.clone().or_else(|| op.gecos_name.clone()),
                        student_id: v.student_id.clone(),
                        email: v.email.clone(),
                        phone: v.phone.clone(),
                        extra: (!v.extra.is_empty()).then(|| Value::Object(v.extra.clone())),
                    },
                    admin_extra: (!v.admin_extra.is_empty()).then(|| Value::Object(v.admin_extra.clone())),
                    account: match &op.account {
                        Some((login, display)) if accounts => AccountLink::New {
                            login: login.clone(),
                            display_name: display.clone(),
                        },
                        _ => AccountLink::None,
                    },
                },
            )?;
            if let (Some(at), false) = (op.changed_at, user.crypt_hash.is_locked()) {
                cx.store.user_set_password(user.id, &user.crypt_hash, at)?;
            }
            if op.account.is_some() && accounts {
                out.created_accounts.push(op.username.clone());
            }
            out.created_users.push(op.username.clone());
        }

        // 4. Existing users.
        for (_, action, op) in &user_ops {
            if !matches!(
                action,
                ItemAction::Update | ItemAction::UpdatePassword | ItemAction::UpdateAll
            ) {
                continue;
            }
            let user = cx
                .store
                .user_find_by_username(team.id, &op.username)?
                .ok_or_else(|| DomainError::Conflict(format!("user {} disappeared", op.username)))?;
            Self::update_user(cx, actor, &user, *action, op)?;
            if accounts {
                if let Some(login) = Self::account_for_update(cx, actor, user.id, op)? {
                    out.created_accounts.push(login);
                }
            }
            out.updated_users.push(op.username.clone());
        }

        // 5. Memberships, once every user of the batch exists.
        let exists = |cx: &Cx<'_>, name: &str| cx.store.user_find_by_username(team.id, name).map(|u| u.is_some());
        for (id, action) in &chosen {
            let (name, members) = match (plan.ops.get(id), action) {
                (Some(Op::Group(g)), ItemAction::Create | ItemAction::Update) => (g.name.clone(), g.members.clone()),
                _ => continue,
            };
            let Some(group) = cx.store.group_find_by_name(team.id, &name)? else {
                continue;
            };
            let mut list: Vec<String> = cx
                .store
                .group_members(group.id)?
                .into_iter()
                .map(|m| cx.store.user_get(m).map(|u| u.username.as_str().to_string()))
                .collect::<Result<_>>()?;
            for m in members {
                if !list.contains(&m) && exists(cx, &m)? {
                    list.push(m);
                }
            }
            GroupService::import_members(cx, actor, group.id, &list)?;
            if matches!(plan.ops.get(id), Some(Op::Group(g)) if g.existing) {
                out.updated_groups.push(name);
            }
        }

        // The services above wrote their own rows; this one ties them together. No hash, no text.
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "import.commit",
            format!("team:{}", team.name),
            json!({
                "source": match &req.input { ImportInput::Posix { .. } => "posix", ImportInput::Sheet { .. } => "sheet" },
                "created_users": out.created_users,
                "updated_users": out.updated_users,
                "created_groups": out.created_groups,
                "updated_groups": out.updated_groups,
                "created_accounts": out.created_accounts,
            }),
        )?;
        Ok(out)
    }

    fn update_user(cx: &mut Cx<'_>, actor: &Actor, user: &User, action: ItemAction, op: &UserOp) -> Result<()> {
        let mut patch = UserPatch::default();
        if action == ItemAction::Update {
            let v = &op.values;
            patch.profile = ProfilePatch {
                full_name: v.full_name.clone(),
                student_id: v.student_id.clone(),
                email: v.email.clone(),
                phone: v.phone.clone(),
                extra: (!v.extra.is_empty()).then(|| merged(&user.profile.extra, &v.extra)),
            };
            if !v.admin_extra.is_empty() {
                patch.admin_extra = Some(merged(&user.admin_extra, &v.admin_extra));
            }
        } else {
            let hash = op.hash.clone().unwrap_or_else(CryptHash::none);
            cx.store
                .user_set_password(user.id, &hash, op.changed_at.unwrap_or(cx.now))?;
            if op.locked != user.locked {
                patch.locked = Some(op.locked);
            }
            if action == ItemAction::UpdateAll {
                // The uid moved in step 2; the gid follows it unless it names a normal group.
                if let (Some(uid), Some(gid)) = (op.uid, op.gid) {
                    if gid != uid {
                        patch.gid = Some(gid);
                    }
                }
                patch.home = Some(op.home.clone());
                patch.shell = Some(op.shell.clone());
                if user.profile.full_name.is_empty() {
                    patch.profile.full_name = op.gecos_name.clone();
                }
            }
        }
        UserService::update(cx, actor, user.id, patch)?;
        Ok(())
    }

    /// Target `account_and_user` on an existing user (§5.5): an unlinked user gets an
    /// account with its (new) password; a linked account that has no password yet gets it.
    /// Returns the login of a newly created account.
    fn account_for_update(cx: &mut Cx<'_>, actor: &Actor, id: UserId, op: &UserOp) -> Result<Option<String>> {
        let user = cx.store.user_get(id)?;
        match user.account_id {
            None => {
                let Some((login, display)) = &op.account else {
                    return Ok(None);
                };
                AccountService::insert(cx, login, &user.crypt_hash, display, false)?;
                UserService::bind_account(cx, actor, id, Some(login))?;
                Ok(Some(login.clone()))
            }
            Some(a) => {
                let account = cx.store.account_get(a)?;
                if account.password_hash.is_locked() && !user.crypt_hash.is_locked() {
                    cx.store.account_set_password(a, &user.crypt_hash)?;
                }
                Ok(None)
            }
        }
    }
}
