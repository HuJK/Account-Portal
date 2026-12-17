//! Servers and GPUs of the compute nodes (DESIGN §11). A claim gives its holder a node (logging
//! in) and some of its GPUs (seen in a container) for a time; the identity is checked on top.
//! Holders are project groups, a user's own group, or team-everyone, every user of the team.
//! Claims may overlap: whoever approves sees it and decides.
//!
//! The portal never touches containers: it hands each node an [`AccessPlan`], and
//! `portal-agent` there works out what everybody has at any time and writes it where
//! code-server-hub reads it. Who may log in goes with the account snapshot (§2.8).

use std::collections::{BTreeMap, BTreeSet};

use portal_types::access::{AccessPlan, GpuMode, Grant, NodeReport, PlanGpu, PlanMount};
use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::ports::Store;
use crate::vo::check_text;

use super::group::GroupService;
use super::notice::{Notice, NoticeService};
use super::{AuditScope, Cx};

/// A start this much in the past is taken as "now" (clocks and slow forms).
const SKEW: i64 = 600;
const DAY: i64 = 86_400;

/// A node as one person sees it: only the GPUs whose identity fits them.
#[derive(Debug, Clone)]
pub struct NodeView {
    pub node: Node,
    pub identity: Option<Identity>,
    pub gpus: Vec<GpuView>,
    /// They may change the node's identity.
    pub may_edit: bool,
}

#[derive(Debug, Clone)]
pub struct GpuView {
    pub gpu: Gpu,
    /// Its own identity, or the node's.
    pub identity: Option<Identity>,
    pub may_edit: bool,
}

#[derive(Debug, Clone)]
pub struct NewGpuRequest {
    pub node: NodeId,
    /// None of them: logging in only.
    pub gpus: Vec<GpuId>,
    pub start_at: i64,
    /// None: no end, only with `allocate`.
    pub end_at: Option<i64>,
    pub purpose: String,
    /// Given by whoever approves, approved on the spot and as long as they like (§11.2).
    pub allocate: bool,
}

/// Who a claim goes to.
#[derive(Debug, Clone, Copy)]
pub enum Holder {
    /// Every user of the team.
    Everyone(TeamId),
    /// A project group, or a user's own group.
    Group(GroupId),
}

/// Who holds a claim, as one person sees it.
#[derive(Debug, Clone)]
pub enum HolderView {
    Everyone,
    Group {
        id: GroupId,
        label: String,
        personal: bool,
    },
    /// A project the viewer may not see.
    Hidden,
}

/// Another holder's claim on some of the same GPUs at an overlapping time.
#[derive(Debug, Clone)]
pub struct Overlap {
    pub request: GpuRequest,
    pub holder: HolderView,
    /// Indexes of the GPUs both have.
    pub gpus: Vec<u32>,
    /// How many people the holder stands for.
    pub people: usize,
}

/// A claim with what a page needs to show it.
#[derive(Debug, Clone)]
pub struct RequestView {
    pub request: GpuRequest,
    pub hostname: String,
    /// `(id, index)` of its GPUs.
    pub gpus: Vec<(GpuId, u32)>,
    pub holder: HolderView,
    pub requested_by: Option<String>,
    /// A request to extend this one that waits for a decision.
    pub extension: Option<GpuRequest>,
    /// Other holders on the same GPUs at the same time, while this one is pending or live.
    pub overlaps: Vec<Overlap>,
}

pub struct GpuService;

fn label(g: &Group) -> String {
    if g.display_name.is_empty() {
        g.name.as_str().to_string()
    } else {
        g.display_name.clone()
    }
}

/// The users a holder stands for: for team-everyone (None) every user of the team.
pub fn holder_users(store: &dyn Store, team: TeamId, group: Option<GroupId>) -> Result<Vec<UserId>> {
    match group {
        None => Ok(store.user_list(team)?.into_iter().map(|u| u.id).collect()),
        Some(g) => match store.group_get(g)?.kind {
            GroupKind::User { user_id } => Ok(vec![user_id]),
            GroupKind::Normal { .. } => store.group_members(g),
        },
    }
}

/// Who may log in to the node at `now` by its claims (§11.1); None while team-everyone holds
/// it, so everybody. Identities are checked on top, by the caller.
pub fn logins(store: &dyn Store, node: &Node, now: i64) -> Result<Option<BTreeSet<UserId>>> {
    let mut out = BTreeSet::new();
    for r in store.gpu_requests_of_node(node.id, now)? {
        if r.extends.is_some() || !r.active(now) {
            continue;
        }
        if r.group.is_none() {
            return Ok(None);
        }
        out.extend(holder_users(store, node.team_id, r.group)?);
    }
    Ok(Some(out))
}

impl GpuService {
    // ---- what a node reports, what it gets --------------------------------------------------

