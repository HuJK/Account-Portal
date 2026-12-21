//! What a person is told, and what waits for them (DESIGN §2.10).
//!
//! **Notifications** are kept per account: the result of something they asked for (a
//! registration, a project group), a change that concerns them (added to or removed from a
//! project group), and NAS work they asked for that ended. Nobody is told what they did
//! themselves. Only the newest [`KEEP`] of an account are kept.
//!
//! **To do** is not kept anywhere: it is what waits for a decision the asker may make
//! (registrations, project groups), worked out from the requests themselves, so that it is
//! gone for every reviewer as soon as one of them decided.

use serde_json::{json, Value};

use crate::authz::{authorize, Action, Actor};
use crate::entity::*;
use crate::error::{invalid, DomainError, Result};

use super::Cx;

/// Notifications kept per account; older ones go.
pub const KEEP: usize = 200;

/// One notification on its way out.
pub struct Notice {
    pub kind: &'static str,
    pub team: Option<TeamId>,
    /// What the page needs to say it, in its own words and language.
    pub data: Value,
    /// Where it leads: a route of the web interface.
    pub link: String,
}

/// Something waiting for the asker's decision.
#[derive(Debug, Clone)]
pub struct TodoItem {
    /// `registration`, `group`, `invitation` (or, from the HTTP layer, `identity` and `gpu`).
    pub kind: &'static str,
    pub team_id: TeamId,
    pub team: String,
    pub id: i64,
    /// The username asked for, or the project group's label.
    pub name: String,
    /// Who asked: a login or a username.
    pub by: String,
    pub at: Option<i64>,
    pub detail: Value,
    pub link: String,
}

pub struct NoticeService;

/// Browsers an account keeps for its notifications; the oldest goes.
pub const PUSH_KEEP: usize = 10;

/// The push services of the browsers' makers (Chrome, Edge, Firefox, Safari): the server
/// sends to these and nowhere else, so a made-up endpoint cannot point it inside the network.
const PUSH_SERVICES: [&str; 4] = [
    "fcm.googleapis.com",
    "notify.windows.com",
    "push.services.mozilla.com",
    "push.apple.com",
];

impl NoticeService {
    /// The asker's browser shows their notifications from now on (Web Push, DESIGN §2.10):
    /// `p256dh` and `auth` are the browser's keys, `origin` where the page is.
    pub fn subscribe(
        cx: &mut Cx<'_>,
        actor: &Actor,
        endpoint: &str,
        p256dh: &[u8],
        auth: &[u8],
        lang: &str,
        origin: &str,
    ) -> Result<()> {
        let account = actor.account_id.ok_or(DomainError::Unauthenticated)?;
        let host = endpoint
            .strip_prefix("https://")
            .and_then(|rest| rest.split(['/', '?', ':']).next())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let known = PUSH_SERVICES
            .iter()
            .any(|s| host == *s || host.ends_with(&format!(".{s}")));
        if !known || endpoint.len() > 2048 || endpoint.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return invalid("the endpoint is not one of a browser's push service");
        }
        if p256dh.len() != 65 || p256dh[0] != 4 || auth.len() != 16 {
            return invalid("these are not a browser's push keys");
        }
        if !["zh", "en"].contains(&lang) {
            return invalid("the language is zh or en");
        }
        // scheme://host[:port] and nothing after it; plain http only for a local test.
        let host = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://localhost").map(|_| "localhost"));
        let origin_ok = origin.is_empty()
            || (origin.len() <= 200 && host.is_some_and(|h| !h.is_empty() && !h.contains(['/', '#', '?', ' ', '@'])));
        if !origin_ok {
            return invalid("the origin is not a page's");
        }
        cx.store.push_subscribe(
            &PushSubscription {
                account,
                endpoint: endpoint.to_string(),
                p256dh: p256dh.to_vec(),
                auth: auth.to_vec(),
                lang: lang.to_string(),
                origin: origin.trim_end_matches('/').to_string(),
            },
            cx.now,
            PUSH_KEEP,
        )
    }

    /// The asker's browser stops showing their notifications.
    pub fn unsubscribe(cx: &mut Cx<'_>, actor: &Actor, endpoint: &str) -> Result<()> {
        let account = actor.account_id.ok_or(DomainError::Unauthenticated)?;
        cx.store.push_unsubscribe(account, endpoint)
    }

    /// Tells everybody who may decide something that now waits: every account `may` lets
    /// through, by the same checks as the to-do list, but not `asker`.
    pub fn tell_deciders(
        cx: &mut Cx<'_>,
        asker: Option<AccountId>,
        may: &dyn Fn(&Cx<'_>, &Actor) -> bool,
        notice: Notice,
    ) -> Result<()> {
        let mut to = Vec::new();
        for account in cx.store.account_list()? {
            if Some(account.id) == asker {
                continue;
            }
            let actor = super::auth::AuthService::actor_of(&*cx.store, &account)?;
            if may(cx, &actor) {
                to.push(account.id);
            }
        }
        for id in to {
            cx.store
                .notification_insert(id, notice.team, notice.kind, &notice.data, &notice.link, cx.now, KEEP)?;
        }
        Ok(())
    }
}

