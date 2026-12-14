//! Machine tokens: what an agent or the NAS daemon presents to the Sync API (DESIGN §4.2).

use serde_json::json;

use crate::authz::{authorize, Action, Actor};
use crate::entity::*;
use crate::error::{DomainError, Result};
use crate::ports::Store;
use crate::vo::check_label;

use super::{secret_hash, AuditScope, Cx};

/// How stale `last_used_at` may get before a poll writes it again.
const TOUCH_EVERY: i64 = 60;

pub struct IssuedToken {
    pub token: MachineToken,
    /// Shown once, never stored.
    pub plaintext: String,
}

pub struct TokenService;

impl TokenService {
    pub fn list(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<MachineToken>> {
        authorize(actor, Action::ManageTokens(cx.scope(team)?))?;
        cx.store.token_list(team)
    }

    /// `storage` makes it a storage token (`aps_…`, for portal-nasd); otherwise it is a
    /// team token for agents (`apt_…`). One token per machine.
    pub fn issue(
        cx: &mut Cx<'_>,
        actor: &Actor,
        team: TeamId,
        name: &str,
        storage: Option<ResourceId>,
    ) -> Result<IssuedToken> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::ManageTokens(scope))?;
        check_label("token name", name)?;
        if let Some(s) = storage {
            if cx.store.storage_get(s)?.team_id != team {
                return Err(DomainError::NotFound(format!("storage {}", s.0)));
            }
        }
        let (plaintext, hash) = cx.new_secret(if storage.is_some() { "aps_" } else { "apt_" })?;
        let id = cx.store.token_insert(team, storage, name, &hash)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "token.issue",
            format!("token:{name}"),
            json!({ "id": id.0, "storage": storage.map(|s| s.0) }),
        )?;
        Ok(IssuedToken {
            token: cx.store.token_get(id)?,
            plaintext,
        })
    }

    pub fn revoke(cx: &mut Cx<'_>, actor: &Actor, id: TokenId) -> Result<()> {
        let token = cx.store.token_get(id)?;
        let scope = cx.scope(token.team_id)?;
        authorize(actor, Action::ManageTokens(scope))?;
        if token.revoked_at.is_none() {
            cx.store.token_revoke(id, cx.now)?;
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "token.revoke",
            format!("token:{}", token.name),
            json!({ "id": id.0 }),
        )
    }

    /// The token behind a bearer string. A revoked or unknown token is the same answer.
    pub fn verify(store: &dyn Store, bearer: &str) -> Result<MachineToken> {
        match store.token_find_by_hash(&secret_hash(bearer))? {
            Some(t) if t.revoked_at.is_none() => Ok(t),
            _ => Err(DomainError::Unauthenticated),
        }
    }

    /// Whether `last_used_at` is old enough to be worth a write.
    pub fn needs_touch(token: &MachineToken, now: i64) -> bool {
        token.last_used_at.is_none_or(|t| now - t >= TOUCH_EVERY)
    }

    pub fn touch(cx: &mut Cx<'_>, id: TokenId) -> Result<()> {
        cx.store.token_touch(id, cx.now)
    }
}
