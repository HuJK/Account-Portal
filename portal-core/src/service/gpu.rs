//! Compute nodes and their GPUs (DESIGN §11). Projects ask for GPUs of a node for a set time;
//! whoever has `gpus.approve` decides. The portal never touches containers: it hands each
//! node an [`AccessPlan`], and `portal-agent` there works out what everybody has at any time
//! and writes it where code-server-hub reads it.

use std::collections::{BTreeMap, BTreeSet};

use portal_types::access::{AccessPlan, Grant, NodeReport, PlanGpu, PlanMount};
use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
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
    /// They may change the mode and the node's identity.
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
    pub gpus: Vec<GpuId>,
    pub start_at: i64,
    pub end_at: i64,
    pub purpose: String,
}

/// A request with what a page needs to show it.
#[derive(Debug, Clone)]
pub struct RequestView {
    pub request: GpuRequest,
    pub hostname: String,
    /// `(id, index)` of its GPUs.
    pub gpus: Vec<(GpuId, u32)>,
    /// The project's label, when the viewer may see the project.
    pub group: Option<(GroupId, String)>,
    pub requested_by: Option<String>,
    /// A request to extend this one that waits for a decision.
    pub extension: Option<GpuRequest>,
}

pub struct GpuService;

fn label(g: &Group) -> String {
    if g.display_name.is_empty() {
        g.name.as_str().to_string()
    } else {
        g.display_name.clone()
    }
}

impl GpuService {
    // ---- what a node reports, what it gets --------------------------------------------------

