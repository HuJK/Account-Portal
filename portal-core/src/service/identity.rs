//! Identities (DESIGN §2.11): org-level special groups with a gid, such as master's student
//! or collaborator. A resource of an identity is only for its members. The org admin adds
//! identities and gives resources to them; each identity has its own admins, who manage its
//! members. Team admins get nothing extra: they hold identities like anybody else.

use std::collections::BTreeSet;

use serde_json::json;

use crate::authz::{authorize, Action, Actor};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::vo::{check_identity_key, check_text, normalize_login};

use super::notice::{Notice, NoticeService};
use super::{AuditScope, Cx};

/// How long before a membership ends the person and the identity's admins are told.
pub const WARN_BEFORE: i64 = 14 * 86_400;

#[derive(Debug, Clone, Default)]
pub struct NewIdentity {
    pub key: String,
    pub name_zh: String,
    pub name_en: String,
    pub description: String,
    pub public: bool,
}

#[derive(Debug, Clone, Default)]
pub struct IdentityPatch {
    pub name_zh: Option<String>,
    pub name_en: Option<String>,
    pub description: Option<String>,
    pub public: Option<bool>,
}

/// An identity as one person sees it.
#[derive(Debug, Clone)]
pub struct IdentityView {
    pub identity: Identity,
    /// They may manage its members.
    pub admin: bool,
    /// They hold it; the end of the membership, if it has one.
    pub member: Option<Option<i64>>,
    /// Their own request waiting for a decision.
    pub requested: bool,
}

/// What the account page shows: one's identities and requests, and what one may ask for.
#[derive(Debug, Clone)]
pub struct MyIdentities {
    /// The identities whose members one manages.
    pub managed: Vec<Identity>,
    pub held: Vec<(Identity, IdentityMember)>,
    pub requests: Vec<(Identity, IdentityRequest)>,
    /// Public identities of the orgs one is in that one does not hold or wait for.
    pub open: Vec<Identity>,
}

pub struct IdentityService;

fn check_names(zh: &str, en: &str, description: &str) -> Result<()> {
    if zh.trim().is_empty() || en.trim().is_empty() {
        return invalid("an identity needs a Chinese and an English name");
    }
    check_text("name_zh", zh, 100)?;
    check_text("name_en", en, 100)?;
    // Several lines are fine in a description.
    if description.len() > 2000 || description.chars().any(|c| c.is_control() && c != '\n') {
        return invalid("description must be at most 2000 bytes");
    }
    Ok(())
}

impl IdentityService {
    fn load(cx: &Cx<'_>, id: IdentityId) -> Result<Identity> {
        cx.store.identity_get(id)
    }

    /// Whether the actor may know the identity exists: the org admin, its admins, its
    /// members, and anybody for a public one.
    fn sees(cx: &Cx<'_>, actor: &Actor, i: &Identity) -> bool {
        i.public
            || authorize(actor, Action::ManageIdentities { org: i.org_id }).is_ok()
            || actor.identity_admin_of.contains(&i.id)
            || actor.holds(i.id, cx.now)
    }

    /// The identity, or 404 to whoever may not know of it.
    fn visible(cx: &Cx<'_>, actor: &Actor, id: IdentityId) -> Result<Identity> {
        let i = Self::load(cx, id)?;
        if Self::sees(cx, actor, &i) {
            Ok(i)
        } else {
            Err(DomainError::NotFound(format!("identity {}", id.0)))
        }
    }

    fn manage_members(cx: &Cx<'_>, actor: &Actor, id: IdentityId) -> Result<Identity> {
        let i = Self::visible(cx, actor, id)?;
        authorize(
            actor,
            Action::ManageIdentityMembers {
                org: i.org_id,
                identity: i.id,
            },
        )?;
        Ok(i)
    }

    fn target(i: &Identity) -> String {
        format!("identity:{}", i.key)
    }

    // ---- the org's identity range ----------------------------------------------------------

    pub fn range(cx: &Cx<'_>, actor: &Actor, org: OrgId) -> Result<Option<(u32, u32)>> {
        authorize(actor, Action::ManageIdentities { org })?;
        cx.store.org_identity_range(org)
    }