impl NoticeService {
    /// Tells `to` about something `actor` did, unless it is the same person.
    pub fn send(cx: &mut Cx<'_>, actor: Option<&Actor>, to: Option<AccountId>, notice: Notice) -> Result<()> {
        let Some(to) = to else { return Ok(()) };
        if actor.is_some_and(|a| a.account_id == Some(to)) {
            return Ok(());
        }
        cx.store
            .notification_insert(to, notice.team, notice.kind, &notice.data, &notice.link, cx.now, KEEP)
    }

    /// The account behind a user of a team, if it has one.
    pub fn account_of(cx: &Cx<'_>, user: UserId) -> Result<Option<AccountId>> {
        Ok(cx.store.user_get(user)?.account_id)
    }

    pub fn list(cx: &Cx<'_>, actor: &Actor, limit: usize, before: Option<i64>) -> Result<(Vec<Notification>, u64)> {
        let Some(me) = actor.account_id else {
            return Ok((Vec::new(), 0));
        };
        Ok((
            cx.store.notifications(me, limit.clamp(1, KEEP), before)?,
            cx.store.notifications_unread(me)?,
        ))
    }

    /// Marks some, or all, of the asker's notifications read.
    pub fn read(cx: &mut Cx<'_>, actor: &Actor, ids: Option<&[i64]>) -> Result<u64> {
        let Some(me) = actor.account_id else { return Ok(0) };
        cx.store.notifications_read(me, ids, cx.now)?;
        cx.store.notifications_unread(me)
    }

    /// What waits for the asker's decision, in every team where they may decide.
    pub fn todo(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<TodoItem>> {
        let mut out = Vec::new();
        // Project groups the asker is invited into (DESIGN §2.4): theirs alone to answer.
        for i in super::group::GroupService::my_invitations(cx, actor)? {
            out.push(TodoItem {
                kind: "invitation",
                team_id: i.team.id,
                team: i.team.name.clone(),
                id: i.group.id.0,
                name: if i.group.display_name.is_empty() {
                    i.group.name.as_str().to_string()
                } else {
                    i.group.display_name.clone()
                },
                by: i.by.unwrap_or_default(),
                at: Some(i.at),
                detail: json!({ "group": i.group.name.as_str(), "description": i.group.description }),
                link: format!("/groups/{}", i.group.id.0),
            });
        }
        for team in cx.store.team_list(None)? {
            let scope = cx.scope(team.id)?;
            if authorize(actor, Action::DecideRegistration(scope)).is_ok() {
                for r in cx.store.registration_list(team.id, true)? {
                    out.push(TodoItem {
                        kind: "registration",
                        team_id: team.id,
                        team: team.name.clone(),
                        id: r.id.0,
                        name: r.username.clone(),
                        by: r.login.clone(),
                        at: Some(r.created_at),
                        detail: json!({ "full_name": r.detail.get("full_name") }),
                        link: format!("/teams/{}/registrations", team.id.0),
                    });
                }
            }
            // Drafts of projects sent for approval (DESIGN §2.9).
            if authorize(actor, Action::ApproveGroups(scope)).is_ok() {
                for d in cx.store.drafts_of_team(team.id)? {
                    if d.status != DraftStatus::Submitted {
                        continue;
                    }
                    out.push(TodoItem {
                        kind: "group",
                        team_id: team.id,
                        team: team.name.clone(),
                        id: d.id.0,
                        name: if d.display_name.is_empty() {
                            d.name.clone()
                        } else {
                            d.display_name.clone()
                        },
                        by: cx.store.user_get(d.owner)?.username.as_str().to_string(),
                        at: d.submitted_at,
                        detail: json!({ "description": d.description, "quota": d.quota.unwrap_or(0), "name": d.name,
                                        "volumes": cx.store.draft_volumes(d.id)?.len() }),
                        link: format!("/drafts/{}", d.id.0),
                    });
                }
            }
        }
        Ok(out)
    }
}
