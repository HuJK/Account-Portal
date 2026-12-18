//! Passkeys of portal accounts (DESIGN §8): made by the account itself, signed in, giving its
//! password again; used to sign in instead of the password. A passkey signs in to the portal
//! only: the machines still take the password or an SSH key.

use serde_json::json;

use crate::authz::Actor;
use crate::entity::{AccountId, Passkey};
use crate::error::{conflict, invalid, DomainError, Result};
use crate::password::VerifyResult;
use crate::webauthn::{self, ClientData, Site};

use super::auth::{AuthService, Login};
use super::{AuditScope, Cx};

/// How long a browser has to answer.
pub const CHALLENGE_TTL: i64 = 300;
/// Challenges waiting at once, all accounts and sign-ins together.
const MAX_PENDING: usize = 1000;
/// Passkeys one account may have.
const MAX_PASSKEYS: usize = 20;
const REGISTER: &str = "register";
const LOGIN: &str = "login";

/// What the browser needs to make a passkey (besides the site).
pub struct CreationOptions {
    pub challenge: Vec<u8>,
    /// The account's user handle.
    pub user_id: Vec<u8>,
    pub user_name: String,
    pub display_name: String,
    /// The account's passkeys, so the same authenticator does not make a second one.
    pub exclude: Vec<Vec<u8>>,
}

/// A passkey made by the browser.
pub struct NewPasskey {
    pub client_data_json: Vec<u8>,
    pub attestation_object: Vec<u8>,
    pub transports: Vec<String>,
    pub name: String,
}

/// A sign-in by the browser.
pub struct Assertion {
    pub credential_id: Vec<u8>,
    pub client_data_json: Vec<u8>,
    pub authenticator_data: Vec<u8>,
    pub signature: Vec<u8>,
    /// The account's user handle, as the passkey keeps it.
    pub user_handle: Option<Vec<u8>>,
}

pub struct PasskeyService;

impl PasskeyService {
    fn account(actor: &Actor) -> Result<AccountId> {
        actor.account_id.ok_or(DomainError::Unauthenticated)
    }

    fn challenge(cx: &mut Cx<'_>, account: Option<AccountId>, purpose: &str) -> Result<Vec<u8>> {
        if cx.store.webauthn_challenges_purge(cx.now)? >= MAX_PENDING {
            return Err(DomainError::TooManyRequests {
                retry_after: CHALLENGE_TTL as u64,
            });
        }
        let mut challenge = vec![0u8; 32];
        cx.random.fill(&mut challenge)?;
        cx.store
            .webauthn_challenge_insert(&challenge, account, purpose, cx.now + CHALLENGE_TTL)?;
        Ok(challenge)
    }

    fn name(name: &str) -> Result<String> {
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.chars().count() > 60 {
            return invalid("a passkey's name is at most 60 characters");
        }
        Ok(if name.is_empty() { "passkey".into() } else { name })
    }

    /// Making a passkey starts with the password: a session alone does not add a way in.
    pub fn creation_options(cx: &mut Cx<'_>, actor: &Actor, password: &str) -> Result<CreationOptions> {
        let id = Self::account(actor)?;
        let account = cx.store.account_get(id)?;
        match cx.verifier.verify(&account.password_hash, password) {
            VerifyResult::Ok | VerifyResult::OkNeedsRehash => {}
            VerifyResult::Wrong | VerifyResult::Refused => return invalid("the current password is wrong"),
        }
        let have = cx.store.passkeys_of_account(id)?;
        if have.len() >= MAX_PASSKEYS {
            return conflict(format!(
                "an account has at most {MAX_PASSKEYS} passkeys: remove one first"
            ));
        }
        let user_id = match cx.store.account_webauthn_id(id)? {
            Some(h) => h,
            None => {
                let mut h = vec![0u8; 32];
                cx.random.fill(&mut h)?;
                cx.store.account_set_webauthn_id(id, &h)?;
                h
            }
        };
        Ok(CreationOptions {
            challenge: Self::challenge(cx, Some(id), REGISTER)?,
            user_id,
            display_name: if account.display_name.is_empty() {
                account.login.clone()
            } else {
                account.display_name.clone()
            },
            user_name: account.login,
            exclude: have.into_iter().map(|p| p.credential_id).collect(),
        })
    }

