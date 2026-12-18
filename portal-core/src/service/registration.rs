//! Self-registration (DESIGN §2.7; work items REG-01 … REG-03). An applicant fills the
//! team's form; approval goes through `UserService::create` like any other user, with the
//! account's hash as the machine password, so the password chosen when applying works on
//! the nodes too.

use std::collections::BTreeMap;

use portal_types::profile::{ADMIN_NOTE, ADMIN_SUBMITTED_AT, CONTACT_KEYS};
use serde_json::{json, Map, Value};

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::vo::{check_password, check_text, normalize_login, CryptHash, Username};

use super::identity::IdentityService;
use super::notice::{Notice, NoticeService};
use super::user::{apply_profile, check_student_id, AccountLink, NewUser, ProfilePatch, UserService};
use super::{AuditScope, Cx};

/// Pending requests one team may collect; past it the form refuses (§2.7 abuse limits).
pub const MAX_PENDING: u32 = 200;

/// What the form shows before anybody logs in.
pub struct RegistrationForm {
    pub team: Team,
    pub org_name: String,
    pub code_required: bool,
    /// The org's public identities, to ask for with the registration (DESIGN §2.11).
    pub identities: Vec<Identity>,
}

/// One filled form.
#[derive(Default)]
pub struct Application {
    pub username: String,
    /// Required without a session: it becomes the new account's password.
    pub password: Option<String>,
    pub code: Option<String>,
    pub full_name: String,
    pub student_id: String,
    pub email: String,
    pub phone: String,
    /// Keys of [`CONTACT_KEYS`] only.
    pub contacts: BTreeMap<String, String>,
    /// To the admins; ends up in `admin_extra.note`.
    pub note: String,
    /// Keys of public identities of the team's org to ask for (DESIGN §2.11).
    pub identities: Vec<String>,
}

pub struct Submitted {
    pub request: RegistrationRequest,
    /// The account was made by this application (no session was given).
    pub new_account: bool,
    /// Set when the team is `open` and the request was approved on the spot.
    pub user: Option<User>,
}

/// Overrides an admin may give when approving.
#[derive(Default)]
pub struct Approval {
    pub username: Option<String>,
    pub uid: Option<u32>,
}

