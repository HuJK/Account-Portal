//! Services: the only write path (DESIGN §9.2, §9.3). Every method starts with
//! `authz::authorize`, validates through value objects, goes through the [`Store`] inside
//! the caller's transaction and writes the audit log.
//!
//! A service is a namespace; everything a call needs travels in [`Cx`]. One `Cx` is one
//! unit of work: the server commits it when the service returns `Ok` and rolls it back
//! otherwise, so a service may call another service and stay atomic.

mod account;
mod auth;
mod draft;
mod gpu;
mod group;
mod home;
mod identity;
mod import;
mod job;
mod node;
mod notice;
mod org;
mod passkey;
mod quota;
mod registration;
mod role;
mod sync;
mod token;
mod user;
mod volume;

pub use account::{AccountService, NewAccount};
pub use auth::{AuthService, Login, SESSION_TTL};
pub use draft::{Abilities, DraftPatch, DraftService, DraftView, NewDraft, PlannedVolume, Problem};
pub use gpu::{Edited, GpuService, GpuView, HolderView, NodeView, Outcome, Overlap, PlanPatch, PlanSpec, RequestView};
pub use group::{
    GroupDetail, GroupPatch, GroupService, MyInvitation, NewGroup, DEFAULT_GROUP_QUOTA, DEFAULT_USER_GROUP_QUOTA,
};
pub use home::HomeService;
pub use identity::{IdentityPatch, IdentityService, IdentityView, MyIdentities, NewIdentity};
pub use import::ImportService;
pub use job::{JobService, NewJobRequest, STALE_AFTER};
pub use node::{NodeService, ServerView, Servers};
pub use notice::{Notice, NoticeService, TodoItem};
pub use org::{NewTeam, OrgService, TeamPatch, TeamService};
pub use passkey::{Assertion, CreationOptions, NewPasskey, PasskeyService, CHALLENGE_TTL};
pub use quota::{Limit, QuotaRow, QuotaService, QuotaSettings, QuotaView, Tally, UsageAsk, UsagePage, UsageSummary};
pub use registration::{Application, Approval, RegistrationForm, RegistrationService, Submitted, MAX_PENDING};
pub use role::RoleService;
pub use sync::SyncService;
pub use token::{IssuedToken, TokenService};
pub use user::{
    check_student_id, AccountLink, BulkAction, NewUser, ProfilePatch, SelfService, UserPatch, UserService, MAX_BULK,
};
pub use volume::{
    Browse, GroupChoice, Listed, MountService, MyVolume, NewVolume, Page, Place, StorageService, TemplateChoice,
    TemplateService, VolumePatch, VolumeService, MAX_PAGE,
};

use sha2::{Digest, Sha256};

use crate::authz::{Actor, TeamScope};
use crate::entity::*;
use crate::error::{DomainError, Result};
use crate::password::{PasswordHasher, PasswordVerifier};
use crate::ports::{NewAudit, Store, TokenHash};

/// Bytes from the operating system's generator, for tokens and session ids.
pub trait RandomSource {
    fn fill(&self, buf: &mut [u8]) -> Result<()>;
}

/// One unit of work.
pub struct Cx<'a> {
    pub store: &'a mut dyn Store,
    pub hasher: &'a dyn PasswordHasher,
    pub verifier: &'a dyn PasswordVerifier,
    /// Passkey signatures (DESIGN §8).
    pub signatures: &'a dyn crate::webauthn::SignatureVerifier,
    pub random: &'a dyn RandomSource,
    /// Unix seconds.
    pub now: i64,
}

/// What an audit row is filed under, so admins see the rows of their own scope.
#[derive(Debug, Clone, Copy)]
pub enum AuditScope {
    Global,
    Org(OrgId),
    Team(TeamScope),
}

impl Cx<'_> {
    pub fn scope(&self, team: TeamId) -> Result<TeamScope> {
        Ok(TeamScope {
            org: self.store.team_get(team)?.org_id,
            team,
        })
    }

    /// Never pass hashes or pasted import text (DESIGN §5.3, §8).
    pub(crate) fn audit(
        &mut self,
        actor: &Actor,
        scope: AuditScope,
        action: &str,
        target: String,
        detail: serde_json::Value,
    ) -> Result<()> {
        let (org, team) = match scope {
            AuditScope::Global => (None, None),
            AuditScope::Org(o) => (Some(o), None),
            AuditScope::Team(s) => (Some(s.org), Some(s.team)),
        };
        self.store.audit_insert(&NewAudit {
            at: self.now,
            account: actor.account_id,
            org,
            team,
            action,
            target,
            detail,
        })
    }

    /// `prefix` + 32 random bytes in hex, and the hash that is stored instead of it.
    pub(crate) fn new_secret(&self, prefix: &str) -> Result<(String, TokenHash)> {
        let mut raw = [0u8; 32];
        self.random.fill(&mut raw)?;
        let mut secret = String::with_capacity(prefix.len() + 64);
        secret.push_str(prefix);
        for b in raw {
            secret.push_str(&format!("{b:02x}"));
        }
        let hash = secret_hash(&secret);
        Ok((secret, hash))
    }
}

/// SHA-256 of a bearer token or session id.
pub fn secret_hash(secret: &str) -> TokenHash {
    Sha256::digest(secret.as_bytes()).into()
}

/// Passes when any of the actions is allowed.
pub(crate) fn authorize_any(actor: &Actor, actions: &[crate::authz::Action]) -> Result<()> {
    if actions.iter().any(|a| crate::authz::authorize(actor, *a).is_ok()) {
        Ok(())
    } else {
        Err(DomainError::Forbidden)
    }
}