    /// Keeps the passkey the browser made for one of the account's challenges.
    pub fn register(cx: &mut Cx<'_>, actor: &Actor, site: &Site, new: NewPasskey) -> Result<Passkey> {
        let id = Self::account(actor)?;
        let client = ClientData::parse(&new.client_data_json)?;
        match cx.store.webauthn_challenge_take(&client.challenge, REGISTER, cx.now)? {
            Some(Some(a)) if a == id => {}
            _ => return invalid("this passkey request has expired or is not yours: start again"),
        }
        let made = webauthn::registration(site, &client, &new.attestation_object)?;
        if cx.store.passkey_by_credential(&made.id)?.is_some() {
            return conflict("this passkey is registered already");
        }
        let transports: Vec<String> = new
            .transports
            .into_iter()
            .filter(|t| t.len() <= 20 && t.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
            .take(8)
            .collect();
        let mut p = Passkey {
            id: 0,
            account: id,
            credential_id: made.id,
            public_key: made.public_key,
            alg: made.alg,
            sign_count: made.sign_count,
            name: Self::name(&new.name)?,
            transports,
            backed_up: made.backed_up,
            created_at: cx.now,
            last_used_at: None,
        };
        p.id = cx.store.passkey_insert(&p)?;
        let login = cx.store.account_get(id)?.login;
        cx.audit(
            actor,
            AuditScope::Global,
            "account.passkey_add",
            format!("account:{login}"),
            json!({ "passkey": p.id, "name": p.name, "alg": p.alg, "synced": p.backed_up }),
        )?;
        Ok(p)
    }

    /// A challenge for signing in; the browser offers whichever passkeys it has for the site.
    pub fn request_options(cx: &mut Cx<'_>) -> Result<Vec<u8>> {
        Self::challenge(cx, None, LOGIN)
    }

    /// Signs in with a passkey, as with a password: a session of its account. Anything wrong
    /// is the same answer. A counter that goes back means a copy of the key is in use.
    pub fn login(cx: &mut Cx<'_>, site: &Site, a: Assertion) -> Result<Login> {
        let client = ClientData::parse(&a.client_data_json).map_err(|_| DomainError::Unauthenticated)?;
        if cx.store.webauthn_challenge_take(&client.challenge, LOGIN, cx.now)? != Some(None) {
            return Err(DomainError::Unauthenticated);
        }
        let p = cx
            .store
            .passkey_by_credential(&a.credential_id)?
            .ok_or(DomainError::Unauthenticated)?;
        if let Some(handle) = &a.user_handle {
            if cx.store.account_webauthn_id(p.account)?.as_ref() != Some(handle) {
                return Err(DomainError::Unauthenticated);
            }
        }
        let auth = webauthn::assertion(
            site,
            cx.signatures,
            &client,
            &a.client_data_json,
            &a.authenticator_data,
            &a.signature,
            &p.public_key,
        )?;
        if auth.sign_count != 0 && auth.sign_count <= p.sign_count {
            return Err(DomainError::Unauthenticated);
        }
        cx.store
            .passkey_used(p.id, auth.sign_count.max(p.sign_count), auth.backed_up(), cx.now)?;
        AuthService::session(cx, p.account)
    }

    pub fn list(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<Passkey>> {
        cx.store.passkeys_of_account(Self::account(actor)?)
    }

    pub fn rename(cx: &mut Cx<'_>, actor: &Actor, id: i64, name: &str) -> Result<()> {
        let name = Self::name(name)?;
        cx.store.passkey_rename(Self::account(actor)?, id, &name)
    }

    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: i64) -> Result<()> {
        let account = Self::account(actor)?;
        cx.store.passkey_delete(account, id)?;
        let login = cx.store.account_get(account)?.login;
        cx.audit(
            actor,
            AuditScope::Global,
            "account.passkey_remove",
            format!("account:{login}"),
            json!({ "passkey": id }),
        )
    }
}
