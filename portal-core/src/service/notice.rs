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
use crate::error::Result;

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
    /// `registration` or `group`.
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
            if authorize(actor, Action::ApproveGroups(scope)).is_ok() {
                for g in cx.store.group_list(team.id)? {
                    if g.status != GroupStatus::Pending {
                        continue;
                    }
                    let by = match g.kind {
                        GroupKind::Normal { owner: Some(u) } => cx.store.user_get(u)?.username.as_str().to_string(),
                        _ => String::new(),
                    };
                    let name = if g.display_name.is_empty() {
                        g.name.as_str().to_string()
                    } else {
                        g.display_name.clone()
                    };
                    out.push(TodoItem {
                        kind: "group",
                        team_id: team.id,
                        team: team.name.clone(),
                        id: g.id.0,
                        name,
                        by,
                        at: None,
                        detail: json!({ "description": g.description, "quota": g.quota.unwrap_or(0), "gid": g.gid.0 }),
                        link: format!("/teams/{}/groups", team.id.0),
                    });
                }
            }
        }
        Ok(out)
    }
}