/// `2026-12-08 03:04:05 UTC`, for `admin_extra.submitted_at`.
fn utc(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

fn text_of(detail: &Value, key: &str) -> String {
    detail.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

pub struct RegistrationService;

impl RegistrationService {
    fn open_team(cx: &Cx<'_>, team: TeamId) -> Result<Team> {
        match cx.store.team_get(team) {
            Ok(t) if t.registration_mode != RegistrationMode::Closed => Ok(t),
            // A closed team looks like no team at all (§2.7).
            _ => Err(DomainError::NotFound(format!("registration for team {}", team.0))),
        }
    }

    pub fn form(cx: &Cx<'_>, team: TeamId) -> Result<RegistrationForm> {
        let team = Self::open_team(cx, team)?;
        Ok(RegistrationForm {
            org_name: cx.store.org_get(team.org_id)?.name,
            code_required: team.registration_code.as_deref().is_some_and(|c| !c.is_empty()),
            identities: IdentityService::public_of_org(cx, team.org_id)?,
            team,
        })
    }

    /// `actor` is the applicant's session, if any; without one, the application creates the
    /// account (login = username) with the given password.
    pub fn submit(cx: &mut Cx<'_>, actor: Option<&Actor>, team: TeamId, app: Application) -> Result<Submitted> {
        let team = Self::open_team(cx, team)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        if let Some(code) = team.registration_code.as_deref().filter(|c| !c.is_empty()) {
            if app.code.as_deref().map(str::trim) != Some(code) {
                return invalid("the invitation code is wrong");
            }
        }
        if cx.store.registration_pending_count(team.id)? >= MAX_PENDING {
            return conflict("this team has too many requests waiting; try again later");
        }

        let username = Username::new(app.username.trim().to_string())?;
        if cx.store.user_find_by_username(team.id, username.as_str())?.is_some()
            || cx.store.group_find_by_name(team.id, username.as_str())?.is_some()
        {
            return conflict(format!("username {} is taken in this team", username.as_str()));
        }
        if cx
            .store
            .registration_list(team.id, true)?
            .iter()
            .any(|r| r.username == username.as_str())
        {
            return conflict(format!(
                "username {} is already asked for by a request waiting for approval",
                username.as_str()
            ));
        }

        // The same checks as the profile of any user, plus what the form requires.
        let sid = check_student_id(cx, team.id, &app.student_id, None)?;
        if cx
            .store
            .registration_list(team.id, true)?
            .iter()
            .any(|r| text_of(&r.detail, "student_id").trim().parse::<u32>().ok() == Some(sid))
        {
            return conflict(format!(
                "student / employee id {} is already asked for by a request waiting for approval",
                app.student_id.trim()
            ));
        }
        if app.full_name.trim().is_empty() {
            return invalid("full name is required");
        }
        if app.email.trim().is_empty() {
            return invalid("email is required");
        }
        let mut extra = Map::new();
        for (k, v) in &app.contacts {
            if !CONTACT_KEYS.contains(&k.as_str()) {
                return invalid(format!("unknown contact field {k}"));
            }
            check_text(k, v, 200)?;
            if !v.trim().is_empty() {
                extra.insert(k.clone(), Value::String(v.trim().to_string()));
            }
        }
        let mut profile = Profile {
            extra: json!({}),
            ..Default::default()
        };
        apply_profile(
            &mut profile,
            ProfilePatch {
                full_name: Some(app.full_name.trim().to_string()),
                student_id: Some(app.student_id.trim().to_string()),
                email: Some(app.email.trim().to_string()),
                phone: Some(app.phone.trim().to_string()),
                extra: Some(Value::Object(extra)),
            },
        )?;
        check_text("note", &app.note, 2000)?;
        // Only public identities of the team's org; anything else is as unknown as a typo.
        let public = IdentityService::public_of_org(cx, team.org_id)?;
        let mut asked: Vec<Identity> = Vec::new();
        for key in &app.identities {
            let Some(i) = public.iter().find(|i| i.key == key.trim()) else {
                return invalid(format!("unknown identity {}", key.trim()));
            };
            if !asked.iter().any(|a| a.id == i.id) {
                asked.push(i.clone());
            }
        }

        let (account, new_account) = match actor.and_then(|a| a.account_id) {
            Some(a) => {
                if cx.store.users_of_account(a)?.iter().any(|u| u.team_id == team.id) {
                    return conflict("your account already has a user in this team");
                }
                (a, false)
            }
            None => {
                let password = app
                    .password
                    .as_deref()
                    .ok_or_else(|| DomainError::Invalid("a password is required".into()))?;
                check_password(password)?;
                let login = normalize_login(username.as_str())?;
                if cx.store.account_find_by_login(&login)?.is_some() {
                    return conflict(format!(
                        "a portal account named {login} exists already: log in with it first, then apply"
                    ));
                }
                let hash = cx.hasher.hash(password)?;
                (cx.store.account_insert(&login, &hash, &profile.full_name, false)?, true)
            }
        };

        let detail = json!({
            "full_name": profile.full_name,
            "student_id": profile.student_id,
            "email": profile.email,
            "phone": profile.phone,
            "extra": profile.extra,
            "note": app.note.trim(),
        });
        let id = cx
            .store
            .registration_insert(team.id, account, username.as_str(), &detail, cx.now)?;
        let applicant = Actor {
            account_id: Some(account),
            ..Default::default()
        };
        cx.audit(
            &applicant,
            AuditScope::Team(scope),
            "registration.submit",
            format!("team:{}/user:{}", team.name, username.as_str()),
            json!({ "request": id.0, "new_account": new_account }),
        )?;
        // Decided by each identity's admins, not by whoever decides the registration.
        for i in &asked {
            let held = cx
                .store
                .identity_memberships(account)?
                .iter()
                .any(|m| m.identity == i.id && m.current(cx.now));
            let waiting = cx
                .store
                .identity_requests(i.id, true)?
                .iter()
                .any(|r| r.account == account);
            if !held && !waiting {
                IdentityService::ask(cx, i, account, Some(id), "")?;
            }
        }

        if team.registration_mode != RegistrationMode::Open {
            let username = cx.store.registration_get(id)?.username;
            NoticeService::tell_deciders(
                cx,
                actor.and_then(|a| a.account_id),
                &|_, a| authorize(a, Action::DecideRegistration(scope)).is_ok(),
                Notice {
                    kind: "registration.asked",
                    team: Some(team.id),
                    data: json!({ "team": team.name, "username": username }),
                    link: format!("/teams/{}/registrations", team.id.0),
                },
            )?;
        }
        let user = if team.registration_mode == RegistrationMode::Open {
            // Approved on the spot, through the same path an admin's approval takes. Nobody
            // decided, so the audit rows carry no account.
            let system = Actor {
                is_system_admin: true,
                ..Default::default()
            };
            Some(Self::approve_as(cx, &system, id, Approval::default())?)
        } else {
            None
        };
        Ok(Submitted {
            request: cx.store.registration_get(id)?,
            new_account,
            user,
        })
    }

    fn load(cx: &Cx<'_>, actor: &Actor, id: RegistrationId) -> Result<(RegistrationRequest, Team, TeamScope)> {
        let request = cx.store.registration_get(id)?;
        let team = cx.store.team_get(request.team_id)?;
        let scope = TeamScope {
            org: team.org_id,
            team: team.id,
        };
        authorize(actor, Action::DecideRegistration(scope))?;
        Ok((request, team, scope))
    }

    pub fn list(cx: &Cx<'_>, actor: &Actor, team: TeamId, pending_only: bool) -> Result<Vec<RegistrationRequest>> {
        authorize(actor, Action::DecideRegistration(cx.scope(team)?))?;
        cx.store.registration_list(team, pending_only)
    }

    /// The caller's own requests, for their overview.
    pub fn mine(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<RegistrationRequest>> {
        match actor.account_id {
            Some(a) => cx.store.registrations_of_account(a),
            None => Ok(Vec::new()),
        }
    }

    pub fn approve(cx: &mut Cx<'_>, actor: &Actor, id: RegistrationId, approval: Approval) -> Result<User> {
        Self::approve_as(cx, actor, id, approval)
    }

    fn approve_as(cx: &mut Cx<'_>, actor: &Actor, id: RegistrationId, approval: Approval) -> Result<User> {
        let (request, team, scope) = Self::load(cx, actor, id)?;
        if request.status != RegistrationStatus::Pending {
            return conflict(format!("request {} was decided already", id.0));
        }
        let account = cx.store.account_get(request.account_id)?;
        let hash = if account.password_hash.is_locked() {
            CryptHash::none()
        } else {
            account.password_hash.clone()
        };
        let d = &request.detail;
        let mut admin_extra = Map::new();
        let note = text_of(d, "note");
        if !note.is_empty() {
            admin_extra.insert(ADMIN_NOTE.into(), Value::String(note));
        }
        admin_extra.insert(ADMIN_SUBMITTED_AT.into(), Value::String(utc(request.created_at)));
        // The student / employee id is checked again (somebody may have taken it since) and is
        // the uid unless the admin gives another. Requests from before it was required have none.
        let sid = text_of(d, "student_id");
        let uid = match (approval.uid, sid.trim().is_empty()) {
            (Some(uid), false) => {
                check_student_id(cx, team.id, &sid, None)?;
                Some(uid)
            }
            (None, false) => Some(check_student_id(cx, team.id, &sid, None)?),
            (uid, true) => uid,
        };
        let user = UserService::create(
            cx,
            actor,
            NewUser {
                team: team.id,
                username: approval.username.unwrap_or_else(|| request.username.clone()),
                uid,
                gid: None,
                password: None,
                crypt_hash: Some(hash),
                locked: false,
                home: None,
                shell: None,
                profile: ProfilePatch {
                    full_name: Some(text_of(d, "full_name")),
                    student_id: Some(text_of(d, "student_id")),
                    email: Some(text_of(d, "email")),
                    phone: Some(text_of(d, "phone")),
                    extra: d.get("extra").filter(|v| v.is_object()).cloned(),
                },
                admin_extra: Some(Value::Object(admin_extra)),
                account: AccountLink::Existing(account.login.clone()),
            },
        )?;
        cx.store.registration_decide(
            id,
            &RegistrationStatus::Approved { user_id: Some(user.id) },
            actor.account_id,
            cx.now,
        )?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "registration.approve",
            format!("team:{}/user:{}", team.name, user.username.as_str()),
            json!({ "request": id.0, "uid": user.uid.0, "account": account.login }),
        )?;
        NoticeService::send(
            cx,
            Some(actor),
            Some(request.account_id),
            Notice {
                kind: "registration.approved",
                team: Some(team.id),
                data: json!({ "team": team.name, "username": user.username.as_str(), "uid": user.uid.0 }),
                link: "/".into(),
            },
        )?;
        Ok(user)
    }

    /// The account stays: it may apply to another team (§2.7).
    pub fn reject(cx: &mut Cx<'_>, actor: &Actor, id: RegistrationId, reason: &str) -> Result<()> {
        let (request, team, scope) = Self::load(cx, actor, id)?;
        if request.status != RegistrationStatus::Pending {
            return conflict(format!("request {} was decided already", id.0));
        }
        check_text("reason", reason, 500)?;
        cx.store.registration_decide(
            id,
            &RegistrationStatus::Rejected {
                reason: reason.trim().to_string(),
            },
            actor.account_id,
            cx.now,
        )?;
        IdentityService::cancel_for_registration(cx, id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "registration.reject",
            format!("team:{}/user:{}", team.name, request.username),
            json!({ "request": id.0, "reason": reason.trim() }),
        )?;
        NoticeService::send(
            cx,
            Some(actor),
            Some(request.account_id),
            Notice {
                kind: "registration.rejected",
                team: Some(team.id),
                data: json!({ "team": team.name, "username": request.username, "reason": reason.trim() }),
                link: "/".into(),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::utc;

    #[test]
    fn utc_dates() {
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc(1_796_686_996), "2026-12-07 23:43:16 UTC");
    }
}
