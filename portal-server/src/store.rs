//! The SQLite implementation of [`portal_core::ports::Store`] (work item REPO-01).
//!
//! One `SqliteStore` wraps one connection inside one transaction; `db::Db` decides which.
//! Constraint and trigger failures are the database's backstop for rules the services
//! check first (DESIGN §9.3), so they are mapped to the same error kinds.

use std::collections::BTreeSet;

use portal_core::entity::*;
use portal_core::gpu_rules::GpuRules;
use portal_core::ports::*;
use portal_core::storage::{OtherMode, Rw, TemplateSpec};
use portal_core::tag::Tags;
use portal_core::vo::{CryptHash, Gid, GroupName, IdRange, RangeSet, Uid, Username};
use portal_core::DomainError;
use portal_types::storage::Visibility;
use portal_types::HostGroup;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, ErrorCode, OptionalExtension, Row};

type Result<T> = std::result::Result<T, DomainError>;

pub struct SqliteStore<'c> {
    conn: &'c Connection,
}

impl<'c> SqliteStore<'c> {
    pub fn new(conn: &'c Connection) -> Self {
        Self { conn }
    }
}

/// SQLite extended result codes of constraint failures.
const UNIQUE: i32 = 2067;
const PRIMARY_KEY: i32 = 1555;
const FOREIGN_KEY: i32 = 787;

fn db(e: rusqlite::Error) -> DomainError {
    match &e {
        rusqlite::Error::QueryReturnedNoRows => DomainError::NotFound("no such row".into()),
        rusqlite::Error::SqliteFailure(code, msg) if code.code == ErrorCode::ConstraintViolation => {
            let msg = msg.clone().unwrap_or_default();
            match code.extended_code {
                UNIQUE | PRIMARY_KEY => DomainError::Conflict(format!("already exists ({msg})")),
                FOREIGN_KEY => DomainError::Conflict("still referenced by other records".into()),
                // CHECK, NOT NULL and RAISE(ABORT) from the triggers of DESIGN §7.3
                _ => DomainError::Invalid(msg),
            }
        }
        _ => DomainError::Internal(e.to_string()),
    }
}

fn missing(what: &str, id: i64) -> impl FnOnce(rusqlite::Error) -> DomainError + '_ {
    move |e| match e {
        rusqlite::Error::QueryReturnedNoRows => DomainError::NotFound(format!("{what} {id}")),
        e => db(e),
    }
}

/// A stored value that no longer passes its own validation: a bug or a hand edit.
fn corrupt(what: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        format!("stored {what} is not valid").into(),
    )
}

fn json(text: String) -> serde_json::Value {
    serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}))
}

/// `below(g)`: the group `?1` and every group below it (DESIGN §2.12), walked down from it
/// rather than read from the view, which would work out the whole tree.
const BELOW: &str = "WITH RECURSIVE below(g) AS (SELECT ?1 \
                     UNION SELECT p.group_id FROM group_parents p JOIN below ON p.parent_id = below.g)";
/// `above(g)`: the groups user `?1` is in and every group above those.
const ABOVE: &str = "WITH RECURSIVE above(g) AS (SELECT group_id FROM group_members WHERE user_id = ?1 \
                     UNION SELECT p.parent_id FROM group_parents p JOIN above ON p.group_id = above.g)";

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

// ---- row mappers ------------------------------------------------------------------------

const TEAM: &str = "id, org_id, name, serial, home_pattern, default_shell, registration_mode, registration_code, \
                    max_owned_groups, max_groups_per_user, group_approval, home_nfs, home_skel, home_mode, \
                    project_notes, gpu_rules, everyone_group_id";

fn team(r: &Row<'_>) -> rusqlite::Result<Team> {
    let mode: String = r.get(6)?;
    Ok(Team {
        id: TeamId(r.get(0)?),
        org_id: OrgId(r.get(1)?),
        name: r.get(2)?,
        serial: r.get::<_, i64>(3)? as u64,
        home_pattern: r.get(4)?,
        default_shell: r.get(5)?,
        registration_mode: match mode.as_str() {
            "closed" => RegistrationMode::Closed,
            "approval" => RegistrationMode::Approval,
            "open" => RegistrationMode::Open,
            _ => return Err(corrupt("registration_mode")),
        },
        registration_code: r.get(7)?,
        max_owned_groups: r.get(8)?,
        max_groups_per_user: r.get(9)?,
        group_approval: r.get(10)?,
        home_nfs: r.get(11)?,
        home_skel: r.get(12)?,
        project_notes: serde_json::from_str(&r.get::<_, String>(14)?).unwrap_or_default(),
        home_mode: r.get(13)?,
        gpu_rules: GpuRules::from_json(&r.get::<_, String>(15)?).ok_or_else(|| corrupt("team gpu_rules"))?,
        everyone_group: r.get::<_, Option<i64>>(16)?.map(GroupId),
    })
}

const ACCOUNT: &str = "a.id, a.login, a.password_hash, a.display_name, a.is_system_admin, a.disabled_at";

fn account(r: &Row<'_>) -> rusqlite::Result<Account> {
    Ok(Account {
        id: AccountId(r.get(0)?),
        login: r.get(1)?,
        password_hash: CryptHash::parse(r.get::<_, String>(2)?).map_err(|_| corrupt("password hash"))?,
        display_name: r.get(3)?,
        is_system_admin: r.get(4)?,
        disabled_at: r.get(5)?,
    })
}

const USER: &str = "u.id, u.team_id, u.account_id, u.username, u.uid, u.gid, u.crypt_hash, u.locked, u.home, u.shell, \
                    u.password_changed_at, u.full_name, u.student_id, u.email, u.phone, u.extra, u.admin_extra, \
                    (SELECT group_concat(key) FROM user_host_groups h WHERE h.user_id = u.id), \
                    (SELECT x.disabled_at IS NOT NULL FROM accounts x WHERE x.id = u.account_id)";

fn user(r: &Row<'_>) -> rusqlite::Result<User> {
    let host_groups: Option<String> = r.get(17)?;
    Ok(User {
        id: UserId(r.get(0)?),
        team_id: TeamId(r.get(1)?),
        account_id: r.get::<_, Option<i64>>(2)?.map(AccountId),
        username: Username::new(r.get::<_, String>(3)?).map_err(|_| corrupt("username"))?,
        uid: Uid(r.get(4)?),
        gid: Gid(r.get(5)?),
        crypt_hash: CryptHash::parse(r.get::<_, String>(6)?).map_err(|_| corrupt("crypt hash"))?,
        locked: r.get(7)?,
        home: r.get(8)?,
        shell: r.get(9)?,
        password_changed_at: r.get(10)?,
        profile: Profile {
            full_name: r.get(11)?,
            student_id: r.get(12)?,
            email: r.get(13)?,
            phone: r.get(14)?,
            extra: json(r.get(15)?),
        },
        admin_extra: json(r.get(16)?),
        host_groups: host_groups
            .unwrap_or_default()
            .split(',')
            .filter_map(|k| match k {
                "docker" => Some(HostGroup::Docker),
                "sudo" => Some(HostGroup::Sudo),
                _ => None,
            })
            .collect(),
        account_disabled: r.get::<_, Option<bool>>(18)?.unwrap_or(false),
    })
}

// The last one tells team-everyone, which the database keeps as a normal group its team names.
const GROUP: &str = "id, team_id, name, gid, kind, user_id, owner_user_id, display_name, visibility, status, \
                     status_reason, description, quota_bytes, \
                     EXISTS (SELECT 1 FROM teams WHERE teams.everyone_group_id = groups.id), \
                     (SELECT parent_id FROM group_parents WHERE group_parents.group_id = groups.id)";

fn group(r: &Row<'_>) -> rusqlite::Result<Group> {
    let kind: String = r.get(4)?;
    Ok(Group {
        id: GroupId(r.get(0)?),
        team_id: TeamId(r.get(1)?),
        name: GroupName::new(r.get::<_, String>(2)?).map_err(|_| corrupt("group name"))?,
        display_name: r.get(7)?,
        visibility: Visibility::parse(&r.get::<_, String>(8)?).ok_or_else(|| corrupt("group visibility"))?,
        gid: Gid(r.get(3)?),
        kind: match (kind.as_str(), r.get::<_, Option<i64>>(5)?, r.get::<_, bool>(13)?) {
            ("user", Some(u), false) => GroupKind::User { user_id: UserId(u) },
            ("normal", None, true) => GroupKind::Everyone,
            ("normal", None, false) => GroupKind::Normal {
                owner: r.get::<_, Option<i64>>(6)?.map(UserId),
            },
            _ => return Err(corrupt("group kind")),
        },
        status: match r.get::<_, String>(9)?.as_str() {
            "active" => GroupStatus::Active,
            "pending" => GroupStatus::Pending,
            "rejected" => GroupStatus::Rejected,
            _ => return Err(corrupt("group status")),
        },
        status_reason: r.get(10)?,
        description: r.get(11)?,
        quota: r.get::<_, Option<i64>>(12)?.map(|b| b.max(0) as u64),
        parent: r.get::<_, Option<i64>>(14)?.map(GroupId),
    })
}

const TOKEN: &str = "id, team_id, resource_id, name, last_used_at, revoked_at";

fn token(r: &Row<'_>) -> rusqlite::Result<MachineToken> {
    Ok(MachineToken {
        id: TokenId(r.get(0)?),
        team_id: TeamId(r.get(1)?),
        resource_id: r.get::<_, Option<i64>>(2)?.map(ResourceId),
        name: r.get(3)?,
        last_used_at: r.get(4)?,
        revoked_at: r.get(5)?,
    })
}

const STORAGE: &str = "SELECT r.id, t.org_id, r.team_id, r.name, r.meta FROM resources r \
                       JOIN teams t ON t.id = r.team_id WHERE r.kind = 'storage'";

fn storage(r: &Row<'_>) -> rusqlite::Result<Storage> {
    let meta = json(r.get(4)?);
    let text = |k: &str| meta.get(k).and_then(|v| v.as_str());
    let field = |k: &str| text(k).unwrap_or_default().to_string();
    Ok(Storage {
        id: ResourceId(r.get(0)?),
        org_id: OrgId(r.get(1)?),
        team_id: TeamId(r.get(2)?),
        name: r.get(3)?,
        nfs_host: field("nfs_host"),
        nfs_path: field("nfs_path"),
        server_path: text("server_path").map(str::to_string),
        child_policy: match text("child_policy") {
            Some(p) => policy(p)?,
            None => ChildPolicy::Managers,
        },
        child_template: text("child_template").map(str::to_string),
    })
}

fn storage_meta(s: &Storage) -> String {
    serde_json::json!({ "nfs_host": s.nfs_host, "nfs_path": s.nfs_path, "server_path": s.server_path,
                        "child_policy": s.child_policy.as_str(), "child_template": s.child_template })
    .to_string()
}

const VOLUME: &str = "id, resource_id, group_id, parent_id, template, name, path, group_mode, other_mode, \
                      child_policy, child_owner, child_template, created_by, archived_at, trash_bytes";

fn rw(s: &str) -> rusqlite::Result<Rw> {
    match s {
        "ro" => Ok(Rw::Ro),
        "rw" => Ok(Rw::Rw),
        _ => Err(corrupt("group_mode")),
    }
}

fn other(s: &str) -> rusqlite::Result<OtherMode> {
    match s {
        "none" => Ok(OtherMode::None),
        "ro" => Ok(OtherMode::Ro),
        "rw" => Ok(OtherMode::Rw),
        _ => Err(corrupt("other_mode")),
    }
}

fn policy(s: &str) -> rusqlite::Result<ChildPolicy> {
    match s {
        "managers" => Ok(ChildPolicy::Managers),
        "members" => Ok(ChildPolicy::Members),
        "everyone" => Ok(ChildPolicy::Everyone),
        _ => Err(corrupt("child_policy")),
    }
}

fn volume(r: &Row<'_>) -> rusqlite::Result<Volume> {
    Ok(Volume {
        id: VolumeId(r.get(0)?),
        storage: ResourceId(r.get(1)?),
        group: r.get::<_, Option<i64>>(2)?.map(GroupId),
        parent: r.get::<_, Option<i64>>(3)?.map(VolumeId),
        template: r.get(4)?,
        name: r.get(5)?,
        path: r.get(6)?,
        group_mode: rw(&r.get::<_, String>(7)?)?,
        other_mode: other(&r.get::<_, String>(8)?)?,
        child_policy: policy(&r.get::<_, String>(9)?)?,
        child_owner: match r.get::<_, String>(10)?.as_str() {
            "project" => ChildOwner::Project,
            "creator" => ChildOwner::Creator,
            _ => return Err(corrupt("child_owner")),
        },
        child_template: r.get(11)?,
        created_by: r.get::<_, Option<i64>>(12)?.map(UserId),
        archived_at: r.get(13)?,
        trash_bytes: r.get::<_, Option<i64>>(14)?.map(|b| b.max(0) as u64),
    })
}

const MOUNT: &str = "id, team_id, nfs_host, nfs_path, dataset, quota_mode, quota_user_default, quota_group_default, \
                     quota_seen_at, quota_problem, quota_users, quota_projects, quota_user_groups, \
                     space_used, space_available, space_snapshots, identity_id";

fn mount_point(r: &Row<'_>) -> rusqlite::Result<MountPoint> {
    let bytes = |v: Option<i64>| v.map(|b| b.max(0) as u64);
    Ok(MountPoint {
        id: MountId(r.get(0)?),
        team_id: TeamId(r.get(1)?),
        nfs_host: r.get(2)?,
        nfs_path: r.get(3)?,
        dataset: r.get(4)?,
        quota_mode: match r.get::<_, String>(5)?.as_str() {
            "off" => QuotaMode::Off,
            "observe" => QuotaMode::Observe,
            "enforce" => QuotaMode::Enforce,
            _ => return Err(corrupt("quota_mode")),
        },
        quota_user_default: bytes(r.get(6)?),
        quota_group_default: bytes(r.get(7)?),
        quota_seen_at: r.get(8)?,
        quota_problem: r.get(9)?,
        quota_users: r.get(10)?,
        quota_projects: r.get(11)?,
        quota_user_groups: r.get(12)?,
        space: match (bytes(r.get(13)?), bytes(r.get(14)?)) {
            (Some(used), Some(available)) => Some(portal_types::quota::DatasetSpace {
                used,
                available,
                snapshots: bytes(r.get(15)?).unwrap_or(0),
            }),
            _ => None,
        },
        identity: r.get::<_, Option<i64>>(16)?.map(IdentityId),
    })
}

const DRAFT: &str = "id, team_id, owner_user_id, account_id, name, display_name, visibility, description, \
                     quota_bytes, members, status, reason, created_at, submitted_at";

fn draft(r: &Row<'_>) -> rusqlite::Result<Draft> {
    let members: Vec<i64> = serde_json::from_str(&r.get::<_, String>(9)?).map_err(|_| corrupt("draft members"))?;
    Ok(Draft {
        id: DraftId(r.get(0)?),
        team_id: TeamId(r.get(1)?),
        owner: UserId(r.get(2)?),
        account: r.get::<_, Option<i64>>(3)?.map(AccountId),
        name: r.get(4)?,
        display_name: r.get(5)?,
        visibility: Visibility::parse(&r.get::<_, String>(6)?).ok_or_else(|| corrupt("draft visibility"))?,
        description: r.get(7)?,
        quota: r.get::<_, Option<i64>>(8)?.map(|b| b.max(0) as u64),
        members: members.into_iter().map(UserId).collect(),
        status: match r.get::<_, String>(10)?.as_str() {
            "draft" => DraftStatus::Draft,
            "submitted" => DraftStatus::Submitted,
            "rejected" => DraftStatus::Rejected,
            _ => return Err(corrupt("draft status")),
        },
        reason: r.get(11)?,
        created_at: r.get(12)?,
        submitted_at: r.get(13)?,
    })
}

