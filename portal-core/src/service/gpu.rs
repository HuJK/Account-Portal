//! Servers and GPUs of the compute nodes (DESIGN §11). A plan gives its holder some servers
//! (logging in) and some of their GPUs (seen in a container) for a time; the identity is checked
//! on top. Holders are groups: project groups, a user's own group, or the team's team-everyone,
//! which the database keeps every user of the team in (§2.4). They all go by the same rules, and
//! what a group has is all of its plans together. Plans may overlap: whoever approves sees it and
//! decides. A plan is edited in place: taking from it is done at once, asking for more waits for
//! approval as a change while the plan goes on as it is.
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
use crate::gpu_rules::{Facts, GpuRules, Hit, Measure, Screen};
use crate::ports::Store;
use crate::tag::{self, SetBy, TagOn, Tags};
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

/// What a plan is to be (DESIGN §11.2).
#[derive(Debug, Clone)]
pub struct PlanSpec {
    /// The servers; a GPU's server comes with it.
    pub nodes: Vec<NodeId>,
    /// None of them: logging in only.
    pub gpus: Vec<GpuId>,
    pub start_at: i64,
    /// None: no end, which whoever approves has to say yes to.
    pub end_at: Option<i64>,
    pub purpose: String,
    /// Its tags (DESIGN §11.2); none: not shareable.
    pub tags: Vec<String>,
}

/// What to change of a plan; left out, it stays.
#[derive(Debug, Clone, Default)]
pub struct PlanPatch {
    pub nodes: Option<Vec<NodeId>>,
    pub gpus: Option<Vec<GpuId>>,
    pub start_at: Option<i64>,
    /// `Some(None)`: no end.
    pub end_at: Option<Option<i64>>,
    pub purpose: Option<String>,
    pub tags: Option<Vec<String>>,
}

/// What sending a plan or an edit would do (DESIGN §11.2): what the plan dialog shows as it
/// is filled in.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Nothing would change.
    Unchanged,
    /// In force at once: whoever approves did it, or it takes away from an approved plan.
    InForce,
    Accept,
    /// The accept items it misses; none when the team approves nothing on its own.
    Review(Vec<Hit>),
    /// The reject items it is over.
    Reject(Vec<Hit>),
}

/// A new plan, checked and not yet kept.
struct Asked {
    scope: TeamScope,
    team: Team,
    approver: bool,
    r: GpuRequest,
}

/// Which way an edit goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Same,
    /// A plan that waits for approval.
    Pending,
    /// Of an approved plan: in force at once.
    Within,
    /// More than an approved plan has: a change.
    Grow,
}

/// An edit, checked and not yet kept.
struct Editing {
    r: GpuRequest,
    new: GpuRequest,
    scope: TeamScope,
    approver: bool,
    team: Team,
    way: Way,
}

/// What became of an edit.
#[derive(Debug, Clone)]
pub enum Edited {
    /// In force: the plan as it is now.
    Applied(GpuRequest),
    /// More than it had: a change that waits for whoever approves; the plan goes on meanwhile.
    Asked(GpuRequest),
}

/// Who holds a plan, as one person sees it.
#[derive(Debug, Clone)]
pub enum HolderView {
    Group {
        id: GroupId,
        label: String,
        personal: bool,
        /// The team's team-everyone: only how pages show it.
        everyone: bool,
    },
    /// A project the viewer may not see.
    Hidden,
}

/// Another holder's plan on some of the same GPUs at an overlapping time.
#[derive(Debug, Clone)]
pub struct Overlap {
    pub request: GpuRequest,
    pub holder: HolderView,
    /// `(server, index)` of the GPUs both have.
    pub gpus: Vec<(String, u32)>,
    /// How many people the holder stands for.
    pub people: usize,
}

/// A plan, or a change of one, with what a page needs to show it: the parts the viewer sees.
#[derive(Debug, Clone)]
pub struct RequestView {
    pub request: GpuRequest,
    /// `(id, hostname)` of its servers.
    pub servers: Vec<(NodeId, String)>,
    /// `(id, server, index)` of its GPUs.
    pub gpus: Vec<(GpuId, NodeId, u32)>,
    pub holder: HolderView,
    pub requested_by: Option<String>,
    /// A plan's change that waits for a decision.
    pub change: Option<Box<RequestView>>,
    /// A change's plan, as it is now.
    pub plan: Option<Box<RequestView>>,
    /// Other holders on the same GPUs at the same time, while it is pending or live.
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

/// The users a holder stands for: a user's own group is that user, any other group its members,
/// those of its subgroups included (DESIGN §2.12).
pub fn holder_users(store: &dyn Store, group: GroupId) -> Result<Vec<UserId>> {
    match store.group_get(group)?.kind {
        GroupKind::User { user_id } => Ok(vec![user_id]),
        GroupKind::Everyone | GroupKind::Normal { .. } => store.group_members_all(group),
    }
}

/// Who may log in to the node at `now` by the plans that have it (§11.1). Identities are checked
/// on top, by the caller.
pub fn logins(store: &dyn Store, node: &Node, now: i64) -> Result<BTreeSet<UserId>> {
    let mut out = BTreeSet::new();
    for r in store.gpu_requests_of_node(node.id, now)? {
        if r.change_of.is_some() || !r.active(now) {
            continue;
        }
        out.extend(holder_users(store, r.group)?);
    }
    Ok(out)
}

impl GpuService {
    // ---- what a node reports, what it gets --------------------------------------------------

