//! Accounts: portal login identities (DESIGN §2.1). Managed by the system admin; a team
//! admin gets one only together with a user (`UserService::create`).

use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::{Account, AccountId};
use crate::error::{conflict, DomainError, Result};
use crate::vo::{check_password, check_text, normalize_login, CryptHash};

use super::{AuditScope, Cx};

pub struct NewAccount {
    pub login: String,
    /// `None` → the account cannot log in until a password is set.
    pub password: Option<String>,
    pub display_name: String,
    pub is_system_admin: bool,
}

pub struct AccountService;

impl AccountService {
    pub fn list(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<Account>> {
        authorize(actor, Action::ManageAccounts)?;
        cx.store.account_list()
    }

    pub fn create(cx: &mut Cx<'_>, actor: &Actor, new: NewAccount) -> Result<Account> {
        authorize(actor, Action::ManageAccounts)?;
        let hash = match &new.password {
            Some(p) => {
                check_password(p)?;
                cx.hasher.hash(p)?
            }
            None => CryptHash::none(),
        };
        let id = Self::insert(cx, &new.login, &hash, &new.display_name, new.is_system_admin)?;
        cx.audit(
            actor,
            AuditScope::Global,
            "account.create",
            format!("account:{}", new.login),
            json!({ "is_system_admin": new.is_system_admin }),
        )?;
        cx.store.account_get(id)
    }

    /// Shared with `UserService::create`, which has already authorized.
    pub(crate) fn insert(
        cx: &mut Cx<'_>,
        login: &str,
        hash: &CryptHash,
        display_name: &str,
        system: bool,
    ) -> Result<AccountId> {
        let login = normalize_login(login)?;
        check_text("display name", display_name, 200)?;
        if cx.store.account_find_by_login(&login)?.is_some() {
            return conflict(format!("login {login} is taken"));
        }
        cx.store.account_insert(&login, hash, display_name, system)
    }

    pub fn update(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: AccountId,
        display_name: Option<String>,
        is_system_admin: Option<bool>,
    ) -> Result<Account> {
        authorize(actor, Action::ManageAccounts)?;
        let account = cx.store.account_get(id)?;
        let display_name = display_name.unwrap_or(account.display_name.clone());
        check_text("display name", &display_name, 200)?;
        let system = is_system_admin.unwrap_or(account.is_system_admin);
        if account.is_system_admin && !system && account.disabled_at.is_none() {
            Self::keep_one_system_admin(cx)?;
        }
        cx.store.account_update(id, &display_name, system)?;
        cx.audit(
            actor,
            AuditScope::Global,
            "account.update",
            format!("account:{}", account.login),
            json!({ "is_system_admin": system }),
        )?;
        cx.store.account_get(id)
    }

    /// A reset by the system admin: the portal password and the machine password of every user
    /// linked to the account, as changing one's own password does, so the two stay the same.
    /// Ends every session of the account. (A team admin's reset of a user changes the machine
    /// password only: it must not be a way into somebody's portal login.)
    /// Resets the password, on the account's machines too, and signs it out everywhere. With
    /// `revoke_passkeys`, its passkeys go as well: for an account somebody else got into.
    pub fn set_password(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: AccountId,
        password: &str,
        revoke_passkeys: bool,
    ) -> Result<()> {
        authorize(actor, Action::ManageAccounts)?;
        check_password(password)?;
        let account = cx.store.account_get(id)?;
        let hash = cx.hasher.hash(password)?;
        cx.store.account_set_password(id, &hash)?;
        let users = cx.store.users_of_account(id)?;
        for user in &users {
            cx.store.user_set_password(user.id, &hash, cx.now)?;
            let team = cx.store.team_get(user.team_id)?;
            cx.audit(
                actor,
                AuditScope::Team(TeamScope {
                    org: team.org_id,
                    team: team.id,
                }),
                "user.reset_password",
                format!("team:{}/user:{}", team.name, user.username.as_str()),
                json!({ "with_account": account.login }),
            )?;
        }
        cx.store.session_delete_others(id, None, cx.now)?;
        let passkeys = if revoke_passkeys {
            cx.store.passkeys_delete_of_account(id)?
        } else {
            0
        };
        cx.audit(
            actor,
            AuditScope::Global,
            "account.set_password",
            format!("account:{}", account.login),
            json!({ "users": users.len(), "passkeys_removed": passkeys }),
        )
    }

    /// Disables the account, or enables it again (DESIGN §2.1). Disabled, it cannot sign in
    /// to the portal, every session of it ends, and the machines lock every user linked to
    /// it at their next sync. Enabled again, each user is as its own `locked` says. Not
    /// one's own account, and not the last system admin in use.
    pub fn set_disabled(cx: &mut Cx<'_>, actor: &Actor, id: AccountId, disabled: bool) -> Result<Account> {
        authorize(actor, Action::ManageAccounts)?;
        let account = cx.store.account_get(id)?;
        if account.disabled_at.is_some() == disabled {
            return Ok(account);
        }
        if disabled {
            if actor.account_id == Some(id) {
                return Err(DomainError::Invalid("an account cannot disable itself".into()));
            }
            if account.is_system_admin {
                Self::keep_one_system_admin(cx)?;
            }
        }
        cx.store.account_set_disabled(id, disabled.then_some(cx.now))?;
        if disabled {
            cx.store.session_delete_others(id, None, cx.now)?;
        }
        let users = cx.store.users_of_account(id)?;
        cx.audit(
            actor,
            AuditScope::Global,
            if disabled { "account.disable" } else { "account.enable" },
            format!("account:{}", account.login),
            json!({ "users": users.iter().map(|u| u.username.as_str()).collect::<Vec<_>>() }),
        )?;
        cx.store.account_get(id)
    }

    /// POSIX users linked to it stay, unclaimed (DESIGN §2.5).
    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: AccountId) -> Result<()> {
        authorize(actor, Action::ManageAccounts)?;
        let account = cx.store.account_get(id)?;
        if actor.account_id == Some(id) {
            return Err(DomainError::Invalid("an account cannot delete itself".into()));
        }
        if account.is_system_admin && account.disabled_at.is_none() {
            Self::keep_one_system_admin(cx)?;
        }
        cx.store.account_delete(id)?;
        cx.audit(
            actor,
            AuditScope::Global,
            "account.delete",
            format!("account:{}", account.login),
            json!({}),
        )
    }

    fn keep_one_system_admin(cx: &Cx<'_>) -> Result<()> {
        if cx.store.system_admin_count()? <= 1 {
            return conflict("this is the last system admin");
        }
        Ok(())
    }

    /// Logins → accounts, for the admin lists of orgs and teams.
    pub(crate) fn resolve(cx: &Cx<'_>, logins: &[String]) -> Result<Vec<Account>> {
        let mut out: Vec<Account> = Vec::new();
        for login in logins {
            let login = normalize_login(login)?;
            let account = cx
                .store
                .account_find_by_login(&login)?
                .ok_or_else(|| DomainError::NotFound(format!("account {login}")))?;
            if !out.iter().any(|a| a.id == account.id) {
                out.push(account);
            }
        }
        Ok(out)
    }
}