fn draft_volume(r: &Row<'_>) -> rusqlite::Result<DraftVolume> {
    Ok(DraftVolume {
        id: r.get(0)?,
        draft: DraftId(r.get(1)?),
        storage: ResourceId(r.get(2)?),
        parent: r.get::<_, Option<i64>>(3)?.map(VolumeId),
        name: r.get(4)?,
        template: r.get(5)?,
    })
}

fn quota_kind(s: &str) -> rusqlite::Result<portal_types::quota::QuotaKind> {
    match s {
        "user" => Ok(portal_types::quota::QuotaKind::User),
        "group" => Ok(portal_types::quota::QuotaKind::Group),
        _ => Err(corrupt("quota kind")),
    }
}

/// The kinds of job that take a moment ([`JobKind::quick`]), as SQL.
const QUICK: &str = "'import','rename','remove','archive','restore'";

const JOB: &str = "id, team_id, volume_id, kind, source, mode, status, cancel_requested, scanned, changed, problems, \
                   message, created_by, worker_token_id, created_at, started_at, heartbeat_at, finished_at, owner_uid, \
                   then_repair, target";

fn job(r: &Row<'_>) -> rusqlite::Result<Job> {
    use portal_types::jobs::{ImportMode, JobKind};
    let problems: String = r.get(10)?;
    Ok(Job {
        id: JobId(r.get(0)?),
        team_id: TeamId(r.get(1)?),
        volume: VolumeId(r.get(2)?),
        kind: JobKind::parse(&r.get::<_, String>(3)?).ok_or_else(|| corrupt("job kind"))?,
        source: r.get(4)?,
        mode: match r.get::<_, Option<String>>(5)?.as_deref() {
            None => None,
            Some("contents") => Some(ImportMode::Contents),
            Some("folder") => Some(ImportMode::Folder),
            Some(_) => return Err(corrupt("job mode")),
        },
        status: match r.get::<_, String>(6)?.as_str() {
            "queued" => JobStatus::Queued,
            "running" => JobStatus::Running,
            "done" => JobStatus::Done,
            "failed" => JobStatus::Failed,
            "cancelled" => JobStatus::Cancelled,
            _ => return Err(corrupt("job status")),
        },
        cancel_requested: r.get(7)?,
        scanned: r.get::<_, i64>(8)? as u64,
        changed: r.get::<_, i64>(9)? as u64,
        problems: serde_json::from_str(&problems).map_err(|_| corrupt("job problems"))?,
        message: r.get(11)?,
        created_by: r.get::<_, Option<i64>>(12)?.map(AccountId),
        worker: r.get::<_, Option<i64>>(13)?.map(TokenId),
        created_at: r.get(14)?,
        started_at: r.get(15)?,
        heartbeat_at: r.get(16)?,
        finished_at: r.get(17)?,
        owner_uid: r.get(18)?,
        then_repair: r.get(19)?,
        target: r.get(20)?,
    })
}

const REGISTRATION: &str = "r.id, r.team_id, r.account_id, a.login, r.username, r.detail, r.status, r.user_id, \
                            r.reason, r.created_at, r.decided_at, r.decided_by";

fn registration(r: &Row<'_>) -> rusqlite::Result<RegistrationRequest> {
    let status: String = r.get(6)?;
    Ok(RegistrationRequest {
        id: RegistrationId(r.get(0)?),
        team_id: TeamId(r.get(1)?),
        account_id: AccountId(r.get(2)?),
        login: r.get(3)?,
        username: r.get(4)?,
        detail: json(r.get(5)?),
        status: match status.as_str() {
            "pending" => RegistrationStatus::Pending,
            "approved" => RegistrationStatus::Approved {
                user_id: r.get::<_, Option<i64>>(7)?.map(UserId),
            },
            "rejected" => RegistrationStatus::Rejected {
                reason: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
            },
            _ => return Err(corrupt("registration status")),
        },
        created_at: r.get(9)?,
        decided_at: r.get(10)?,
        decided_by: r.get::<_, Option<i64>>(11)?.map(AccountId),
    })
}