    /// The node behind the token says what it is and has. The first report makes the node,
    /// and the team's team-everyone holds it and its GPUs; a team without one allocates it
    /// (§11.1).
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
        let everyone = cx.store.team_get(machine.team_id)?.everyone_group;
        if let (true, Some(group)) = (new, everyone) {
            let gpus = cx.store.gpus_of_node(node)?.into_iter().map(|g| g.id).collect();
            cx.store.gpu_request_insert(&GpuRequest {
                id: GpuRequestId(0),
                team_id: machine.team_id,
                group,
                nodes: vec![node],
                gpus,
                start_at: cx.now,
                end_at: GpuRequest::FOREVER,
                purpose: String::new(),
                status: GpuRequestStatus::Approved,
                change_of: None,
                requested_by: None,
                decided_by: None,
                reason: String::new(),
                created_at: cx.now,
                decided_at: Some(cx.now),
                released_at: None,
                told: 0,
                tags: Tags::default(),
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
                .filter(|u| !u.locked_out())
                .map(|u| u.username.as_str().to_string())
                .collect(),
            locked: users
                .iter()
                .filter(|u| u.locked_out())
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
            // A plan's GPUs on this node; those on its other servers are theirs.
            for r in cx.store.gpu_requests_of_node(node.id, cx.now)? {
                if r.status != GpuRequestStatus::Approved || r.change_of.is_some() {
                    continue;
                }
                let on: Vec<String> = r.gpus.iter().filter_map(|g| uuid.get(g).cloned()).collect();
                if on.is_empty() {
                    continue;
                }
                let holders = holder_users(&*cx.store, r.group)?;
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

    /// The identity of one GPU (`Some(None)`: follow the node) and its tags (DESIGN §11.2): the
    /// org admin, or a team admin whose identities fit the GPU.
    pub fn set_gpu(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: GpuId,
        identity: Option<Option<IdentityId>>,
        tags: Option<Vec<String>>,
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
        let mut detail = json!({ "uuid": gpu.uuid });
        if let Some(identity) = identity {
            Self::check_target(cx, actor, scope, identity)?;
            cx.store.gpu_set_identity(id, identity)?;
            detail["identity"] = json!(identity.map(|i| i.0));
        }
        if let Some(tags) = tags {
            let tags = Tags::new(TagOn::Gpu, &tags)?;
            cx.store.gpu_set_tags(id, &tags)?;
            detail["tags"] = json!(tags.names().collect::<Vec<_>>());
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.update",
            format!("node:{}/gpu:{}", view.node.hostname, gpu.index),
            detail,
        )
    }

    // ---- plans ------------------------------------------------------------------------------

    fn group(cx: &Cx<'_>, actor: &Actor, id: GroupId) -> Result<(Group, TeamScope)> {
        let g = cx.store.group_get(id)?;
        let scope = cx.scope(g.team_id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        GroupService::check_visible(actor, scope, &g)?;
        Ok((g, scope))
    }

    /// The project's owner and admins (and team admins), and members given the entitlement
    /// `plans`, ask, change, withdraw and end; a user so for their own group.
    fn manage(actor: &Actor, scope: TeamScope, group: GroupId) -> Result<()> {
        authorize(actor, Action::ManagePlans { scope, group })
    }

    fn approver(actor: &Actor, scope: TeamScope) -> bool {
        authorize(actor, Action::ApproveGpus(scope)).is_ok()
    }

    /// Who may change, withdraw or end a plan: the holder's managers, and whoever approves.
    fn manage_claim(cx: &Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<TeamScope> {
        let (g, scope) = Self::group(cx, actor, r.group)?;
        if Self::manage(actor, scope, g.id).is_err() {
            authorize(actor, Action::ApproveGpus(scope))?;
        }
        Ok(scope)
    }

    /// What the audit log calls the holder.
    fn target(cx: &Cx<'_>, group: GroupId) -> Result<String> {
        Ok(format!("group:{}", cx.store.group_get(group)?.name.as_str()))
    }

    fn claims_of(cx: &Cx<'_>, r: &GpuRequest) -> Result<Vec<GpuRequest>> {
        cx.store.gpu_requests_of_group(r.group)
    }

    /// Other holders' pending or approved plans on any of the GPUs of `r` at a time that
    /// overlaps it. Logging in never overlaps: anybody may share a node (§11.2).
    fn overlapping(cx: &Cx<'_>, r: &GpuRequest) -> Result<Vec<GpuRequest>> {
        let mut out: Vec<GpuRequest> = Vec::new();
        if r.gpus.is_empty() {
            return Ok(out);
        }
        for n in &r.nodes {
            for x in cx.store.gpu_requests_of_node(*n, r.start_at)? {
                let hit = x.id != r.id
                    && x.change_of.is_none()
                    && x.group != r.group
                    && matches!(x.status, GpuRequestStatus::Pending | GpuRequestStatus::Approved)
                    && x.start_at < r.end_at
                    && r.start_at < x.end_at
                    && x.gpus.iter().any(|g| r.gpus.contains(g));
                if hit && !out.iter().any(|o| o.id == x.id) {
                    out.push(x);
                }
            }
        }
        Ok(out)
    }

    /// The servers and GPUs as the actor may give them: of the team, GPUs they see and that are
    /// there, each GPU's server among the servers. A server none of whose GPUs are in it is for
    /// logging in, and its own identity has to fit (§2.11). Sorted, no repeats.
    fn resolve(
        cx: &Cx<'_>,
        actor: &Actor,
        scope: TeamScope,
        nodes: &[NodeId],
        gpus: &[GpuId],
    ) -> Result<(Vec<NodeId>, Vec<GpuId>)> {
        let mut ns: BTreeSet<NodeId> = nodes.iter().copied().collect();
        let mut gs: BTreeMap<GpuId, Gpu> = BTreeMap::new();
        for id in gpus {
            let gpu = cx
                .store
                .gpu_get(*id)
                .map_err(|_| DomainError::NotFound(format!("GPU {}", id.0)))?;
            ns.insert(gpu.node);
            gs.insert(*id, gpu);
        }
        if ns.is_empty() {
            return invalid("pick at least one server");
        }
        for n in &ns {
            let view = Self::node(cx, actor, *n)?;
            if view.node.team_id != scope.team {
                return Err(DomainError::NotFound(format!("node {}", n.0)));
            }
            let mine: Vec<&Gpu> = gs.values().filter(|g| g.node == *n).collect();
            for g in &mine {
                let Some(v) = view.gpus.iter().find(|v| v.gpu.id == g.id) else {
                    return Err(DomainError::NotFound(format!(
                        "GPU {} on {}",
                        g.id.0, view.node.hostname
                    )));
                };
                if !v.gpu.present {
                    return conflict(format!("GPU {} is not on {} any more", v.gpu.index, view.node.hostname));
                }
            }
            if mine.is_empty() && !actor.fits(scope.org, view.node.identity, cx.now) {
                return Err(DomainError::NotFound(format!("node {}", n.0)));
            }
        }
        Ok((ns.into_iter().collect(), gs.into_keys().collect()))
    }

    /// What the request rules count (DESIGN §11.2): how long, counted from now for one that has
    /// started (none for no end); its GPUs, and those that require review; the GPUs its requester
    /// has at that time with it (a plan stays its requester's whoever changes it); the approved
    /// plans of other holders in its way, and those that do not share; whether it is personal.
    fn facts(cx: &Cx<'_>, r: &GpuRequest) -> Result<Facts> {
        let g = cx.store.group_get(r.group)?;
        let mut review_gpus = 0;
        for id in &r.gpus {
            if cx.store.gpu_get(*id)?.tags.has(tag::REQUIRE_REVIEW) {
                review_gpus += 1;
            }
        }
        let conflicts: Vec<GpuRequest> = Self::overlapping(cx, r)?
            .into_iter()
            .filter(|x| x.status == GpuRequestStatus::Approved)
            .collect();
        let mut mine: BTreeSet<GpuId> = r.gpus.iter().copied().collect();
        if let Some(a) = r.requested_by {
            for x in cx.store.gpu_requests_of_requester(a, r.start_at.max(cx.now))? {
                if x.id != r.id && x.start_at < r.end_at && r.start_at < x.end_at {
                    mine.extend(x.gpus);
                }
            }
        }
        Ok(Facts {
            days: (!r.forever()).then(|| (r.end_at - r.start_at.max(cx.now)) as f64 / DAY as f64),
            gpus: r.gpus.len(),
            requester_gpus: mine.len(),
            conflicts: conflicts.len(),
            unshared: conflicts.iter().filter(|x| !x.tags.has(tag::SHAREABLE)).count(),
            review_gpus,
            personal: matches!(g.kind, GroupKind::User { .. }),
        })
    }

    /// What the team's rules make of something asked for (a new plan, a plan that waits, more
    /// than a plan has).
    fn outcome(cx: &Cx<'_>, team: &Team, r: &GpuRequest) -> Result<Outcome> {
        Ok(match team.gpu_rules.screen(&Self::facts(cx, r)?) {
            Screen::Reject(hits) => Outcome::Reject(hits),
            Screen::Accept => Outcome::Accept,
            Screen::Review(unmet) => Outcome::Review(unmet),
        })
    }

    /// Sent anyway, what the rules turn down is refused with the items it is over, and nothing
    /// is kept; else whether it goes through on its own.
    fn screened(cx: &Cx<'_>, team: &Team, r: &GpuRequest) -> Result<bool> {
        match Self::outcome(cx, team, r)? {
            Outcome::Reject(hits) => conflict(format!(
                "turned down by the team's rules: {}",
                hits.iter()
                    .map(|h| format!("{} > {}", h.measure.as_str(), h.limit))
                    .collect::<Vec<_>>()
                    .join("; ")
            )),
            Outcome::Accept => Ok(true),
            _ => Ok(false),
        }
    }

    /// Approved on the spot, by nobody in particular, when the rules let it through.
    fn auto(cx: &mut Cx<'_>, accept: bool, r: GpuRequest) -> Result<GpuRequest> {
        if !accept {
            return Ok(r);
        }
        let system = Actor {
            is_system_admin: true,
            ..Default::default()
        };
        Self::approve(cx, &system, r.id)
    }

    /// The tags a plan is to have: each one there for plans, and one that only those who
    /// approve put on or take off left as it was by anybody else.
    fn plan_tags(approver: bool, was: &Tags, want: &[String]) -> Result<Tags> {
        let tags = Tags::new(TagOn::Plan, want)?;
        for name in tags.changed(was) {
            let admin = tag::def(TagOn::Plan, name).is_none_or(|d| d.set_by == SetBy::Admin);
            if admin && !approver {
                return Err(DomainError::Forbidden);
            }
        }
        Ok(tags)
    }

    /// A start in the future, or now.
    fn start(cx: &Cx<'_>, at: i64) -> Result<i64> {
        if at < cx.now - SKEW {
            return invalid("the start is in the past");
        }
        Ok(at.max(cx.now))
    }

    fn end(at: Option<i64>) -> Result<i64> {
        match at {
            Some(e) if e >= GpuRequest::FOREVER => invalid("the end is too far away; leave it out for no end"),
            Some(e) => Ok(e),
            None => Ok(GpuRequest::FOREVER),
        }
    }

    /// A new plan as asked for, checked, not kept yet.
    fn ask(cx: &Cx<'_>, actor: &Actor, group: GroupId, new: PlanSpec) -> Result<Asked> {
        let (g, scope) = Self::group(cx, actor, group)?;
        let approver = Self::approver(actor, scope);
        if !approver {
            Self::manage(actor, scope, g.id)?;
        }
        let ready = match g.kind {
            GroupKind::User { .. } => true,
            GroupKind::Everyone | GroupKind::Normal { .. } => g.status == GroupStatus::Active,
        };
        if !ready {
            return invalid("a project group that is not approved holds nothing");
        }
        let (nodes, gpus) = Self::resolve(cx, actor, scope, &new.nodes, &new.gpus)?;
        check_text("purpose", &new.purpose, 1000)?;
        let team = cx.store.team_get(g.team_id)?;
        let start = Self::start(cx, new.start_at)?;
        let end = Self::end(new.end_at)?;
        if end <= start {
            return invalid("the end has to be after the start");
        }
        let tags = Self::plan_tags(approver, &Tags::default(), &new.tags)?;
        let r = GpuRequest {
            id: GpuRequestId(0),
            team_id: g.team_id,
            group,
            nodes,
            gpus,
            start_at: start,
            end_at: end,
            purpose: new.purpose.trim().to_string(),
            status: if approver {
                GpuRequestStatus::Approved
            } else {
                GpuRequestStatus::Pending
            },
            change_of: None,
            requested_by: actor.account_id,
            decided_by: if approver { actor.account_id } else { None },
            reason: String::new(),
            created_at: cx.now,
            decided_at: approver.then_some(cx.now),
            released_at: None,
            told: 0,
            tags,
        };
        Ok(Asked {
            scope,
            team,
            approver,
            r,
        })
    }

    /// What sending this new plan would do, without sending it (the plan dialog, as it is
    /// filled in).
    pub fn check_request(cx: &Cx<'_>, actor: &Actor, group: GroupId, new: PlanSpec) -> Result<Outcome> {
        let a = Self::ask(cx, actor, group, new)?;
        if a.approver {
            return Ok(Outcome::InForce);
        }
        Self::outcome(cx, &a.team, &a.r)
    }

    /// A new plan of a group. Those who look after its plans ask: the team's rules turn it
    /// down, let it through, or leave it for whoever approves; whoever approves gives it at
    /// once (§11.2).
    pub fn request(cx: &mut Cx<'_>, actor: &Actor, group: GroupId, new: PlanSpec) -> Result<GpuRequest> {
        let Asked {
            scope,
            team,
            approver,
            mut r,
        } = Self::ask(cx, actor, group, new)?;
        let accept = !approver && Self::screened(cx, &team, &r)?;
        r.id = cx.store.gpu_request_insert(&r)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            if approver { "gpu.allocate" } else { "gpu.request" },
            Self::target(cx, group)?,
            Self::audit_detail(&r),
        )?;
        if approver {
            let by = Self::login(cx, actor)?;
            Self::tell(cx, Some(actor), &r, "gpu.allocated", json!({ "by": by }))?;
            return Ok(r);
        }
        let r = Self::auto(cx, accept, r)?;
        Self::tell_deciders(cx, actor, &r)?;
        Ok(r)
    }

    fn audit_detail(r: &GpuRequest) -> serde_json::Value {
        json!({ "plan": r.change_of.unwrap_or(r.id).0, "change": r.change_of.map(|_| r.id.0),
                "nodes": r.nodes.iter().map(|n| n.0).collect::<Vec<_>>(),
                "gpus": r.gpus.iter().map(|g| g.0).collect::<Vec<_>>(),
                "start_at": r.start_at, "end_at": (!r.forever()).then_some(r.end_at),
                "tags": r.tags.names().collect::<Vec<_>>() })
    }

    fn login(cx: &Cx<'_>, actor: &Actor) -> Result<Option<String>> {
        actor
            .account_id
            .map(|a| cx.store.account_get(a).map(|a| a.login))
            .transpose()
    }

    /// An edit as asked for, checked, not kept yet: the plan as it is and as it would be, and
    /// which way it goes.
    fn prepare_edit(cx: &Cx<'_>, actor: &Actor, id: GpuRequestId, patch: PlanPatch) -> Result<Editing> {
        let r = cx.store.gpu_request_get(id)?;
        if r.change_of.is_some() {
            return conflict("that is a change asked for: change the plan itself");
        }
        let scope = Self::manage_claim(cx, actor, &r)?;
        let approver = Self::approver(actor, scope);
        let (seen_nodes, seen_gpus) = Self::seen(cx, actor, &r)?;
        let pending = r.status == GpuRequestStatus::Pending;
        if !pending && !r.live(cx.now) {
            return conflict("only a plan that waits for approval or has not ended can be changed");
        }
        let want_nodes = patch.nodes.clone().unwrap_or_else(|| seen_nodes.clone());
        let want_gpus = patch.gpus.clone().unwrap_or_else(|| seen_gpus.clone());
        let (mut nodes, mut gpus) = Self::resolve(cx, actor, scope, &want_nodes, &want_gpus)?;
        nodes.extend(r.nodes.iter().filter(|n| !seen_nodes.contains(n)));
        gpus.extend(r.gpus.iter().filter(|g| !seen_gpus.contains(g)));
        nodes.sort();
        nodes.dedup();
        gpus.sort();
        gpus.dedup();
        let started = !pending && r.start_at <= cx.now;
        let start = match patch.start_at {
            Some(s) if started && s != r.start_at => return invalid("it has started: its start stays"),
            Some(s) if !started => Self::start(cx, s)?,
            _ => r.start_at,
        };
        let end = match patch.end_at {
            None => r.end_at,
            Some(e) => Self::end(e)?,
        };
        if end <= start || end <= cx.now {
            return invalid("the end has to be after the start and after now; to stop it now, end it");
        }
        let purpose = match &patch.purpose {
            Some(p) => {
                check_text("purpose", p, 1000)?;
                p.trim().to_string()
            }
            None => r.purpose.clone(),
        };
        let tags = match &patch.tags {
            Some(t) => Self::plan_tags(approver, &r.tags, t)?,
            None => r.tags.clone(),
        };
        let new = GpuRequest {
            nodes,
            gpus,
            start_at: start,
            end_at: end,
            purpose,
            tags,
            ..r.clone()
        };
        let same = new.nodes == r.nodes
            && new.gpus == r.gpus
            && new.start_at == r.start_at
            && new.end_at == r.end_at
            && new.purpose == r.purpose
            && new.tags == r.tags;
        let way = if same {
            Way::Same
        } else if pending {
            Way::Pending
        } else if approver || new.within(&r) {
            Way::Within
        } else {
            Way::Grow
        };
        Ok(Editing {
            team: cx.store.team_get(r.team_id)?,
            r,
            new,
            scope,
            approver,
            way,
        })
    }

    /// What saving this edit would do, without saving it.
    pub fn check_edit(cx: &Cx<'_>, actor: &Actor, id: GpuRequestId, patch: PlanPatch) -> Result<Outcome> {
        let e = Self::prepare_edit(cx, actor, id, patch)?;
        Ok(match e.way {
            Way::Same => Outcome::Unchanged,
            Way::Within => Outcome::InForce,
            Way::Pending if e.approver => Outcome::InForce,
            Way::Pending | Way::Grow => Self::outcome(cx, &e.team, &e.new)?,
        })
    }

    /// Changes a plan. One that waits for approval just changes, and is held against the rules
    /// again. Of one that is approved, taking away (fewer servers or GPUs, a shorter time) and
    /// anything whoever approves does are in force at once; more than it has is a change held
    /// against the rules, which waits for approval unless they let it through, while the plan
    /// goes on as it is (§11.2). What the actor does not see of it stays.
    pub fn edit(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId, patch: PlanPatch) -> Result<Edited> {
        let Editing {
            r,
            new,
            scope,
            approver,
            team,
            way,
        } = Self::prepare_edit(cx, actor, id, patch)?;
        if way == Way::Same {
            return Ok(Edited::Applied(r));
        }
        let accept = match way {
            Way::Pending if !approver => Self::screened(cx, &team, &new)?,
            Way::Grow => Self::screened(cx, &team, &new)?,
            _ => false,
        };
        // This edit takes the place of a change asked for before.
        Self::drop_changes(cx, &r)?;
        if way == Way::Pending {
            let mut x = new;
            if approver {
                x.status = GpuRequestStatus::Approved;
                x.decided_by = actor.account_id;
                x.decided_at = Some(cx.now);
            }
            cx.store.gpu_request_update(&x)?;
            cx.audit(
                actor,
                AuditScope::Team(scope),
                "gpu.edit",
                Self::target(cx, x.group)?,
                Self::audit_detail(&x),
            )?;
            if approver {
                let by = Self::login(cx, actor)?;
                Self::tell(cx, Some(actor), &x, "gpu.allocated", json!({ "by": by }))?;
                return Ok(Edited::Applied(x));
            }
            let x = Self::auto(cx, accept, x)?;
            Self::tell_deciders(cx, actor, &x)?;
            return Ok(Edited::Applied(x));
        }
        if way == Way::Within {
            let mut x = new;
            if x.end_at != r.end_at {
                x.told = 0;
            }
            cx.store.gpu_request_update(&x)?;
            cx.audit(
                actor,
                AuditScope::Team(scope),
                "gpu.edit",
                Self::target(cx, x.group)?,
                Self::audit_detail(&x),
            )?;
            let by = Self::login(cx, actor)?;
            Self::tell(cx, Some(actor), &x, "gpu.changed", json!({ "by": by }))?;
            return Ok(Edited::Applied(x));
        }
        let mut c = GpuRequest {
            id: GpuRequestId(0),
            status: GpuRequestStatus::Pending,
            change_of: Some(r.id),
            requested_by: actor.account_id,
            decided_by: None,
            reason: String::new(),
            created_at: cx.now,
            decided_at: None,
            released_at: None,
            told: 0,
            ..new
        };
        c.id = cx.store.gpu_request_insert(&c)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.change",
            Self::target(cx, c.group)?,
            Self::audit_detail(&c),
        )?;
        let c = Self::auto(cx, accept, c)?;
        Self::tell_deciders(cx, actor, &c)?;
        Ok(Edited::Asked(c))
    }

    /// `(servers, GPUs)` of the plan the viewer may see; NotFound when that is nothing. A server
    /// counts when they see one of its GPUs in the plan, or, for logging in, its identity fits.
    /// A plan of team-everyone has every GPU of a node, some of them maybe of an identity: the
    /// others see the rest of it.
    fn seen(cx: &Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<(Vec<NodeId>, Vec<GpuId>)> {
        let (mut nodes, mut gpus) = (Vec::new(), Vec::new());
        let org = cx.scope(r.team_id)?.org;
        for n in &r.nodes {
            let Ok(view) = Self::node(cx, actor, *n) else {
                continue;
            };
            let on: Vec<GpuId> = r
                .gpus
                .iter()
                .copied()
                .filter(|g| view.gpus.iter().any(|v| v.gpu.id == *g))
                .collect();
            if !on.is_empty() || actor.fits(org, view.node.identity, cx.now) {
                nodes.push(*n);
                gpus.extend(on);
            }
        }
        if nodes.is_empty() {
            return Err(DomainError::NotFound(format!("plan {}", r.id.0)));
        }
        Ok((nodes, gpus))
    }

    /// Deciding takes seeing all of it.
    fn visible_request(cx: &Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<()> {
        let (nodes, gpus) = Self::seen(cx, actor, r)?;
        if nodes.len() == r.nodes.len() && gpus.len() == r.gpus.len() {
            Ok(())
        } else {
            Err(DomainError::NotFound(format!("plan {}", r.id.0)))
        }
    }

    fn decide_scope(cx: &Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<TeamScope> {
        let scope = cx.scope(r.team_id)?;
        Self::visible_request(cx, actor, r)?;
        authorize(actor, Action::ApproveGpus(scope))?;
        if r.status != GpuRequestStatus::Pending {
            return conflict(format!("plan {} was decided already", r.id.0));
        }
        Ok(scope)
    }

    /// Whoever approves has seen the overlaps (the to-do list shows them) and lets it share. A
    /// change takes its plan's place; the plan is what this answers.
    pub fn approve(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId) -> Result<GpuRequest> {
        let mut r = cx.store.gpu_request_get(id)?;
        let scope = Self::decide_scope(cx, actor, &r)?;
        for g in &r.gpus {
            let gpu = cx.store.gpu_get(*g)?;
            if !gpu.present || !r.on(gpu.node) {
                return conflict(format!("GPU {} is not on its server any more", gpu.index));
            }
        }
        if r.end_at <= cx.now {
            return conflict("the time asked for is over");
        }
        let kept = match r.change_of {
            Some(plan) => {
                let mut o = cx.store.gpu_request_get(plan)?;
                if !o.live(cx.now) {
                    return conflict("the plan has ended or was ended");
                }
                if o.end_at != r.end_at {
                    o.told = 0;
                }
                o.nodes = r.nodes.clone();
                o.gpus = r.gpus.clone();
                if o.start_at > cx.now {
                    o.start_at = r.start_at;
                }
                o.end_at = r.end_at;
                o.purpose = r.purpose.clone();
                o.tags = r.tags.clone();
                cx.store.gpu_request_update(&o)?;
                cx.store.gpu_request_delete(r.id)?;
                o
            }
            None => {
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
            json!({ "plan": kept.id.0, "change": r.change_of.map(|_| r.id.0) }),
        )?;
        Self::tell(
            cx,
            Some(actor),
            &kept,
            "gpu.approved",
            json!({ "change": r.change_of.is_some() }),
        )?;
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
            json!({ "plan": r.change_of.unwrap_or(r.id).0, "change": r.change_of.map(|_| r.id.0), "reason": r.reason }),
        )?;
        Self::tell(
            cx,
            Some(actor),
            &r,
            "gpu.rejected",
            json!({ "reason": r.reason, "change": r.change_of.is_some() }),
        )
    }

    /// A plan or a change that waits, taken back by whoever asked or the holder's managers.
    pub fn withdraw(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId) -> Result<()> {
        let mut r = cx.store.gpu_request_get(id)?;
        let scope = if actor.account_id.is_some() && actor.account_id == r.requested_by {
            cx.scope(r.team_id)?
        } else {
            Self::manage_claim(cx, actor, &r)?
        };
        if r.status != GpuRequestStatus::Pending {
            return conflict(format!("plan {} was decided already", id.0));
        }
        if r.change_of.is_some() {
            cx.store.gpu_request_delete(r.id)?;
        } else {
            r.status = GpuRequestStatus::Withdrawn;
            r.decided_at = Some(cx.now);
            cx.store.gpu_request_update(&r)?;
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.withdraw",
            Self::target(cx, r.group)?,
            json!({ "plan": r.change_of.unwrap_or(r.id).0, "change": r.change_of.map(|_| r.id.0) }),
        )
    }

    /// Drops the change of `r` that waits: what it would change went, or changed again.
    fn drop_changes(cx: &mut Cx<'_>, r: &GpuRequest) -> Result<()> {
        for x in Self::claims_of(cx, r)? {
            if x.change_of == Some(r.id) && x.status == GpuRequestStatus::Pending {
                cx.store.gpu_request_delete(x.id)?;
            }
        }
        Ok(())
    }

    /// Ends an approved plan now, or calls off one that has not started.
    pub fn release(cx: &mut Cx<'_>, actor: &Actor, id: GpuRequestId) -> Result<()> {
        let mut r = cx.store.gpu_request_get(id)?;
        let scope = Self::manage_claim(cx, actor, &r)?;
        Self::seen(cx, actor, &r)?;
        if r.change_of.is_some() || !r.live(cx.now) {
            return conflict("only an approved plan that has not ended can be ended");
        }
        if r.start_at < cx.now {
            r.end_at = cx.now;
        }
        r.status = GpuRequestStatus::Released;
        r.released_at = Some(cx.now);
        r.told = 3;
        cx.store.gpu_request_update(&r)?;
        Self::drop_changes(cx, &r)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "gpu.release",
            Self::target(cx, r.group)?,
            json!({ "plan": id.0 }),
        )?;
        Self::tell(cx, Some(actor), &r, "gpu.released", json!({}))
    }

    fn holder_view(cx: &Cx<'_>, actor: &Actor, id: GroupId) -> Result<HolderView> {
        let g = cx.store.group_get(id)?;
        let scope = cx.scope(g.team_id)?;
        Ok(if GroupService::check_visible(actor, scope, &g).is_ok() {
            HolderView::Group {
                id,
                label: label(&g),
                personal: matches!(g.kind, GroupKind::User { .. }),
                everyone: g.kind == GroupKind::Everyone,
            }
        } else {
            HolderView::Hidden
        })
    }

    /// A plan or change as the viewer sees it; `all`: its group's rows, where its change is.
    /// NotFound when they see none of it.
    fn view_request(
        cx: &Cx<'_>,
        actor: &Actor,
        r: GpuRequest,
        all: &[GpuRequest],
        with_overlaps: bool,
    ) -> Result<RequestView> {
        let (nodes, shown) = Self::seen(cx, actor, &r)?;
        let mut servers = Vec::new();
        for n in &nodes {
            servers.push((*n, cx.store.node_get(*n)?.hostname));
        }
        let host = |n: NodeId| {
            servers
                .iter()
                .find(|(id, _)| *id == n)
                .map(|(_, h)| h.clone())
                .unwrap_or_default()
        };
        let mut gpus = Vec::new();
        for g in &shown {
            let gpu = cx.store.gpu_get(*g)?;
            gpus.push((*g, gpu.node, gpu.index));
        }
        let mut overlaps = Vec::new();
        if with_overlaps && (r.status == GpuRequestStatus::Pending || r.live(cx.now)) {
            for x in Self::overlapping(cx, &r)? {
                let both: Vec<(String, u32)> = gpus
                    .iter()
                    .filter(|(g, _, _)| x.gpus.contains(g))
                    .map(|(_, n, i)| (host(*n), *i))
                    .collect();
                if both.is_empty() {
                    continue;
                }
                overlaps.push(Overlap {
                    holder: Self::holder_view(cx, actor, x.group)?,
                    people: holder_users(&*cx.store, x.group)?.len(),
                    gpus: both,
                    request: x,
                });
            }
        }
        let change = match r.change_of {
            Some(_) => None,
            None => match all
                .iter()
                .find(|x| x.change_of == Some(r.id) && x.status == GpuRequestStatus::Pending)
            {
                Some(x) => Self::view_request(cx, actor, x.clone(), &[], with_overlaps)
                    .ok()
                    .map(Box::new),
                None => None,
            },
        };
        Ok(RequestView {
            servers,
            gpus,
            holder: Self::holder_view(cx, actor, r.group)?,
            requested_by: r
                .requested_by
                .map(|a| cx.store.account_get(a).map(|a| a.login))
                .transpose()?,
            change,
            plan: None,
            overlaps,
            request: r,
        })
    }

    fn views(cx: &Cx<'_>, actor: &Actor, all: Vec<GpuRequest>) -> Result<Vec<RequestView>> {
        let mut out = Vec::new();
        for r in all.iter().filter(|r| r.change_of.is_none()) {
            if let Ok(v) = Self::view_request(cx, actor, r.clone(), &all, true) {
                out.push(v);
            }
        }
        Ok(out)
    }

    /// A group's plans on what the viewer may see, each with its change that waits.
    pub fn of_group(cx: &Cx<'_>, actor: &Actor, group: GroupId) -> Result<Vec<RequestView>> {
        Self::group(cx, actor, group)?;
        Self::views(cx, actor, cx.store.gpu_requests_of_group(group)?)
    }

    /// Pending and approved plans with the node among their servers that end after `from` and
    /// start before `to`.
    pub fn schedule(cx: &Cx<'_>, actor: &Actor, node: NodeId, from: i64, to: i64) -> Result<Vec<RequestView>> {
        Self::node(cx, actor, node)?;
        let all = cx.store.gpu_requests_of_node(node, from)?;
        let mut out = Vec::new();
        for r in all.iter() {
            let shown = matches!(r.status, GpuRequestStatus::Pending | GpuRequestStatus::Approved)
                && r.change_of.is_none()
                && r.start_at < to;
            if !shown {
                continue;
            }
            let group = Self::claims_of(cx, r)?;
            if let Ok(v) = Self::view_request(cx, actor, r.clone(), &group, false) {
                out.push(v);
            }
        }
        Ok(out)
    }

    /// Plans and changes waiting for the actor's decision (the to-do list), with whatever they
    /// would share; a change with its plan as it is now.
    pub fn pending(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<RequestView>> {
        let mut out = Vec::new();
        for team in cx.store.team_list(None)? {
            let scope = cx.scope(team.id)?;
            if authorize(actor, Action::ApproveGpus(scope)).is_err() {
                continue;
            }
            for r in cx.store.gpu_requests_pending(team.id)? {
                if Self::visible_request(cx, actor, &r).is_err() {
                    continue;
                }
                let plan = match r.change_of {
                    Some(p) => {
                        let o = cx.store.gpu_request_get(p)?;
                        Self::view_request(cx, actor, o, &[], false).ok().map(Box::new)
                    }
                    None => None,
                };
                let mut v = Self::view_request(cx, actor, r, &[], true)?;
                v.plan = plan;
                out.push(v);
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
        let claimed = logins(cx.store, &view.node, cx.now)?.contains(&id);
        Ok(Some((
            user.username.as_str().to_string(),
            fits && claimed && !user.locked_out(),
        )))
    }

    /// The request rules (DESIGN §11.2): team admins tick the items and give their limits.
    pub fn set_rules(
        cx: &mut Cx<'_>,
        actor: &Actor,
        team: TeamId,
        reject: BTreeMap<Measure, u32>,
        accept: BTreeMap<Measure, u32>,
    ) -> Result<Team> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::ManageNodes(scope))?;
        let mut t = cx.store.team_get(team)?;
        t.gpu_rules = GpuRules::new(reject, accept)?;
        cx.store.team_update(&t)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "team.gpu_rules",
            format!("team:{}", t.name),
            t.gpu_rules.to_json(),
        )?;
        Ok(t)
    }

    /// Whether the group has approved plans that have not ended (they keep it, §2.5).
    pub fn holds_group(cx: &Cx<'_>, group: GroupId) -> Result<bool> {
        Ok(cx
            .store
            .gpu_requests_of_group(group)?
            .iter()
            .any(|r| r.change_of.is_none() && r.live(cx.now)))
    }

    /// Tells whoever asked and the holder's owner (once each): a project's owner, or the user
    /// of their own group.
    /// What a notice about `r` says: the group, each server with its GPUs (`host` and `gpus`
    /// flat for notices from before plans), the time and what for, and `extra`.
    fn notice_data(cx: &Cx<'_>, r: &GpuRequest, extra: serde_json::Value) -> Result<serde_json::Value> {
        let (mut hosts, mut parts, mut idx) = (Vec::new(), Vec::new(), Vec::new());
        for n in &r.nodes {
            let host = cx.store.node_get(*n)?.hostname;
            let mut on = Vec::new();
            for g in &r.gpus {
                let gpu = cx.store.gpu_get(*g)?;
                if gpu.node == *n {
                    on.push(gpu.index);
                }
            }
            idx.extend(on.iter().copied());
            parts.push(json!({ "host": host, "gpus": on }));
            hosts.push(host);
        }
        let group = cx.store.group_get(r.group)?;
        let mut data = json!({ "group": label(&group), "host": hosts.join(", "), "parts": parts, "gpus": idx,
                               "purpose": r.purpose, "start_at": r.start_at, "end_at": (!r.forever()).then_some(r.end_at) });
        if let (Some(d), Some(e)) = (data.as_object_mut(), extra.as_object()) {
            d.extend(e.clone());
        }
        Ok(data)
    }

    /// A plan or a change that waits for approval (it did not go through on its own): whoever
    /// may approve it, and sees all of it, is told (§2.10).
    fn tell_deciders(cx: &mut Cx<'_>, actor: &Actor, r: &GpuRequest) -> Result<()> {
        if r.status != GpuRequestStatus::Pending {
            return Ok(());
        }
        let scope = cx.scope(r.team_id)?;
        let by = Self::login(cx, actor)?;
        let data = Self::notice_data(cx, r, json!({ "by": by, "change": r.change_of.is_some() }))?;
        NoticeService::tell_deciders(
            cx,
            actor.account_id,
            &|cx, a| authorize(a, Action::ApproveGpus(scope)).is_ok() && Self::visible_request(cx, a, r).is_ok(),
            Notice {
                kind: "gpu.asked",
                team: Some(r.team_id),
                data,
                link: "/todo".into(),
            },
        )
    }

    fn tell(
        cx: &mut Cx<'_>,
        actor: Option<&Actor>,
        r: &GpuRequest,
        kind: &'static str,
        extra: serde_json::Value,
    ) -> Result<()> {
        let data = Self::notice_data(cx, r, extra)?;
        let mut to: Vec<AccountId> = r.requested_by.into_iter().collect();
        let group = cx.store.group_get(r.group)?;
        let owner = match group.kind {
            GroupKind::Normal { owner } => owner,
            GroupKind::Everyone => None,
            GroupKind::User { user_id } => Some(user_id),
        };
        if let Some(o) = owner {
            if let Some(a) = NoticeService::account_of(cx, o)? {
                if !to.contains(&a) {
                    to.push(a);
                }
            }
        }
        let link = format!("/groups/{}", r.group.0);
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

    /// Once a minute: plans that started or ended move the team's serial, since who may log in
    /// is in the account snapshot; reminders a day and an hour before an approved plan ends,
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
