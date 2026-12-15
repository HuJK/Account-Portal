//! Looking into directories of the NAS (DESIGN §10.10). The server has neither the mount
//! nor root: a question from the web page is handed to the machine that runs
//! `portal-agent jobs`, which waits for one on a held request and answers at once.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use portal_core::authz::{authorize, Action};
use portal_core::entity::*;
use portal_core::service::{Cx, TokenService};
use portal_core::storage::nfs_target;
use portal_core::vo::Gid;
use portal_core::DomainError;
use portal_types::files::{EntryKind, ListOrder, ListReply};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};

use super::{bearer, views, Api, AppRef, Body};

/// Entries one listing describes; a larger directory says how many more there are.
const MAX_ENTRIES: usize = 1000;
/// How long the page waits for the machine's answer.
const PATIENCE: Duration = Duration::from_secs(12);
/// A machine that has not asked for this long is taken to be away.
const AWAY_AFTER: Duration = Duration::from_secs(60);

/// Questions on their way to a machine, and the pages waiting for the answers. Kept in
/// memory: a question nobody answers is dropped when its page gives up.
#[derive(Default)]
pub struct FileDesk {
    next: AtomicU64,
    pending: Mutex<VecDeque<(i64, ListOrder)>>,
    waiting: Mutex<HashMap<u64, oneshot::Sender<ListReply>>>,
    asked: Notify,
    /// When a machine of each team last waited for questions.
    seen: Mutex<HashMap<i64, Instant>>,
}

impl FileDesk {
    fn online(&self, team: TeamId) -> bool {
        self.seen
            .lock()
            .unwrap()
            .get(&team.0)
            .is_some_and(|t| t.elapsed() < AWAY_AFTER)
    }

    async fn ask(&self, team: TeamId, mut order: ListOrder) -> Option<ListReply> {
        order.id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let id = order.id;
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap().insert(id, tx);
        self.pending.lock().unwrap().push_back((team.0, order));
        self.asked.notify_waiters();
        let reply = tokio::time::timeout(PATIENCE, rx).await.ok().and_then(Result::ok);
        if reply.is_none() {
            self.waiting.lock().unwrap().remove(&id);
            self.pending.lock().unwrap().retain(|(_, o)| o.id != id);
        }
        reply
    }

    /// The next question for a machine of `team`, waiting up to `wait` for one.
    async fn claim(&self, team: TeamId, wait: Duration) -> Option<ListOrder> {
        let until = Instant::now() + wait;
        loop {
            self.seen.lock().unwrap().insert(team.0, Instant::now());
            // Listening before looking: a question asked in between is not missed.
            let asked = self.asked.notified();
            tokio::pin!(asked);
            asked.as_mut().enable();
            {
                let mut pending = self.pending.lock().unwrap();
                if let Some(at) = pending.iter().position(|(t, _)| *t == team.0) {
                    return pending.remove(at).map(|(_, o)| o);
                }
            }
            let left = until.checked_duration_since(Instant::now())?;
            tokio::time::timeout(left, asked).await.ok()?;
        }
    }

    fn answer(&self, id: u64, reply: ListReply) -> bool {
        match self.waiting.lock().unwrap().remove(&id) {
            Some(tx) => tx.send(reply).is_ok(),
            None => false,
        }
    }
}

fn parts(path: &str) -> Vec<&str> {
    path.split('/').filter(|p| !p.is_empty()).collect()
}

#[derive(Deserialize)]
pub struct ListQuery {
    /// Relative to the mount point; left out or empty: the mount point itself.
    #[serde(default)]
    path: String,
}

fn unavailable(code: &str, message: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": message, "code": code })),
    )
        .into_response()
}