    /// The node behind the token says what it is and has. The first report makes the node.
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
        let node = match cx.store.node_of_token(machine.id)? {
            Some(n) => n.id,
            // A machine installed again gets a new token; by its name it keeps its node, with
            // the mode and identities set for it.
            None => match cx
                .store
                .node_list(machine.team_id)?
                .into_iter()
                .find(|n| n.hostname == host)
            {
                Some(n) => {
                    cx.store.node_set_token(n.id, machine.id)?;
                    n.id
                }
                None => cx.store.node_insert(machine.team_id, machine.id, host, cx.now)?,
            },
        };
        cx.store.node_seen(node, host, cx.now)?;
        cx.store.gpus_sync(node, &report.gpus)?;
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
            plan.mode = node.gpu_mode;
            let gpus: Vec<Gpu> = cx
                .store
                .gpus_of_node(node.id)?
                .into_iter()
                // One kept for a service is nobody's: not in the plan at all, so that agents
                // of any version leave it alone (§11.1).
                .filter(|g| g.present && g.service.is_none())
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
                let members = cx.store.group_members(r.group)?;
                plan.grants.push(Grant {
                    id: r.id.0,
                    gpus: r.gpus.iter().filter_map(|g| uuid.get(g).cloned()).collect(),
                    from: r.start_at,
                    until: r.end_at,
                    users: members.iter().filter_map(|u| username.get(u).cloned()).collect(),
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

    /// Mode and identity of a node: the org admin, or a team admin who sees every GPU on it.
    pub fn set_node(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: NodeId,
        mode: Option<GpuMode>,
        identity: Option<Option<IdentityId>>,
    ) -> Result<NodeView> {
        let view = Self::node(cx, actor, id)?;
        if !view.may_edit {
            return Err(DomainError::Forbidden);
        }
        let scope = Self::scope_of(cx, &view.node)?;
        let mut node = view.node;
        if let Some(i) = identity {
            Self::check_target(cx, actor, scope, i)?;
            // The default identity is what no identity means for a node (§2.11).
            let default = cx.store.org_get(scope.org)?.default_identity;
            node.identity = i.filter(|i| Some(*i) != default);
        }
        if let Some(m) = mode {
            node.gpu_mode = m;
        }
        cx.store.node_update(&node)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "node.update",
            format!("node:{}", node.hostname),
            json!({ "gpu_mode": node.gpu_mode.as_str(), "identity": node.identity.map(|i| i.0) }),
        )?;
        Self::node(cx, actor, id)
    }

    /// One GPU's identity (`Some(None)`: follow the node) and whether it is kept for a
    /// service (`Some(None)`: not any more): the org admin, or a team admin whose identities
    /// fit the GPU. A GPU with an approved request that has not ended cannot be kept.
    pub fn set_gpu(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: GpuId,
        identity: Option<Option<IdentityId>>,
        service: Option<Option<String>>,
    ) -> Result<()> {
        let gpu = cx.store.gpu_get(id)?;
        let view = Self::node(cx, actor, gpu.node)?;
        let Some(g) = view.gpus.iter().find(|g| g.gpu.id == id) else {
            return Err(DomainError::NotFound(format!("GPU {}", id.0)));
        };
        if !g.may_edit {
            return Err(DomainError::Forbidden);
        }
        let scope = Self::scope_of(cx, &view.node)?;
        if let Some(identity) = identity {
            Self::check_target(cx, actor, scope, identity)?;
            cx.store.gpu_set_identity(id, identity)?;
        }
        let service = match service {
            None => gpu.service.clone(),
            Some(s) => {
                let s = s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                if let Some(text) = &s {
                    check_text("service", text, 200)?;
                    if gpu.service.is_none() {
                        let live = Self::clashes(cx, gpu.node, &[id], cx.now, i64::MAX, None)?;
                        if !live.is_empty() {
                            return conflict(format!(
                                "approved for a project first: {}; release or wait for it",
                                Self::clash_text(cx, &live)?
                            ));
                        }
                    }
                }
                cx.store.gpu_set_service(id, s.as_deref())?;
                s
            }
        };
        let now = cx.store.gpu_get(id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.update",
            format!("node:{}/gpu:{}", view.node.hostname, gpu.index),
            json!({ "uuid": gpu.uuid, "identity": now.identity.map(|i| i.0), "service": service }),
        )
    }

    // ---- requests ----------------------------------------------------------------------------

    fn group(cx: &Cx<'_>, actor: &Actor, id: GroupId) -> Result<(Group, TeamScope)> {
        let g = cx.store.group_get(id)?;
        let scope = cx.scope(g.team_id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        GroupService::check_visible(actor, scope, &g)?;
        Ok((g, scope))
    }

    /// The project's owner and admins (and team admins) ask, extend, withdraw and release.
    fn manage(actor: &Actor, scope: TeamScope, group: GroupId) -> Result<()> {
        authorize(actor, Action::ManageVolumes { scope, group })
    }

    /// Approved requests on any of `gpus` overlapping `[from, until)`, other than `skip`.
    fn clashes(
        cx: &Cx<'_>,
        node: NodeId,
        gpus: &[GpuId],
        from: i64,
        until: i64,
        skip: Option<GpuRequestId>,
    ) -> Result<Vec<GpuRequest>> {
        Ok(cx
            .store
            .gpu_requests_of_node(node, from)?
            .into_iter()
            .filter(|r| {
                r.status == GpuRequestStatus::Approved
                    && r.extends.is_none()
                    && Some(r.id) != skip
                    && r.start_at < until
                    && from < r.end_at
                    && r.gpus.iter().any(|g| gpus.contains(g))
            })
            .collect())
    }

    fn clash_text(cx: &Cx<'_>, clashes: &[GpuRequest]) -> Result<String> {
        let mut out = Vec::new();
        for r in clashes {
            let idx: Vec<String> = r
                .gpus
                .iter()
                .map(|g| cx.store.gpu_get(*g).map(|g| g.index.to_string()))
                .collect::<Result<_>>()?;
            out.push(format!("GPU {} from {} to {}", idx.join(","), r.start_at, r.end_at));
        }
        Ok(out.join("; "))
    }

    pub fn request(cx: &mut Cx<'_>, actor: &Actor, group: GroupId, new: NewGpuRequest) -> Result<GpuRequest> {
        let (g, scope) = Self::group(cx, actor, group)?;
        Self::manage(actor, scope, g.id)?;
        if !matches!(g.kind, GroupKind::Normal { .. }) || g.status != GroupStatus::Active {
            return invalid("GPUs are asked for by a project group");
        }
        let view = Self::node(cx, actor, new.node)?;
        if view.node.team_id != g.team_id {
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
            if let Some(s) = &v.gpu.service {
                return conflict(format!("GPU {} is kept for a service ({s})", v.gpu.index));
            }
            if !gpus.contains(id) {
                gpus.push(*id);
            }
        }
        if gpus.is_empty() {
            return invalid("pick at least one GPU");
        }
        check_text("purpose", &new.purpose, 1000)?;
        let team = cx.store.team_get(g.team_id)?;
        let start = if new.start_at < cx.now - SKEW {
            return invalid("the start is in the past");
        } else {
            new.start_at.max(cx.now)
        };
        if new.end_at <= start {
            return invalid("the end has to be after the start");
        }
        if new.end_at - start > i64::from(team.gpu_max_days) * DAY {
            return invalid(format!("a request is at most {} days long", team.gpu_max_days));
        }
        let clashes = Self::clashes(cx, view.node.id, &gpus, start, new.end_at, None)?;
        if !clashes.is_empty() {
            return conflict(format!("taken in that time: {}", Self::clash_text(cx, &clashes)?));
        }
        let mut r = GpuRequest {
            id: GpuRequestId(0),
            team_id: g.team_id,
            group: g.id,
            node: view.node.id,
            gpus,
            start_at: start,
            end_at: new.end_at,
            purpose: new.purpose.trim().to_string(),
            status: GpuRequestStatus::Pending,
            extends: None,
            requested_by: actor.account_id,
            decided_by: None,
            reason: String::new(),
            created_at: cx.now,
            decided_at: None,
            released_at: None,
            told: 0,
        };
        r.id = cx.store.gpu_request_insert(&r)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.request",
            format!("group:{}/node:{}", g.name.as_str(), view.node.hostname),
            json!({ "request": r.id.0, "gpus": r.gpus.iter().map(|g| g.0).collect::<Vec<_>>(),
                    "start_at": r.start_at, "end_at": r.end_at }),
        )?;
        Self::maybe_auto(cx, &team, r)
    }

    /// Approves on the spot what the team lets through without anybody looking.
    fn maybe_auto(cx: &mut Cx<'_>, team: &Team, r: GpuRequest) -> Result<GpuRequest> {
        let Some((gpus, days)) = team.gpu_auto else {
            return Ok(r);
        };
        if r.gpus.len() as u32 > gpus || r.end_at - r.start_at > i64::from(days) * DAY {
            return Ok(r);
        }
        let system = Actor {
            is_system_admin: true,
            ..Default::default()
        };
        Self::approve(cx, &system, r.id)
    }

    /// Asks to move the end of an approved request later.
    pub fn extend(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId, end_at: i64) -> Result<GpuRequest> {
        let r = cx.store.gpu_request_get(id)?;
        let (g, scope) = Self::group(cx, actor, r.group)?;
        Self::manage(actor, scope, g.id)?;
        Self::visible_request(cx, actor, &r)?;
        if r.extends.is_some() || !r.live(cx.now) {
            return conflict("only an approved request that has not ended can be extended");
        }
        if end_at <= r.end_at {
            return invalid("the new end has to be later than the current one");
        }
        let team = cx.store.team_get(r.team_id)?;
        if end_at - r.start_at.max(cx.now) > i64::from(team.gpu_max_days) * DAY {
            return invalid(format!("a request is at most {} days long", team.gpu_max_days));
        }
        if cx
            .store
            .gpu_requests_of_group(r.group)?
            .iter()
            .any(|x| x.extends == Some(id) && x.status == GpuRequestStatus::Pending)
        {
            return conflict("a request to extend it is waiting already");
        }
        let clashes = Self::clashes(cx, r.node, &r.gpus, r.end_at, end_at, Some(id))?;
        if !clashes.is_empty() {
            return conflict(format!("taken in that time: {}", Self::clash_text(cx, &clashes)?));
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
            format!("group:{}", g.name.as_str()),
            json!({ "request": id.0, "extension": x.id.0, "end_at": end_at }),
        )?;
        Self::maybe_auto(cx, &team, x)
    }

    /// The viewer's identities fit every GPU of the request.
    fn visible_request(cx: &Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<NodeView> {
        let view = Self::node(cx, actor, r.node)?;
        if r.gpus.iter().all(|g| view.gpus.iter().any(|v| v.gpu.id == *g)) {
            Ok(view)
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

    pub fn approve(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId) -> Result<GpuRequest> {
        let mut r = cx.store.gpu_request_get(id)?;
        let scope = Self::decide_scope(cx, actor, &r)?;
        for g in &r.gpus {
            let gpu = cx.store.gpu_get(*g)?;
            if !gpu.present || gpu.node != r.node {
                return conflict(format!("GPU {} is not on the node any more", gpu.index));
            }
            if let Some(s) = &gpu.service {
                return conflict(format!("GPU {} is kept for a service ({s})", gpu.index));
            }
        }
        let kept = match r.extends {
            Some(orig) => {
                let mut o = cx.store.gpu_request_get(orig)?;
                if !o.live(cx.now) {
                    return conflict("the request to extend has ended or was released");
                }
                let clashes = Self::clashes(cx, o.node, &o.gpus, o.end_at, r.end_at, Some(orig))?;
                if !clashes.is_empty() {
                    return conflict(format!("taken in that time: {}", Self::clash_text(cx, &clashes)?));
                }
                o.end_at = r.end_at;
                o.told = 0;
                cx.store.gpu_request_update(&o)?;
                cx.store.gpu_request_delete(r.id)?;
                o
            }
            None => {
                let start = r.start_at.max(cx.now);
                let clashes = Self::clashes(cx, r.node, &r.gpus, start, r.end_at, Some(r.id))?;
                if !clashes.is_empty() {
                    return conflict(format!("taken in that time: {}", Self::clash_text(cx, &clashes)?));
                }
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
            format!("group:{}", cx.store.group_get(r.group)?.name.as_str()),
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
            format!("group:{}", cx.store.group_get(r.group)?.name.as_str()),
            json!({ "request": id.0, "reason": r.reason }),
        )?;
        Self::tell(cx, Some(actor), &r, "gpu.rejected", json!({ "reason": r.reason }))
    }

    /// A waiting request taken back by whoever asked or the project's managers.
    pub fn withdraw(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId) -> Result<()> {
        let mut r = cx.store.gpu_request_get(id)?;
        let (g, scope) = Self::group(cx, actor, r.group)?;
        if actor.account_id.is_none() || actor.account_id != r.requested_by {
            Self::manage(actor, scope, g.id)?;
        }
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
            format!("group:{}", g.name.as_str()),
            json!({ "request": id.0 }),
        )
    }

    /// Ends an approved request now, or cancels one that has not started.
    pub fn release(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId) -> Result<()> {
        let mut r = cx.store.gpu_request_get(id)?;
        let (g, scope) = Self::group(cx, actor, r.group)?;
        Self::manage(actor, scope, g.id)?;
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
        // A request to extend it has nothing left to extend.
        for x in cx.store.gpu_requests_of_group(r.group)? {
            if x.extends == Some(id) && x.status == GpuRequestStatus::Pending {
                cx.store.gpu_request_delete(x.id)?;
            }
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.release",
            format!("group:{}", g.name.as_str()),
            json!({ "request": id.0 }),
        )?;
        Self::tell(cx, Some(actor), &r, "gpu.released", json!({}))
    }

    fn view_request(cx: &Cx<'_>, actor: &Actor, r: GpuRequest, all: &[GpuRequest]) -> Result<RequestView> {
        let node = cx.store.node_get(r.node)?;
        let mut gpus = Vec::new();
        for g in &r.gpus {
            gpus.push((*g, cx.store.gpu_get(*g)?.index));
        }
        let group = cx.store.group_get(r.group)?;
        let scope = cx.scope(group.team_id)?;
        let shown = GroupService::check_visible(actor, scope, &group).is_ok();
        Ok(RequestView {
            hostname: node.hostname,
            gpus,
            group: shown.then(|| (group.id, label(&group))),
            requested_by: r
                .requested_by
                .map(|a| cx.store.account_get(a).map(|a| a.login))
                .transpose()?,
            extension: all
                .iter()
                .find(|x| x.extends == Some(r.id) && x.status == GpuRequestStatus::Pending)
                .cloned(),
            request: r,
        })
    }

    /// The project's requests on GPUs the viewer may see; requests to extend are folded in.
    pub fn of_group(cx: &Cx<'_>, actor: &Actor, group: GroupId) -> Result<Vec<RequestView>> {
        Self::group(cx, actor, group)?;
        let all = cx.store.gpu_requests_of_group(group)?;
        let mut out = Vec::new();
        for r in all.iter().filter(|r| r.extends.is_none()) {
            if Self::visible_request(cx, actor, r).is_ok() {
                out.push(Self::view_request(cx, actor, r.clone(), &all)?);
            }
        }
        Ok(out)
    }

    /// Pending and approved requests on the node that end after `from` and start before `to`.
    pub fn schedule(cx: &Cx<'_>, actor: &Actor, node: NodeId, from: i64, to: i64) -> Result<Vec<RequestView>> {
        Self::node(cx, actor, node)?;
        let all = cx.store.gpu_requests_of_node(node, from)?;
        let mut out = Vec::new();
        for r in all.iter() {
            let shown = matches!(r.status, GpuRequestStatus::Pending | GpuRequestStatus::Approved)
                && r.extends.is_none()
                && r.start_at < to;
            if shown && Self::visible_request(cx, actor, r).is_ok() {
                out.push(Self::view_request(cx, actor, r.clone(), &all)?);
            }
        }
        Ok(out)
    }

    /// Requests and requests to extend waiting for the actor's decision (the to-do list).
    pub fn pending(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<RequestView>> {
        let mut out = Vec::new();
        for team in cx.store.team_list(None)? {
            let scope = cx.scope(team.id)?;
            if authorize(actor, Action::ApproveGpus(scope)).is_err() {
                continue;
            }
            for r in cx.store.gpu_requests_pending(team.id)? {
                if Self::visible_request(cx, actor, &r).is_ok() {
                    let all = cx.store.gpu_requests_of_group(r.group)?;
                    out.push(Self::view_request(cx, actor, r, &all)?);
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
            if a.is_some_and(|(g, d)| g == 0 || d == 0) {
                return invalid("approving without review needs at least 1 GPU and 1 day");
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

    /// Whether the group has approved requests that have not ended (they keep it, §2.5).
    pub fn holds_group(cx: &Cx<'_>, group: GroupId) -> Result<bool> {
        Ok(cx
            .store
            .gpu_requests_of_group(group)?
            .iter()
            .any(|r| r.extends.is_none() && r.live(cx.now)))
    }

    /// Tells whoever asked and the project's owner (once each).
    fn tell(
        cx: &mut Cx<'_>,
        actor: Option<&Actor>,
        r: &GpuRequest,
        kind: &'static str,
        extra: serde_json::Value,
    ) -> Result<()> {
        let group = cx.store.group_get(r.group)?;
        let node = cx.store.node_get(r.node)?;
        let mut idx = Vec::new();
        for g in &r.gpus {
            idx.push(cx.store.gpu_get(*g)?.index);
        }
        let mut data = json!({ "group": label(&group), "host": node.hostname, "gpus": idx,
                               "start_at": r.start_at, "end_at": r.end_at });
        if let (Some(d), Some(e)) = (data.as_object_mut(), extra.as_object()) {
            d.extend(e.clone());
        }
        let mut to: Vec<AccountId> = r.requested_by.into_iter().collect();
        if let GroupKind::Normal { owner: Some(o) } = group.kind {
            if let Some(a) = NoticeService::account_of(cx, o)? {
                if !to.contains(&a) {
                    to.push(a);
                }
            }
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
                    link: format!("/groups/{}", r.group.0),
                },
            )?;
        }
        Ok(())
    }

    /// Reminders: a day and an hour before an approved request ends, and when it ended.
    pub fn tick(cx: &mut Cx<'_>) -> Result<()> {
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