impl SqliteStore<'_> {
    fn rows<T>(
        &self,
        sql: &str,
        args: impl rusqlite::Params,
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let mut stmt = self.conn.prepare_cached(sql).map_err(db)?;
        let rows = stmt.query_map(args, map).map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<T>>>().map_err(db)
    }

    fn one<T>(
        &self,
        sql: &str,
        args: impl rusqlite::Params,
        map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        self.conn.prepare_cached(sql)?.query_row(args, map)
    }

    fn exec(&self, sql: &str, args: impl rusqlite::Params) -> Result<usize> {
        self.conn.prepare_cached(sql).map_err(db)?.execute(args).map_err(db)
    }

    /// An UPDATE or DELETE that must hit its row.
    fn exec_one(&self, sql: &str, args: impl rusqlite::Params, what: &str, id: i64) -> Result<()> {
        match self.exec(sql, args)? {
            0 => Err(DomainError::NotFound(format!("{what} {id}"))),
            _ => Ok(()),
        }
    }

    fn insert(&self, sql: &str, args: impl rusqlite::Params) -> Result<i64> {
        self.exec(sql, args)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Replaces the rows of a (parent, member) link table.
    fn set_links(&self, table: &str, parent_col: &str, child_col: &str, parent: i64, children: &[i64]) -> Result<()> {
        self.exec(&format!("DELETE FROM {table} WHERE {parent_col} = ?1"), [parent])?;
        for c in children {
            self.exec(
                &format!("INSERT OR IGNORE INTO {table} ({parent_col}, {child_col}) VALUES (?1, ?2)"),
                [parent, *c],
            )?;
        }
        Ok(())
    }

    fn ids(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<i64>> {
        self.rows(sql, args, |r| r.get(0))
    }
}

impl Store for SqliteStore<'_> {
    // ---- orgs ---------------------------------------------------------------------------
    fn org_get(&self, id: OrgId) -> Result<Org> {
        self.one(
            "SELECT id, name, default_identity_id FROM orgs WHERE id = ?1",
            [id.0],
            org,
        )
        .map_err(missing("org", id.0))
    }
    fn org_list(&self) -> Result<Vec<Org>> {
        self.rows("SELECT id, name, default_identity_id FROM orgs ORDER BY name", [], org)
    }
    fn org_set_default_identity(&mut self, id: OrgId, identity: Option<IdentityId>) -> Result<()> {
        self.exec_one(
            "UPDATE orgs SET default_identity_id = ?2 WHERE id = ?1",
            params![id.0, identity.map(|i| i.0)],
            "org",
            id.0,
        )?;
        // Nodes and mount points of no identity are the default's: say it once.
        if let Some(i) = identity {
            self.exec("UPDATE nodes SET identity_id = NULL WHERE identity_id = ?1", [i.0])?;
            self.exec(
                "UPDATE mount_points SET identity_id = NULL WHERE identity_id = ?1",
                [i.0],
            )?;
        }
        Ok(())
    }
    fn org_insert(&mut self, name: &str) -> Result<OrgId> {
        self.insert("INSERT INTO orgs (name) VALUES (?1)", [name]).map(OrgId)
    }
    fn org_rename(&mut self, id: OrgId, name: &str) -> Result<()> {
        self.exec_one(
            "UPDATE orgs SET name = ?2 WHERE id = ?1",
            params![id.0, name],
            "org",
            id.0,
        )
    }
    fn org_delete(&mut self, id: OrgId) -> Result<()> {
        self.exec_one("DELETE FROM orgs WHERE id = ?1", [id.0], "org", id.0)
    }
    fn org_admins(&self, id: OrgId) -> Result<Vec<Account>> {
        self.rows(
            &format!("SELECT {ACCOUNT} FROM accounts a JOIN org_admins x ON x.account_id = a.id WHERE x.org_id = ?1 ORDER BY a.login"),
            [id.0],
            account,
        )
    }
    fn org_set_admins(&mut self, id: OrgId, accounts: &[AccountId]) -> Result<()> {
        let ids: Vec<i64> = accounts.iter().map(|a| a.0).collect();
        self.set_links("org_admins", "org_id", "account_id", id.0, &ids)
    }

    // ---- teams --------------------------------------------------------------------------
    fn team_get(&self, id: TeamId) -> Result<Team> {
        self.one(&format!("SELECT {TEAM} FROM teams WHERE id = ?1"), [id.0], team)
            .map_err(missing("team", id.0))
    }
    fn team_list(&self, org: Option<OrgId>) -> Result<Vec<Team>> {
        match org {
            Some(o) => self.rows(
                &format!("SELECT {TEAM} FROM teams WHERE org_id = ?1 ORDER BY name"),
                [o.0],
                team,
            ),
            None => self.rows(&format!("SELECT {TEAM} FROM teams ORDER BY org_id, name"), [], team),
        }
    }
    fn team_insert(&mut self, org: OrgId, name: &str) -> Result<TeamId> {
        self.insert("INSERT INTO teams (org_id, name) VALUES (?1, ?2)", params![org.0, name])
            .map(TeamId)
    }
    fn team_update(&mut self, t: &Team) -> Result<()> {
        let mode = match t.registration_mode {
            RegistrationMode::Closed => "closed",
            RegistrationMode::Approval => "approval",
            RegistrationMode::Open => "open",
        };
        self.exec_one(
            "UPDATE teams SET name = ?2, home_pattern = ?3, default_shell = ?4, registration_mode = ?5, \
             registration_code = ?6, max_owned_groups = ?7, max_groups_per_user = ?8, group_approval = ?9, \
             home_nfs = ?10, home_skel = ?11, home_mode = ?12, project_notes = ?13, gpu_rules = ?14 \
             WHERE id = ?1",
            params![
                t.id.0,
                t.name,
                t.home_pattern,
                t.default_shell,
                mode,
                t.registration_code,
                t.max_owned_groups,
                t.max_groups_per_user,
                t.group_approval,
                t.home_nfs,
                t.home_skel,
                t.home_mode,
                serde_json::to_string(&t.project_notes).unwrap_or_else(|_| "{}".into()),
                t.gpu_rules.to_json().to_string()
            ],
            "team",
            t.id.0,
        )
    }
    fn team_set_everyone(&mut self, id: TeamId, group: GroupId) -> Result<()> {
        self.exec_one(
            "UPDATE teams SET everyone_group_id = ?2 WHERE id = ?1",
            [id.0, group.0],
            "team",
            id.0,
        )
    }
    fn team_delete(&mut self, id: TeamId) -> Result<()> {
        self.exec_one("DELETE FROM teams WHERE id = ?1", [id.0], "team", id.0)
    }
    fn team_ranges(&self, id: TeamId) -> Result<RangeSet> {
        let rows = self.rows(
            "SELECT kind, lo, hi FROM team_ranges WHERE team_id = ?1 ORDER BY lo",
            [id.0],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, u32>(2)?)),
        )?;
        let (mut uid, mut gid) = (Vec::new(), Vec::new());
        for (kind, lo, hi) in rows {
            let range = IdRange::new(lo, hi).map_err(|_| DomainError::Internal("stored range is not valid".into()))?;
            if kind == "uid" {
                uid.push(range);
            } else {
                gid.push(range);
            }
        }
        RangeSet::new(uid, gid).map_err(|_| DomainError::Internal("stored ranges overlap".into()))
    }
    fn team_set_ranges(&mut self, id: TeamId, ranges: &RangeSet) -> Result<()> {
        self.exec("DELETE FROM team_ranges WHERE team_id = ?1", [id.0])?;
        for (kind, list) in [("uid", ranges.uid_ranges()), ("gid", ranges.gid_ranges())] {
            for r in list {
                self.exec(
                    "INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (?1, ?2, ?3, ?4)",
                    params![id.0, kind, r.lo(), r.hi()],
                )?;
            }
        }
        Ok(())
    }
    fn team_admins(&self, id: TeamId) -> Result<Vec<Account>> {
        self.rows(
            &format!("SELECT {ACCOUNT} FROM accounts a JOIN team_admins x ON x.account_id = a.id WHERE x.team_id = ?1 ORDER BY a.login"),
            [id.0],
            account,
        )
    }
    fn team_set_admins(&mut self, id: TeamId, accounts: &[AccountId]) -> Result<()> {
        let ids: Vec<i64> = accounts.iter().map(|a| a.0).collect();
        self.set_links("team_admins", "team_id", "account_id", id.0, &ids)
    }

    // ---- accounts and sessions ----------------------------------------------------------
    fn account_get(&self, id: AccountId) -> Result<Account> {
        self.one(
            &format!("SELECT {ACCOUNT} FROM accounts a WHERE a.id = ?1"),
            [id.0],
            account,
        )
        .map_err(missing("account", id.0))
    }
    fn account_find_by_login(&self, login: &str) -> Result<Option<Account>> {
        self.one(
            &format!("SELECT {ACCOUNT} FROM accounts a WHERE a.login = ?1"),
            [login],
            account,
        )
        .optional()
        .map_err(db)
    }
    fn account_list(&self) -> Result<Vec<Account>> {
        self.rows(
            &format!("SELECT {ACCOUNT} FROM accounts a ORDER BY a.login"),
            [],
            account,
        )
    }
    fn account_insert(&mut self, login: &str, hash: &CryptHash, display_name: &str, system: bool) -> Result<AccountId> {
        self.insert(
            "INSERT INTO accounts (login, password_hash, display_name, is_system_admin) VALUES (?1, ?2, ?3, ?4)",
            params![login, hash.as_str(), display_name, system],
        )
        .map(AccountId)
    }
    fn account_update(&mut self, id: AccountId, display_name: &str, system: bool) -> Result<()> {
        self.exec_one(
            "UPDATE accounts SET display_name = ?2, is_system_admin = ?3 WHERE id = ?1",
            params![id.0, display_name, system],
            "account",
            id.0,
        )
    }
    fn account_set_password(&mut self, id: AccountId, hash: &CryptHash) -> Result<()> {
        self.exec_one(
            "UPDATE accounts SET password_hash = ?2 WHERE id = ?1",
            params![id.0, hash.as_str()],
            "account",
            id.0,
        )
    }
    fn account_delete(&mut self, id: AccountId) -> Result<()> {
        self.exec_one("DELETE FROM accounts WHERE id = ?1", [id.0], "account", id.0)
    }
    fn account_roles(&self, id: AccountId) -> Result<(BTreeSet<OrgId>, BTreeSet<TeamId>)> {
        let orgs = self.ids("SELECT org_id FROM org_admins WHERE account_id = ?1", [id.0])?;
        let teams = self.ids("SELECT team_id FROM team_admins WHERE account_id = ?1", [id.0])?;
        Ok((
            orgs.into_iter().map(OrgId).collect(),
            teams.into_iter().map(TeamId).collect(),
        ))
    }
    fn system_admin_count(&self) -> Result<u32> {
        self.one(
            "SELECT count(*) FROM accounts WHERE is_system_admin = 1 AND disabled_at IS NULL",
            [],
            |r| r.get(0),
        )
        .map_err(db)
    }
    fn account_set_disabled(&mut self, id: AccountId, at: Option<i64>) -> Result<()> {
        self.exec_one(
            "UPDATE accounts SET disabled_at = ?2 WHERE id = ?1",
            params![id.0, at],
            "account",
            id.0,
        )
    }

    fn session_insert(&mut self, hash: &TokenHash, account: AccountId, now: i64, expires_at: i64) -> Result<()> {
        self.exec(
            "INSERT INTO sessions (token_hash, account_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![hash.as_slice(), account.0, now, expires_at],
        )
        .map(drop)
    }
    fn session_find(&self, hash: &TokenHash, now: i64) -> Result<Option<AccountId>> {
        self.one(
            "SELECT account_id FROM sessions WHERE token_hash = ?1 AND expires_at > ?2",
            params![hash.as_slice(), now],
            |r| r.get(0).map(AccountId),
        )
        .optional()
        .map_err(db)
    }
    fn session_delete(&mut self, hash: &TokenHash) -> Result<()> {
        self.exec("DELETE FROM sessions WHERE token_hash = ?1", [hash.as_slice()])
            .map(drop)
    }
    fn session_delete_others(&mut self, account: AccountId, keep: Option<&TokenHash>, now: i64) -> Result<()> {
        self.exec("DELETE FROM sessions WHERE expires_at <= ?1", [now])?;
        match keep {
            Some(k) => self.exec(
                "DELETE FROM sessions WHERE account_id = ?1 AND token_hash <> ?2",
                params![account.0, k.as_slice()],
            ),
            None => self.exec("DELETE FROM sessions WHERE account_id = ?1", [account.0]),
        }
        .map(drop)
    }

    // ---- passkeys ------------------------------------------------------------------------
    fn account_webauthn_id(&self, id: AccountId) -> Result<Option<Vec<u8>>> {
        self.one("SELECT webauthn_id FROM accounts WHERE id = ?1", [id.0], |r| r.get(0))
            .map_err(missing("account", id.0))
    }
    fn account_set_webauthn_id(&mut self, id: AccountId, handle: &[u8]) -> Result<()> {
        self.exec_one(
            "UPDATE accounts SET webauthn_id = ?2 WHERE id = ?1",
            params![id.0, handle],
            "account",
            id.0,
        )
    }
    fn passkey_insert(&mut self, p: &Passkey) -> Result<i64> {
        self.insert(
            "INSERT INTO passkeys (account_id, credential_id, public_key, alg, sign_count, name, transports, backed_up, \
             created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                p.account.0,
                p.credential_id,
                p.public_key,
                p.alg,
                p.sign_count,
                p.name,
                serde_json::to_string(&p.transports).unwrap_or_else(|_| "[]".into()),
                p.backed_up,
                p.created_at
            ],
        )
    }
    fn passkey_by_credential(&self, credential_id: &[u8]) -> Result<Option<Passkey>> {
        self.one(
            &format!("SELECT {PASSKEY} FROM passkeys WHERE credential_id = ?1"),
            [credential_id],
            passkey,
        )
        .optional()
        .map_err(db)
    }
    fn passkeys_of_account(&self, account: AccountId) -> Result<Vec<Passkey>> {
        self.rows(
            &format!("SELECT {PASSKEY} FROM passkeys WHERE account_id = ?1 ORDER BY created_at, id"),
            [account.0],
            passkey,
        )
    }
    fn passkey_used(&mut self, id: i64, sign_count: u32, backed_up: bool, now: i64) -> Result<()> {
        self.exec_one(
            "UPDATE passkeys SET sign_count = ?2, backed_up = ?3, last_used_at = ?4 WHERE id = ?1",
            params![id, sign_count, backed_up, now],
            "passkey",
            id,
        )
    }
    fn passkey_rename(&mut self, account: AccountId, id: i64, name: &str) -> Result<()> {
        self.exec_one(
            "UPDATE passkeys SET name = ?3 WHERE id = ?1 AND account_id = ?2",
            params![id, account.0, name],
            "passkey",
            id,
        )
    }
    fn passkey_delete(&mut self, account: AccountId, id: i64) -> Result<()> {
        self.exec_one(
            "DELETE FROM passkeys WHERE id = ?1 AND account_id = ?2",
            params![id, account.0],
            "passkey",
            id,
        )
    }
    fn passkeys_delete_of_account(&mut self, account: AccountId) -> Result<usize> {
        self.exec("DELETE FROM passkeys WHERE account_id = ?1", [account.0])
    }
    fn webauthn_challenge_insert(
        &mut self,
        challenge: &[u8],
        account: Option<AccountId>,
        purpose: &str,
        expires_at: i64,
    ) -> Result<()> {
        self.exec(
            "INSERT INTO webauthn_challenges (challenge, account_id, purpose, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![challenge, account.map(|a| a.0), purpose, expires_at],
        )
        .map(drop)
    }
    fn webauthn_challenge_take(
        &mut self,
        challenge: &[u8],
        purpose: &str,
        now: i64,
    ) -> Result<Option<Option<AccountId>>> {
        let found: Option<Option<i64>> = self
            .one(
                "DELETE FROM webauthn_challenges WHERE challenge = ?1 AND purpose = ?2 AND expires_at > ?3 \
                 RETURNING account_id",
                params![challenge, purpose, now],
                |r| r.get(0),
            )
            .optional()
            .map_err(db)?;
        Ok(found.map(|a| a.map(AccountId)))
    }
    fn webauthn_challenges_purge(&mut self, now: i64) -> Result<usize> {
        self.exec("DELETE FROM webauthn_challenges WHERE expires_at <= ?1", [now])?;
        self.one("SELECT count(*) FROM webauthn_challenges", [], |r| r.get::<_, i64>(0))
            .map(|n| n as usize)
            .map_err(db)
    }

    // ---- users --------------------------------------------------------------------------
    fn user_get(&self, id: UserId) -> Result<User> {
        self.one(&format!("SELECT {USER} FROM users u WHERE u.id = ?1"), [id.0], user)
            .map_err(missing("user", id.0))
    }
    fn user_find_by_username(&self, team: TeamId, username: &str) -> Result<Option<User>> {
        self.one(
            &format!("SELECT {USER} FROM users u WHERE u.team_id = ?1 AND u.username = ?2"),
            params![team.0, username],
            user,
        )
        .optional()
        .map_err(db)
    }
    fn user_list(&self, team: TeamId) -> Result<Vec<User>> {
        self.rows(
            &format!("SELECT {USER} FROM users u WHERE u.team_id = ?1 ORDER BY u.username"),
            [team.0],
            user,
        )
    }
    fn users_of_account(&self, account: AccountId) -> Result<Vec<User>> {
        self.rows(
            &format!("SELECT {USER} FROM users u WHERE u.account_id = ?1 ORDER BY u.team_id"),
            [account.0],
            user,
        )
    }
    fn user_insert(&mut self, u: &UserRow) -> Result<UserId> {
        self.insert(
            "INSERT INTO users (team_id, account_id, username, uid, gid, crypt_hash, locked, home, shell, \
             password_changed_at, full_name, student_id, email, phone, extra, admin_extra) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                u.team_id.0,
                u.account_id.map(|a| a.0),
                u.username,
                u.uid.0,
                u.gid.0,
                u.crypt_hash.as_str(),
                u.locked,
                u.home,
                u.shell,
                u.password_changed_at,
                u.profile.full_name,
                u.profile.student_id,
                u.profile.email,
                u.profile.phone,
                u.profile.extra.to_string(),
                u.admin_extra.to_string()
            ],
        )
        .map(UserId)
    }
    fn user_update(&mut self, u: &User) -> Result<()> {
        // username and uid are only named when they change: naming them fires the trigger
        // that moves the user group, and with it a needless serial bump.
        let old = self.user_get(u.id)?;
        if old.username != u.username || old.uid != u.uid {
            self.exec(
                "UPDATE users SET username = ?2, uid = ?3, gid = ?4 WHERE id = ?1",
                params![u.id.0, u.username.as_str(), u.uid.0, u.gid.0],
            )?;
        } else if old.gid != u.gid {
            self.exec("UPDATE users SET gid = ?2 WHERE id = ?1", params![u.id.0, u.gid.0])?;
        }
        self.exec_one(
            "UPDATE users SET account_id = ?2, locked = ?3, home = ?4, shell = ?5, full_name = ?6, student_id = ?7, \
             email = ?8, phone = ?9, extra = ?10, admin_extra = ?11 WHERE id = ?1",
            params![
                u.id.0,
                u.account_id.map(|a| a.0),
                u.locked,
                u.home,
                u.shell,
                u.profile.full_name,
                u.profile.student_id,
                u.profile.email,
                u.profile.phone,
                u.profile.extra.to_string(),
                u.admin_extra.to_string()
            ],
            "user",
            u.id.0,
        )
    }
    fn user_delete(&mut self, id: UserId) -> Result<()> {
        self.exec_one("DELETE FROM users WHERE id = ?1", [id.0], "user", id.0)
    }
    fn user_set_password(&mut self, id: UserId, hash: &CryptHash, now: i64) -> Result<()> {
        self.exec_one(
            "UPDATE users SET crypt_hash = ?2, password_changed_at = ?3 WHERE id = ?1",
            params![id.0, hash.as_str(), now],
            "user",
            id.0,
        )
    }
    fn user_set_host_groups(&mut self, id: UserId, groups: &BTreeSet<HostGroup>) -> Result<()> {
        let have: BTreeSet<String> = self
            .rows("SELECT key FROM user_host_groups WHERE user_id = ?1", [id.0], |r| {
                r.get(0)
            })?
            .into_iter()
            .collect();
        let want: BTreeSet<String> = groups.iter().map(|g| g.as_str().to_string()).collect();
        for key in have.difference(&want) {
            self.exec(
                "DELETE FROM user_host_groups WHERE user_id = ?1 AND key = ?2",
                params![id.0, key],
            )?;
        }
        for key in want.difference(&have) {
            self.exec(
                "INSERT INTO user_host_groups (user_id, key) VALUES (?1, ?2)",
                params![id.0, key],
            )?;
        }
        Ok(())
    }
    fn user_set_primary_gid(&mut self, id: UserId, gid: Gid) -> Result<()> {
        self.exec_one(
            "UPDATE users SET gid = ?2 WHERE id = ?1",
            params![id.0, gid.0],
            "user",
            id.0,
        )
    }
    fn ssh_keys(&self, user: UserId) -> Result<Vec<SshKey>> {
        self.rows(
            "SELECT id, user_id, key, comment FROM ssh_keys WHERE user_id = ?1 ORDER BY id",
            [user.0],
            ssh_key,
        )
    }
    fn ssh_keys_of_team(&self, team: TeamId) -> Result<Vec<SshKey>> {
        self.rows(
            "SELECT k.id, k.user_id, k.key, k.comment FROM ssh_keys k JOIN users u ON u.id = k.user_id \
             WHERE u.team_id = ?1 ORDER BY k.id",
            [team.0],
            ssh_key,
        )
    }
    fn ssh_key_insert(&mut self, user: UserId, key: &str, comment: &str) -> Result<i64> {
        self.insert(
            "INSERT INTO ssh_keys (user_id, key, comment) VALUES (?1, ?2, ?3)",
            params![user.0, key, comment],
        )
    }
    fn ssh_key_delete(&mut self, user: UserId, key_id: i64) -> Result<()> {
        self.exec_one(
            "DELETE FROM ssh_keys WHERE user_id = ?1 AND id = ?2",
            [user.0, key_id],
            "ssh key",
            key_id,
        )
    }

    // ---- groups -------------------------------------------------------------------------
    fn group_get(&self, id: GroupId) -> Result<Group> {
        self.one(&format!("SELECT {GROUP} FROM groups WHERE id = ?1"), [id.0], group)
            .map_err(missing("group", id.0))
    }
    fn group_find_by_name(&self, team: TeamId, name: &str) -> Result<Option<Group>> {
        self.one(
            &format!("SELECT {GROUP} FROM groups WHERE team_id = ?1 AND name = ?2"),
            params![team.0, name],
            group,
        )
        .optional()
        .map_err(db)
    }
    fn group_find_by_gid(&self, team: TeamId, gid: Gid) -> Result<Option<Group>> {
        self.one(
            &format!("SELECT {GROUP} FROM groups WHERE team_id = ?1 AND gid = ?2"),
            params![team.0, gid.0],
            group,
        )
        .optional()
        .map_err(db)
    }
    fn group_list(&self, team: TeamId) -> Result<Vec<Group>> {
        self.rows(
            &format!("SELECT {GROUP} FROM groups WHERE team_id = ?1 ORDER BY name"),
            [team.0],
            group,
        )
    }
    fn group_insert(
        &mut self,
        team: TeamId,
        name: &str,
        display_name: &str,
        visibility: Visibility,
        gid: Gid,
        owner: Option<UserId>,
    ) -> Result<GroupId> {
        self.insert(
            "INSERT INTO groups (team_id, name, display_name, visibility, gid, kind, owner_user_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'normal', ?6)",
            params![
                team.0,
                name,
                display_name,
                visibility.as_str(),
                gid.0,
                owner.map(|o| o.0)
            ],
        )
        .map(GroupId)
    }
    fn group_set_profile(&mut self, id: GroupId, display_name: &str, visibility: Visibility) -> Result<()> {
        self.exec_one(
            "UPDATE groups SET display_name = ?2, visibility = ?3 WHERE id = ?1",
            params![id.0, display_name, visibility.as_str()],
            "group",
            id.0,
        )
    }
    fn group_update(&mut self, id: GroupId, name: &str, gid: Gid) -> Result<()> {
        self.exec_one(
            "UPDATE groups SET name = ?2, gid = ?3 WHERE id = ?1",
            params![id.0, name, gid.0],
            "group",
            id.0,
        )
    }
    fn group_set_owner(&mut self, id: GroupId, owner: Option<UserId>) -> Result<()> {
        self.exec_one(
            "UPDATE groups SET owner_user_id = ?2 WHERE id = ?1",
            params![id.0, owner.map(|o| o.0)],
            "group",
            id.0,
        )
    }
    fn group_delete(&mut self, id: GroupId) -> Result<()> {
        self.exec_one("DELETE FROM groups WHERE id = ?1", [id.0], "group", id.0)
    }
    fn group_members(&self, id: GroupId) -> Result<Vec<UserId>> {
        let ids = self.ids(
            "SELECT m.user_id FROM group_members m JOIN users u ON u.id = m.user_id WHERE m.group_id = ?1 ORDER BY u.username",
            [id.0],
        )?;
        Ok(ids.into_iter().map(UserId).collect())
    }
    fn group_members_all(&self, id: GroupId) -> Result<Vec<UserId>> {
        let ids = self.ids(
            &format!(
                "{BELOW} SELECT DISTINCT m.user_id, u.username FROM group_members m JOIN below b ON b.g = m.group_id \
                 JOIN users u ON u.id = m.user_id ORDER BY u.username"
            ),
            [id.0],
        )?;
        Ok(ids.into_iter().map(UserId).collect())
    }
    fn group_below(&self, id: GroupId) -> Result<Vec<GroupId>> {
        let ids = self.ids(&format!("{BELOW} SELECT g FROM below ORDER BY g"), [id.0])?;
        Ok(ids.into_iter().map(GroupId).collect())
    }
    fn group_children(&self, id: GroupId) -> Result<Vec<Group>> {
        self.rows(
            &format!(
                "SELECT {GROUP} FROM groups WHERE id IN (SELECT group_id FROM group_parents WHERE parent_id = ?1) ORDER BY name"
            ),
            [id.0],
            group,
        )
    }
    fn group_set_parent(&mut self, id: GroupId, parent: Option<GroupId>) -> Result<()> {
        if self.group_get(id)?.parent == parent {
            return Ok(());
        }
        self.exec("DELETE FROM group_parents WHERE group_id = ?1", [id.0])?;
        if let Some(p) = parent {
            self.exec(
                "INSERT INTO group_parents (group_id, parent_id) VALUES (?1, ?2)",
                [id.0, p.0],
            )?;
        }
        Ok(())
    }
    fn group_set_members(&mut self, id: GroupId, members: &[UserId]) -> Result<()> {
        // Only the difference is written, so an unchanged list does not bump the serial.
        let have: BTreeSet<i64> = self.group_members(id)?.into_iter().map(|u| u.0).collect();
        let want: BTreeSet<i64> = members.iter().map(|u| u.0).collect();
        for u in have.difference(&want) {
            self.exec(
                "DELETE FROM group_members WHERE group_id = ?1 AND user_id = ?2",
                [id.0, *u],
            )?;
        }
        for u in want.difference(&have) {
            self.exec(
                "INSERT INTO group_members (group_id, user_id) VALUES (?1, ?2)",
                [id.0, *u],
            )?;
        }
        Ok(())
    }
    fn invitation_insert(&mut self, group: GroupId, user: UserId, by: Option<AccountId>, now: i64) -> Result<()> {
        self.exec(
            "INSERT OR IGNORE INTO group_invitations (group_id, user_id, invited_by, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![group.0, user.0, by.map(|a| a.0), now],
        )?;
        Ok(())
    }
    fn invitation_get(&self, group: GroupId, user: UserId) -> Result<Option<Invitation>> {
        Ok(self
            .rows(
                "SELECT group_id, user_id, invited_by, created_at FROM group_invitations WHERE group_id = ?1 AND user_id = ?2",
                [group.0, user.0],
                invitation,
            )?
            .pop())
    }
    fn invitation_delete(&mut self, group: GroupId, user: UserId) -> Result<bool> {
        Ok(self.exec(
            "DELETE FROM group_invitations WHERE group_id = ?1 AND user_id = ?2",
            [group.0, user.0],
        )? > 0)
    }
    fn invitations_of_group(&self, group: GroupId) -> Result<Vec<Invitation>> {
        self.rows(
            "SELECT i.group_id, i.user_id, i.invited_by, i.created_at FROM group_invitations i \
             JOIN users u ON u.id = i.user_id WHERE i.group_id = ?1 ORDER BY u.username",
            [group.0],
            invitation,
        )
    }
    fn invitations_of_user(&self, user: UserId) -> Result<Vec<Invitation>> {
        self.rows(
            "SELECT group_id, user_id, invited_by, created_at FROM group_invitations \
             WHERE user_id = ?1 ORDER BY created_at, group_id",
            [user.0],
            invitation,
        )
    }
    fn group_admins(&self, id: GroupId) -> Result<Vec<UserId>> {
        let ids = self.ids(
            "SELECT m.user_id FROM group_admins m JOIN users u ON u.id = m.user_id WHERE m.group_id = ?1 ORDER BY u.username",
            [id.0],
        )?;
        Ok(ids.into_iter().map(UserId).collect())
    }
    fn group_set_admins(&mut self, id: GroupId, admins: &[UserId]) -> Result<()> {
        let ids: Vec<i64> = admins.iter().map(|u| u.0).collect();
        self.set_links("group_admins", "group_id", "user_id", id.0, &ids)
    }
    fn group_entitled(&self, id: GroupId, entitlement: &str) -> Result<Vec<UserId>> {
        let ids = self.ids(
            "SELECT e.user_id FROM group_entitlements e JOIN users u ON u.id = e.user_id \
             WHERE e.group_id = ?1 AND e.entitlement = ?2 ORDER BY u.username",
            params![id.0, entitlement],
        )?;
        Ok(ids.into_iter().map(UserId).collect())
    }
    fn group_set_entitled(&mut self, id: GroupId, entitlement: &str, users: &[UserId]) -> Result<()> {
        self.exec(
            "DELETE FROM group_entitlements WHERE group_id = ?1 AND entitlement = ?2",
            params![id.0, entitlement],
        )?;
        for u in users {
            self.exec(
                "INSERT OR IGNORE INTO group_entitlements (group_id, user_id, entitlement) VALUES (?1, ?2, ?3)",
                params![id.0, u.0, entitlement],
            )?;
        }
        Ok(())
    }
    fn memberships_of_team(&self, team: TeamId) -> Result<Vec<(GroupId, UserId)>> {
        self.rows(
            "SELECT m.group_id, m.user_id FROM group_members_all m JOIN groups g ON g.id = m.group_id WHERE g.team_id = ?1",
            [team.0],
            |r| Ok((GroupId(r.get(0)?), UserId(r.get(1)?))),
        )
    }
    fn groups_owned_count(&self, user: UserId) -> Result<u32> {
        self.one(
            "SELECT count(*) FROM groups WHERE owner_user_id = ?1 AND kind = 'normal' AND status <> 'rejected'",
            [user.0],
            |r| r.get(0),
        )
        .map_err(db)
    }
    fn memberships_count(&self, user: UserId) -> Result<u32> {
        self.one(&format!("{ABOVE} SELECT count(*) FROM above"), [user.0], |r| r.get(0))
            .map_err(db)
    }
    fn users_with_primary_gid(&self, team: TeamId, gid: Gid) -> Result<Vec<UserId>> {
        let ids = self.ids(
            "SELECT id FROM users WHERE team_id = ?1 AND gid = ?2 AND uid <> ?2",
            params![team.0, gid.0],
        )?;
        Ok(ids.into_iter().map(UserId).collect())
    }
    fn group_roles(&self, users: &[UserId]) -> Result<GroupRoles> {
        if users.is_empty() {
            return Ok(GroupRoles::default());
        }
        let list = placeholders(users.len());
        let args = || params_from_iter(users.iter().map(|u| u.0));
        let set = |sql: String| -> Result<BTreeSet<GroupId>> {
            Ok(self.ids(&sql, args())?.into_iter().map(GroupId).collect())
        };
        // Their groups and every group above those (DESIGN §2.12), walked up from them.
        let mut member_of = set(format!(
            "WITH RECURSIVE above(g) AS (SELECT group_id FROM group_members WHERE user_id IN ({list}) \
             UNION SELECT p.parent_id FROM group_parents p JOIN above ON p.group_id = above.g) SELECT g FROM above"
        ))?;
        // The primary group counts as membership, as it does on the machines.
        member_of.extend(set(format!(
            "SELECT g.id FROM groups g JOIN users u ON u.team_id = g.team_id AND u.gid = g.gid WHERE u.id IN ({list})"
        ))?);
        // Whoever manages a group does for its subgroups what their owners do (DESIGN §2.12).
        let mut owner_of = set(format!("SELECT id FROM groups WHERE owner_user_id IN ({list})"))?;
        let admin_of = set(format!("SELECT group_id FROM group_admins WHERE user_id IN ({list})"))?;
        let managed: Vec<i64> = owner_of.iter().chain(&admin_of).map(|g| g.0).collect();
        if !managed.is_empty() {
            let below = self.ids(
                &format!(
                    "WITH RECURSIVE d(g) AS (SELECT group_id FROM group_parents WHERE parent_id IN ({}) \
                     UNION SELECT p.group_id FROM group_parents p JOIN d ON p.parent_id = d.g) SELECT g FROM d",
                    placeholders(managed.len())
                ),
                params_from_iter(managed.iter()),
            )?;
            owner_of.extend(below.into_iter().map(GroupId));
        }
        Ok(GroupRoles {
            owner_of,
            admin_of,
            plans_of: set(format!(
                "SELECT group_id FROM group_entitlements WHERE entitlement = 'plans' AND user_id IN ({list})"
            ))?,
            member_of,
        })
    }

    // ---- machine tokens -----------------------------------------------------------------
    fn token_insert(
        &mut self,
        team: TeamId,
        resource: Option<ResourceId>,
        name: &str,
        hash: &TokenHash,
    ) -> Result<TokenId> {
        self.insert(
            "INSERT INTO machine_tokens (team_id, resource_id, name, token_hash) VALUES (?1, ?2, ?3, ?4)",
            params![team.0, resource.map(|r| r.0), name, hash.as_slice()],
        )
        .map(TokenId)
    }
    fn token_get(&self, id: TokenId) -> Result<MachineToken> {
        self.one(
            &format!("SELECT {TOKEN} FROM machine_tokens WHERE id = ?1"),
            [id.0],
            token,
        )
        .map_err(missing("token", id.0))
    }
    fn token_list(&self, team: TeamId) -> Result<Vec<MachineToken>> {
        self.rows(
            &format!("SELECT {TOKEN} FROM machine_tokens WHERE team_id = ?1 ORDER BY id"),
            [team.0],
            token,
        )
    }
    fn token_find_by_hash(&self, hash: &TokenHash) -> Result<Option<MachineToken>> {
        self.one(
            &format!("SELECT {TOKEN} FROM machine_tokens WHERE token_hash = ?1"),
            [hash.as_slice()],
            token,
        )
        .optional()
        .map_err(db)
    }
    fn token_revoke(&mut self, id: TokenId, now: i64) -> Result<()> {
        self.exec_one(
            "UPDATE machine_tokens SET revoked_at = ?2 WHERE id = ?1",
            [id.0, now],
            "token",
            id.0,
        )
    }
    fn token_touch(&mut self, id: TokenId, now: i64) -> Result<()> {
        self.exec("UPDATE machine_tokens SET last_used_at = ?2 WHERE id = ?1", [id.0, now])
            .map(drop)
    }

    // ---- storage ------------------------------------------------------------------------
    fn storage_get(&self, id: ResourceId) -> Result<Storage> {
        self.one(&format!("{STORAGE} AND r.id = ?1"), [id.0], storage)
            .map_err(missing("storage", id.0))
    }
    fn storage_list(&self, team: TeamId) -> Result<Vec<Storage>> {
        self.rows(
            &format!("{STORAGE} AND r.team_id = ?1 ORDER BY r.name"),
            [team.0],
            storage,
        )
    }
    fn storage_insert(&mut self, team: TeamId, org: OrgId, name: &str, host: &str, path: &str) -> Result<ResourceId> {
        let meta = serde_json::json!({ "nfs_host": host, "nfs_path": path }).to_string();
        self.insert(
            "INSERT INTO resources (name, kind, org_id, team_id, meta) VALUES (?1, 'storage', ?2, ?3, ?4)",
            params![name, org.0, team.0, meta],
        )
        .map(ResourceId)
    }
    fn storage_update(&mut self, s: &Storage) -> Result<()> {
        self.exec_one(
            "UPDATE resources SET name = ?2, meta = ?3 WHERE id = ?1 AND kind = 'storage'",
            params![s.id.0, s.name, storage_meta(s)],
            "storage",
            s.id.0,
        )
    }
    fn storage_delete(&mut self, id: ResourceId) -> Result<()> {
        self.exec_one(
            "DELETE FROM resources WHERE id = ?1 AND kind = 'storage'",
            [id.0],
            "storage",
            id.0,
        )
    }
    fn template_get(&self, key: &str) -> Result<TemplateSpec> {
        let spec: String = self
            .one("SELECT spec FROM volume_templates WHERE key = ?1", [key], |r| r.get(0))
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => DomainError::NotFound(format!("template {key}")),
                e => db(e),
            })?;
        serde_json::from_str(&spec).map_err(|e| DomainError::Internal(format!("template {key}: {e}")))
    }
    fn template_list(&self) -> Result<Vec<TemplateSpec>> {
        let specs: Vec<String> = self.rows("SELECT spec FROM volume_templates ORDER BY rowid", [], |r| r.get(0))?;
        specs
            .iter()
            .map(|s| serde_json::from_str(s).map_err(|e| DomainError::Internal(format!("template: {e}"))))
            .collect()
    }
    fn template_put(&mut self, spec: &TemplateSpec) -> Result<()> {
        let text = serde_json::to_string(spec).map_err(|e| DomainError::Internal(e.to_string()))?;
        self.exec(
            "INSERT INTO volume_templates (key, name, spec) VALUES (?1, ?2, ?3) \
             ON CONFLICT (key) DO UPDATE SET name = excluded.name, spec = excluded.spec",
            params![spec.key, spec.name, text],
        )
        .map(drop)
    }
    fn template_delete(&mut self, key: &str) -> Result<()> {
        self.exec("DELETE FROM volume_templates WHERE key = ?1", [key])
            .map(drop)
    }
    fn volume_get(&self, id: VolumeId) -> Result<Volume> {
        self.one(&format!("SELECT {VOLUME} FROM volumes WHERE id = ?1"), [id.0], volume)
            .map_err(missing("volume", id.0))
    }
    fn volume_find_by_path(&self, storage: ResourceId, path: &str) -> Result<Option<Volume>> {
        self.one(
            &format!("SELECT {VOLUME} FROM volumes WHERE resource_id = ?1 AND path = ?2"),
            params![storage.0, path],
            volume,
        )
        .optional()
        .map_err(db)
    }
    fn volume_children(&self, id: VolumeId) -> Result<Vec<Volume>> {
        self.rows(
            &format!("SELECT {VOLUME} FROM volumes WHERE parent_id = ?1 ORDER BY path"),
            [id.0],
            volume,
        )
    }
    fn volumes_of_storage(&self, storage: ResourceId) -> Result<Vec<Volume>> {
        self.rows(
            &format!("SELECT {VOLUME} FROM volumes WHERE resource_id = ?1 ORDER BY path"),
            [storage.0],
            volume,
        )
    }
    fn volumes_of_group(&self, group: GroupId) -> Result<Vec<Volume>> {
        self.rows(
            &format!("SELECT {VOLUME} FROM volumes WHERE group_id = ?1 ORDER BY path"),
            [group.0],
            volume,
        )
    }
    fn volume_insert(&mut self, v: &VolumeRow) -> Result<VolumeId> {
        self.insert(
            "INSERT INTO volumes (resource_id, group_id, parent_id, template, name, path, group_mode, other_mode, \
             child_policy, child_owner, child_template, created_by) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                v.storage.0,
                v.group.0,
                v.parent.map(|p| p.0),
                v.template,
                v.name,
                v.path,
                v.group_mode.as_str(),
                v.other_mode.as_str(),
                v.child_policy.as_str(),
                v.child_owner.as_str(),
                v.child_template,
                v.created_by.map(|u| u.0)
            ],
        )
        .map(VolumeId)
    }
    fn volume_update(&mut self, id: VolumeId, group: GroupId, group_mode: Rw, other_mode: OtherMode) -> Result<()> {
        self.exec_one(
            "UPDATE volumes SET group_id = ?2, group_mode = ?3, other_mode = ?4 WHERE id = ?1 AND archived_at IS NULL",
            params![id.0, group.0, group_mode.as_str(), other_mode.as_str()],
            "volume",
            id.0,
        )
    }
    fn volume_set_children(
        &mut self,
        id: VolumeId,
        policy: ChildPolicy,
        owner: ChildOwner,
        template: Option<&str>,
    ) -> Result<()> {
        self.exec_one(
            "UPDATE volumes SET child_policy = ?2, child_owner = ?3, child_template = ?4 \
             WHERE id = ?1 AND archived_at IS NULL",
            params![id.0, policy.as_str(), owner.as_str(), template],
            "volume",
            id.0,
        )
    }
    fn volume_restore(&mut self, id: VolumeId, group: GroupId, name: &str, path: &str) -> Result<()> {
        self.exec_one(
            "UPDATE volumes SET archived_at = NULL, group_id = ?2, name = ?3, path = ?4, trash_bytes = NULL \
             WHERE id = ?1 AND archived_at IS NOT NULL",
            params![id.0, group.0, name, path],
            "volume",
            id.0,
        )
    }
    fn volume_archive(&mut self, id: VolumeId, now: i64, trash: &str) -> Result<()> {
        self.exec_one(
            "UPDATE volumes SET archived_at = ?2, path = ?3, trash_bytes = NULL WHERE id = ?1 AND archived_at IS NULL",
            params![id.0, now, trash],
            "volume",
            id.0,
        )
    }
    fn volume_delete(&mut self, id: VolumeId) -> Result<()> {
        self.exec_one("DELETE FROM volumes WHERE id = ?1", [id.0], "volume", id.0)
    }
    fn volume_move(&mut self, id: VolumeId, parent: Option<VolumeId>, name: &str, path: &str) -> Result<()> {
        let v = self.volume_get(id)?;
        // Below it: by prefix, compared as text (a LIKE pattern would take % and _ in names).
        self.exec(
            "UPDATE volumes SET path = ?3 || substr(path, length(?2) + 1) \
             WHERE resource_id = ?1 AND archived_at IS NULL AND substr(path, 1, length(?2) + 1) = ?2 || '/'",
            params![v.storage.0, v.path, path],
        )?;
        self.exec_one(
            "UPDATE volumes SET parent_id = ?2, name = ?3, path = ?4 WHERE id = ?1",
            params![id.0, parent.map(|p| p.0), name, path],
            "volume",
            id.0,
        )
    }
    fn volume_set_archived_group(&mut self, id: VolumeId, group: GroupId) -> Result<()> {
        self.exec_one(
            "UPDATE volumes SET group_id = ?2 WHERE id = ?1 AND archived_at IS NOT NULL",
            params![id.0, group.0],
            "archived volume",
            id.0,
        )
    }
    fn notification_insert(
        &mut self,
        account: AccountId,
        team: Option<TeamId>,
        kind: &str,
        data: &serde_json::Value,
        link: &str,
        now: i64,
        keep: usize,
    ) -> Result<()> {
        self.exec(
            "INSERT INTO notifications (account_id, team_id, kind, data, link, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![account.0, team.map(|t| t.0), kind, data.to_string(), link, now],
        )?;
        self.exec(
            "DELETE FROM notifications WHERE account_id = ?1 AND id NOT IN \
             (SELECT id FROM notifications WHERE account_id = ?1 ORDER BY id DESC LIMIT ?2)",
            params![account.0, keep as i64],
        )?;
        Ok(())
    }
    fn notifications(&self, account: AccountId, limit: usize, before: Option<i64>) -> Result<Vec<Notification>> {
        self.rows(
            "SELECT id, team_id, kind, data, link, created_at, read_at FROM notifications \
             WHERE account_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3",
            params![account.0, before.unwrap_or(i64::MAX), limit as i64],
            |r| {
                let data: String = r.get(3)?;
                Ok(Notification {
                    id: r.get(0)?,
                    team_id: r.get::<_, Option<i64>>(1)?.map(TeamId),
                    kind: r.get(2)?,
                    data: serde_json::from_str(&data).unwrap_or(serde_json::Value::Null),
                    link: r.get(4)?,
                    created_at: r.get(5)?,
                    read_at: r.get(6)?,
                })
            },
        )
    }
    fn push_key(&self) -> Result<Option<Vec<u8>>> {
        self.one("SELECT pkcs8 FROM push_key WHERE id = 1", [], |r| r.get(0))
            .optional()
            .map_err(db)
    }
    fn push_key_set(&mut self, pkcs8: &[u8]) -> Result<()> {
        self.exec("INSERT OR REPLACE INTO push_key (id, pkcs8) VALUES (1, ?1)", [pkcs8])?;
        Ok(())
    }
    fn push_subscribe(&mut self, s: &PushSubscription, now: i64, keep: usize) -> Result<()> {
        self.exec(
            "INSERT INTO push_subscriptions (account_id, endpoint, p256dh, auth, lang, origin, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT (endpoint) DO UPDATE SET \
             account_id = excluded.account_id, p256dh = excluded.p256dh, auth = excluded.auth, \
             lang = excluded.lang, origin = excluded.origin, failures = 0",
            params![s.account.0, s.endpoint, s.p256dh, s.auth, s.lang, s.origin, now],
        )?;
        self.exec(
            "DELETE FROM push_subscriptions WHERE account_id = ?1 AND id NOT IN \
             (SELECT id FROM push_subscriptions WHERE account_id = ?1 ORDER BY id DESC LIMIT ?2)",
            params![s.account.0, keep as i64],
        )?;
        Ok(())
    }
    fn push_unsubscribe(&mut self, account: AccountId, endpoint: &str) -> Result<()> {
        self.exec(
            "DELETE FROM push_subscriptions WHERE account_id = ?1 AND endpoint = ?2",
            params![account.0, endpoint],
        )?;
        Ok(())
    }
    fn push_subscriptions(&self, account: AccountId) -> Result<Vec<PushSubscription>> {
        self.rows(
            "SELECT account_id, endpoint, p256dh, auth, lang, origin FROM push_subscriptions \
             WHERE account_id = ?1 ORDER BY id",
            [account.0],
            |r| {
                Ok(PushSubscription {
                    account: AccountId(r.get(0)?),
                    endpoint: r.get(1)?,
                    p256dh: r.get(2)?,
                    auth: r.get(3)?,
                    lang: r.get(4)?,
                    origin: r.get(5)?,
                })
            },
        )
    }
    fn push_result(&mut self, endpoint: &str, ok: bool, gone: bool, give_up: u32) -> Result<()> {
        if gone {
            self.exec("DELETE FROM push_subscriptions WHERE endpoint = ?1", [endpoint])?;
            return Ok(());
        }
        if ok {
            self.exec(
                "UPDATE push_subscriptions SET failures = 0 WHERE endpoint = ?1",
                [endpoint],
            )?;
            return Ok(());
        }
        self.exec(
            "UPDATE push_subscriptions SET failures = failures + 1 WHERE endpoint = ?1",
            [endpoint],
        )?;
        self.exec(
            "DELETE FROM push_subscriptions WHERE endpoint = ?1 AND failures >= ?2",
            params![endpoint, give_up],
        )?;
        Ok(())
    }
    fn push_pending(&mut self, now: i64, stale: i64, limit: usize) -> Result<Vec<(AccountId, Notification)>> {
        self.exec(
            "UPDATE notifications SET pushed_at = ?1 WHERE pushed_at IS NULL AND (created_at < ?2 \
             OR account_id NOT IN (SELECT account_id FROM push_subscriptions))",
            params![now, now - stale],
        )?;
        self.rows(
            "SELECT account_id, id, team_id, kind, data, link, created_at, read_at FROM notifications \
             WHERE pushed_at IS NULL ORDER BY id LIMIT ?1",
            [limit as i64],
            |r| {
                let data: String = r.get(4)?;
                Ok((
                    AccountId(r.get(0)?),
                    Notification {
                        id: r.get(1)?,
                        team_id: r.get::<_, Option<i64>>(2)?.map(TeamId),
                        kind: r.get(3)?,
                        data: serde_json::from_str(&data).unwrap_or(serde_json::Value::Null),
                        link: r.get(5)?,
                        created_at: r.get(6)?,
                        read_at: r.get(7)?,
                    },
                ))
            },
        )
    }
    fn push_sent(&mut self, id: i64, now: i64) -> Result<()> {
        self.exec(
            "UPDATE notifications SET pushed_at = ?2 WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }
    fn draft_insert(&mut self, d: &Draft) -> Result<DraftId> {
        let members = serde_json::to_string(&d.members.iter().map(|u| u.0).collect::<Vec<_>>())
            .map_err(|e| DomainError::Internal(e.to_string()))?;
        self.insert(
            "INSERT INTO project_drafts (team_id, owner_user_id, account_id, name, display_name, visibility, \
             description, quota_bytes, members, status, reason, created_at, submitted_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                d.team_id.0,
                d.owner.0,
                d.account.map(|a| a.0),
                d.name,
                d.display_name,
                d.visibility.as_str(),
                d.description,
                d.quota.map(|b| b as i64),
                members,
                d.status.as_str(),
                d.reason,
                d.created_at,
                d.submitted_at
            ],
        )
        .map(DraftId)
    }
    fn draft_get(&self, id: DraftId) -> Result<Draft> {
        self.one(
            &format!("SELECT {DRAFT} FROM project_drafts WHERE id = ?1"),
            [id.0],
            draft,
        )
        .map_err(missing("draft", id.0))
    }
    fn draft_update(&mut self, d: &Draft) -> Result<()> {
        let members = serde_json::to_string(&d.members.iter().map(|u| u.0).collect::<Vec<_>>())
            .map_err(|e| DomainError::Internal(e.to_string()))?;
        self.exec_one(
            "UPDATE project_drafts SET owner_user_id = ?2, account_id = ?3, name = ?4, display_name = ?5, \
             visibility = ?6, description = ?7, quota_bytes = ?8, members = ?9, status = ?10, reason = ?11, \
             submitted_at = ?12 WHERE id = ?1",
            params![
                d.id.0,
                d.owner.0,
                d.account.map(|a| a.0),
                d.name,
                d.display_name,
                d.visibility.as_str(),
                d.description,
                d.quota.map(|b| b as i64),
                members,
                d.status.as_str(),
                d.reason,
                d.submitted_at
            ],
            "draft",
            d.id.0,
        )
    }
    fn draft_delete(&mut self, id: DraftId) -> Result<()> {
        self.exec_one("DELETE FROM project_drafts WHERE id = ?1", [id.0], "draft", id.0)
    }
    fn drafts_of_team(&self, team: TeamId) -> Result<Vec<Draft>> {
        self.rows(
            &format!("SELECT {DRAFT} FROM project_drafts WHERE team_id = ?1 ORDER BY id"),
            [team.0],
            draft,
        )
    }
    fn drafts_of_owner(&self, owner: UserId) -> Result<Vec<Draft>> {
        self.rows(
            &format!("SELECT {DRAFT} FROM project_drafts WHERE owner_user_id = ?1 ORDER BY id"),
            [owner.0],
            draft,
        )
    }
    fn draft_volumes(&self, d: DraftId) -> Result<Vec<DraftVolume>> {
        self.rows(
            "SELECT id, draft_id, storage_id, parent_id, name, template FROM draft_volumes WHERE draft_id = ?1 ORDER BY id",
            [d.0],
            draft_volume,
        )
    }
    fn draft_volume_insert(&mut self, v: &DraftVolume) -> Result<i64> {
        self.insert(
            "INSERT INTO draft_volumes (draft_id, storage_id, parent_id, name, template) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![v.draft.0, v.storage.0, v.parent.map(|p| p.0), v.name, v.template],
        )
    }
    fn draft_volume_rename(&mut self, d: DraftId, id: i64, name: &str) -> Result<()> {
        self.exec_one(
            "UPDATE draft_volumes SET name = ?3 WHERE id = ?2 AND draft_id = ?1",
            params![d.0, id, name],
            "draft volume",
            id,
        )
    }
    fn draft_volume_delete(&mut self, d: DraftId, id: i64) -> Result<()> {
        self.exec_one(
            "DELETE FROM draft_volumes WHERE id = ?2 AND draft_id = ?1",
            params![d.0, id],
            "draft volume",
            id,
        )
    }
    fn homes_pending(&self, team: TeamId) -> Result<Vec<PendingHome>> {
        self.rows(
            "SELECT id, username, uid, gid, home FROM users WHERE team_id = ?1 AND home_state = 'pending' ORDER BY id",
            [team.0],
            |r| {
                Ok(PendingHome {
                    user: UserId(r.get(0)?),
                    username: r.get(1)?,
                    uid: r.get(2)?,
                    gid: r.get(3)?,
                    home: r.get(4)?,
                })
            },
        )
    }
    fn home_state(&self, user: UserId) -> Result<(Option<String>, String)> {
        self.conn
            .query_row(
                "SELECT home_state, home_message FROM users WHERE id = ?1",
                [user.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(missing("user", user.0))
    }
    fn home_set_state(&mut self, user: UserId, state: Option<&str>, message: &str) -> Result<()> {
        self.exec_one(
            "UPDATE users SET home_state = ?2, home_message = ?3 WHERE id = ?1",
            params![user.0, state, message],
            "user",
            user.0,
        )
    }
    fn notifications_unread(&self, account: AccountId) -> Result<u64> {
        self.conn
            .query_row(
                "SELECT count(*) FROM notifications WHERE account_id = ?1 AND read_at IS NULL",
                [account.0],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as u64)
            .map_err(db)
    }
    fn notifications_read(&mut self, account: AccountId, ids: Option<&[i64]>, now: i64) -> Result<()> {
        match ids {
            None => self.exec(
                "UPDATE notifications SET read_at = ?2 WHERE account_id = ?1 AND read_at IS NULL",
                params![account.0, now],
            )?,
            Some(ids) => {
                for id in ids {
                    self.exec(
                        "UPDATE notifications SET read_at = ?3 WHERE account_id = ?1 AND id = ?2 AND read_at IS NULL",
                        params![account.0, id, now],
                    )?;
                }
                0
            }
        };
        Ok(())
    }
    fn volume_set_trash_bytes(&mut self, id: VolumeId, bytes: u64) -> Result<()> {
        self.exec_one(
            "UPDATE volumes SET trash_bytes = ?2 WHERE id = ?1",
            params![id.0, bytes as i64],
            "volume",
            id.0,
        )
    }
    fn volume_path_taken(&self, storage: ResourceId, path: &str) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM volumes WHERE resource_id = ?1 AND path = ?2) \
                 OR EXISTS (SELECT 1 FROM volume_jobs j JOIN volumes v ON v.id = j.volume_id \
                 WHERE v.resource_id = ?1 AND j.target = ?2 AND j.status IN ('queued','running'))",
                params![storage.0, path],
                |r| r.get(0),
            )
            .map_err(db)
    }

    fn volume_page(&self, q: &VolumeQuery) -> Result<(Vec<VolumeListed>, u64)> {
        use rusqlite::types::Value;
        // `%`, `_` and the escape itself are literal in what the user typed.
        let like = |s: &str| s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let mut wher = vec!["v.resource_id = ?".to_string()];
        let mut args = vec![Value::Integer(q.storage.0)];
        match &q.place {
            VolumePlace::Top => wher.push("v.parent_id IS NULL".into()),
            VolumePlace::Children(id) => {
                wher.push("v.parent_id = ?".into());
                args.push(Value::Integer(id.0));
            }
            VolumePlace::Under(path) => {
                wher.push("v.path LIKE ? ESCAPE '\\'".into());
                args.push(Value::Text(format!("{}/%", like(path))));
            }
            VolumePlace::Anywhere => {}
        }
        if !q.archived {
            wher.push("v.archived_at IS NULL".into());
        }
        if q.open {
            wher.push("v.child_policy <> 'managers' AND v.child_owner = 'project'".into());
        }
        if let Some(text) = &q.text {
            // A private group the asker may not see is not found by its names.
            let seen = match &q.named {
                Some(_) => "(g.visibility <> 'private' OR g.id IN (SELECT value FROM json_each(?{named})))",
                None => "1",
            };
            let (text_at, named) = (args.len() + 1, args.len() + 2);
            let seen = seen.replace("{named}", &named.to_string());
            wher.push(format!(
                "(v.name LIKE ?{text_at} ESCAPE '\\' OR v.path LIKE ?{text_at} ESCAPE '\\' \
                 OR ({seen} AND (g.name LIKE ?{text_at} ESCAPE '\\' OR g.display_name LIKE ?{text_at} ESCAPE '\\')))"
            ));
            args.push(Value::Text(format!("%{}%", like(text))));
            if let Some(named) = &q.named {
                let ids: Vec<i64> = named.iter().map(|g| g.0).collect();
                args.push(Value::Text(serde_json::to_string(&ids).unwrap_or_default()));
            }
        }
        if let Some(groups) = &q.groups {
            wher.push("v.group_id IN (SELECT value FROM json_each(?))".into());
            let ids: Vec<i64> = groups.iter().map(|g| g.0).collect();
            args.push(Value::Text(serde_json::to_string(&ids).unwrap_or_default()));
        }
        if let Some(groups) = &q.looked_into {
            // Everything below the closed volumes, found down the parent links; their own
            // groups' volumes stay.
            wher.push(
                "(v.group_id IN (SELECT value FROM json_each(?)) OR v.id NOT IN (WITH RECURSIVE below(id) AS ( \
                   SELECT c.id FROM volumes c JOIN volumes a ON a.id = c.parent_id \
                   WHERE a.resource_id = ? AND a.other_mode = 'none' \
                     AND (a.group_id IS NULL OR a.group_id NOT IN (SELECT value FROM json_each(?))) \
                   UNION ALL SELECT c.id FROM volumes c JOIN below b ON c.parent_id = b.id) \
                 SELECT id FROM below))"
                    .into(),
            );
            let ids = serde_json::to_string(&groups.iter().map(|g| g.0).collect::<Vec<_>>()).unwrap_or_default();
            args.push(Value::Text(ids.clone()));
            args.push(Value::Integer(q.storage.0));
            args.push(Value::Text(ids));
        }
        let from = format!(
            "FROM volumes v LEFT JOIN groups g ON g.id = v.group_id WHERE {}",
            wher.join(" AND ")
        );
        let total: i64 = self
            .one(
                &format!("SELECT count(*) {from}"),
                rusqlite::params_from_iter(args.iter()),
                |r| r.get(0),
            )
            .map_err(db)?;
        let cols = VOLUME
            .split(", ")
            .map(|c| format!("v.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        // One level reads like a directory; a search across levels reads by path.
        let order = match q.place {
            VolumePlace::Top | VolumePlace::Children(_) => "v.name COLLATE NOCASE, v.id",
            _ => "v.path COLLATE NOCASE, v.id",
        };
        args.push(Value::Integer(q.limit as i64));
        args.push(Value::Integer(q.offset as i64));
        let rows = self.rows(
            &format!(
                "SELECT {cols}, (SELECT count(*) FROM volumes c WHERE c.parent_id = v.id AND c.archived_at IS NULL) \
                 {from} ORDER BY {order} LIMIT ? OFFSET ?"
            ),
            rusqlite::params_from_iter(args.iter()),
            |r| Ok((volume(r)?, r.get::<_, i64>(15)?)),
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for (v, children) in rows {
            let group = match v.group {
                Some(g) => Some(self.group_get(g)?),
                None => None,
            };
            out.push(VolumeListed {
                volume: v,
                group,
                children: children as u64,
            });
        }
        Ok((out, total as u64))
    }
    fn storage_counts(&self, storage: ResourceId) -> Result<(u64, u64)> {
        self.one(
            "SELECT count(*) FILTER (WHERE archived_at IS NULL), count(*) FILTER (WHERE archived_at IS NOT NULL) \
             FROM volumes WHERE resource_id = ?1",
            [storage.0],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )
        .map_err(db)
    }
    fn pin_set(&mut self, account: AccountId, volume: VolumeId, now: i64) -> Result<()> {
        self.exec(
            "INSERT OR IGNORE INTO volume_pins (account_id, volume_id, created_at) VALUES (?1, ?2, ?3)",
            params![account.0, volume.0, now],
        )
        .map(drop)
    }
    fn pin_unset(&mut self, account: AccountId, volume: VolumeId) -> Result<()> {
        self.exec(
            "DELETE FROM volume_pins WHERE account_id = ?1 AND volume_id = ?2",
            params![account.0, volume.0],
        )
        .map(drop)
    }
    fn pins_of(&self, account: AccountId) -> Result<Vec<VolumeId>> {
        let ids = self.ids(
            "SELECT volume_id FROM volume_pins WHERE account_id = ?1 ORDER BY created_at, volume_id",
            [account.0],
        )?;
        Ok(ids.into_iter().map(VolumeId).collect())
    }

    // ---- roles --------------------------------------------------------------------------
    fn role_list(&self) -> Result<Vec<Role>> {
        self.rows(
            "SELECT key, name, description, permissions, builtin FROM roles ORDER BY builtin DESC, key",
            [],
            |r| {
                let names: Vec<String> =
                    serde_json::from_str(&r.get::<_, String>(3)?).map_err(|_| corrupt("role permissions"))?;
                Ok(Role {
                    key: r.get(0)?,
                    name: r.get(1)?,
                    description: r.get(2)?,
                    // A permission this version does not know grants nothing.
                    permissions: names
                        .iter()
                        .filter_map(|n| portal_core::authz::Permission::parse(n))
                        .collect(),
                    builtin: r.get(4)?,
                })
            },
        )
    }
    fn account_permissions(&self, account: AccountId) -> Result<Vec<(TeamId, portal_core::authz::Permission)>> {
        let rows: Vec<(i64, String)> = self.rows(
            "SELECT b.team_id, r.permissions FROM role_bindings b JOIN roles r ON r.key = b.role_key WHERE b.account_id = ?1",
            [account.0],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut out = Vec::new();
        for (team, names) in rows {
            let names: Vec<String> = serde_json::from_str(&names).unwrap_or_default();
            out.extend(
                names
                    .iter()
                    .filter_map(|n| portal_core::authz::Permission::parse(n))
                    .map(|p| (TeamId(team), p)),
            );
        }
        Ok(out)
    }
    fn role_bindings(&self, team: TeamId) -> Result<Vec<(String, AccountId, String)>> {
        self.rows(
            "SELECT b.role_key, a.id, a.login FROM role_bindings b JOIN accounts a ON a.id = b.account_id \
             WHERE b.team_id = ?1 ORDER BY b.role_key, a.login",
            [team.0],
            |r| Ok((r.get(0)?, AccountId(r.get(1)?), r.get(2)?)),
        )
    }
    fn role_bind(&mut self, role: &str, account: AccountId, team: TeamId, now: i64) -> Result<()> {
        self.exec(
            "INSERT OR IGNORE INTO role_bindings (role_key, account_id, team_id, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![role, account.0, team.0, now],
        )
        .map(drop)
    }
    fn role_unbind(&mut self, role: &str, account: AccountId, team: TeamId) -> Result<()> {
        self.exec(
            "DELETE FROM role_bindings WHERE role_key = ?1 AND account_id = ?2 AND team_id = ?3",
            params![role, account.0, team.0],
        )
        .map(drop)
    }
    fn group_set_details(&mut self, id: GroupId, description: &str, quota: Option<u64>) -> Result<()> {
        self.exec_one(
            "UPDATE groups SET description = ?2, quota_bytes = ?3 WHERE id = ?1",
            params![id.0, description, quota.map(|b| b as i64)],
            "group",
            id.0,
        )
    }
    fn group_set_status(&mut self, id: GroupId, status: GroupStatus, reason: &str) -> Result<()> {
        self.exec_one(
            "UPDATE groups SET status = ?2, status_reason = ?3 WHERE id = ?1 AND kind = 'normal'",
            params![id.0, status.as_str(), reason],
            "group",
            id.0,
        )
    }

    // ---- mount points -------------------------------------------------------------------
    fn mount_list(&self, team: TeamId) -> Result<Vec<MountPoint>> {
        self.rows(
            &format!("SELECT {MOUNT} FROM mount_points WHERE team_id = ?1 ORDER BY nfs_host, nfs_path"),
            [team.0],
            mount_point,
        )
    }
    fn mount_get(&self, id: MountId) -> Result<MountPoint> {
        self.one(
            &format!("SELECT {MOUNT} FROM mount_points WHERE id = ?1"),
            [id.0],
            mount_point,
        )
        .map_err(missing("mount point", id.0))
    }
    fn mount_insert(&mut self, team: TeamId, host: &str, path: &str) -> Result<MountId> {
        self.insert(
            "INSERT INTO mount_points (team_id, nfs_host, nfs_path) VALUES (?1, ?2, ?3)",
            params![team.0, host, path],
        )
        .map(MountId)
    }
    fn mount_delete(&mut self, id: MountId) -> Result<()> {
        self.exec_one("DELETE FROM mount_points WHERE id = ?1", [id.0], "mount point", id.0)
    }
    fn mount_set_quota(&mut self, m: &MountPoint) -> Result<()> {
        self.exec_one(
            "UPDATE mount_points SET dataset = ?2, quota_mode = ?3, quota_user_default = ?4, quota_group_default = ?5, \
             quota_users = ?6, quota_projects = ?7, quota_user_groups = ?8 WHERE id = ?1",
            params![
                m.id.0,
                m.dataset,
                m.quota_mode.as_str(),
                m.quota_user_default.map(|b| b as i64),
                m.quota_group_default.map(|b| b as i64),
                m.quota_users,
                m.quota_projects,
                m.quota_user_groups
            ],
            "mount point",
            m.id.0,
        )
    }
    fn quota_overrides(&self, mount: MountId) -> Result<Vec<QuotaOverride>> {
        self.rows(
            "SELECT kind, subject_id, bytes FROM quota_overrides WHERE mount_id = ?1",
            [mount.0],
            |r| {
                Ok(QuotaOverride {
                    kind: quota_kind(&r.get::<_, String>(0)?)?,
                    subject: r.get(1)?,
                    bytes: r.get::<_, Option<i64>>(2)?.map(|b| b.max(0) as u64),
                })
            },
        )
    }
    fn quota_override_set(&mut self, mount: MountId, o: QuotaOverride, keep: bool) -> Result<()> {
        if keep {
            self.exec(
                "INSERT INTO quota_overrides (mount_id, kind, subject_id, bytes) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (mount_id, kind, subject_id) DO UPDATE SET bytes = excluded.bytes",
                params![mount.0, o.kind.as_str(), o.subject, o.bytes.map(|b| b as i64)],
            )
            .map(drop)
        } else {
            self.exec(
                "DELETE FROM quota_overrides WHERE mount_id = ?1 AND kind = ?2 AND subject_id = ?3",
                params![mount.0, o.kind.as_str(), o.subject],
            )
            .map(drop)
        }
    }
    fn quota_usage(&self, mount: MountId) -> Result<Vec<portal_types::quota::QuotaUsage>> {
        self.rows(
            "SELECT kind, xid, used, quota FROM quota_usage WHERE mount_id = ?1",
            [mount.0],
            |r| {
                Ok(portal_types::quota::QuotaUsage {
                    kind: quota_kind(&r.get::<_, String>(0)?)?,
                    id: r.get::<_, i64>(1)? as u32,
                    used: r.get::<_, i64>(2)?.max(0) as u64,
                    quota: r.get::<_, i64>(3)?.max(0) as u64,
                })
            },
        )
    }
    fn quota_usage_replace(
        &mut self,
        mount: MountId,
        rows: &[portal_types::quota::QuotaUsage],
        problem: &str,
        space: Option<portal_types::quota::DatasetSpace>,
        now: i64,
    ) -> Result<()> {
        if let Some(s) = space {
            self.exec(
                "UPDATE mount_points SET space_used = ?2, space_available = ?3, space_snapshots = ?4 WHERE id = ?1",
                params![mount.0, s.used as i64, s.available as i64, s.snapshots as i64],
            )?;
        }
        // A round that failed keeps the last numbers and only says why.
        if !rows.is_empty() || problem.is_empty() {
            self.exec("DELETE FROM quota_usage WHERE mount_id = ?1", [mount.0])?;
            for r in rows {
                self.exec(
                    "INSERT OR REPLACE INTO quota_usage (mount_id, kind, xid, used, quota) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![mount.0, r.kind.as_str(), r.id, r.used as i64, r.quota as i64],
                )?;
            }
        }
        self.exec_one(
            "UPDATE mount_points SET quota_seen_at = ?2, quota_problem = ?3 WHERE id = ?1",
            params![mount.0, now, problem],
            "mount point",
            mount.0,
        )
    }

    // ---- jobs ---------------------------------------------------------------------------
    fn job_insert(&mut self, j: &NewJob) -> Result<JobId> {
        self.insert(
            "INSERT INTO volume_jobs (team_id, volume_id, kind, source, mode, created_by, created_at, owner_uid, \
             then_repair, target) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                j.team.0,
                j.volume.0,
                j.kind.as_str(),
                j.source,
                j.mode.map(|m| m.as_str()),
                j.created_by.map(|a| a.0),
                j.now,
                j.owner_uid,
                j.then_repair,
                j.target
            ],
        )
        .map(JobId)
    }
    fn job_get(&self, id: JobId) -> Result<Job> {
        self.one(&format!("SELECT {JOB} FROM volume_jobs WHERE id = ?1"), [id.0], job)
            .map_err(missing("job", id.0))
    }
    fn jobs_of_volume(&self, volume: VolumeId, limit: usize) -> Result<Vec<Job>> {
        self.rows(
            &format!("SELECT {JOB} FROM volume_jobs WHERE volume_id = ?1 ORDER BY id DESC LIMIT ?2"),
            params![volume.0, limit as i64],
            job,
        )
    }
    fn job_open_of_volume(&self, volume: VolumeId) -> Result<Option<Job>> {
        self.one(
            &format!("SELECT {JOB} FROM volume_jobs WHERE volume_id = ?1 AND status IN ('queued','running')"),
            [volume.0],
            job,
        )
        .optional()
        .map_err(db)
    }
    fn job_next(
        &self,
        team: TeamId,
        worker: TokenId,
        stale_before: i64,
        skip: &[i64],
        imports_only: bool,
    ) -> Result<Option<Job>> {
        // Numbers only, so they can stand in the statement itself.
        let skip = skip.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        self.one(
            &format!(
                "SELECT {JOB} FROM volume_jobs WHERE team_id = ?1 AND (status = 'queued' OR (status = 'running' \
                 AND (worker_token_id = ?2 OR worker_token_id IS NULL OR coalesce(heartbeat_at, 0) < ?3))) \
                 AND id NOT IN ({skip}) AND (?4 = 0 OR kind IN ({QUICK})) \
                 ORDER BY status = 'queued', kind NOT IN ({QUICK}), id LIMIT 1"
            ),
            params![team.0, worker.0, stale_before, imports_only],
            job,
        )
        .optional()
        .map_err(db)
    }
    fn job_start(&mut self, id: JobId, worker: TokenId, now: i64) -> Result<()> {
        self.exec_one(
            "UPDATE volume_jobs SET status = 'running', worker_token_id = ?2, heartbeat_at = ?3, \
             started_at = coalesce(started_at, ?3) WHERE id = ?1 AND status IN ('queued','running')",
            params![id.0, worker.0, now],
            "job",
            id.0,
        )
    }
    fn job_progress(&mut self, id: JobId, scanned: u64, changed: u64, now: i64) -> Result<()> {
        self.exec_one(
            "UPDATE volume_jobs SET scanned = ?2, changed = ?3, heartbeat_at = ?4 WHERE id = ?1 AND status = 'running'",
            params![id.0, scanned as i64, changed as i64, now],
            "job",
            id.0,
        )
    }
    fn job_finish(
        &mut self,
        id: JobId,
        status: JobStatus,
        report: &portal_types::jobs::JobReport,
        now: i64,
    ) -> Result<()> {
        let problems = serde_json::to_string(&report.problems).map_err(|e| DomainError::Internal(e.to_string()))?;
        self.exec_one(
            "UPDATE volume_jobs SET status = ?2, scanned = ?3, changed = ?4, problems = ?5, message = ?6, \
             finished_at = ?7 WHERE id = ?1 AND status IN ('queued','running')",
            params![
                id.0,
                status.as_str(),
                report.scanned as i64,
                report.changed as i64,
                problems,
                report.message,
                now
            ],
            "job",
            id.0,
        )
    }
    fn job_request_cancel(&mut self, id: JobId) -> Result<()> {
        self.exec_one(
            "UPDATE volume_jobs SET cancel_requested = 1 WHERE id = ?1 AND status = 'running'",
            [id.0],
            "job",
            id.0,
        )
    }
    fn job_then_repair(&mut self, id: JobId) -> Result<()> {
        self.exec_one(
            "UPDATE volume_jobs SET then_repair = 1 WHERE id = ?1 AND status IN ('queued','running')",
            [id.0],
            "job",
            id.0,
        )
    }

    // ---- registration requests ----------------------------------------------------------
    fn registration_insert(
        &mut self,
        team: TeamId,
        account: AccountId,
        username: &str,
        detail: &serde_json::Value,
        now: i64,
    ) -> Result<RegistrationId> {
        self.insert(
            "INSERT INTO registration_requests (team_id, account_id, username, detail, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![team.0, account.0, username, detail.to_string(), now],
        )
        .map(RegistrationId)
    }
    fn registration_get(&self, id: RegistrationId) -> Result<RegistrationRequest> {
        self.one(
            &format!(
                "SELECT {REGISTRATION} FROM registration_requests r JOIN accounts a ON a.id = r.account_id \
                 WHERE r.id = ?1"
            ),
            [id.0],
            registration,
        )
        .map_err(missing("registration request", id.0))
    }
    fn registration_list(&self, team: TeamId, pending_only: bool) -> Result<Vec<RegistrationRequest>> {
        let only = if pending_only { "AND r.status = 'pending'" } else { "" };
        self.rows(
            &format!(
                "SELECT {REGISTRATION} FROM registration_requests r JOIN accounts a ON a.id = r.account_id \
                 WHERE r.team_id = ?1 {only} ORDER BY r.id DESC"
            ),
            [team.0],
            registration,
        )
    }
    fn registrations_of_account(&self, account: AccountId) -> Result<Vec<RegistrationRequest>> {
        self.rows(
            &format!(
                "SELECT {REGISTRATION} FROM registration_requests r JOIN accounts a ON a.id = r.account_id \
                 WHERE r.account_id = ?1 ORDER BY r.id DESC"
            ),
            [account.0],
            registration,
        )
    }
    fn registration_pending_count(&self, team: TeamId) -> Result<u32> {
        self.one(
            "SELECT count(*) FROM registration_requests WHERE team_id = ?1 AND status = 'pending'",
            [team.0],
            |r| r.get(0),
        )
        .map_err(db)
    }
    fn registration_decide(
        &mut self,
        id: RegistrationId,
        status: &RegistrationStatus,
        by: Option<AccountId>,
        now: i64,
    ) -> Result<()> {
        let (user, reason) = match status {
            RegistrationStatus::Pending => (None, None),
            RegistrationStatus::Approved { user_id } => (user_id.map(|u| u.0), None),
            RegistrationStatus::Rejected { reason } => (None, Some(reason.as_str())),
        };
        self.exec_one(
            "UPDATE registration_requests SET status = ?2, user_id = ?3, reason = ?4, decided_by = ?5, \
             decided_at = ?6 WHERE id = ?1",
            params![id.0, status.as_str(), user, reason, by.map(|a| a.0), now],
            "registration request",
            id.0,
        )
    }

    // ---- audit --------------------------------------------------------------------------
    fn audit_insert(&mut self, e: &NewAudit<'_>) -> Result<()> {
        self.exec(
            "INSERT INTO audit_log (at, account_id, org_id, team_id, action, target, detail) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                e.at,
                e.account.map(|a| a.0),
                e.org.map(|o| o.0),
                e.team.map(|t| t.0),
                e.action,
                e.target,
                e.detail.to_string()
            ],
        )
        .map(drop)
    }
    fn audit_list(&self, f: &AuditFilter) -> Result<Vec<AuditEntry>> {
        let mut sql =
            String::from("SELECT id, at, account_id, org_id, team_id, action, target, detail FROM audit_log WHERE 1");
        let mut args: Vec<Value> = Vec::new();
        if f.orgs.is_some() || f.teams.is_some() {
            let orgs = f.orgs.clone().unwrap_or_default();
            let teams = f.teams.clone().unwrap_or_default();
            sql.push_str(&format!(
                " AND (org_id IN ({}) OR team_id IN ({}))",
                placeholders(orgs.len()),
                placeholders(teams.len())
            ));
            args.extend(orgs.iter().map(|o| Value::Integer(o.0)));
            args.extend(teams.iter().map(|t| Value::Integer(t.0)));
        }
        if let Some(before) = f.before_id {
            sql.push_str(" AND id < ?");
            args.push(Value::Integer(before));
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?");
        args.push(Value::Integer(i64::from(f.limit.clamp(1, 1000))));
        self.rows(&sql, params_from_iter(args), |r| {
            Ok(AuditEntry {
                id: r.get(0)?,
                at: r.get(1)?,
                account_id: r.get::<_, Option<i64>>(2)?.map(AccountId),
                org_id: r.get::<_, Option<i64>>(3)?.map(OrgId),
                team_id: r.get::<_, Option<i64>>(4)?.map(TeamId),
                action: r.get(5)?,
                target: r.get(6)?,
                detail: json(r.get(7)?),
            })
        })
    }

    // ---- identities (DESIGN §2.11) --------------------------------------------------------
    fn org_identity_range(&self, org: OrgId) -> Result<Option<(u32, u32)>> {
        self.one("SELECT lo, hi FROM org_ranges WHERE org_id = ?1", [org.0], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()
        .map_err(db)
    }
    fn org_set_identity_range(&mut self, org: OrgId, range: Option<(u32, u32)>) -> Result<()> {
        match range {
            None => self
                .exec("DELETE FROM org_ranges WHERE org_id = ?1", [org.0])
                .map(|_| ()),
            Some((lo, hi)) => self
                .exec(
                    "INSERT INTO org_ranges (org_id, lo, hi) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (org_id) DO UPDATE SET lo = excluded.lo, hi = excluded.hi",
                    params![org.0, lo, hi],
                )
                .map(|_| ()),
        }
    }
    fn identity_list(&self, org: OrgId) -> Result<Vec<Identity>> {
        self.rows(
            &format!("SELECT {IDENTITY} FROM identities WHERE org_id = ?1 ORDER BY key"),
            [org.0],
            identity,
        )
    }
    fn identity_get(&self, id: IdentityId) -> Result<Identity> {
        self.one(
            &format!("SELECT {IDENTITY} FROM identities WHERE id = ?1"),
            [id.0],
            identity,
        )
        .map_err(missing("identity", id.0))
    }
    fn identity_find(&self, org: OrgId, key: &str) -> Result<Option<Identity>> {
        self.one(
            &format!("SELECT {IDENTITY} FROM identities WHERE org_id = ?1 AND key = ?2"),
            params![org.0, key],
            identity,
        )
        .optional()
        .map_err(db)
    }
    fn identity_insert(&mut self, i: &Identity) -> Result<IdentityId> {
        self.insert(
            "INSERT INTO identities (org_id, key, gid, name_zh, name_en, description, public, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                i.org_id.0,
                i.key,
                i.gid,
                i.name_zh,
                i.name_en,
                i.description,
                i.public,
                i.created_at
            ],
        )
        .map(IdentityId)
    }
    fn identity_update(&mut self, i: &Identity) -> Result<()> {
        self.exec_one(
            "UPDATE identities SET name_zh = ?2, name_en = ?3, description = ?4, public = ?5 WHERE id = ?1",
            params![i.id.0, i.name_zh, i.name_en, i.description, i.public],
            "identity",
            i.id.0,
        )
    }
    fn identity_delete(&mut self, id: IdentityId) -> Result<()> {
        self.exec_one("DELETE FROM identities WHERE id = ?1", [id.0], "identity", id.0)
    }
    fn identity_resources(&self, id: IdentityId) -> Result<u64> {
        self.one(
            "SELECT (SELECT count(*) FROM nodes WHERE identity_id = ?1) + (SELECT count(*) FROM gpus WHERE identity_id = ?1) \
             + (SELECT count(*) FROM mount_points WHERE identity_id = ?1)",
            [id.0],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n as u64)
        .map_err(db)
    }
    fn identity_admins(&self, id: IdentityId) -> Result<Vec<Account>> {
        self.rows(
            &format!(
                "SELECT {ACCOUNT} FROM identity_admins x JOIN accounts a ON a.id = x.account_id \
                 WHERE x.identity_id = ?1 ORDER BY a.login"
            ),
            [id.0],
            account,
        )
    }
    fn identity_set_admins(&mut self, id: IdentityId, accounts: &[AccountId]) -> Result<()> {
        let ids: Vec<i64> = accounts.iter().map(|a| a.0).collect();
        self.set_links("identity_admins", "identity_id", "account_id", id.0, &ids)
    }
    fn identities_administered(&self, account: AccountId) -> Result<Vec<IdentityId>> {
        self.rows(
            "SELECT identity_id FROM identity_admins WHERE account_id = ?1",
            [account.0],
            |r| Ok(IdentityId(r.get(0)?)),
        )
    }
    fn identity_members(&self, id: IdentityId) -> Result<Vec<IdentityMember>> {
        self.rows(
            &format!("{MEMBER_SELECT} WHERE m.identity_id = ?1 ORDER BY a.login"),
            [id.0],
            member,
        )
    }
    fn identity_memberships(&self, account: AccountId) -> Result<Vec<IdentityMember>> {
        self.rows(
            &format!("{MEMBER_SELECT} WHERE m.account_id = ?1 ORDER BY m.identity_id"),
            [account.0],
            member,
        )
    }
    fn identity_member_put(
        &mut self,
        id: IdentityId,
        account: AccountId,
        expires_at: Option<i64>,
        note: &str,
        by: Option<AccountId>,
        now: i64,
    ) -> Result<()> {
        self.exec(
            "INSERT INTO identity_members (identity_id, account_id, expires_at, note, added_by, added_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (identity_id, account_id) DO UPDATE SET \
             expires_at = excluded.expires_at, note = excluded.note, warned_at = NULL, ended_seen = NULL",
            params![id.0, account.0, expires_at, note, by.map(|a| a.0), now],
        )
        .map(|_| ())
    }
    fn identity_member_remove(&mut self, id: IdentityId, account: AccountId) -> Result<()> {
        self.exec_one(
            "DELETE FROM identity_members WHERE identity_id = ?1 AND account_id = ?2",
            params![id.0, account.0],
            "member of identity",
            id.0,
        )
    }
    fn identity_members_ending(&self, from: i64, to: i64) -> Result<Vec<IdentityMember>> {
        self.rows(
            &format!(
                "{MEMBER_SELECT} WHERE m.expires_at IS NOT NULL AND m.expires_at > ?1 AND m.expires_at <= ?2 \
                 AND m.warned_at IS NULL"
            ),
            params![from, to],
            member,
        )
    }
    fn identity_member_warned(&mut self, id: IdentityId, account: AccountId, now: i64) -> Result<()> {
        self.exec(
            "UPDATE identity_members SET warned_at = ?3 WHERE identity_id = ?1 AND account_id = ?2",
            params![id.0, account.0, now],
        )
        .map(|_| ())
    }
    fn identity_members_ended(&self, now: i64) -> Result<Vec<(IdentityId, AccountId)>> {
        self.rows(
            "SELECT identity_id, account_id FROM identity_members \
             WHERE expires_at IS NOT NULL AND expires_at <= ?1 AND ended_seen IS NULL",
            [now],
            |r| Ok((IdentityId(r.get(0)?), AccountId(r.get(1)?))),
        )
    }
    fn identity_member_ended_seen(&mut self, id: IdentityId, account: AccountId, now: i64) -> Result<()> {
        self.exec(
            "UPDATE identity_members SET ended_seen = ?3 WHERE identity_id = ?1 AND account_id = ?2",
            params![id.0, account.0, now],
        )
        .map(|_| ())
    }
    fn identity_request_insert(
        &mut self,
        id: IdentityId,
        account: AccountId,
        registration: Option<RegistrationId>,
        note: &str,
        now: i64,
    ) -> Result<IdentityRequestId> {
        self.insert(
            "INSERT INTO identity_requests (identity_id, account_id, registration_id, note, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id.0, account.0, registration.map(|r| r.0), note, now],
        )
        .map(IdentityRequestId)
    }
    fn identity_request_get(&self, id: IdentityRequestId) -> Result<IdentityRequest> {
        self.one(&format!("{REQUEST_SELECT} WHERE q.id = ?1"), [id.0], identity_request)
            .map_err(missing("identity request", id.0))
    }
    fn identity_requests(&self, identity: IdentityId, pending_only: bool) -> Result<Vec<IdentityRequest>> {
        self.rows(
            &format!(
                "{REQUEST_SELECT} WHERE q.identity_id = ?1 AND (?2 = 0 OR q.status = 'pending') ORDER BY q.id DESC LIMIT 500"
            ),
            params![identity.0, pending_only],
            identity_request,
        )
    }
    fn identity_requests_of_account(&self, account: AccountId) -> Result<Vec<IdentityRequest>> {
        self.rows(
            &format!("{REQUEST_SELECT} WHERE q.account_id = ?1 ORDER BY q.id DESC LIMIT 100"),
            [account.0],
            identity_request,
        )
    }
    fn identity_request_decide(
        &mut self,
        id: IdentityRequestId,
        status: RequestStatus,
        reason: &str,
        by: Option<AccountId>,
        now: i64,
    ) -> Result<()> {
        self.exec_one(
            "UPDATE identity_requests SET status = ?2, reason = ?3, decided_by = ?4, decided_at = ?5 \
             WHERE id = ?1 AND status = 'pending'",
            params![id.0, status.as_str(), reason, by.map(|a| a.0), now],
            "pending identity request",
            id.0,
        )
    }
    fn identity_requests_of_registration(&self, registration: RegistrationId) -> Result<Vec<IdentityRequest>> {
        self.rows(
            &format!("{REQUEST_SELECT} WHERE q.registration_id = ?1 AND q.status = 'pending'"),
            [registration.0],
            identity_request,
        )
    }
    fn mount_set_identity(&mut self, id: MountId, identity: Option<IdentityId>) -> Result<()> {
        self.exec_one(
            "UPDATE mount_points SET identity_id = ?2 WHERE id = ?1",
            params![id.0, identity.map(|i| i.0)],
            "mount point",
            id.0,
        )
    }

    // ---- compute nodes and GPUs (DESIGN §11) ----------------------------------------------
    fn node_of_token(&self, token: TokenId) -> Result<Option<Node>> {
        self.one(
            &format!("SELECT {NODE} FROM nodes WHERE token_id = ?1"),
            [token.0],
            node,
        )
        .optional()
        .map_err(db)
    }
    fn node_insert(&mut self, team: TeamId, token: TokenId, hostname: &str, now: i64) -> Result<NodeId> {
        self.insert(
            "INSERT INTO nodes (team_id, token_id, hostname, seen_at) VALUES (?1, ?2, ?3, ?4)",
            params![team.0, token.0, hostname, now],
        )
        .map(NodeId)
    }
    fn node_seen(&mut self, id: NodeId, hostname: &str, now: i64) -> Result<()> {
        self.exec_one(
            "UPDATE nodes SET hostname = ?2, seen_at = ?3 WHERE id = ?1",
            params![id.0, hostname, now],
            "node",
            id.0,
        )
    }
    fn node_set_token(&mut self, id: NodeId, token: TokenId) -> Result<()> {
        self.exec_one(
            "UPDATE nodes SET token_id = ?2 WHERE id = ?1",
            params![id.0, token.0],
            "node",
            id.0,
        )
    }
    fn node_get(&self, id: NodeId) -> Result<Node> {
        self.one(&format!("SELECT {NODE} FROM nodes WHERE id = ?1"), [id.0], node)
            .map_err(missing("node", id.0))
    }
    fn node_list(&self, team: TeamId) -> Result<Vec<Node>> {
        self.rows(
            &format!("SELECT {NODE} FROM nodes WHERE team_id = ?1 ORDER BY hostname"),
            [team.0],
            node,
        )
    }
    fn node_update(&mut self, n: &Node) -> Result<()> {
        self.exec_one(
            "UPDATE nodes SET identity_id = ?2 WHERE id = ?1",
            params![n.id.0, n.identity.map(|i| i.0)],
            "node",
            n.id.0,
        )
    }
    fn node_set_own_host_groups(&mut self, id: NodeId, own: bool) -> Result<()> {
        self.exec("DELETE FROM node_host_groups WHERE node_id = ?1", [id.0])?;
        if own {
            self.exec(
                "INSERT INTO node_host_groups (node_id, user_id, key) SELECT ?1, h.user_id, h.key \
                 FROM user_host_groups h JOIN users u ON u.id = h.user_id \
                 WHERE u.team_id = (SELECT team_id FROM nodes WHERE id = ?1)",
                [id.0],
            )?;
        }
        self.exec_one(
            "UPDATE nodes SET own_host_groups = ?2 WHERE id = ?1",
            params![id.0, own],
            "node",
            id.0,
        )
    }
    fn node_host_groups(&self, id: NodeId) -> Result<Vec<(UserId, HostGroup)>> {
        self.rows(
            "SELECT user_id, key FROM node_host_groups WHERE node_id = ?1 ORDER BY user_id, key",
            [id.0],
            |r| {
                let key: String = r.get(1)?;
                let group = match key.as_str() {
                    "docker" => HostGroup::Docker,
                    "sudo" => HostGroup::Sudo,
                    _ => return Err(corrupt("host group")),
                };
                Ok((UserId(r.get(0)?), group))
            },
        )
    }
    fn node_host_group_set(&mut self, id: NodeId, group: HostGroup, users: &[UserId]) -> Result<()> {
        self.exec(
            "DELETE FROM node_host_groups WHERE node_id = ?1 AND key = ?2",
            params![id.0, group.as_str()],
        )?;
        for u in users {
            self.exec(
                "INSERT OR IGNORE INTO node_host_groups (node_id, user_id, key) VALUES (?1, ?2, ?3)",
                params![id.0, u.0, group.as_str()],
            )?;
        }
        Ok(())
    }
    fn gpus_of_node(&self, node_id: NodeId) -> Result<Vec<Gpu>> {
        self.rows(
            &format!("SELECT {GPU} FROM gpus WHERE node_id = ?1 ORDER BY present DESC, idx"),
            [node_id.0],
            gpu,
        )
    }
    fn gpu_get(&self, id: GpuId) -> Result<Gpu> {
        self.one(&format!("SELECT {GPU} FROM gpus WHERE id = ?1"), [id.0], gpu)
            .map_err(missing("GPU", id.0))
    }
    fn gpus_sync(&mut self, node_id: NodeId, seen: &[portal_types::access::ReportedGpu]) -> Result<()> {
        self.exec("UPDATE gpus SET present = 0 WHERE node_id = ?1", [node_id.0])?;
        for g in seen {
            // A card moved to another node keeps its row (and its identity) and follows.
            self.exec(
                "INSERT INTO gpus (node_id, uuid, idx, model, memory_mb, present) VALUES (?1, ?2, ?3, ?4, ?5, 1) \
                 ON CONFLICT (uuid) DO UPDATE SET node_id = excluded.node_id, idx = excluded.idx, \
                 model = excluded.model, memory_mb = excluded.memory_mb, present = 1",
                params![node_id.0, g.uuid, g.index, g.model, g.memory_mb as i64],
            )?;
        }
        Ok(())
    }
    fn gpu_set_identity(&mut self, id: GpuId, identity: Option<IdentityId>) -> Result<()> {
        self.exec_one(
            "UPDATE gpus SET identity_id = ?2 WHERE id = ?1",
            params![id.0, identity.map(|i| i.0)],
            "GPU",
            id.0,
        )
    }
    fn gpu_set_tags(&mut self, id: GpuId, tags: &Tags) -> Result<()> {
        self.exec_one(
            "UPDATE gpus SET tags = ?2 WHERE id = ?1",
            params![id.0, tags.to_json()],
            "GPU",
            id.0,
        )
    }
    fn gpu_request_insert(&mut self, r: &GpuRequest) -> Result<GpuRequestId> {
        self.insert(
            "INSERT INTO gpu_requests (team_id, group_id, nodes, gpus, start_at, end_at, purpose, status, change_of, \
             requested_by, decided_by, reason, created_at, decided_at, tags) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                r.team_id.0,
                r.group.0,
                node_ids(&r.nodes),
                gpu_ids(&r.gpus),
                r.start_at,
                r.end_at,
                r.purpose,
                r.status.as_str(),
                r.change_of.map(|e| e.0),
                r.requested_by.map(|a| a.0),
                r.decided_by.map(|a| a.0),
                r.reason,
                r.created_at,
                r.decided_at,
                r.tags.to_json()
            ],
        )
        .map(GpuRequestId)
    }
    fn gpu_request_get(&self, id: GpuRequestId) -> Result<GpuRequest> {
        self.one(
            &format!("SELECT {GPU_REQUEST} FROM gpu_requests WHERE id = ?1"),
            [id.0],
            gpu_request,
        )
        .map_err(missing("GPU request", id.0))
    }
    fn gpu_request_update(&mut self, r: &GpuRequest) -> Result<()> {
        self.exec_one(
            "UPDATE gpu_requests SET gpus = ?2, start_at = ?3, end_at = ?4, purpose = ?5, status = ?6, decided_by = ?7, \
             reason = ?8, decided_at = ?9, released_at = ?10, told = ?11, nodes = ?12, tags = ?13 WHERE id = ?1",
            params![
                r.id.0,
                gpu_ids(&r.gpus),
                r.start_at,
                r.end_at,
                r.purpose,
                r.status.as_str(),
                r.decided_by.map(|a| a.0),
                r.reason,
                r.decided_at,
                r.released_at,
                r.told,
                node_ids(&r.nodes),
                r.tags.to_json()
            ],
            "GPU request",
            r.id.0,
        )
    }
    fn gpu_request_delete(&mut self, id: GpuRequestId) -> Result<()> {
        self.exec_one("DELETE FROM gpu_requests WHERE id = ?1", [id.0], "GPU request", id.0)
    }
    fn gpu_requests_of_group(&self, group: GroupId) -> Result<Vec<GpuRequest>> {
        self.rows(
            &format!(
                "SELECT {GPU_REQUEST} FROM gpu_requests WHERE group_id = ?1 ORDER BY start_at DESC, id DESC LIMIT 200"
            ),
            [group.0],
            gpu_request,
        )
    }
    fn gpu_requests_of_node(&self, node_id: NodeId, from: i64) -> Result<Vec<GpuRequest>> {
        self.rows(
            &format!(
                "SELECT {GPU_REQUEST} FROM gpu_requests WHERE end_at > ?2 \
                 AND EXISTS (SELECT 1 FROM json_each(nodes) WHERE value = ?1) ORDER BY start_at, id"
            ),
            params![node_id.0, from],
            gpu_request,
        )
    }
    fn gpu_requests_of_requester(&self, account: AccountId, from: i64) -> Result<Vec<GpuRequest>> {
        self.rows(
            &format!(
                "SELECT {GPU_REQUEST} FROM gpu_requests WHERE requested_by = ?1 AND status = 'approved' \
                 AND change_of IS NULL AND end_at > ?2 ORDER BY start_at, id"
            ),
            params![account.0, from],
            gpu_request,
        )
    }
    fn gpu_requests_pending(&self, team: TeamId) -> Result<Vec<GpuRequest>> {
        self.rows(
            &format!("SELECT {GPU_REQUEST} FROM gpu_requests WHERE team_id = ?1 AND status = 'pending' ORDER BY id"),
            [team.0],
            gpu_request,
        )
    }
    fn gpu_requests_to_tell(&self, to: i64) -> Result<Vec<GpuRequest>> {
        self.rows(
            &format!(
                "SELECT {GPU_REQUEST} FROM gpu_requests WHERE status = 'approved' AND change_of IS NULL \
                 AND told < 3 AND end_at <= ?1 ORDER BY end_at"
            ),
            [to],
            gpu_request,
        )
    }
    fn gpu_requests_to_see(&self, now: i64) -> Result<Vec<GpuRequestId>> {
        self.rows(
            "SELECT id FROM gpu_requests WHERE status = 'approved' AND change_of IS NULL \
             AND ((start_at <= ?1 AND started_seen IS NULL) OR (end_at <= ?1 AND ended_seen IS NULL))",
            [now],
            |r| Ok(GpuRequestId(r.get(0)?)),
        )
    }
    fn gpu_request_seen(&mut self, id: GpuRequestId, now: i64) -> Result<()> {
        self.exec_one(
            "UPDATE gpu_requests SET \
             started_seen = CASE WHEN start_at <= ?2 THEN COALESCE(started_seen, ?2) END, \
             ended_seen = CASE WHEN end_at <= ?2 THEN COALESCE(ended_seen, ?2) END WHERE id = ?1",
            params![id.0, now],
            "GPU request",
            id.0,
        )
    }
}

fn ssh_key(r: &Row<'_>) -> rusqlite::Result<SshKey> {
    Ok(SshKey {
        id: r.get(0)?,
        user_id: UserId(r.get(1)?),
        key: r.get(2)?,
        comment: r.get(3)?,
    })
}

fn invitation(r: &Row<'_>) -> rusqlite::Result<Invitation> {
    Ok(Invitation {
        group: GroupId(r.get(0)?),
        user: UserId(r.get(1)?),
        invited_by: r.get::<_, Option<i64>>(2)?.map(AccountId),
        created_at: r.get(3)?,
    })
}

// ---- identities, nodes and GPUs (DESIGN §2.11, §11) --------------------------------------

fn org(r: &Row<'_>) -> rusqlite::Result<Org> {
    Ok(Org {
        id: OrgId(r.get(0)?),
        name: r.get(1)?,
        default_identity: r.get::<_, Option<i64>>(2)?.map(IdentityId),
    })
}

const IDENTITY: &str = "id, org_id, key, gid, name_zh, name_en, description, public, created_at";

fn identity(r: &Row<'_>) -> rusqlite::Result<Identity> {
    Ok(Identity {
        id: IdentityId(r.get(0)?),
        org_id: OrgId(r.get(1)?),
        key: r.get(2)?,
        gid: r.get(3)?,
        name_zh: r.get(4)?,
        name_en: r.get(5)?,
        description: r.get(6)?,
        public: r.get(7)?,
        created_at: r.get(8)?,
    })
}

const MEMBER_SELECT: &str = "SELECT m.identity_id, m.account_id, a.login, a.display_name, m.expires_at, m.note, \
                             b.login, m.added_at, m.warned_at FROM identity_members m \
                             JOIN accounts a ON a.id = m.account_id LEFT JOIN accounts b ON b.id = m.added_by";

fn member(r: &Row<'_>) -> rusqlite::Result<IdentityMember> {
    Ok(IdentityMember {
        identity: IdentityId(r.get(0)?),
        account: AccountId(r.get(1)?),
        login: r.get(2)?,
        display_name: r.get(3)?,
        expires_at: r.get(4)?,
        note: r.get(5)?,
        added_by: r.get(6)?,
        added_at: r.get(7)?,
        warned_at: r.get(8)?,
    })
}

const REQUEST_SELECT: &str = "SELECT q.id, q.identity_id, q.account_id, a.login, a.display_name, q.registration_id, \
                              q.note, q.status, q.reason, q.decided_by, q.created_at, q.decided_at \
                              FROM identity_requests q JOIN accounts a ON a.id = q.account_id";

fn identity_request(r: &Row<'_>) -> rusqlite::Result<IdentityRequest> {
    Ok(IdentityRequest {
        id: IdentityRequestId(r.get(0)?),
        identity: IdentityId(r.get(1)?),
        account: AccountId(r.get(2)?),
        login: r.get(3)?,
        display_name: r.get(4)?,
        registration: r.get::<_, Option<i64>>(5)?.map(RegistrationId),
        note: r.get(6)?,
        status: match r.get::<_, String>(7)?.as_str() {
            "pending" => RequestStatus::Pending,
            "approved" => RequestStatus::Approved,
            "rejected" => RequestStatus::Rejected,
            "cancelled" => RequestStatus::Cancelled,
            _ => return Err(corrupt("identity request status")),
        },
        reason: r.get(8)?,
        decided_by: r.get::<_, Option<i64>>(9)?.map(AccountId),
        created_at: r.get(10)?,
        decided_at: r.get(11)?,
    })
}

const NODE: &str = "id, team_id, token_id, hostname, seen_at, identity_id, own_host_groups";

fn node(r: &Row<'_>) -> rusqlite::Result<Node> {
    Ok(Node {
        id: NodeId(r.get(0)?),
        team_id: TeamId(r.get(1)?),
        token_id: TokenId(r.get(2)?),
        hostname: r.get(3)?,
        seen_at: r.get(4)?,
        identity: r.get::<_, Option<i64>>(5)?.map(IdentityId),
        own_host_groups: r.get(6)?,
    })
}

const PASSKEY: &str = "id, account_id, credential_id, public_key, alg, sign_count, name, transports, backed_up, \
                       created_at, last_used_at";

fn passkey(r: &Row<'_>) -> rusqlite::Result<Passkey> {
    Ok(Passkey {
        id: r.get(0)?,
        account: AccountId(r.get(1)?),
        credential_id: r.get(2)?,
        public_key: r.get(3)?,
        alg: r.get(4)?,
        sign_count: r.get(5)?,
        name: r.get(6)?,
        transports: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
        backed_up: r.get(8)?,
        created_at: r.get(9)?,
        last_used_at: r.get(10)?,
    })
}

const GPU: &str = "id, node_id, uuid, idx, model, memory_mb, present, identity_id, tags";

fn gpu(r: &Row<'_>) -> rusqlite::Result<Gpu> {
    Ok(Gpu {
        id: GpuId(r.get(0)?),
        node: NodeId(r.get(1)?),
        uuid: r.get(2)?,
        index: r.get(3)?,
        model: r.get(4)?,
        memory_mb: r.get::<_, i64>(5)?.max(0) as u64,
        present: r.get(6)?,
        identity: r.get::<_, Option<i64>>(7)?.map(IdentityId),
        tags: Tags::from_json(&r.get::<_, String>(8)?).ok_or_else(|| corrupt("GPU tags"))?,
    })
}

const GPU_REQUEST: &str = "id, team_id, group_id, nodes, gpus, start_at, end_at, purpose, status, change_of, \
                           requested_by, decided_by, reason, created_at, decided_at, released_at, told, tags";

fn gpu_ids(ids: &[GpuId]) -> String {
    serde_json::to_string(&ids.iter().map(|g| g.0).collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into())
}

fn node_ids(ids: &[NodeId]) -> String {
    serde_json::to_string(&ids.iter().map(|n| n.0).collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into())
}

fn gpu_request(r: &Row<'_>) -> rusqlite::Result<GpuRequest> {
    let gpus: Vec<i64> = serde_json::from_str(&r.get::<_, String>(4)?).map_err(|_| corrupt("GPU request gpus"))?;
    let nodes: Vec<i64> = serde_json::from_str(&r.get::<_, String>(3)?).map_err(|_| corrupt("GPU request nodes"))?;
    Ok(GpuRequest {
        id: GpuRequestId(r.get(0)?),
        team_id: TeamId(r.get(1)?),
        group: GroupId(r.get(2)?),
        nodes: nodes.into_iter().map(NodeId).collect(),
        gpus: gpus.into_iter().map(GpuId).collect(),
        start_at: r.get(5)?,
        end_at: r.get(6)?,
        purpose: r.get(7)?,
        status: GpuRequestStatus::parse(&r.get::<_, String>(8)?).ok_or_else(|| corrupt("GPU request status"))?,
        change_of: r.get::<_, Option<i64>>(9)?.map(GpuRequestId),
        requested_by: r.get::<_, Option<i64>>(10)?.map(AccountId),
        decided_by: r.get::<_, Option<i64>>(11)?.map(AccountId),
        reason: r.get(12)?,
        created_at: r.get(13)?,
        decided_at: r.get(14)?,
        released_at: r.get(15)?,
        told: r.get(16)?,
        tags: Tags::from_json(&r.get::<_, String>(17)?).ok_or_else(|| corrupt("GPU request tags"))?,
    })
}
