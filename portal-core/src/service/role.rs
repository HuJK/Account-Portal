//! Roles (DESIGN §3.1): who holds which role in a team. What a role lets its holder do is
//! decided in `authz`; here roles are only listed and handed out.

use serde_json::json;

use crate::authz::{authorize, Action, Actor};
use crate::entity::*;
use crate::error::{DomainError, Result};
use crate::vo::normalize_login;

use super::{AuditScope, Cx};

pub struct RoleService;

impl RoleService {
    pub fn list(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<Role>> {
        actor.account_id.ok_or(DomainError::Unauthenticated)?;
        cx.store.role_list()
    }

    /// Role key and login of everybody who holds a role in the team.
    pub fn bindings(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<(String, String)>> {
        authorize(actor, Action::ManageRoles(cx.scope(team)?))?;
        Ok(cx
            .store
            .role_bindings(team)?
            .into_iter()
            .map(|(role, _, login)| (role, login))
            .collect())
    }

    /// Makes the accounts with these logins the holders of `role` in the team, and nobody
    /// else. The team's admins hand roles out; a role cannot hand out roles.
    pub fn set(cx: &mut Cx<'_>, actor: &Actor, team: TeamId, role: &str, logins: &[String]) -> Result<Vec<String>> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::ManageRoles(scope))?;
        if !cx.store.role_list()?.iter().any(|r| r.key == role) {
            return Err(DomainError::NotFound(format!("role {role}")));
        }
        let mut want = Vec::new();
        for login in logins {
            let login = normalize_login(login)?;
            let account = cx
                .store
                .account_find_by_login(&login)?
                .ok_or_else(|| DomainError::NotFound(format!("account {login}")))?;
            if !want.iter().any(|(id, _)| *id == account.id) {
                want.push((account.id, login));
            }
        }
        let have: Vec<(AccountId, String)> = cx
            .store
            .role_bindings(team)?
            .into_iter()
            .filter(|(r, ..)| r == role)
            .map(|(_, id, login)| (id, login))
            .collect();
        for (id, _) in have.iter().filter(|(id, _)| !want.iter().any(|(w, _)| w == id)) {
            cx.store.role_unbind(role, *id, team)?;
        }
        for (id, _) in want.iter().filter(|(id, _)| !have.iter().any(|(h, _)| h == id)) {
            cx.store.role_bind(role, *id, team, cx.now)?;
        }
        let logins: Vec<String> = want.into_iter().map(|(_, l)| l).collect();
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "role.set",
            format!("team:{}/role:{role}", cx.store.team_get(team)?.name),
            json!({ "accounts": logins }),
        )?;
        Ok(logins)
    }
}