    /// The node behind the token says what it is and has. The first report makes the node,
    /// and team-everyone holds it and its GPUs, as any node was before claims (§11.1).
    pub fn report(cx: &mut Cx<'_>, machine: &MachineToken, report: &NodeReport) -> Result<NodeId> {
        let host = report.hostname.trim();
        if host.is_empty() || host.len() > 253 || host.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return invalid("hostname is missing or not a host name");
        }
        if report.gpus.len() > 64 {
            return invalid("at most 64 GPUs per node");
        }
        let mut seen = BTreeSet::new();
        for g in &report.gpus {
            let ok = !g.uuid.is_empty()
                && g.uuid.len() <= 100
                && g.uuid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
            if !ok || !seen.insert(g.uuid.clone()) {
                return invalid(format!("GPU uuid {:?} is not valid or comes twice", g.uuid));
            }
            check_text("GPU model", &g.model, 200)?;
        }
        let (node, new) = match cx.store.node_of_token(machine.id)? {
            Some(n) => (n.id, false),
            // A machine installed again gets a new token; by its name it keeps its node, with
            // the identities and claims of it.
            None => match cx
                .store
                .node_list(machine.team_id)?
                .into_iter()
                .find(|n| n.hostname == host)
            {
                Some(n) => {
                    cx.store.node_set_token(n.id, machine.id)?;
                    (n.id, false)
                }
                None => (cx.store.node_insert(machine.team_id, machine.id, host, cx.now)?, true),
            },
        };
        cx.store.node_seen(node, host, cx.now)?;
        cx.store.gpus_sync(node, &report.gpus)?;
        if new {
            let gpus = cx.store.gpus_of_node(node)?.into_iter().map(|g| g.id).collect();
            cx.store.gpu_request_insert(&GpuRequest {
                id: GpuRequestId(0),
                team_id: machine.team_id,
                group: None,
                node,
                gpus,
                start_at: cx.now,
                end_at: GpuRequest::FOREVER,
                purpose: String::new(),
                status: GpuRequestStatus::Approved,
                extends: None,
                requested_by: None,
                decided_by: None,
                reason: String::new(),
                created_at: cx.now,
                decided_at: Some(cx.now),
                released_at: None,
                told: 0,
            })?;
        }
        Ok(node)
    }

    /// The rules and data a node needs to know who may use which of its GPUs and which of
    /// the team's mount points, at any time (DESIGN §11.3).
    pub fn plan(cx: &Cx<'_>, machine: &MachineToken) -> Result<AccessPlan> {
        let team = machine.team_id;
        let users = cx.store.user_list(team)?;
        let mut names: BTreeMap<AccountId, Vec<String>> = BTreeMap::new();
        let mut username: BTreeMap<UserId, String> = BTreeMap::new();
        for u in &users {
            if let Some(a) = u.account_id {
                names.entry(a).or_default().push(u.username.as_str().to_string());
            }
            username.insert(u.id, u.username.as_str().to_string());
        }
        let mut keys: BTreeMap<IdentityId, String> = BTreeMap::new();
        let mut key = |cx: &Cx<'_>, id: Option<IdentityId>| -> Result<Option<String>> {
            match id {
                None => Ok(None),
                Some(i) => {
                    if let std::collections::btree_map::Entry::Vacant(e) = keys.entry(i) {
                        e.insert(cx.store.identity_get(i)?.key);
                    }
                    Ok(keys.get(&i).cloned())
                }
            }
        };
        let mut plan = AccessPlan {
            users: users
                .iter()
                .filter(|u| !u.locked)
                .map(|u| u.username.as_str().to_string())
                .collect(),
            locked: users
                .iter()
                .filter(|u| u.locked)
                .map(|u| u.username.as_str().to_string())
                .collect(),
            // Every GPU goes by its claims; agents of any version read it so.
            mode: GpuMode::Reserved,
            ..Default::default()
        };
        for m in cx.store.mount_list(team)? {
            plan.mounts.push(PlanMount {
                id: m.id.0,
                nfs_host: m.nfs_host.clone(),
                nfs_path: m.nfs_path.clone(),
                identity: key(cx, m.identity)?,
            });
        }
        if let Some(node) = cx.store.node_of_token(machine.id)? {
            let gpus: Vec<Gpu> = cx
                .store
                .gpus_of_node(node.id)?
                .into_iter()
                .filter(|g| g.present)
                .collect();
            let uuid: BTreeMap<GpuId, String> = gpus.iter().map(|g| (g.id, g.uuid.clone())).collect();
            for g in &gpus {
                plan.gpus.push(PlanGpu {
                    uuid: g.uuid.clone(),
                    index: g.index,
                    identity: key(cx, g.identity.or(node.identity))?,
                });
            }
            for r in cx.store.gpu_requests_of_node(node.id, cx.now)? {
                if r.status != GpuRequestStatus::Approved || r.extends.is_some() {
                    continue;
                }
                let on: Vec<String> = r.gpus.iter().filter_map(|g| uuid.get(g).cloned()).collect();
                if on.is_empty() {
                    continue;
                }
                let holders = holder_users(&*cx.store, team, r.group)?;
                plan.grants.push(Grant {
                    id: r.id.0,
                    gpus: on,
                    from: r.start_at,
                    until: r.end_at,
                    users: holders.iter().filter_map(|u| username.get(u).cloned()).collect(),
                });
            }
        }
        let default = cx.store.org_get(cx.store.team_get(team)?.org_id)?.default_identity;
        for (id, k) in keys {
            let mut held = BTreeMap::new();
            if Some(id) == default {
                // Everybody in the org holds it.
                for u in &users {
                    held.insert(u.username.as_str().to_string(), None);
                }
                plan.identities.insert(k, held);
                continue;
            }
            for m in cx.store.identity_members(id)? {
                if m.current(cx.now) {
                    for name in names.get(&m.account).into_iter().flatten() {
                        held.insert(name.clone(), m.expires_at);
                    }
                }
            }
            plan.identities.insert(k, held);
        }
        Ok(plan)
    }

    // ---- nodes and GPUs on the pages --------------------------------------------------------

    fn scope_of(cx: &Cx<'_>, node: &Node) -> Result<TeamScope> {
        cx.scope(node.team_id)
    }

    fn identity(cx: &Cx<'_>, id: Option<IdentityId>) -> Result<Option<Identity>> {
        id.map(|i| cx.store.identity_get(i)).transpose()
    }

    fn org_admin(actor: &Actor, scope: TeamScope) -> bool {
        authorize(actor, Action::ManageIdentities { org: scope.org }).is_ok()
    }

    fn view(cx: &Cx<'_>, actor: &Actor, node: Node) -> Result<Option<NodeView>> {
        let scope = Self::scope_of(cx, &node)?;
        let fits = |i: Option<IdentityId>| actor.fits(scope.org, i, cx.now);
        let all = cx.store.gpus_of_node(node.id)?;
        let manage = authorize(actor, Action::ManageNodes(scope)).is_ok();
        let org_admin = Self::org_admin(actor, scope);
        let mut gpus = Vec::new();
        for g in &all {
            let eff = g.identity.or(node.identity);
            if fits(eff) {
                gpus.push(GpuView {
                    identity: Self::identity(cx, eff)?,
                    may_edit: org_admin || manage,
                    gpu: g.clone(),
                });
            }
        }
        if gpus.is_empty() && !(all.is_empty() && fits(node.identity)) {
            return Ok(None);
        }
        let whole = all.iter().all(|g| fits(g.identity.or(node.identity))) && fits(node.identity);
        Ok(Some(NodeView {
            identity: Self::identity(cx, node.identity)?,
            may_edit: org_admin || (manage && whole),
            gpus,
            node,
        }))
    }

    /// The team's nodes with the GPUs the actor's identities fit.
    pub fn nodes(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<NodeView>> {
        authorize(actor, Action::ViewTeam(cx.scope(team)?))?;
        let mut out = Vec::new();
        for n in cx.store.node_list(team)? {
            if let Some(v) = Self::view(cx, actor, n)? {
                out.push(v);
            }
        }
        Ok(out)
    }

    pub fn node(cx: &Cx<'_>, actor: &Actor, id: NodeId) -> Result<NodeView> {
        let n = cx.store.node_get(id)?;
        authorize(actor, Action::ViewTeam(Self::scope_of(cx, &n)?))?;
        Self::view(cx, actor, n)?.ok_or_else(|| DomainError::NotFound(format!("node {}", id.0)))
    }

    /// The identity a team admin may give: one they hold, or none; the org admin any of the
    /// org's. Giving one they do not hold would put the resource out of their own reach.
    fn check_target(cx: &Cx<'_>, actor: &Actor, scope: TeamScope, to: Option<IdentityId>) -> Result<()> {
        let Some(i) = to else { return Ok(()) };
        let identity = cx.store.identity_get(i)?;
        if identity.org_id != scope.org {
            return Err(DomainError::NotFound(format!("identity {}", i.0)));
        }
        if !Self::org_admin(actor, scope) && !actor.holds(i, cx.now) {
            return Err(DomainError::Forbidden);
        }
        Ok(())
    }

    /// The identity of a node: the org admin, or a team admin who sees every GPU on it.
    pub fn set_node(cx: &mut Cx<'_>, actor: &Actor, id: NodeId, identity: Option<IdentityId>) -> Result<NodeView> {
        let view = Self::node(cx, actor, id)?;
        if !view.may_edit {
            return Err(DomainError::Forbidden);
        }
        let scope = Self::scope_of(cx, &view.node)?;
        let mut node = view.node;
        Self::check_target(cx, actor, scope, identity)?;
        // The default identity is what no identity means for a node (§2.11).
        let default = cx.store.org_get(scope.org)?.default_identity;
        node.identity = identity.filter(|i| Some(*i) != default);
        cx.store.node_update(&node)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "node.update",
            format!("node:{}", node.hostname),
            json!({ "identity": node.identity.map(|i| i.0) }),
        )?;
        Self::node(cx, actor, id)
    }

    /// The identity of one GPU (`None`: follow the node): the org admin, or a team admin
    /// whose identities fit the GPU.
    pub fn set_gpu(cx: &mut Cx<'_>, actor: &Actor, id: GpuId, identity: Option<IdentityId>) -> Result<()> {
        let gpu = cx.store.gpu_get(id)?;
        let view = Self::node(cx, actor, gpu.node)?;
        let Some(g) = view.gpus.iter().find(|g| g.gpu.id == id) else {
            return Err(DomainError::NotFound(format!("GPU {}", id.0)));
        };
        if !g.may_edit {
            return Err(DomainError::Forbidden);
        }
        let scope = Self::scope_of(cx, &view.node)?;
        Self::check_target(cx, actor, scope, identity)?;
        cx.store.gpu_set_identity(id, identity)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.update",
            format!("node:{}/gpu:{}", view.node.hostname, gpu.index),
            json!({ "uuid": gpu.uuid, "identity": identity.map(|i| i.0) }),
        )
    }

    // ---- claims -----------------------------------------------------------------------------

    fn group(cx: &Cx<'_>, actor: &Actor, id: GroupId) -> Result<(Group, TeamScope)> {
        let g = cx.store.group_get(id)?;
        let scope = cx.scope(g.team_id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        GroupService::check_visible(actor, scope, &g)?;
        Ok((g, scope))
    }

    /// The project's owner and admins (and team admins) ask, extend, withdraw and release;
    /// a user so for their own group.
    fn manage(actor: &Actor, scope: TeamScope, group: GroupId) -> Result<()> {
        authorize(actor, Action::ManageVolumes { scope, group })
    }

    /// Who may extend, withdraw or release a claim: the holder's managers, and whoever
    /// approves; team-everyone's, only whoever approves.
    fn manage_claim(cx: &Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<TeamScope> {
        let scope = match r.group {
            Some(g) => {
                let (g, scope) = Self::group(cx, actor, g)?;
                if Self::manage(actor, scope, g.id).is_ok() {
                    return Ok(scope);
                }
                scope
            }
            None => {
                let scope = cx.scope(r.team_id)?;
                authorize(actor, Action::ViewTeam(scope))?;
                scope
            }
        };
        authorize(actor, Action::ApproveGpus(scope))?;
        Ok(scope)
    }

    /// What the audit log calls the holder.
    fn target(cx: &Cx<'_>, group: Option<GroupId>) -> Result<String> {
        Ok(match group {
            Some(g) => format!("group:{}", cx.store.group_get(g)?.name.as_str()),
            None => "team-everyone".into(),
        })
    }

    fn claims_of(cx: &Cx<'_>, r: &GpuRequest) -> Result<Vec<GpuRequest>> {
        match r.group {
            Some(g) => cx.store.gpu_requests_of_group(g),
            None => cx.store.gpu_requests_of_everyone(r.team_id),
        }
    }

    /// Other holders' pending or approved claims on any of the GPUs of `r` at a time that
    /// overlaps it. Logging in never overlaps: anybody may share a node (§11.2).
    fn overlapping(cx: &Cx<'_>, r: &GpuRequest) -> Result<Vec<GpuRequest>> {
        if r.gpus.is_empty() {
            return Ok(Vec::new());
        }
        Ok(cx
            .store
            .gpu_requests_of_node(r.node, r.start_at)?
            .into_iter()
            .filter(|x| {
                x.id != r.id
                    && x.extends.is_none()
                    && x.group != r.group
                    && matches!(x.status, GpuRequestStatus::Pending | GpuRequestStatus::Approved)
                    && x.start_at < r.end_at
                    && r.start_at < x.end_at
                    && x.gpus.iter().any(|g| r.gpus.contains(g))
            })
            .collect())
    }

    /// A holder asks for a node and GPUs; or, with `allocate`, whoever approves gives them at
    /// once, for as long as they like or with no end. team-everyone only gets them so.
    pub fn request(cx: &mut Cx<'_>, actor: &Actor, holder: Holder, new: NewGpuRequest) -> Result<GpuRequest> {
        let (team, group, scope) = match holder {
            Holder::Group(id) => {
                let (g, scope) = Self::group(cx, actor, id)?;
                if new.allocate {
                    authorize(actor, Action::ApproveGpus(scope))?;
                } else {
                    Self::manage(actor, scope, g.id)?;
                }
                let ready = match g.kind {
                    GroupKind::User { .. } => true,
                    GroupKind::Normal { .. } => g.status == GroupStatus::Active,
                };
                if !ready {
                    return invalid("a project group that is not approved holds nothing");
                }
                (g.team_id, Some(g.id), scope)
            }
            Holder::Everyone(team) => {
                let scope = cx.scope(team)?;
                authorize(actor, Action::ViewTeam(scope))?;
                authorize(actor, Action::ApproveGpus(scope))?;
                if !new.allocate {
                    return invalid("team-everyone gets nodes and GPUs allocated, not asked for");
                }
                (team, None, scope)
            }
        };
        let view = Self::node(cx, actor, new.node)?;
        if view.node.team_id != team {
            return Err(DomainError::NotFound(format!("node {}", new.node.0)));
        }
        let mut gpus: Vec<GpuId> = Vec::new();
        for id in &new.gpus {
            let Some(v) = view.gpus.iter().find(|v| v.gpu.id == *id) else {
                return Err(DomainError::NotFound(format!("GPU {} on {}", id.0, view.node.hostname)));
            };
            if !v.gpu.present {
                return conflict(format!("GPU {} is not on {} any more", v.gpu.index, view.node.hostname));
            }
            if !gpus.contains(id) {
                gpus.push(*id);
            }
        }
        // Logging in only: the node's own identity has to fit (§2.11).
        if gpus.is_empty() && !actor.fits(scope.org, view.node.identity, cx.now) {
            return Err(DomainError::NotFound(format!("node {}", new.node.0)));
        }
        check_text("purpose", &new.purpose, 1000)?;
        let t = cx.store.team_get(team)?;
        let start = if new.start_at < cx.now - SKEW {
            return invalid("the start is in the past");
        } else {
            new.start_at.max(cx.now)
        };
        let end = match new.end_at {
            Some(e) if e >= GpuRequest::FOREVER => return invalid("the end is too far away; leave it out for no end"),
            Some(e) => e,
            None if new.allocate => GpuRequest::FOREVER,
            None => return invalid("a request needs an end"),
        };
        if end <= start {
            return invalid("the end has to be after the start");
        }
        if !new.allocate && end - start > i64::from(t.gpu_max_days) * DAY {
            return invalid(format!("a request is at most {} days long", t.gpu_max_days));
        }
        let mut r = GpuRequest {
            id: GpuRequestId(0),
            team_id: team,
            group,
            node: view.node.id,
            gpus,
            start_at: start,
            end_at: end,
            purpose: new.purpose.trim().to_string(),
            status: if new.allocate {
                GpuRequestStatus::Approved
            } else {
                GpuRequestStatus::Pending
            },
            extends: None,
            requested_by: actor.account_id,
            decided_by: if new.allocate { actor.account_id } else { None },
            reason: String::new(),
            created_at: cx.now,
            decided_at: new.allocate.then_some(cx.now),
            released_at: None,
            told: 0,
        };
        r.id = cx.store.gpu_request_insert(&r)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            if new.allocate { "gpu.allocate" } else { "gpu.request" },
            format!("{}/node:{}", Self::target(cx, group)?, view.node.hostname),
            json!({ "request": r.id.0, "gpus": r.gpus.iter().map(|g| g.0).collect::<Vec<_>>(),
                    "start_at": r.start_at, "end_at": (!r.forever()).then_some(r.end_at) }),
        )?;
        if new.allocate {
            let by = actor
                .account_id
                .map(|a| cx.store.account_get(a).map(|a| a.login))
                .transpose()?;
            Self::tell(cx, Some(actor), &r, "gpu.allocated", json!({ "by": by }))?;
            return Ok(r);
        }
        Self::maybe_auto(cx, &t, r)
    }

    /// Approves on the spot what the team lets through without anybody looking, as long as it
    /// takes nothing anybody else holds: a short claim on GPUs a project has would otherwise
    /// go through on its own and get in that project's way (§11.2).
    fn maybe_auto(cx: &mut Cx<'_>, team: &Team, r: GpuRequest) -> Result<GpuRequest> {
        let Some((gpus, days)) = team.gpu_auto else {
            return Ok(r);
        };
        if r.gpus.len() as u32 > gpus || r.end_at - r.start_at > i64::from(days) * DAY {
            return Ok(r);
        }
        if Self::overlapping(cx, &r)?
            .iter()
            .any(|x| x.status == GpuRequestStatus::Approved)
        {
            return Ok(r);
        }
        let system = Actor {
            is_system_admin: true,
            ..Default::default()
        };
        Self::approve(cx, &system, r.id)
    }

    /// Asks to move the end of an approved claim later.
    pub fn extend(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId, end_at: i64) -> Result<GpuRequest> {
        let r = cx.store.gpu_request_get(id)?;
        let scope = Self::manage_claim(cx, actor, &r)?;
        Self::visible_request(cx, actor, &r)?;
        if r.extends.is_some() || !r.live(cx.now) {
            return conflict("only an approved request that has not ended can be extended");
        }
        if r.forever() {
            return conflict("it has no end to move");
        }
        if end_at <= r.end_at {
            return invalid("the new end has to be later than the current one");
        }
        if end_at >= GpuRequest::FOREVER {
            return invalid("the end is too far away");
        }
        let team = cx.store.team_get(r.team_id)?;
        if end_at - r.start_at.max(cx.now) > i64::from(team.gpu_max_days) * DAY {
            return invalid(format!("a request is at most {} days long", team.gpu_max_days));
        }
        if Self::claims_of(cx, &r)?
            .iter()
            .any(|x| x.extends == Some(id) && x.status == GpuRequestStatus::Pending)
        {
            return conflict("a request to extend it is waiting already");
        }
        let mut x = GpuRequest {
            id: GpuRequestId(0),
            start_at: r.end_at,
            end_at,
            status: GpuRequestStatus::Pending,
            extends: Some(id),
            requested_by: actor.account_id,
            decided_by: None,
            reason: String::new(),
            created_at: cx.now,
            decided_at: None,
            released_at: None,
            told: 0,
            ..r.clone()
        };
        x.id = cx.store.gpu_request_insert(&x)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.extend",
            Self::target(cx, r.group)?,
            json!({ "request": id.0, "extension": x.id.0, "end_at": end_at }),
        )?;
        Self::maybe_auto(cx, &team, x)
    }

    /// The viewer's identities fit every GPU of the claim, and the node's for logging in only.
    fn visible_request(cx: &Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<NodeView> {
        let view = Self::node(cx, actor, r.node)?;
        let scope = Self::scope_of(cx, &view.node)?;
        let gpus = r.gpus.iter().all(|g| view.gpus.iter().any(|v| v.gpu.id == *g));
        let node = !r.gpus.is_empty() || actor.fits(scope.org, view.node.identity, cx.now);
        if gpus && node {
            Ok(view)
        } else {
            Err(DomainError::NotFound(format!("GPU request {}", r.id.0)))
        }
    }

    /// The GPUs of the claim the viewer may see; NotFound when that is none of them (for
    /// logging in only: when the node's identity does not fit). A claim of team-everyone has
    /// every GPU of a node, some of them maybe of an identity: the others see the rest of it.
    fn seen_gpus(cx: &Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<Vec<GpuId>> {
        let view = Self::node(cx, actor, r.node)?;
        let scope = Self::scope_of(cx, &view.node)?;
        let seen: Vec<GpuId> = r
            .gpus
            .iter()
            .copied()
            .filter(|g| view.gpus.iter().any(|v| v.gpu.id == *g))
            .collect();
        let ok = if r.gpus.is_empty() {
            actor.fits(scope.org, view.node.identity, cx.now)
        } else {
            !seen.is_empty()
        };
        if ok {
            Ok(seen)
        } else {
            Err(DomainError::NotFound(format!("GPU request {}", r.id.0)))
        }
    }

    fn decide_scope(cx: &Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<TeamScope> {
        let scope = cx.scope(r.team_id)?;
        Self::visible_request(cx, actor, r)?;
        authorize(actor, Action::ApproveGpus(scope))?;
        if r.status != GpuRequestStatus::Pending {
            return conflict(format!("request {} was decided already", r.id.0));
        }
        Ok(scope)
    }

    /// Whoever approves has seen the overlaps (the to-do list shows them) and lets it share.
    pub fn approve(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId) -> Result<GpuRequest> {
        let mut r = cx.store.gpu_request_get(id)?;
        let scope = Self::decide_scope(cx, actor, &r)?;
        for g in &r.gpus {
            let gpu = cx.store.gpu_get(*g)?;
            if !gpu.present || gpu.node != r.node {
                return conflict(format!("GPU {} is not on the node any more", gpu.index));
            }
        }
        let kept = match r.extends {
            Some(orig) => {
                let mut o = cx.store.gpu_request_get(orig)?;
                if !o.live(cx.now) {
                    return conflict("the request to extend has ended or was released");
                }
                o.end_at = r.end_at;
                o.told = 0;
                cx.store.gpu_request_update(&o)?;
                cx.store.gpu_request_delete(r.id)?;
                o
            }
            None => {
                if r.end_at <= cx.now {
                    return conflict("the time asked for is over");
                }
                r.status = GpuRequestStatus::Approved;
                r.decided_by = actor.account_id;
                r.decided_at = Some(cx.now);
                cx.store.gpu_request_update(&r)?;
                r.clone()
            }
        };
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.approve",
            Self::target(cx, r.group)?,
            json!({ "request": id.0, "extends": r.extends.map(|e| e.0), "end_at": r.end_at }),
        )?;
        Self::tell(cx, Some(actor), &r, "gpu.approved", json!({}))?;
        Ok(kept)
    }

    pub fn reject(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId, reason: &str) -> Result<()> {
        let mut r = cx.store.gpu_request_get(id)?;
        let scope = Self::decide_scope(cx, actor, &r)?;
        check_text("reason", reason, 500)?;
        r.status = GpuRequestStatus::Rejected;
        r.reason = reason.trim().to_string();
        r.decided_by = actor.account_id;
        r.decided_at = Some(cx.now);
        cx.store.gpu_request_update(&r)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.reject",
            Self::target(cx, r.group)?,
            json!({ "request": id.0, "reason": r.reason }),
        )?;
        Self::tell(cx, Some(actor), &r, "gpu.rejected", json!({ "reason": r.reason }))
    }

    /// A waiting request taken back by whoever asked or the holder's managers.
    pub fn withdraw(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId) -> Result<()> {
        let mut r = cx.store.gpu_request_get(id)?;
        let scope = if actor.account_id.is_some() && actor.account_id == r.requested_by {
            cx.scope(r.team_id)?
        } else {
            Self::manage_claim(cx, actor, &r)?
        };
        if r.status != GpuRequestStatus::Pending {
            return conflict(format!("request {} was decided already", id.0));
        }
        r.status = GpuRequestStatus::Withdrawn;
        r.decided_at = Some(cx.now);
        cx.store.gpu_request_update(&r)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.withdraw",
            Self::target(cx, r.group)?,
            json!({ "request": id.0 }),
        )
    }

    /// Drops the waiting requests to extend `r`: what they would extend went or changed.
    fn drop_extensions(cx: &mut Cx<'_>, r: &GpuRequest) -> Result<()> {
        for x in Self::claims_of(cx, r)? {
            if x.extends == Some(r.id) && x.status == GpuRequestStatus::Pending {
                cx.store.gpu_request_delete(x.id)?;
            }
        }
        Ok(())
    }

    /// Ends an approved claim now, or cancels one that has not started.
    pub fn release(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId) -> Result<()> {
        let mut r = cx.store.gpu_request_get(id)?;
        let scope = Self::manage_claim(cx, actor, &r)?;
        if r.extends.is_some() || !r.live(cx.now) {
            return conflict("only an approved request that has not ended can be released");
        }
        if r.start_at < cx.now {
            r.end_at = cx.now;
        }
        r.status = GpuRequestStatus::Released;
        r.released_at = Some(cx.now);
        r.told = 3;
        cx.store.gpu_request_update(&r)?;
        Self::drop_extensions(cx, &r)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.release",
            Self::target(cx, r.group)?,
            json!({ "request": id.0 }),
        )?;
        Self::tell(cx, Some(actor), &r, "gpu.released", json!({}))
    }

    /// Takes some GPUs out of an approved claim, the rest stays: how a GPU stops being
    /// everybody's (§11.2). What the claim had until now stays in its history: it ends now,
    /// and the rest goes on as a claim of its own. One that has not started just changes.
    pub fn take_back(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId, gpus: &[GpuId]) -> Result<GpuRequest> {
        let mut r = cx.store.gpu_request_get(id)?;
        let scope = cx.scope(r.team_id)?;
        // Only GPUs the actor sees; the claim may have others, which stay as they are.
        let seen = Self::seen_gpus(cx, actor, &r)?;
        authorize(actor, Action::ApproveGpus(scope))?;
        if r.extends.is_some() || !r.live(cx.now) {
            return conflict("only an approved claim that has not ended gives GPUs back");
        }
        if gpus.is_empty() || gpus.iter().any(|g| !seen.contains(g)) {
            return invalid("pick GPUs the claim has");
        }
        let rest: Vec<GpuId> = r.gpus.iter().copied().filter(|g| !gpus.contains(g)).collect();
        Self::drop_extensions(cx, &r)?;
        let kept = if r.start_at >= cx.now {
            r.gpus = rest;
            cx.store.gpu_request_update(&r)?;
            r
        } else {
            let mut next = GpuRequest {
                id: GpuRequestId(0),
                gpus: rest,
                start_at: cx.now,
                decided_by: actor.account_id,
                decided_at: Some(cx.now),
                created_at: cx.now,
                released_at: None,
                told: 0,
                ..r.clone()
            };
            r.end_at = cx.now;
            r.told = 3;
            cx.store.gpu_request_update(&r)?;
            next.id = cx.store.gpu_request_insert(&next)?;
            next
        };
        let mut taken = Vec::new();
        for g in gpus {
            taken.push(cx.store.gpu_get(*g)?.index);
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.take_back",
            Self::target(cx, kept.group)?,
            json!({ "request": id.0, "gpus": gpus.iter().map(|g| g.0).collect::<Vec<_>>(), "claim": kept.id.0 }),
        )?;
        Self::tell(cx, Some(actor), &kept, "gpu.taken_back", json!({ "taken": taken }))?;
        Ok(kept)
    }

    fn holder_view(cx: &Cx<'_>, actor: &Actor, group: Option<GroupId>) -> Result<HolderView> {
        let Some(id) = group else {
            return Ok(HolderView::Everyone);
        };
        let g = cx.store.group_get(id)?;
        let scope = cx.scope(g.team_id)?;
        Ok(if GroupService::check_visible(actor, scope, &g).is_ok() {
            HolderView::Group {
                id,
                label: label(&g),
                personal: matches!(g.kind, GroupKind::User { .. }),
            }
        } else {
            HolderView::Hidden
        })
    }

    /// `shown`: the GPUs of it the viewer may see.
    fn view_request(
        cx: &Cx<'_>,
        actor: &Actor,
        r: GpuRequest,
        shown: &[GpuId],
        all: &[GpuRequest],
        with_overlaps: bool,
    ) -> Result<RequestView> {
        let node = cx.store.node_get(r.node)?;
        let mut gpus = Vec::new();
        for g in shown {
            gpus.push((*g, cx.store.gpu_get(*g)?.index));
        }
        let mut overlaps = Vec::new();
        if with_overlaps && (r.status == GpuRequestStatus::Pending || r.live(cx.now)) {
            for x in Self::overlapping(cx, &r)? {
                let both: Vec<u32> = gpus
                    .iter()
                    .filter(|(g, _)| x.gpus.contains(g))
                    .map(|(_, i)| *i)
                    .collect();
                if both.is_empty() {
                    continue;
                }
                overlaps.push(Overlap {
                    holder: Self::holder_view(cx, actor, x.group)?,
                    people: holder_users(&*cx.store, x.team_id, x.group)?.len(),
                    gpus: both,
                    request: x,
                });
            }
        }
        Ok(RequestView {
            hostname: node.hostname,
            gpus,
            holder: Self::holder_view(cx, actor, r.group)?,
            requested_by: r
                .requested_by
                .map(|a| cx.store.account_get(a).map(|a| a.login))
                .transpose()?,
            extension: all
                .iter()
                .find(|x| x.extends == Some(r.id) && x.status == GpuRequestStatus::Pending)
                .cloned(),
            overlaps,
            request: r,
        })
    }

    fn views(cx: &Cx<'_>, actor: &Actor, all: Vec<GpuRequest>) -> Result<Vec<RequestView>> {
        let mut out = Vec::new();
        for r in all.iter().filter(|r| r.extends.is_none()) {
            if let Ok(seen) = Self::seen_gpus(cx, actor, r) {
                out.push(Self::view_request(cx, actor, r.clone(), &seen, &all, true)?);
            }
        }
        Ok(out)
    }

    /// A group's claims on what the viewer may see; requests to extend are folded in.
    pub fn of_group(cx: &Cx<'_>, actor: &Actor, group: GroupId) -> Result<Vec<RequestView>> {
        Self::group(cx, actor, group)?;
        Self::views(cx, actor, cx.store.gpu_requests_of_group(group)?)
    }

    /// team-everyone's claims on what the viewer may see.
    pub fn of_everyone(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<RequestView>> {
        authorize(actor, Action::ViewTeam(cx.scope(team)?))?;
        Self::views(cx, actor, cx.store.gpu_requests_of_everyone(team)?)
    }

    /// Pending and approved claims on the node that end after `from` and start before `to`.
    pub fn schedule(cx: &Cx<'_>, actor: &Actor, node: NodeId, from: i64, to: i64) -> Result<Vec<RequestView>> {
        Self::node(cx, actor, node)?;
        let all = cx.store.gpu_requests_of_node(node, from)?;
        let mut out = Vec::new();
        for r in all.iter() {
            let shown = matches!(r.status, GpuRequestStatus::Pending | GpuRequestStatus::Approved)
                && r.extends.is_none()
                && r.start_at < to;
            if !shown {
                continue;
            }
            if let Ok(seen) = Self::seen_gpus(cx, actor, r) {
                out.push(Self::view_request(cx, actor, r.clone(), &seen, &all, false)?);
            }
        }
        Ok(out)
    }

    /// Requests and requests to extend waiting for the actor's decision (the to-do list),
    /// with whatever they would share.
    pub fn pending(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<RequestView>> {
        let mut out = Vec::new();
        for team in cx.store.team_list(None)? {
            let scope = cx.scope(team.id)?;
            if authorize(actor, Action::ApproveGpus(scope)).is_err() {
                continue;
            }
            for r in cx.store.gpu_requests_pending(team.id)? {
                // Deciding takes seeing all of it.
                if Self::visible_request(cx, actor, &r).is_ok() {
                    let all = Self::claims_of(cx, &r)?;
                    let gpus = r.gpus.clone();
                    out.push(Self::view_request(cx, actor, r, &gpus, &all, true)?);
                }
            }
        }
        Ok(out)
    }

    /// What everybody has on the node now, for its page.
    pub fn now_on(cx: &Cx<'_>, actor: &Actor, node: NodeId) -> Result<BTreeMap<String, Vec<String>>> {
        let view = Self::node(cx, actor, node)?;
        let token = cx.store.token_get(view.node.token_id)?;
        let plan = Self::plan(cx, &token)?;
        let shown: BTreeSet<&str> = view.gpus.iter().map(|g| g.gpu.uuid.as_str()).collect();
        Ok(plan
            .gpus_at(cx.now)
            .into_iter()
            .map(|(u, g)| (u, g.into_iter().filter(|x| shown.contains(x.as_str())).collect()))
            .collect())
    }

    /// The actor's own user in the node's team, and whether it may log in there now: a live
    /// claim covers it and it holds the node's identity, as the node's accounts say (§11.1).
    /// None when the actor has no user in the team.
    pub fn login_of(cx: &Cx<'_>, actor: &Actor, node: NodeId) -> Result<Option<(String, bool)>> {
        let view = Self::node(cx, actor, node)?;
        let team = view.node.team_id;
        let Some(&(_, id)) = actor.posix_users.iter().find(|(t, _)| *t == team) else {
            return Ok(None);
        };
        let user = cx.store.user_get(id)?;
        let default = cx.store.org_get(cx.scope(team)?.org)?.default_identity;
        let fits = view
            .node
            .identity
            .filter(|i| Some(*i) != default)
            .is_none_or(|i| actor.holds(i, cx.now));
        let claimed = logins(cx.store, &view.node, cx.now)?.is_none_or(|c| c.contains(&id));
        Ok(Some((
            user.username.as_str().to_string(),
            fits && claimed && !user.locked,
        )))
    }

    /// How long requests may be, and what is approved without anybody looking: team admins.
    pub fn set_team(
        cx: &mut Cx<'_>,
        actor: &Actor,
        team: TeamId,
        max_days: Option<u32>,
        auto: Option<Option<(u32, u32)>>,
    ) -> Result<Team> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::ManageNodes(scope))?;
        let mut t = cx.store.team_get(team)?;
        if let Some(d) = max_days {
            if !(1..=365).contains(&d) {
                return invalid("a request is at most 1 to 365 days long");
            }
            t.gpu_max_days = d;
        }
        if let Some(a) = auto {
            if a.is_some_and(|(_, d)| d == 0) {
                return invalid("approving without review needs at least 1 day");
            }
            t.gpu_auto = a;
        }
        cx.store.team_update(&t)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "team.gpu_settings",
            format!("team:{}", t.name),
            json!({ "max_days": t.gpu_max_days, "auto": t.gpu_auto.map(|(g, d)| [g, d]) }),
        )?;
        Ok(t)
    }

    /// Whether the group has approved claims that have not ended (they keep it, §2.5).
    pub fn holds_group(cx: &Cx<'_>, group: GroupId) -> Result<bool> {
        Ok(cx
            .store
            .gpu_requests_of_group(group)?
            .iter()
            .any(|r| r.extends.is_none() && r.live(cx.now)))
    }

    /// Tells whoever asked and the holder's owner (once each): a project's owner, or the user
    /// of their own group.
    fn tell(
        cx: &mut Cx<'_>,
        actor: Option<&Actor>,
        r: &GpuRequest,
        kind: &'static str,
        extra: serde_json::Value,
    ) -> Result<()> {
        let node = cx.store.node_get(r.node)?;
        let mut idx = Vec::new();
        for g in &r.gpus {
            idx.push(cx.store.gpu_get(*g)?.index);
        }
        let mut to: Vec<AccountId> = r.requested_by.into_iter().collect();
        let (name, link) = match r.group {
            None => ("team-everyone".to_string(), format!("/teams/{}/gpus", r.team_id.0)),
            Some(id) => {
                let group = cx.store.group_get(id)?;
                let owner = match group.kind {
                    GroupKind::Normal { owner } => owner,
                    GroupKind::User { user_id } => Some(user_id),
                };
                if let Some(o) = owner {
                    if let Some(a) = NoticeService::account_of(cx, o)? {
                        if !to.contains(&a) {
                            to.push(a);
                        }
                    }
                }
                (label(&group), format!("/groups/{}", id.0))
            }
        };
        let mut data = json!({ "group": name, "host": node.hostname, "gpus": idx,
                               "start_at": r.start_at, "end_at": (!r.forever()).then_some(r.end_at) });
        if let (Some(d), Some(e)) = (data.as_object_mut(), extra.as_object()) {
            d.extend(e.clone());
        }
        for a in to {
            NoticeService::send(
                cx,
                actor,
                Some(a),
                Notice {
                    kind,
                    team: Some(r.team_id),
                    data: data.clone(),
                    link: link.clone(),
                },
            )?;
        }
        Ok(())
    }

    /// Once a minute: claims that started or ended move the team's serial, since who may log in
    /// is in the account snapshot; reminders a day and an hour before an approved claim ends,
    /// and when it ended.
    pub fn tick(cx: &mut Cx<'_>) -> Result<()> {
        for id in cx.store.gpu_requests_to_see(cx.now)? {
            cx.store.gpu_request_seen(id, cx.now)?;
        }
        for mut r in cx.store.gpu_requests_to_tell(cx.now + DAY)? {
            let left = r.end_at - cx.now;
            let (step, kind, data) = if left <= 0 {
                (3, "gpu.ended", json!({}))
            } else if left <= 3600 {
                (2, "gpu.ending", json!({ "within": "hour" }))
            } else {
                (1, "gpu.ending", json!({ "within": "day" }))
            };
            if r.told >= step {
                continue;
            }
            // A request shorter than a day goes straight to the reminder that fits.
            r.told = step;
            cx.store.gpu_request_update(&r)?;
            if r.start_at <= cx.now {
                Self::tell(cx, None, &r, kind, data)?;
            }
        }
        Ok(())
    }
}