    /// Where new identities get their gids. It may not overlap a range of a team in the org,
    /// and every identity there is keeps its gid inside it.
    pub fn set_range(cx: &mut Cx<'_>, actor: &Actor, org: OrgId, range: Option<(u32, u32)>) -> Result<()> {
        authorize(actor, Action::ManageIdentities { org })?;
        let identities = cx.store.identity_list(org)?;
        match range {
            None if !identities.is_empty() => {
                return conflict("the org has identities; they keep their gids in the range")
            }
            None => {}
            Some((lo, hi)) => {
                if lo < 1000 || lo > hi {
                    return invalid("the range goes from at least 1000 up to at least its start");
                }
                if let Some(i) = identities.iter().find(|i| i.gid < lo || i.gid > hi) {
                    return conflict(format!("identity {} has gid {}, outside {lo}-{hi}", i.key, i.gid));
                }
                for team in cx.store.team_list(Some(org))? {
                    let ranges = cx.store.team_ranges(team.id)?;
                    for r in ranges.uid_ranges().iter().chain(ranges.gid_ranges()) {
                        if r.lo() <= hi && lo <= r.hi() {
                            return conflict(format!(
                                "{lo}-{hi} overlaps the range {}-{} of team {}",
                                r.lo(),
                                r.hi(),
                                team.name
                            ));
                        }
                    }
                }
            }
        }
        cx.store.org_set_identity_range(org, range)?;
        cx.audit(
            actor,
            AuditScope::Org(org),
            "identity.range",
            format!("org:{}", cx.store.org_get(org)?.name),
            json!({ "range": range.map(|(lo, hi)| [lo, hi]) }),
        )
    }

    // ---- identities --------------------------------------------------------------------------

    /// The identities of the org the actor may know of.
    pub fn list(cx: &Cx<'_>, actor: &Actor, org: OrgId) -> Result<Vec<IdentityView>> {
        cx.store.org_get(org)?;
        let mine: BTreeSet<IdentityId> = match actor.account_id {
            Some(a) => cx
                .store
                .identity_requests_of_account(a)?
                .into_iter()
                .filter(|r| r.status == RequestStatus::Pending)
                .map(|r| r.identity)
                .collect(),
            None => BTreeSet::new(),
        };
        Ok(cx
            .store
            .identity_list(org)?
            .into_iter()
            .filter(|i| Self::sees(cx, actor, i))
            .map(|i| IdentityView {
                admin: authorize(
                    actor,
                    Action::ManageIdentityMembers {
                        org: i.org_id,
                        identity: i.id,
                    },
                )
                .is_ok(),
                member: if actor.default_identities.contains(&i.id) {
                    Some(None)
                } else {
                    actor
                        .identities
                        .get(&i.id)
                        .copied()
                        .filter(|until| until.is_none_or(|u| cx.now < u))
                },
                requested: mine.contains(&i.id),
                identity: i,
            })
            .collect())
    }

    pub fn get(cx: &Cx<'_>, actor: &Actor, id: IdentityId) -> Result<Identity> {
        Self::visible(cx, actor, id)
    }

    pub fn create(cx: &mut Cx<'_>, actor: &Actor, org: OrgId, new: NewIdentity) -> Result<Identity> {
        authorize(actor, Action::ManageIdentities { org })?;
        let key = new.key.trim().to_string();
        check_identity_key(&key)?;
        check_names(&new.name_zh, &new.name_en, &new.description)?;
        if cx.store.identity_find(org, &key)?.is_some() {
            return conflict(format!("identity {key} exists already"));
        }
        let Some((lo, hi)) = cx.store.org_identity_range(org)? else {
            return conflict("set the org's identity range first: the identities' gids come from it");
        };
        let taken: BTreeSet<u32> = cx.store.identity_list(org)?.iter().map(|i| i.gid).collect();
        let Some(gid) = (lo..=hi).find(|g| !taken.contains(g)) else {
            return conflict(format!("no free gid left in {lo}-{hi}"));
        };
        let mut identity = Identity {
            id: IdentityId(0),
            org_id: org,
            key,
            gid,
            name_zh: new.name_zh.trim().to_string(),
            name_en: new.name_en.trim().to_string(),
            description: new.description.trim().to_string(),
            public: new.public,
            created_at: cx.now,
        };
        identity.id = cx.store.identity_insert(&identity)?;
        cx.audit(
            actor,
            AuditScope::Org(org),
            "identity.create",
            Self::target(&identity),
            json!({ "gid": gid, "public": identity.public }),
        )?;
        Ok(identity)
    }

