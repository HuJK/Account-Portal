//! Home directories made when a user is made (DESIGN §6.4).
//!
//! The database marks a new user's home `pending` when the team says where homes go; the
//! machine that runs `portal-agent jobs` asks for those, makes each one that is missing,
//! copies the template in, gives it to the user and reports. One that is there is left
//! alone. An admin may ask for a user's home again (after a failure, or for a user from
//! before).

use portal_types::homes::{HomeOrder, HomeReport, HomesOrder};
use serde_json::json;

use crate::authz::{authorize, Action, Actor};
use crate::entity::*;
use crate::error::{invalid, DomainError, Result};
use crate::ports::Store;

use super::{AuditScope, Cx};

pub struct HomeService;

impl HomeService {
    /// The name a user's home has in the team's home directory on the NAS: what their home
    /// (their own, or the team's pattern) has after the pattern's part before `{username}`.
    pub fn dir_of(team: &Team, username: &str, own: Option<&str>) -> Option<String> {
        let (prefix, _) = team.home_pattern.split_once("{username}")?;
        if !prefix.ends_with('/') {
            return None;
        }
        let home = match own {
            Some(h) => h.to_string(),
            None => team.home_pattern.replace("{username}", username),
        };
        let rest = home.strip_prefix(prefix)?.trim_end_matches('/');
        let ok = !rest.is_empty()
            && !rest.contains('/')
            && rest != "."
            && rest != ".."
            && !rest.chars().any(char::is_control);
        ok.then(|| rest.to_string())
    }

    /// What the machine is to make for the team.
    pub fn order(store: &dyn Store, team: TeamId) -> Result<HomesOrder> {
        let team = store.team_get(team)?;
        let Some((host, path)) = team.home_nfs.as_deref().and_then(|n| n.split_once(':')) else {
            return Ok(HomesOrder::default());
        };
        let mut homes = Vec::new();
        for p in store.homes_pending(team.id)? {
            if let Some(dir) = Self::dir_of(&team, &p.username, p.home.as_deref()) {
                homes.push(HomeOrder {
                    user_id: p.user.0,
                    username: p.username,
                    dir,
                    uid: p.uid,
                    gid: p.gid,
                });
            }
        }
        Ok(HomesOrder {
            nfs_host: host.to_string(),
            nfs_path: path.to_string(),
            skel: team.home_skel.clone(),
            mode: team.home_mode.clone(),
            homes,
        })
    }

    /// What the machine did with one home.
    pub fn report(cx: &mut Cx<'_>, machine: &MachineToken, user: UserId, report: &HomeReport) -> Result<()> {
        let u = cx.store.user_get(user)?;
        if u.team_id != machine.team_id {
            return Err(DomainError::NotFound(format!("user {}", user.0)));
        }
        if cx.store.home_state(user)?.0.as_deref() != Some("pending") {
            return Ok(());
        }
        let message: String = report.message.chars().take(500).collect();
        let (state, message) = match (report.ok, report.existed) {
            (true, true) => ("done", "it was there already and was left alone".to_string()),
            (true, false) => ("done", String::new()),
            (false, _) => ("failed", message),
        };
        cx.store.home_set_state(user, Some(state), &message)
    }

    /// Asks for a user's home again: made if it is missing, left alone if it is there.
    pub fn request(cx: &mut Cx<'_>, actor: &Actor, user: UserId) -> Result<(Option<String>, String)> {
        let u = cx.store.user_get(user)?;
        let team = cx.store.team_get(u.team_id)?;
        let scope = cx.scope(team.id)?;
        authorize(actor, Action::ManageUsers(scope))?;
        if team.home_nfs.is_none() {
            return invalid("this team makes no homes: say where they go in the team's settings first");
        }
        if Self::dir_of(&team, u.username.as_str(), u.home.as_deref()).is_none() {
            return invalid("this user's home is not in the team's home directory");
        }
        cx.store.home_set_state(user, Some("pending"), "")?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "user.home",
            format!("team:{}/user:{}", team.name, u.username.as_str()),
            json!({}),
        )?;
        cx.store.home_state(user)
    }
}