/// What is in a directory of a mount point, as the asker could list it on a node; a team
/// admin sees everything. Directories that are volumes or storages say so.
pub async fn list(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(mount): Path<i64>,
    Query(q): Query<ListQuery>,
) -> Api<Response> {
    let rel = q.path.clone();
    let (mount, order, admin) = app
        .read_as(&headers, move |cx, who| {
            let mount = portal_core::service::MountService::get_for(cx, &who.actor, MountId(mount))?;
            let scope = cx.scope(mount.team_id)?;
            authorize(&who.actor, Action::ViewTeam(scope))?;
            let admin = authorize(&who.actor, Action::ManageGroups(scope)).is_ok();
            // With whose eyes: the asker's own uid and groups on the machines.
            let (uid, gids) = if admin {
                (None, Vec::new())
            } else {
                let me = who.actor.user_in(mount.team_id).ok_or(DomainError::Forbidden)?;
                let user = cx.store.user_get(me)?;
                let mut gids = vec![user.gid.0, user.uid.0];
                for g in &who.actor.member_of {
                    let g = cx.store.group_get(*g)?;
                    if g.team_id == mount.team_id {
                        gids.push(g.gid.0);
                    }
                }
                gids.sort_unstable();
                gids.dedup();
                (Some(user.uid.0), gids)
            };
            // Spelled the canonical way, and never out of the mount point.
            let target = nfs_target(&mount.nfs_host, &mount.nfs_path, &rel)?;
            let nfs_path = target
                .split_once(":/")
                .map(|(_, p)| format!("/{p}"))
                .unwrap_or_default();
            let order = ListOrder {
                id: 0,
                nfs_host: mount.nfs_host.clone(),
                nfs_path,
                uid,
                gids,
                limit: MAX_ENTRIES,
            };
            Ok((mount, order, admin))
        })
        .await?;
    let team = mount.team_id;
    if !app.files.online(team) {
        return Ok(unavailable(
            "offline",
            "no machine is answering for the NAS: portal-agent jobs is not running, or cannot reach the portal",
        ));
    }
    let asked = order.clone();
    let Some(reply) = app.files.ask(team, order).await else {
        return Ok(unavailable(
            "timeout",
            "the machine that looks into the NAS did not answer in time",
        ));
    };
    let body = app.read(move |cx| describe(cx, &mount, &asked, admin, reply)).await?;
    Ok(Json(body).into_response())
}

