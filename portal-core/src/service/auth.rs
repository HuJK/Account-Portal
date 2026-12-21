//! Login, sessions and the Actor of a request (DESIGN §4.1, §8).

use crate::authz::Actor;
use crate::entity::{Account, AccountId, TeamId};
use crate::error::{DomainError, Result};
use crate::password::VerifyResult;
use crate::ports::Store;
use crate::vo::{check_password, normalize_login};

use super::{secret_hash, Cx};

/// A session lasts this long after login.
pub const SESSION_TTL: i64 = 12 * 3600;

/// What signing in to a disabled account answers (409), once the password or passkey was right.
pub const DISABLED: &str = "this account is disabled";

pub struct Login {
    /// Goes into the session cookie; only its hash is stored.
    pub token: String,
    pub account: Account,
}

pub struct AuthService;

impl AuthService {
    /// A wrong login and a wrong password are the same answer, and cost the same time.
    pub fn login(cx: &mut Cx<'_>, login: &str, password: &str) -> Result<Login> {
        let account = match normalize_login(login) {
            Ok(login) => cx.store.account_find_by_login(&login)?,
            Err(_) => None,
        };
        let Some(account) = account else {
            // Spend what a real check would have spent.
            let _ = cx.hasher.hash(password);
            return Err(DomainError::Unauthenticated);
        };
        match cx.verifier.verify(&account.password_hash, password) {
            VerifyResult::Ok => {}
            VerifyResult::OkNeedsRehash => {
                // Older scheme and we hold the plaintext right now: upgrade it (§8).
                let hash = cx.hasher.hash(password)?;
                cx.store.account_set_password(account.id, &hash)?;
            }
            VerifyResult::Wrong | VerifyResult::Refused => return Err(DomainError::Unauthenticated),
        }
        Self::session(cx, account.id)
    }

    /// A new session of the account, once it has shown who it is (a password, a passkey).
    /// A disabled account is told so then, and only then (DESIGN §2.1).
    pub(crate) fn session(cx: &mut Cx<'_>, account: AccountId) -> Result<Login> {
        if cx.store.account_get(account)?.disabled_at.is_some() {
            return Err(DomainError::Conflict(DISABLED.into()));
        }
        let (token, hash) = cx.new_secret("")?;
        cx.store.session_insert(&hash, account, cx.now, cx.now + SESSION_TTL)?;
        let account = cx.store.account_get(account)?;
        Ok(Login { token, account })
    }

    pub fn logout(cx: &mut Cx<'_>, token: &str) -> Result<()> {
        cx.store.session_delete(&secret_hash(token))
    }

    /// The account behind a session token and what it may do.
    pub fn actor(store: &dyn Store, token: &str, now: i64) -> Result<(Actor, Account)> {
        let id = store
            .session_find(&secret_hash(token), now)?
            .ok_or(DomainError::Unauthenticated)?;
        let account = store.account_get(id)?;
        if account.disabled_at.is_some() {
            return Err(DomainError::Unauthenticated);
        }
        Ok((Self::actor_of(store, &account)?, account))
    }

    pub fn actor_of(store: &dyn Store, account: &Account) -> Result<Actor> {
        let (org_admin_of, team_admin_of) = store.account_roles(account.id)?;
        let users = store.users_of_account(account.id)?;
        let roles = store.group_roles(&users.iter().map(|u| u.id).collect::<Vec<_>>())?;
        let mut team_perms = std::collections::BTreeMap::<TeamId, std::collections::BTreeSet<_>>::new();
        for (team, permission) in store.account_permissions(account.id)? {
            team_perms.entry(team).or_default().insert(permission);
        }
        Ok(Actor {
            account_id: Some(account.id),
            is_system_admin: account.is_system_admin,
            org_admin_of,
            team_admin_of,
            posix_users: users.iter().map(|u| (u.team_id, u.id)).collect(),
            owner_of: roles.owner_of,
            admin_of: roles.admin_of,
            member_of: roles.member_of,
            plans_of: roles.plans_of,
            team_perms,
            identities: store
                .identity_memberships(account.id)?
                .into_iter()
                .map(|m| (m.identity, m.expires_at))
                .collect(),
            identity_admin_of: store.identities_administered(account.id)?.into_iter().collect(),
            default_identities: users
                .iter()
                .map(|u| store.team_get(u.team_id).and_then(|t| store.org_get(t.org_id)))
                .filter_map(|o| o.map(|o| o.default_identity).transpose())
                .collect::<Result<_>>()?,
        })
    }

    /// The first system admin, from the server's command line (work item OPS-02). An
    /// existing account with this login gets the new password and the flag.
    pub fn bootstrap_admin(cx: &mut Cx<'_>, login: &str, password: &str) -> Result<AccountId> {
        let login = normalize_login(login)?;
        check_password(password)?;
        let hash = cx.hasher.hash(password)?;
        let id = match cx.store.account_find_by_login(&login)? {
            Some(a) => {
                cx.store.account_set_password(a.id, &hash)?;
                cx.store.account_update(a.id, &a.display_name, true)?;
                // The way back in for a system admin: a disabled one is enabled again.
                cx.store.account_set_disabled(a.id, None)?;
                cx.store.session_delete_others(a.id, None, cx.now)?;
                a.id
            }
            None => cx.store.account_insert(&login, &hash, "", true)?,
        };
        cx.audit(
            &Actor::default(),
            super::AuditScope::Global,
            "account.bootstrap_admin",
            format!("account:{login}"),
            serde_json::json!({}),
        )?;
        Ok(id)
    }
}
