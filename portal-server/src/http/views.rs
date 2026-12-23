//! JSON shapes of the Management API. Which fields a caller gets is decided here, next to
//! the fields themselves.

use portal_core::entity::*;
use portal_core::service::GroupDetail;
use portal_core::storage::Access;
use portal_core::vo::{IdRange, RangeSet};
use serde_json::{json, Value};

pub fn account(a: &Account) -> Value {
    json!({ "id": a.id.0, "login": a.login, "display_name": a.display_name,
            "is_system_admin": a.is_system_admin, "disabled_at": a.disabled_at })
}

pub fn accounts(list: &[Account]) -> Value {
    Value::Array(list.iter().map(account).collect())
}

pub fn org(o: &Org) -> Value {
    json!({ "id": o.id.0, "name": o.name })
}

fn pairs(r: &[IdRange]) -> Vec<(u32, u32)> {
    r.iter().map(|r| (r.lo(), r.hi())).collect()
}

/// `admin` adds what only those who run the team need: the invitation code.
pub fn team(t: &Team, ranges: Option<&RangeSet>, admin: bool) -> Value {
    let mut v = json!({
        "id": t.id.0, "org_id": t.org_id.0, "name": t.name, "serial": t.serial,
        "home_pattern": t.home_pattern, "default_shell": t.default_shell,
        "home_nfs": t.home_nfs, "home_skel": t.home_skel, "home_mode": t.home_mode,
        "registration_mode": format!("{:?}", t.registration_mode).to_lowercase(),
        "max_owned_groups": t.max_owned_groups, "max_groups_per_user": t.max_groups_per_user,
        "group_approval": t.group_approval, "project_notes": t.project_notes,
        "gpu_rules": t.gpu_rules.to_json(),
        "everyone_group": t.everyone_group.map(|g| g.0),
    });
    if let Some(r) = ranges {
        v["uid_ranges"] = json!(pairs(r.uid_ranges()));
        v["gid_ranges"] = json!(pairs(r.gid_ranges()));
    }
    if admin {
        v["registration_code"] = json!(t.registration_code);
    }
    v
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Detail {
    /// What `/etc/passwd` on any node shows anyway.
    Public,
    /// The user's own record: contact data and keys, no admin notes.
    Own,
    /// Team admin and above.
    Admin,
}

pub fn user(u: &User, detail: Detail) -> Value {
    let mut v = json!({
        "id": u.id.0, "team_id": u.team_id.0, "username": u.username.as_str(),
        "uid": u.uid.0, "gid": u.gid.0, "full_name": u.profile.full_name,
    });
    if detail >= Detail::Own {
        v["account_id"] = json!(u.account_id.map(|a| a.0));
        v["locked"] = json!(u.locked);
        // Locked on the machines all the same while its account is disabled (DESIGN §2.1).
        v["account_disabled"] = json!(u.account_disabled);
        v["home"] = json!(u.home);
        v["shell"] = json!(u.shell);
        // Whether a password is set; the hash itself never leaves through this API.
        v["has_password"] = json!(!u.crypt_hash.is_locked());
        v["password_changed_at"] = json!(u.password_changed_at);
        v["student_id"] = json!(u.profile.student_id);
        v["email"] = json!(u.profile.email);
        v["phone"] = json!(u.profile.phone);
        v["extra"] = u.profile.extra.clone();
        v["host_groups"] = json!(u.host_groups.iter().map(|h| h.as_str()).collect::<Vec<_>>());
    }
    if detail == Detail::Admin {
        v["admin_extra"] = u.admin_extra.clone();
    }
    v
}

pub fn group(g: &Group) -> Value {
    let (kind, owner) = match g.kind {
        GroupKind::User { user_id } => ("user", Some(user_id.0)),
        GroupKind::Everyone => ("everyone", None),
        GroupKind::Normal { owner } => ("normal", owner.map(|o| o.0)),
    };
    json!({ "id": g.id.0, "team_id": g.team_id.0, "name": g.name.as_str(), "display_name": g.display_name,
            "visibility": g.visibility.as_str(),
            "gid": g.gid.0, "kind": kind, "owner_user_id": owner,
            "status": g.status.as_str(), "status_reason": g.status_reason,
            // 0: no limit
            "description": g.description, "quota": g.quota.unwrap_or(0),
            "parent_id": g.parent.map(|p| p.0) })
}

pub fn group_detail(d: &GroupDetail) -> Value {
    let mut v = group(&d.group);
    v["owner"] = json!(d.owner);
    v["admins"] = json!(d.admins);
    v["members"] = json!(d.members);
    v["planners"] = json!(d.planners);
    v["invited"] = json!(d.invited);
    v["all_members"] = json!(d.all_members);
    v["parent"] = d.parent.as_ref().map(group).unwrap_or(Value::Null);
    v["subgroups"] = json!(d.subgroups.iter().map(group).collect::<Vec<_>>());
    v
}

pub fn ssh_key(k: &SshKey) -> Value {
    json!({ "id": k.id, "key": k.key, "comment": k.comment })
}

pub fn token(t: &MachineToken) -> Value {
    json!({ "id": t.id.0, "team_id": t.team_id.0, "storage_id": t.resource_id.map(|r| r.0),
            "name": t.name, "last_used_at": t.last_used_at, "revoked_at": t.revoked_at })
}

pub fn storage(s: &Storage) -> Value {
    json!({ "id": s.id.0, "team_id": s.team_id.0, "name": s.name,
            "nfs_host": s.nfs_host, "nfs_path": s.nfs_path, "server_path": s.server_path,
            "child_policy": s.child_policy.as_str(), "child_template": s.child_template })
}

pub fn mount_point(m: &MountPoint) -> Value {
    json!({ "id": m.id.0, "team_id": m.team_id.0, "nfs_host": m.nfs_host, "nfs_path": m.nfs_path,
            "identity": m.identity.map(|i| i.0),
            "dataset": m.dataset, "quota_mode": m.quota_mode.as_str(),
            "quota_user_default": m.quota_user_default, "quota_group_default": m.quota_group_default,
            "quota_users": m.quota_users, "quota_projects": m.quota_projects, "quota_user_groups": m.quota_user_groups,
            "quota_seen_at": m.quota_seen_at, "quota_problem": m.quota_problem,
            "space": m.space.map(|s| json!({ "used": s.used, "available": s.available, "snapshots": s.snapshots })) })
}

pub fn volume(v: &Volume) -> Value {
    json!({
        "id": v.id.0, "storage_id": v.storage.0, "group_id": v.group.map(|g| g.0),
        "parent_id": v.parent.map(|p| p.0), "template": v.template, "name": v.name, "path": v.path,
        "group_mode": v.group_mode.as_str(), "other_mode": v.other_mode.as_str(),
        "child_policy": v.child_policy.as_str(), "child_owner": v.child_owner.as_str(),
        "child_template": v.child_template,
        "archived_at": v.archived_at, "created_by": v.created_by.map(|u| u.0), "trash_bytes": v.trash_bytes,
    })
}

pub fn job(j: &Job) -> Value {
    json!({
        "id": j.id.0, "volume_id": j.volume.0, "kind": j.kind.as_str(), "source": j.source,
        "mode": j.mode.map(|m| m.as_str()), "owner_uid": j.owner_uid, "then_repair": j.then_repair, "status": j.status.as_str(),
        "cancel_requested": j.cancel_requested, "scanned": j.scanned, "changed": j.changed,
        "problems": j.problems, "message": j.message, "created_at": j.created_at,
        "started_at": j.started_at, "heartbeat_at": j.heartbeat_at, "finished_at": j.finished_at,
        "target": j.target,
    })
}

pub fn access(a: Access) -> &'static str {
    match a {
        Access::None => "none",
        Access::ReadOnly => "ro",
        Access::ReadWrite => "rw",
    }
}

pub fn audit(e: &AuditEntry) -> Value {
    json!({ "id": e.id, "at": e.at, "account_id": e.account_id.map(|a| a.0),
            "org_id": e.org_id.map(|o| o.0), "team_id": e.team_id.map(|t| t.0),
            "action": e.action, "target": e.target, "detail": e.detail })
}