/// The machine's answer with what the portal knows: which directories are storages and
/// volumes, and the names behind the uids and gids.
fn describe(
    cx: &Cx<'_>,
    mount: &MountPoint,
    asked: &ListOrder,
    admin: bool,
    reply: ListReply,
) -> Result<Value, DomainError> {
    let here = parts(&asked.nfs_path);
    let storages: Vec<Storage> = cx
        .store
        .storage_list(mount.team_id)?
        .into_iter()
        .filter(|s| s.nfs_host == mount.nfs_host)
        .collect();
    // The storage this directory is in, or is.
    let inside = storages.iter().find(|s| here.starts_with(&parts(&s.nfs_path)));
    let within = inside.map(|s| here[parts(&s.nfs_path).len()..].join("/"));
    let volume_at = |storage: &Storage, path: &str| -> Result<Option<Value>, DomainError> {
        Ok(match cx.store.volume_find_by_path(storage.id, path)? {
            Some(v) => {
                let label = match v.group {
                    Some(g) => {
                        let g = cx.store.group_get(g)?;
                        Some(if g.display_name.is_empty() {
                            g.name.as_str().to_string()
                        } else {
                            g.display_name
                        })
                    }
                    None => None,
                };
                Some(
                    json!({ "id": v.id.0, "name": v.name, "group_id": v.group.map(|g| g.0), "group_label": label,
                             "archived": v.is_archived() }),
                )
            }
            None => None,
        })
    };
    let users: BTreeMap<u32, String> = cx
        .store
        .user_list(mount.team_id)?
        .into_iter()
        .map(|u| (u.uid.0, u.username.as_str().to_string()))
        .collect();
    let mut groups: BTreeMap<u32, Option<String>> = BTreeMap::new();
    let mut entries = Vec::with_capacity(reply.entries.len());
    for e in &reply.entries {
        let group = match groups.get(&e.gid) {
            Some(g) => g.clone(),
            None => {
                let g = cx.store.group_find_by_gid(mount.team_id, Gid(e.gid))?.map(|g| {
                    if g.display_name.is_empty() {
                        g.name.as_str().to_string()
                    } else {
                        g.display_name
                    }
                });
                groups.insert(e.gid, g.clone());
                g
            }
        };
        let mut row = json!({ "name": e.name, "kind": e.kind, "size": e.size, "mtime": e.mtime,
                              "uid": e.uid, "gid": e.gid, "mode": e.mode,
                              "owner": users.get(&e.uid), "group": group });
        if e.kind == EntryKind::Dir {
            match (inside, &within) {
                (Some(s), Some(rel)) => {
                    let path = if rel.is_empty() {
                        e.name.clone()
                    } else {
                        format!("{rel}/{}", e.name)
                    };
                    row["volume"] = json!(volume_at(s, &path)?);
                }
                _ => {
                    let mut child = here.clone();
                    child.push(&e.name);
                    row["storage"] = json!(storages
                        .iter()
                        .find(|s| parts(&s.nfs_path) == child)
                        .map(|s| json!({ "id": s.id.0, "name": s.name })));
                }
            }
        }
        entries.push(row);
    }
    let volume = match (inside, &within) {
        (Some(s), Some(rel)) if !rel.is_empty() => volume_at(s, rel)?,
        _ => None,
    };
    Ok(json!({
        "mount": views::mount_point(mount),
        "path": here[parts(&mount.nfs_path).len()..].join("/"),
        "nfs_path": asked.nfs_path,
        // Inside a storage the portal manages the directories; elsewhere it only looks.
        "zone": if inside.is_some() { "managed" } else { "unmanaged" },
        "storage": inside.map(|s| json!({ "id": s.id.0, "name": s.name, "nfs_path": s.nfs_path })),
        // The storages in this mount point: where something from here can be moved to.
        "covered": storages
            .iter()
            .filter(|s| {
                let (share, root) = (parts(&mount.nfs_path), parts(&s.nfs_path));
                share.len() < root.len() && root.starts_with(&share)
            })
            .map(|s| json!({ "id": s.id.0, "name": s.name }))
            .collect::<Vec<_>>(),
        "volume": volume,
        "entries": entries,
        "total": reply.total,
        "truncated": reply.total > reply.entries.len() as u64,
        "me": { "uid": asked.uid, "admin": admin },
        "code": reply.code,
        "message": reply.message,
    }))
}

// ---- the machine's side ----------------------------------------------------------------------

#[derive(Deserialize)]
pub struct ClaimQuery {
    /// Seconds to keep the request open while there is nothing to ask.
    wait: Option<u64>,
}

async fn machine(app: &AppRef, headers: &HeaderMap) -> Result<MachineToken, super::ApiError> {
    let token = bearer(headers);
    app.read(move |cx| {
        let token = token.ok_or(DomainError::Unauthenticated)?;
        let machine = TokenService::verify(&*cx.store, &token)?;
        if machine.resource_id.is_some() {
            return Err(DomainError::Forbidden);
        }
        Ok(machine)
    })
    .await
}

/// A directory to list, as soon as somebody asks; 204 when nobody did.
pub async fn claim(State(app): State<AppRef>, headers: HeaderMap, Query(q): Query<ClaimQuery>) -> Api<Response> {
    let machine = machine(&app, &headers).await?;
    let wait = Duration::from_secs(q.wait.unwrap_or(0).min(50));
    Ok(match app.files.claim(machine.team_id, wait).await {
        Some(order) => Json(order).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

pub async fn answer(
    State(app): State<AppRef>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Body(reply): Body<ListReply>,
) -> Api<StatusCode> {
    machine(&app, &headers).await?;
    // The page may have given up in the meantime; that is no error of the machine's.
    app.files.answer(id, reply);
    Ok(StatusCode::NO_CONTENT)
}
