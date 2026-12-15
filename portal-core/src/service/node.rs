//! The machines of a team as a resource (DESIGN §2.8, §11.1): docker / sudo per machine.
//!
//! Every user has docker / sudo attributes: the default machine, which is every machine that
//! has no list of its own, a machine that never reported to the portal included. A node can be
//! switched to a list of its own; it starts as a copy of the default, so the switch itself
//! changes nothing on the machine. Switching back drops its list.

use serde_json::json;

use portal_types::HostGroup;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, DomainError, Result};

use super::{AuditScope, Cx};

/// One machine with its docker / sudo.
#[derive(Debug, Clone)]
pub struct ServerView {
    pub node: Node,
    pub identity: Option<Identity>,
    /// GPUs it has now.
    pub gpus: usize,
    /// Usernames; the default's when the node has no list of its own.
    pub docker: Vec<String>,
    pub sudo: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Servers {
    /// The default machine: every machine without a list of its own.
    pub docker: Vec<String>,
    pub sudo: Vec<String>,
    pub servers: Vec<ServerView>,
}

pub struct NodeService;

impl NodeService {
    /// The node, for someone who sets docker / sudo in its team and whose identities fit it
    /// (a node of an identity is a resource of that identity, §2.11).
    fn load(cx: &Cx<'_>, actor: &Actor, id: NodeId) -> Result<(Node, Team, TeamScope)> {
        let node = cx.store.node_get(id)?;
        let team = cx.store.team_get(node.team_id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize(actor, Action::SetHostGroups(scope))?;
        if !actor.fits(scope.org, node.identity, cx.now) {
            return Err(DomainError::NotFound(format!("node {}", id.0)));
        }
        Ok((node, team, scope))
    }

    pub fn servers(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Servers> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::SetHostGroups(scope))?;
        let users = cx.store.user_list(team)?;
        let name = |id: UserId| {
            users
                .iter()
                .find(|u| u.id == id)
                .map(|u| u.username.as_str().to_string())
        };
        let having = |g: HostGroup| {
            users
                .iter()
                .filter(|u| u.host_groups.contains(&g))
                .map(|u| u.username.as_str().to_string())
                .collect::<Vec<_>>()
        };
        let (docker, sudo) = (having(HostGroup::Docker), having(HostGroup::Sudo));
        let mut servers = Vec::new();
        for node in cx.store.node_list(team)? {
            if !actor.fits(scope.org, node.identity, cx.now) {
                continue;
            }
            let (mut d, mut s) = (Vec::new(), Vec::new());
            if node.own_host_groups {
                for (user, group) in cx.store.node_host_groups(node.id)? {
                    if let Some(n) = name(user) {
                        match group {
                            HostGroup::Docker => d.push(n),
                            HostGroup::Sudo => s.push(n),
                        }
                    }
                }
                d.sort();
                s.sort();
            } else {
                d = docker.clone();
                s = sudo.clone();
            }
            servers.push(ServerView {
                identity: node.identity.map(|i| cx.store.identity_get(i)).transpose()?,
                gpus: cx.store.gpus_of_node(node.id)?.iter().filter(|g| g.present).count(),
                docker: d,
                sudo: s,
                node,
            });
        }
        Ok(Servers { docker, sudo, servers })
    }

    /// The node gets docker / sudo of its own (a copy of the default), or goes back to the
    /// default.
    pub fn set_own(cx: &mut Cx<'_>, actor: &Actor, id: NodeId, own: bool) -> Result<()> {
        let (node, team, scope) = Self::load(cx, actor, id)?;
        if node.own_host_groups == own {
            return Ok(());
        }
        cx.store.node_set_own_host_groups(id, own)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "node.host_groups.own",
            format!("team:{}/node:{}", team.name, node.hostname),
            json!({ "own": own }),
        )
    }

    /// Who has docker (or sudo) on a node with its own list, from now on.
    pub fn set_group(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: NodeId,
        group: HostGroup,
        usernames: &[String],
    ) -> Result<Vec<String>> {
        let (node, team, scope) = Self::load(cx, actor, id)?;
        if !node.own_host_groups {
            return conflict(format!(
                "{} goes by the default; switch it to a list of its own first",
                node.hostname
            ));
        }
        let mut ids = Vec::new();
        let mut names = Vec::new();
        for n in usernames {
            let user = cx
                .store
                .user_find_by_username(team.id, n.trim())?
                .ok_or_else(|| DomainError::NotFound(format!("user {}", n.trim())))?;
            if !ids.contains(&user.id) {
                ids.push(user.id);
                names.push(user.username.as_str().to_string());
            }
        }
        let before: Vec<UserId> = cx
            .store
            .node_host_groups(id)?
            .into_iter()
            .filter(|(_, g)| *g == group)
            .map(|(u, _)| u)
            .collect();
        cx.store.node_host_group_set(id, group, &ids)?;
        names.sort();
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "node.host_groups.set",
            format!("team:{}/node:{}", team.name, node.hostname),
            json!({ "group": group.as_str(), "before": before.len(), "users": names }),
        )?;
        Ok(names)
    }
}