    pub fn update(cx: &mut Cx<'_>, actor: &Actor, id: IdentityId, patch: IdentityPatch) -> Result<Identity> {
        let mut i = Self::load(cx, id)?;
        authorize(actor, Action::ManageIdentities { org: i.org_id })?;
        if let Some(v) = patch.name_zh {
            i.name_zh = v.trim().to_string();
        }
        if let Some(v) = patch.name_en {
            i.name_en = v.trim().to_string();
        }
        if let Some(v) = patch.description {
            i.description = v.trim().to_string();
        }
        if let Some(v) = patch.public {
            i.public = v;
        }
        check_names(&i.name_zh, &i.name_en, &i.description)?;
        cx.store.identity_update(&i)?;
        cx.audit(
            actor,
            AuditScope::Org(i.org_id),
            "identity.update",
            Self::target(&i),
            json!({ "name_zh": i.name_zh, "name_en": i.name_en, "public": i.public }),
        )?;
        Ok(i)
    }

    /// Refused while a node, a GPU or a mount point belongs to it.
    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: IdentityId) -> Result<()> {
        let i = Self::load(cx, id)?;
        authorize(actor, Action::ManageIdentities { org: i.org_id })?;
        let n = cx.store.identity_resources(id)?;
        if n > 0 {
            return conflict(format!(
                "{n} nodes, GPUs or mount points belong to identity {}; give them to another identity or to nobody first",
                i.key
            ));
        }
        cx.store.identity_delete(id)?;
        cx.audit(
            actor,
            AuditScope::Org(i.org_id),
            "identity.delete",
            Self::target(&i),
            json!({ "gid": i.gid }),
        )
    }

    /// Whether `i` is its org's default identity, which every member of the org holds.
    pub fn is_default(cx: &Cx<'_>, i: &Identity) -> Result<bool> {
        Ok(cx.store.org_get(i.org_id)?.default_identity == Some(i.id))
    }

    fn not_default(cx: &Cx<'_>, i: &Identity) -> Result<()> {
        if Self::is_default(cx, i)? {
            return conflict(format!(
                "everybody in the organization holds {}, the default identity; nobody is added to it",
                i.key
            ));
        }
        Ok(())
    }

    /// The identity every member of the org holds (§2.11); `None`: none. Nodes and mount
    /// points given it so far go back to no identity, which is the default's.
    pub fn set_default(cx: &mut Cx<'_>, actor: &Actor, org: OrgId, identity: Option<IdentityId>) -> Result<()> {
        authorize(actor, Action::ManageIdentities { org })?;
        let key = match identity {
            Some(id) => {
                let i = Self::load(cx, id)?;
                if i.org_id != org {
                    return Err(DomainError::NotFound(format!("identity {}", id.0)));
                }
                Some(i.key)
            }
            None => None,
        };
        cx.store.org_set_default_identity(org, identity)?;
        cx.audit(
            actor,
            AuditScope::Org(org),
            "identity.default",
            format!("org:{}", cx.store.org_get(org)?.name),
            json!({ "identity": key }),
        )
    }

    pub fn admins(cx: &Cx<'_>, actor: &Actor, id: IdentityId) -> Result<Vec<Account>> {
        Self::manage_members(cx, actor, id)?;
        cx.store.identity_admins(id)
    }

    /// Makes the accounts with these logins the admins of the identity, and nobody else.
    pub fn set_admins(cx: &mut Cx<'_>, actor: &Actor, id: IdentityId, logins: &[String]) -> Result<Vec<String>> {
        let i = Self::load(cx, id)?;
        authorize(actor, Action::ManageIdentities { org: i.org_id })?;
        let mut accounts = Vec::new();
        let mut names = Vec::new();
        for login in logins {
            let a = Self::account(cx, login)?;
            if !accounts.contains(&a.id) {
                accounts.push(a.id);
                names.push(a.login);
            }
        }
        cx.store.identity_set_admins(id, &accounts)?;
        cx.audit(
            actor,
            AuditScope::Org(i.org_id),
            "identity.admins",
            Self::target(&i),
            json!({ "accounts": names }),
        )?;
        Ok(names)
    }

    fn account(cx: &Cx<'_>, login: &str) -> Result<Account> {
        let login = normalize_login(login)?;
        cx.store
            .account_find_by_login(&login)?
            .ok_or_else(|| DomainError::NotFound(format!("account {login}")))
    }

    // ---- members -----------------------------------------------------------------------------

    pub fn members(cx: &Cx<'_>, actor: &Actor, id: IdentityId) -> Result<Vec<IdentityMember>> {
        Self::manage_members(cx, actor, id)?;
        cx.store.identity_members(id)
    }

    /// Adds the account, or changes the end of its membership.
    pub fn put_member(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: IdentityId,
        login: &str,
        expires_at: Option<i64>,
        note: &str,
    ) -> Result<()> {
        let i = Self::manage_members(cx, actor, id)?;
        Self::not_default(cx, &i)?;
        let account = Self::account(cx, login)?;
        check_text("note", note, 500)?;
        if expires_at.is_some_and(|e| e <= cx.now) {
            return invalid("the end of the membership has to be in the future");
        }
        let was = cx
            .store
            .identity_members(id)?
            .into_iter()
            .find(|m| m.account == account.id)
            .filter(|m| m.current(cx.now));
        cx.store
            .identity_member_put(id, account.id, expires_at, note.trim(), actor.account_id, cx.now)?;
        // Whatever the person asked for is answered by this.
        if let Some(r) = cx
            .store
            .identity_requests(id, true)?
            .into_iter()
            .find(|r| r.account == account.id)
        {
            cx.store
                .identity_request_decide(r.id, RequestStatus::Approved, "", actor.account_id, cx.now)?;
        }
        cx.audit(
            actor,
            AuditScope::Org(i.org_id),
            if was.is_some() {
                "identity.member.update"
            } else {
                "identity.member.add"
            },
            format!("{}/account:{}", Self::target(&i), account.login),
            json!({ "expires_at": expires_at }),
        )?;
        if was.is_none() {
            NoticeService::send(
                cx,
                Some(actor),
                Some(account.id),
                Notice {
                    kind: "identity.added",
                    team: None,
                    data: json!({ "identity": i.key, "name_zh": i.name_zh, "name_en": i.name_en,
                                  "expires_at": expires_at, "by": Self::login_of(cx, actor)? }),
                    link: "/me".into(),
                },
            )?;
        }
        Ok(())
    }

    pub fn remove_member(cx: &mut Cx<'_>, actor: &Actor, id: IdentityId, login: &str) -> Result<()> {
        let i = Self::manage_members(cx, actor, id)?;
        let account = Self::account(cx, login)?;
        cx.store.identity_member_remove(id, account.id)?;
        cx.audit(
            actor,
            AuditScope::Org(i.org_id),
            "identity.member.remove",
            format!("{}/account:{}", Self::target(&i), account.login),
            json!({}),
        )?;
        NoticeService::send(
            cx,
            Some(actor),
            Some(account.id),
            Notice {
                kind: "identity.removed",
                team: None,
                data: json!({ "identity": i.key, "name_zh": i.name_zh, "name_en": i.name_en,
                              "by": Self::login_of(cx, actor)? }),
                link: "/me".into(),
            },
        )
    }

    fn login_of(cx: &Cx<'_>, actor: &Actor) -> Result<Option<String>> {
        actor
            .account_id
            .map(|a| cx.store.account_get(a).map(|a| a.login))
            .transpose()
    }

    // ---- requests ----------------------------------------------------------------------------

    /// The actor asks for a public identity for themselves.
    pub fn request(cx: &mut Cx<'_>, actor: &Actor, id: IdentityId, note: &str) -> Result<IdentityRequestId> {
        let i = Self::visible(cx, actor, id)?;
        let Some(account) = actor.account_id else {
            return Err(DomainError::Unauthenticated);
        };
        Self::ask(cx, &i, account, None, note)
    }

    /// One request; also what a registration form makes for each identity picked.
    pub(crate) fn ask(
        cx: &mut Cx<'_>,
        i: &Identity,
        account: AccountId,
        registration: Option<RegistrationId>,
        note: &str,
    ) -> Result<IdentityRequestId> {
        if !i.public {
            return Err(DomainError::NotFound(format!("identity {}", i.key)));
        }
        Self::not_default(cx, i)?;
        check_text("note", note, 500)?;
        if cx
            .store
            .identity_memberships(account)?
            .iter()
            .any(|m| m.identity == i.id && m.current(cx.now))
        {
            return conflict(format!("you hold {} already", i.key));
        }
        if cx
            .store
            .identity_requests(i.id, true)?
            .iter()
            .any(|r| r.account == account)
        {
            return conflict(format!("your request for {} is waiting already", i.key));
        }
        let id = cx
            .store
            .identity_request_insert(i.id, account, registration, note.trim(), cx.now)?;
        let applicant = Actor {
            account_id: Some(account),
            ..Default::default()
        };
        cx.audit(
            &applicant,
            AuditScope::Org(i.org_id),
            "identity.request",
            Self::target(i),
            json!({ "request": id.0, "registration": registration.map(|r| r.0) }),
        )?;
        let login = cx.store.account_get(account)?.login;
        let (org, identity) = (i.org_id, i.id);
        NoticeService::tell_deciders(
            cx,
            Some(account),
            &|_, a| authorize(a, Action::ManageIdentityMembers { org, identity }).is_ok(),
            Notice {
                kind: "identity.asked",
                team: None,
                data: json!({ "name_zh": i.name_zh, "name_en": i.name_en, "login": login }),
                link: format!("/identities/{}", i.id.0),
            },
        )?;
        Ok(id)
    }

    /// Waiting requests for one identity.
    pub fn requests(cx: &Cx<'_>, actor: &Actor, id: IdentityId) -> Result<Vec<IdentityRequest>> {
        Self::manage_members(cx, actor, id)?;
        cx.store.identity_requests(id, true)
    }

    /// Every waiting request the actor may decide, with its identity (the to-do list).
    pub fn pending(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<(Identity, IdentityRequest)>> {
        let mut out = Vec::new();
        for org in cx.store.org_list()? {
            for i in cx.store.identity_list(org.id)? {
                let may = authorize(
                    actor,
                    Action::ManageIdentityMembers {
                        org: i.org_id,
                        identity: i.id,
                    },
                )
                .is_ok();
                if may {
                    for r in cx.store.identity_requests(i.id, true)? {
                        out.push((i.clone(), r));
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn approve(cx: &mut Cx<'_>, actor: &Actor, request: IdentityRequestId, expires_at: Option<i64>) -> Result<()> {
        let r = cx.store.identity_request_get(request)?;
        let i = Self::manage_members(cx, actor, r.identity)?;
        if r.status != RequestStatus::Pending {
            return conflict(format!("request {} was decided already", request.0));
        }
        Self::not_default(cx, &i)?;
        if expires_at.is_some_and(|e| e <= cx.now) {
            return invalid("the end of the membership has to be in the future");
        }
        cx.store
            .identity_member_put(i.id, r.account, expires_at, "", actor.account_id, cx.now)?;
        cx.store
            .identity_request_decide(request, RequestStatus::Approved, "", actor.account_id, cx.now)?;
        cx.audit(
            actor,
            AuditScope::Org(i.org_id),
            "identity.request.approve",
            format!("{}/account:{}", Self::target(&i), r.login),
            json!({ "request": request.0, "expires_at": expires_at }),
        )?;
        NoticeService::send(
            cx,
            Some(actor),
            Some(r.account),
            Notice {
                kind: "identity.approved",
                team: None,
                data: json!({ "identity": i.key, "name_zh": i.name_zh, "name_en": i.name_en, "expires_at": expires_at }),
                link: "/me".into(),
            },
        )
    }

    pub fn reject(cx: &mut Cx<'_>, actor: &Actor, request: IdentityRequestId, reason: &str) -> Result<()> {
        let r = cx.store.identity_request_get(request)?;
        let i = Self::manage_members(cx, actor, r.identity)?;
        if r.status != RequestStatus::Pending {
            return conflict(format!("request {} was decided already", request.0));
        }
        check_text("reason", reason, 500)?;
        cx.store.identity_request_decide(
            request,
            RequestStatus::Rejected,
            reason.trim(),
            actor.account_id,
            cx.now,
        )?;
        cx.audit(
            actor,
            AuditScope::Org(i.org_id),
            "identity.request.reject",
            format!("{}/account:{}", Self::target(&i), r.login),
            json!({ "request": request.0, "reason": reason.trim() }),
        )?;
        NoticeService::send(
            cx,
            Some(actor),
            Some(r.account),
            Notice {
                kind: "identity.rejected",
                team: None,
                data: json!({ "identity": i.key, "name_zh": i.name_zh, "name_en": i.name_en, "reason": reason.trim() }),
                link: "/me".into(),
            },
        )
    }

    /// The person takes back their own waiting request.
    pub fn withdraw(cx: &mut Cx<'_>, actor: &Actor, request: IdentityRequestId) -> Result<()> {
        let r = cx.store.identity_request_get(request)?;
        if actor.account_id != Some(r.account) {
            return Err(DomainError::NotFound(format!("identity request {}", request.0)));
        }
        if r.status != RequestStatus::Pending {
            return conflict(format!("request {} was decided already", request.0));
        }
        cx.store
            .identity_request_decide(request, RequestStatus::Cancelled, "", actor.account_id, cx.now)
    }

    /// Requests sent with a registration go when it is rejected.
    pub(crate) fn cancel_for_registration(cx: &mut Cx<'_>, registration: RegistrationId) -> Result<()> {
        for r in cx.store.identity_requests_of_registration(registration)? {
            cx.store
                .identity_request_decide(r.id, RequestStatus::Cancelled, "", None, cx.now)?;
        }
        Ok(())
    }

    /// The public identities of a team's org, for its registration form.
    /// Everybody holds the default one already.
    pub fn public_of_org(cx: &Cx<'_>, org: OrgId) -> Result<Vec<Identity>> {
        let default = cx.store.org_get(org)?.default_identity;
        Ok(cx
            .store
            .identity_list(org)?
            .into_iter()
            .filter(|i| i.public && Some(i.id) != default)
            .collect())
    }

    pub fn mine(cx: &Cx<'_>, actor: &Actor) -> Result<MyIdentities> {
        let Some(account) = actor.account_id else {
            return Ok(MyIdentities {
                managed: Vec::new(),
                held: Vec::new(),
                requests: Vec::new(),
                open: Vec::new(),
            });
        };
        let mut held = Vec::new();
        for id in &actor.default_identities {
            let a = cx.store.account_get(account)?;
            held.push((
                Self::load(cx, *id)?,
                IdentityMember {
                    identity: *id,
                    account,
                    login: a.login,
                    display_name: a.display_name,
                    expires_at: None,
                    note: String::new(),
                    added_by: None,
                    added_at: 0,
                    warned_at: None,
                },
            ));
        }
        for m in cx.store.identity_memberships(account)? {
            if m.current(cx.now) && !actor.default_identities.contains(&m.identity) {
                held.push((Self::load(cx, m.identity)?, m));
            }
        }
        let mut requests = Vec::new();
        for r in cx.store.identity_requests_of_account(account)?.into_iter().take(20) {
            requests.push((Self::load(cx, r.identity)?, r));
        }
        let waiting: BTreeSet<IdentityId> = requests
            .iter()
            .filter(|(_, r)| r.status == RequestStatus::Pending)
            .map(|(i, _)| i.id)
            .collect();
        let have: BTreeSet<IdentityId> = held.iter().map(|(i, _)| i.id).collect();
        let mut orgs: BTreeSet<OrgId> = BTreeSet::new();
        for (team, _) in &actor.posix_users {
            orgs.insert(cx.store.team_get(*team)?.org_id);
        }
        let mut open = Vec::new();
        for org in orgs {
            for i in Self::public_of_org(cx, org)? {
                if !have.contains(&i.id) && !waiting.contains(&i.id) {
                    open.push(i);
                }
            }
        }
        let mut managed = Vec::new();
        for id in &actor.identity_admin_of {
            managed.push(Self::load(cx, *id)?);
        }
        Ok(MyIdentities {
            managed,
            held,
            requests,
            open,
        })
    }

    /// Tells people whose membership ends within [`WARN_BEFORE`], and the identity's admins;
    /// notes memberships that ended, so the nodes of the identity lock those people out.
    pub fn tick(cx: &mut Cx<'_>) -> Result<()> {
        for (identity, account) in cx.store.identity_members_ended(cx.now)? {
            cx.store.identity_member_ended_seen(identity, account, cx.now)?;
        }
        for m in cx.store.identity_members_ending(cx.now, cx.now + WARN_BEFORE)? {
            let i = Self::load(cx, m.identity)?;
            let data = json!({ "identity": i.key, "name_zh": i.name_zh, "name_en": i.name_en,
                               "login": m.login, "expires_at": m.expires_at });
            NoticeService::send(
                cx,
                None,
                Some(m.account),
                Notice {
                    kind: "identity.ending",
                    team: None,
                    data: data.clone(),
                    link: "/me".into(),
                },
            )?;
            for admin in cx.store.identity_admins(i.id)? {
                if admin.id != m.account {
                    NoticeService::send(
                        cx,
                        None,
                        Some(admin.id),
                        Notice {
                            kind: "identity.member_ending",
                            team: None,
                            data: data.clone(),
                            link: format!("/identities/{}", i.id.0),
                        },
                    )?;
                }
            }
            cx.store.identity_member_warned(i.id, m.account, cx.now)?;
        }
        Ok(())
    }
}
