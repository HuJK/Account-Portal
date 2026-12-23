//! SQLite connection setup and migrations (DESIGN §7.1).

use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use portal_core::DomainError;
use rusqlite::{Connection, TransactionBehavior};

use crate::store::SqliteStore;

/// Applied in order; `PRAGMA user_version` records how many have run.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_core", include_str!("../migrations/0001_core.sql")),
    ("0002_triggers", include_str!("../migrations/0002_triggers.sql")),
    ("0003_storage", include_str!("../migrations/0003_storage.sql")),
    ("0004_auth", include_str!("../migrations/0004_auth.sql")),
    ("0005_registration", include_str!("../migrations/0005_registration.sql")),
    (
        "0006_group_display_name",
        include_str!("../migrations/0006_group_display_name.sql"),
    ),
    (
        "0007_group_visibility",
        include_str!("../migrations/0007_group_visibility.sql"),
    ),
    ("0008_volume_jobs", include_str!("../migrations/0008_volume_jobs.sql")),
    ("0009_mount_points", include_str!("../migrations/0009_mount_points.sql")),
    ("0010_mount_serial", include_str!("../migrations/0010_mount_serial.sql")),
    ("0011_browse", include_str!("../migrations/0011_browse.sql")),
    ("0012_then_repair", include_str!("../migrations/0012_then_repair.sql")),
    ("0013_quotas", include_str!("../migrations/0013_quotas.sql")),
    (
        "0014_roles_and_group_approval",
        include_str!("../migrations/0014_roles_and_group_approval.sql"),
    ),
    (
        "0015_group_description_quota",
        include_str!("../migrations/0015_group_description_quota.sql"),
    ),
    ("0016_volume_moves", include_str!("../migrations/0016_volume_moves.sql")),
    (
        "0017_user_group_quota",
        include_str!("../migrations/0017_user_group_quota.sql"),
    ),
    (
        "0018_notifications",
        include_str!("../migrations/0018_notifications.sql"),
    ),
    ("0019_homes", include_str!("../migrations/0019_homes.sql")),
    (
        "0020_dataset_space",
        include_str!("../migrations/0020_dataset_space.sql"),
    ),
    (
        "0021_project_drafts",
        include_str!("../migrations/0021_project_drafts.sql"),
    ),
    (
        "0022_identities_gpus",
        include_str!("../migrations/0022_identities_gpus.sql"),
    ),
    (
        "0023_node_host_groups",
        include_str!("../migrations/0023_node_host_groups.sql"),
    ),
    (
        "0024_default_identity",
        include_str!("../migrations/0024_default_identity.sql"),
    ),
    ("0025_gpu_service", include_str!("../migrations/0025_gpu_service.sql")),
    (
        "0026_gpu_service_gone",
        include_str!("../migrations/0026_gpu_service_gone.sql"),
    ),
    ("0027_claims", include_str!("../migrations/0027_claims.sql")),
    (
        "0028_team_everyone",
        include_str!("../migrations/0028_team_everyone.sql"),
    ),
    (
        "0029_everyone_special",
        include_str!("../migrations/0029_everyone_special.sql"),
    ),
    ("0030_plans", include_str!("../migrations/0030_plans.sql")),
    ("0031_web_push", include_str!("../migrations/0031_web_push.sql")),
    ("0032_gpu_rules", include_str!("../migrations/0032_gpu_rules.sql")),
    ("0033_passkeys", include_str!("../migrations/0033_passkeys.sql")),
    (
        "0034_group_invitations",
        include_str!("../migrations/0034_group_invitations.sql"),
    ),
    (
        "0035_account_disabled",
        include_str!("../migrations/0035_account_disabled.sql"),
    ),
    ("0036_subgroups", include_str!("../migrations/0036_subgroups.sql")),
];

/// Read connections kept around; more are opened on demand and dropped afterwards.
const READERS_KEPT: usize = 8;

/// One writer, many readers (DESIGN §7.1, work item DB-02). Writes queue on the writer's
/// mutex and run as `BEGIN IMMEDIATE` transactions, so a request never sees `SQLITE_BUSY`
/// from another request of this process. Readers are separate `query_only` connections:
/// under WAL they are not blocked by the writer, which keeps the machines' polling cheap.
pub struct Db {
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    /// `None` for an in-memory database, where the writer serves reads as well.
    path: Option<String>,
    /// Counts the write transactions that changed something; whoever waits for news (a
    /// machine's long poll, DESIGN §6.2) wakes up on it and looks again.
    changed: tokio::sync::watch::Sender<u64>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic inside a transaction rolled it back when the transaction was dropped; the
    // connection itself is fine.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn internal(e: impl std::fmt::Display) -> DomainError {
    DomainError::Internal(e.to_string())
}

impl Db {
    pub fn open(path: &str) -> Result<Self> {
        Ok(Self {
            writer: Mutex::new(open(path)?),
            readers: Mutex::new(Vec::new()),
            changed: tokio::sync::watch::channel(0).0,
            path: Some(path.to_string()),
        })
    }

    #[cfg(test)]
    pub fn memory() -> Self {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        migrate(&conn).unwrap();
        Self {
            writer: Mutex::new(conn),
            readers: Mutex::new(Vec::new()),
            changed: tokio::sync::watch::channel(0).0,
            path: None,
        }
    }

    /// The bare connection, for tests that look at what is really stored.
    #[cfg(test)]
    pub fn raw<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        f(&lock(&self.writer))
    }

    /// One unit of work: committed when `f` returns `Ok`, rolled back otherwise.
    pub fn write<T>(
        &self,
        f: impl FnOnce(&mut SqliteStore<'_>) -> std::result::Result<T, DomainError>,
    ) -> std::result::Result<T, DomainError> {
        let mut conn = lock(&self.writer);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        let before = tx.total_changes();
        let out = f(&mut SqliteStore::new(&tx))?;
        let changed = tx.total_changes() != before;
        tx.commit().map_err(internal)?;
        // Only real changes: a machine asking for work and finding none writes nothing, and
        // must not wake the others who are waiting.
        if changed {
            self.changed.send_modify(|n| *n = n.wrapping_add(1));
        }
        Ok(out)
    }

    /// Wakes up after the next write that changed something.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// A consistent read-only view. Anything `f` tries to write fails.
    pub fn read<T>(
        &self,
        f: impl FnOnce(&mut SqliteStore<'_>) -> std::result::Result<T, DomainError>,
    ) -> std::result::Result<T, DomainError> {
        let Some(path) = &self.path else {
            let mut conn = lock(&self.writer);
            let tx = conn.transaction().map_err(internal)?;
            return f(&mut SqliteStore::new(&tx));
        };
        let pooled = lock(&self.readers).pop();
        let mut conn = match pooled {
            Some(c) => c,
            None => {
                let c = Connection::open(path).map_err(internal)?;
                configure(&c).map_err(internal)?;
                c.pragma_update(None, "query_only", "ON").map_err(internal)?;
                c
            }
        };
        let out = {
            let tx = conn.transaction().map_err(internal)?;
            f(&mut SqliteStore::new(&tx))
        };
        let mut pool = lock(&self.readers);
        if pool.len() < READERS_KEPT {
            pool.push(conn);
        }
        out
    }
}

pub fn open(path: &str) -> Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("open {path}"))?;
    configure(&conn)?;
    migrate(&conn)?;
    Ok(conn)
}

fn configure(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    Ok(())
}

pub fn migrate(conn: &Connection) -> Result<()> {
    let done: usize = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (i, (name, sql)) in MIGRATIONS.iter().enumerate().skip(done) {
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE;\n{sql}\nPRAGMA user_version = {};\nCOMMIT;",
            i + 1
        ))
        .with_context(|| format!("migration {name}"))?;
    }
    Ok(())
}

/// Integration tests against the invariant table of DESIGN §2.4 / §10.6 (work item DB-03
/// extends this to every row of the table).
#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO orgs (id, name) VALUES (1, 'ntu');
             INSERT INTO teams (id, org_id, name) VALUES (1, 1, 'nlplab');
             INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (1, 'uid', 5000, 5999), (1, 'gid', 6500, 6599);
             INSERT INTO users (id, team_id, username, uid, gid) VALUES (1, 1, 'alice', 5001, 5001);",
        )
        .unwrap();
        conn
    }

    fn err(conn: &Connection, sql: &str) -> String {
        conn.execute_batch(sql).expect_err(sql).to_string()
    }

    fn one<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn migrate_is_idempotent() {
        let conn = db();
        migrate(&conn).unwrap();
        assert_eq!(one::<i64>(&conn, "PRAGMA user_version"), MIGRATIONS.len() as i64);
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM volume_templates"), 2);
    }

    /// DESIGN §11.2 (v0.33): a claim becomes a plan with its one server; a request to extend
    /// becomes a change with the plan's start, its servers and GPUs, and the new end.
    #[test]
    fn claims_become_plans() {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        let at = MIGRATIONS.iter().position(|(n, _)| *n == "0030_plans").unwrap();
        for (i, (_, sql)) in MIGRATIONS.iter().enumerate().take(at) {
            conn.execute_batch(&format!("BEGIN; {sql}\nPRAGMA user_version = {}; COMMIT;", i + 1))
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO orgs (id, name) VALUES (1, 'ntu');
             INSERT INTO teams (id, org_id, name) VALUES (1, 1, 'nlplab');
             INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (1, 'uid', 5000, 5999), (1, 'gid', 6500, 6599);
             INSERT INTO groups (id, team_id, name, gid, kind) VALUES (10, 1, 'asr', 6500, 'normal');
             INSERT INTO machine_tokens (id, team_id, name, token_hash) VALUES (1, 1, 'n1', x'01');
             INSERT INTO nodes (id, team_id, token_id, hostname) VALUES (7, 1, 1, 'deep01');
             INSERT INTO gpu_requests (id, team_id, group_id, node_id, gpus, start_at, end_at, purpose, status, created_at)
               VALUES (1, 1, 10, 7, '[3,4]', 100, 200, 'ASR', 'approved', 50);
             INSERT INTO gpu_requests (id, team_id, group_id, node_id, gpus, start_at, end_at, status, extends, created_at)
               VALUES (2, 1, 10, 7, '[3,4]', 200, 300, 'pending', 1, 60);",
        )
        .unwrap();
        let serial = one::<i64>(&conn, "SELECT serial FROM teams WHERE id = 1");
        migrate(&conn).unwrap();
        let rows: Vec<(i64, String, String, i64, i64, Option<i64>)> = conn
            .prepare("SELECT id, nodes, gpus, start_at, end_at, change_of FROM gpu_requests ORDER BY id")
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            rows,
            [
                (1, "[7]".into(), "[3,4]".into(), 100, 200, None),
                (2, "[7]".into(), "[3,4]".into(), 100, 300, Some(1)),
            ]
        );
        // nobody's access changed in it
        assert_eq!(one::<i64>(&conn, "SELECT serial FROM teams WHERE id = 1"), serial);
        // a plan's servers count for logging in, its change goes with it
        conn.execute_batch("UPDATE gpu_requests SET nodes = '[7,8]' WHERE id = 1;")
            .unwrap();
        assert!(one::<i64>(&conn, "SELECT serial FROM teams WHERE id = 1") > serial);
        conn.execute_batch("DELETE FROM gpu_requests WHERE id = 1;").unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM gpu_requests"), 0);
    }

    /// DESIGN §2.9: project groups that waited for approval, or were sent back, become
    /// drafts with their members; nothing else is touched.
    #[test]
    fn pending_groups_become_drafts() {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        let at = MIGRATIONS
            .iter()
            .position(|(n, _)| *n == "0021_project_drafts")
            .unwrap();
        for (i, (_, sql)) in MIGRATIONS.iter().enumerate().take(at) {
            conn.execute_batch(&format!("BEGIN; {sql}\nPRAGMA user_version = {}; COMMIT;", i + 1))
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO orgs (id, name) VALUES (1, 'ntu');
             INSERT INTO teams (id, org_id, name) VALUES (1, 1, 'nlplab');
             INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (1, 'uid', 5000, 5999), (1, 'gid', 6500, 6599);
             INSERT INTO users (id, team_id, username, uid, gid) VALUES (1, 1, 'alice', 5001, 5001), (2, 1, 'bob', 5002, 5002);
             INSERT INTO groups (id, team_id, name, gid, kind, owner_user_id, status, status_reason, description, quota_bytes)
               VALUES (10, 1, 'asked', 6500, 'normal', 1, 'pending', '', 'ASR', 1099511627776),
                      (11, 1, 'no', 6501, 'normal', 2, 'rejected', 'say why', '', NULL),
                      (12, 1, 'live', 6502, 'normal', 1, 'active', '', '', NULL);
             INSERT INTO group_members (group_id, user_id) VALUES (10, 1), (10, 2), (12, 2);",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let drafts: Vec<(String, i64, String, String, String, Option<i64>)> = conn
            .prepare(
                "SELECT name, owner_user_id, status, reason, members, quota_bytes FROM project_drafts ORDER BY name",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            drafts,
            [
                (
                    "asked".into(),
                    1,
                    "submitted".into(),
                    "".into(),
                    "[2]".into(),
                    Some(1 << 40)
                ),
                ("no".into(), 2, "rejected".into(), "say why".into(), "[]".into(), None)
            ]
        );
        assert_eq!(
            one::<String>(&conn, "SELECT group_concat(name) FROM groups WHERE kind = 'normal'"),
            "live"
        );
        assert_eq!(
            one::<i64>(&conn, "SELECT count(*) FROM group_members WHERE group_id = 12"),
            1
        );
    }

    /// DESIGN §11.2 (v0.34): the longest plan and the threshold for approving on its own become
    /// the rule items that do the same; a new team gets what the defaults were. The entitlement
    /// to ask for plans goes with being a member.
    #[test]
    fn gpu_settings_become_rules() {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        let at = MIGRATIONS.iter().position(|(n, _)| *n == "0032_gpu_rules").unwrap();
        for (i, (_, sql)) in MIGRATIONS.iter().enumerate().take(at) {
            conn.execute_batch(&format!("BEGIN; {sql}\nPRAGMA user_version = {}; COMMIT;", i + 1))
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO orgs (id, name) VALUES (1, 'ntu');
             INSERT INTO teams (id, org_id, name, gpu_max_days) VALUES (1, 1, 'lab', 28);
             INSERT INTO teams (id, org_id, name, gpu_max_days, gpu_auto_gpus, gpu_auto_days) VALUES (2, 1, 'auto', 14, 2, 3);",
        )
        .unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch("INSERT INTO teams (id, org_id, name) VALUES (3, 1, 'new');")
            .unwrap();
        let rules = |t: i64| {
            portal_core::gpu_rules::GpuRules::from_json(&one::<String>(
                &conn,
                &format!("SELECT gpu_rules FROM teams WHERE id = {t}"),
            ))
            .unwrap()
            .to_json()
        };
        assert_eq!(rules(1), serde_json::json!({ "reject": { "days": 28 }, "accept": {} }));
        assert_eq!(
            rules(2),
            serde_json::json!({ "reject": { "days": 14 }, "accept": { "days": 3, "gpus": 2, "conflicts": 0 } })
        );
        assert_eq!(rules(3), serde_json::json!({ "reject": { "days": 14 }, "accept": {} }));

        // only a member is given an entitlement, and leaving takes it away
        conn.execute_batch(
            "INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (1, 'uid', 5000, 5999), (1, 'gid', 6500, 6599);
             INSERT INTO users (id, team_id, username, uid, gid) VALUES (1, 1, 'alice', 5001, 5001), (2, 1, 'bob', 5002, 5002);
             INSERT INTO groups (id, team_id, name, gid, kind, owner_user_id) VALUES (10, 1, 'asr', 6500, 'normal', 1);
             INSERT INTO group_members (group_id, user_id) VALUES (10, 1), (10, 2);
             INSERT INTO group_entitlements (group_id, user_id, entitlement) VALUES (10, 2, 'plans');",
        )
        .unwrap();
        assert!(err(&conn, "INSERT INTO group_entitlements VALUES (10, 1, 'volumes')").contains("CHECK"));
        conn.execute_batch("DELETE FROM group_members WHERE user_id = 2;")
            .unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM group_entitlements"), 0);
        assert!(err(&conn, "INSERT INTO group_entitlements VALUES (10, 2, 'plans')").contains("FOREIGN KEY"));
    }

    /// DESIGN §2.4 (v0.31): the group a team names as team-everyone has everybody of the
    /// team in it, and keeps them while they are in the team; every claim has a group.
    #[test]
    fn team_everyone_has_everybody() {
        let conn = db();
        conn.execute_batch(
            "INSERT INTO teams (id, org_id, name) VALUES (2, 1, 'quiet');
             INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (2, 'uid', 7000, 7999), (2, 'gid', 8500, 8599);
             INSERT INTO users (id, team_id, username, uid, gid) VALUES (2, 1, 'bob', 5002, 5002), (3, 2, 'carol', 7001, 7001);
             INSERT INTO groups (id, team_id, name, gid, kind, owner_user_id) VALUES (10, 1, 'team-everyone', 6500, 'normal', NULL),
                                                                                     (11, 1, 'asr', 6501, 'normal', 1),
                                                                                     (12, 2, 'team-everyone', 8500, 'normal', NULL),
                                                                                     (13, 1, 'admined', 6502, 'normal', NULL);
             INSERT INTO group_members (group_id, user_id) VALUES (11, 1);
             INSERT INTO group_admins (group_id, user_id) VALUES (13, 1);",
        )
        .unwrap();
        let members = |g: i64| {
            one::<String>(
                &conn,
                &format!("SELECT group_concat(user_id) FROM group_members WHERE group_id = {g}"),
            )
        };

        // a group of the team without an owner or admins
        for g in [1, 11, 12, 13] {
            assert!(
                err(&conn, &format!("UPDATE teams SET everyone_group_id = {g} WHERE id = 1"))
                    .contains("without an owner")
            );
        }
        // naming it puts everybody in; a user made later joins
        let serial = one::<i64>(&conn, "SELECT serial FROM teams WHERE id = 1");
        conn.execute_batch("UPDATE teams SET everyone_group_id = 10 WHERE id = 1;")
            .unwrap();
        assert_eq!(members(10), "1,2");
        assert!(one::<i64>(&conn, "SELECT serial FROM teams WHERE id = 1") > serial);
        conn.execute_batch("INSERT INTO users (id, team_id, username, uid, gid) VALUES (4, 1, 'dave', 5004, 5004);")
            .unwrap();
        assert_eq!(members(10), "1,2,4");
        assert_eq!(
            one::<i64>(&conn, "SELECT count(*) FROM group_members WHERE user_id = 3"),
            0
        );

        // nobody is taken out while in the team; deleting the user is fine
        assert!(err(&conn, "DELETE FROM group_members WHERE group_id = 10 AND user_id = 1").contains("team-everyone"));
        conn.execute_batch("DELETE FROM users WHERE id = 4;").unwrap();
        assert_eq!(members(10), "1,2");

        // named for good: not another, not none, not deleted, not renamed, no owner, no admins
        assert!(err(&conn, "UPDATE teams SET everyone_group_id = NULL WHERE id = 1").contains("fixed"));
        conn.execute_batch("UPDATE teams SET everyone_group_id = 10 WHERE id = 1;")
            .unwrap();
        assert!(err(&conn, "DELETE FROM groups WHERE id = 10").contains("as long as its team"));
        assert!(err(&conn, "UPDATE groups SET name = 'all' WHERE id = 10").contains("immutable"));
        assert!(err(&conn, "UPDATE groups SET owner_user_id = 1 WHERE id = 10").contains("immutable"));
        assert!(err(&conn, "INSERT INTO group_admins (group_id, user_id) VALUES (10, 1)").contains("no admins"));
        // its gid may move, as any group's
        conn.execute_batch("UPDATE groups SET gid = 6599 WHERE id = 10;")
            .unwrap();

        // a user group: nobody added, no admins
        let own = one::<i64>(&conn, "SELECT id FROM groups WHERE user_id = 2");
        assert!(err(
            &conn,
            &format!("INSERT INTO group_members (group_id, user_id) VALUES ({own}, 1)")
        )
        .contains("user group"));
        assert!(err(
            &conn,
            &format!("INSERT INTO group_admins (group_id, user_id) VALUES ({own}, 1)")
        )
        .contains("no admins"));

        // deleting a team takes its team-everyone with it
        conn.execute_batch("UPDATE teams SET everyone_group_id = 12 WHERE id = 2; DELETE FROM teams WHERE id = 2;")
            .unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM groups WHERE id = 12"), 0);

        // every claim has a group
        conn.execute_batch(
            "INSERT INTO machine_tokens (id, team_id, name, token_hash) VALUES (1, 1, 'n1', x'01');
             INSERT INTO nodes (id, team_id, token_id, hostname) VALUES (1, 1, 1, 'deep01');",
        )
        .unwrap();
        assert!(err(
            &conn,
            "INSERT INTO gpu_requests (team_id, group_id, nodes, gpus, start_at, end_at, status, created_at)
             VALUES (1, NULL, '[1]', '[]', 1, 2, 'approved', 1)"
        )
        .contains("NOT NULL"));
    }

    /// DESIGN §10.3: the default templates open one level for everybody's own volumes.
    #[test]
    fn default_templates_parse() {
        use portal_core::entity::{ChildOwner, ChildPolicy};
        use portal_core::storage::TemplateSpec;
        let conn = db();
        let mut open = Vec::new();
        for key in ["dataset", "models"] {
            let spec: String = conn
                .query_row("SELECT spec FROM volume_templates WHERE key = ?1", [key], |r| r.get(0))
                .unwrap();
            let spec: TemplateSpec = serde_json::from_str(&spec).unwrap();
            assert_eq!(spec.key, key);
            for sub in &spec.subs {
                if let Some(c) = sub.children {
                    assert_eq!((c.create, c.owner), (ChildPolicy::Everyone, ChildOwner::Creator));
                    open.push(sub.name.clone());
                }
            }
        }
        assert_eq!(open, ["preprocessed", "adapters"]);
    }

    #[test]
    fn user_group_is_created_and_follows_its_user() {
        let conn = db();
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT name || ':' || gid || ':' || kind FROM groups WHERE user_id = 1"
            ),
            "alice:5001:user"
        );

        conn.execute_batch("UPDATE users SET username = 'alicia', uid = 5010 WHERE id = 1")
            .unwrap();
        assert_eq!(
            one::<String>(&conn, "SELECT name || ':' || gid FROM groups WHERE user_id = 1"),
            "alicia:5010"
        );
        assert_eq!(one::<i64>(&conn, "SELECT gid FROM users WHERE id = 1"), 5010);
    }

    #[test]
    fn user_group_cannot_be_touched_directly() {
        let conn = db();
        assert!(err(&conn, "DELETE FROM groups WHERE user_id = 1").contains("bound to its user"));
        assert!(err(&conn, "UPDATE groups SET gid = 5002 WHERE user_id = 1").contains("immutable"));
        assert!(err(&conn, "UPDATE groups SET owner_user_id = NULL WHERE user_id = 1").contains("immutable"));
        // Deleting the user takes the group with it.
        conn.execute_batch("DELETE FROM users WHERE id = 1").unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM groups"), 0);
    }

    #[test]
    fn ids_must_be_in_range_and_unique() {
        let conn = db();
        assert!(err(
            &conn,
            "INSERT INTO users (team_id, username, uid, gid) VALUES (1, 'bob', 4999, 4999)"
        )
        .contains("managed_uid_range"));
        assert!(err(&conn, "UPDATE users SET uid = 7000 WHERE id = 1").contains("managed_uid_range"));
        assert!(err(
            &conn,
            "INSERT INTO users (team_id, username, uid, gid) VALUES (1, 'bob', 5002, 6501)"
        )
        .contains("invalid primary gid"));
        assert!(err(
            &conn,
            "INSERT INTO groups (team_id, name, gid, kind) VALUES (1, 'gpu', 5500, 'normal')"
        )
        .contains("managed_gid_range"));
        // A normal group may not take a user's name; a user may not take a group's name.
        assert!(err(
            &conn,
            "INSERT INTO groups (team_id, name, gid, kind) VALUES (1, 'alice', 6501, 'normal')"
        )
        .contains("UNIQUE"));
        conn.execute_batch("INSERT INTO groups (team_id, name, gid, kind) VALUES (1, 'gpu', 6501, 'normal')")
            .unwrap();
        assert!(err(
            &conn,
            "INSERT INTO users (team_id, username, uid, gid) VALUES (1, 'gpu', 5002, 5002)"
        )
        .contains("UNIQUE"));
        // Primary gid may point at a normal group.
        conn.execute_batch("INSERT INTO users (team_id, username, uid, gid) VALUES (1, 'bob', 5002, 6501)")
            .unwrap();
    }

    #[test]
    fn ranges_do_not_overlap() {
        let conn = db();
        assert!(err(
            &conn,
            "INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (1, 'gid', 5999, 6100)"
        )
        .contains("overlap"));
        assert!(err(
            &conn,
            "INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (1, 'uid', 500, 900)"
        )
        .contains("CHECK"));
        // Another team is its own namespace.
        conn.execute_batch(
            "INSERT INTO teams (id, org_id, name) VALUES (2, 1, 'cvlab');
             INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (2, 'uid', 5000, 5999);",
        )
        .unwrap();
    }

    #[test]
    fn members_must_share_the_team() {
        let conn = db();
        conn.execute_batch(
            "INSERT INTO teams (id, org_id, name) VALUES (2, 1, 'cvlab');
             INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (2, 'uid', 5000, 5999);
             INSERT INTO users (id, team_id, username, uid, gid) VALUES (2, 2, 'carol', 5001, 5001);
             INSERT INTO groups (id, team_id, name, gid, kind) VALUES (100, 1, 'gpu', 6501, 'normal');",
        )
        .unwrap();
        assert!(err(&conn, "INSERT INTO group_members (group_id, user_id) VALUES (100, 2)").contains("same team"));
        conn.execute_batch("INSERT INTO group_members (group_id, user_id) VALUES (100, 1)")
            .unwrap();
    }

    /// DESIGN §2.12 (v0.42): subgroups make a tree of project groups of one team; whoever is
    /// in a subgroup is in every group above it.
    #[test]
    fn subgroups_make_a_tree() {
        let conn = db();
        conn.execute_batch(
            "INSERT INTO users (id, team_id, username, uid, gid) VALUES (2, 1, 'bob', 5002, 5002), (3, 1, 'carol', 5003, 5003);
             INSERT INTO groups (id, team_id, name, gid, kind) VALUES (100, 1, 'anti', 6501, 'normal'),
               (101, 1, 'anti-data', 6502, 'normal'), (102, 1, 'anti-code', 6503, 'normal'), (103, 1, 'deep', 6504, 'normal');
             INSERT INTO group_members (group_id, user_id) VALUES (100, 1), (101, 2), (102, 3), (103, 2);",
        )
        .unwrap();
        let serial = || one::<i64>(&conn, "SELECT serial FROM teams WHERE id = 1");
        let before = serial();
        conn.execute_batch(
            "INSERT INTO group_parents (group_id, parent_id) VALUES (101, 100), (102, 100), (103, 101);",
        )
        .unwrap();
        assert!(serial() > before);
        let members = |g: i64| {
            one::<String>(
                &conn,
                &format!("SELECT group_concat(user_id) FROM (SELECT user_id FROM group_members_all WHERE group_id = {g} ORDER BY user_id)"),
            )
        };
        assert_eq!(members(100), "1,2,3");
        assert_eq!(members(101), "2");
        assert_eq!(members(102), "3");
        assert_eq!(
            one::<i64>(&conn, "SELECT count(*) FROM group_below WHERE group_id = 100"),
            4
        );
        // One group above at most, never below itself however far down, only project groups of the team.
        assert!(err(
            &conn,
            "INSERT INTO group_parents (group_id, parent_id) VALUES (101, 102)"
        )
        .contains("UNIQUE"));
        assert!(err(&conn, "UPDATE group_parents SET parent_id = 102 WHERE group_id = 101").contains("delete the row"));
        assert!(err(
            &conn,
            "INSERT INTO group_parents (group_id, parent_id) VALUES (100, 103)"
        )
        .contains("below itself"));
        assert!(err(
            &conn,
            "INSERT INTO group_parents (group_id, parent_id) VALUES (100, 100)"
        )
        .contains("below itself"));
        let own = one::<i64>(&conn, "SELECT id FROM groups WHERE kind = 'user' AND user_id = 1");
        assert!(err(
            &conn,
            &format!("INSERT INTO group_parents (group_id, parent_id) VALUES ({own}, 100)")
        )
        .contains("project groups"));
        conn.execute_batch(
            "INSERT INTO teams (id, org_id, name) VALUES (2, 1, 'cvlab');
             INSERT INTO team_ranges (team_id, kind, lo, hi) VALUES (2, 'gid', 6500, 6599);
             INSERT INTO groups (id, team_id, name, gid, kind) VALUES (200, 2, 'vision', 6501, 'normal');",
        )
        .unwrap();
        assert!(err(
            &conn,
            "INSERT INTO group_parents (group_id, parent_id) VALUES (200, 100)"
        )
        .contains("same team"));
        // A group with subgroups is not deleted alone; a subgroup is, and its members leave the groups above.
        assert!(err(&conn, "DELETE FROM groups WHERE id = 101").contains("FOREIGN KEY"));
        conn.execute_batch("DELETE FROM groups WHERE id = 103; DELETE FROM groups WHERE id = 101;")
            .unwrap();
        assert_eq!(members(100), "1,3");
        // Deleting the whole team takes the tree with it.
        conn.execute_batch("DELETE FROM teams WHERE id = 1").unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM group_parents"), 0);
    }

    #[test]
    fn serial_bumps_on_snapshot_changes() {
        let conn = db();
        let serial = || one::<i64>(&conn, "SELECT serial FROM teams WHERE id = 1");
        let mut last = serial();
        for sql in [
            "INSERT INTO ssh_keys (user_id, key) VALUES (1, 'ssh-ed25519 AAAA')",
            "INSERT INTO user_host_groups (user_id, key) VALUES (1, 'docker')",
            "UPDATE users SET locked = 1 WHERE id = 1",
            "DELETE FROM user_host_groups WHERE user_id = 1",
        ] {
            conn.execute_batch(sql).unwrap();
            assert!(serial() > last, "{sql}");
            last = serial();
        }
        assert!(err(&conn, "INSERT INTO user_host_groups (user_id, key) VALUES (1, 'root')").contains("CHECK"));
    }

    /// DESIGN §2.5: deleting a team takes its users, groups, ranges and tokens along, and
    /// the user groups do not stand in the way.
    #[test]
    fn deleting_a_team_cascades() {
        let conn = db();
        conn.execute_batch(
            "INSERT INTO users (id, team_id, username, uid, gid) VALUES (2, 1, 'bob', 5002, 5002);
             INSERT INTO groups (id, team_id, name, gid, kind, owner_user_id) VALUES (100, 1, 'gpu', 6501, 'normal', 2);
             INSERT INTO group_members (group_id, user_id) VALUES (100, 1), (100, 2);
             INSERT INTO ssh_keys (user_id, key) VALUES (1, 'ssh-ed25519 AAAA');
             INSERT INTO machine_tokens (team_id, name, token_hash) VALUES (1, 'node01', x'00');
             INSERT INTO resources (id, name, org_id, team_id, group_id) VALUES (7, 'printer', 1, 1, 100);
             DELETE FROM teams WHERE id = 1;",
        )
        .unwrap();
        for table in [
            "users",
            "groups",
            "group_members",
            "ssh_keys",
            "team_ranges",
            "machine_tokens",
        ] {
            assert_eq!(
                one::<i64>(&conn, &format!("SELECT count(*) FROM {table}")),
                0,
                "{table}"
            );
        }
        // a generic resource stays, dangling (invariant 8)
        assert_eq!(
            one::<i64>(
                &conn,
                "SELECT count(*) FROM resources WHERE id = 7 AND team_id IS NULL AND group_id IS NULL"
            ),
            1
        );
        conn.execute_batch("DELETE FROM orgs WHERE id = 1").unwrap();
    }

    /// Invariant 8 outside of that cascade: a resource cannot keep a group while losing
    /// the group's team.
    #[test]
    fn resource_scope_chain_holds_outside_the_cascade() {
        let conn = db();
        conn.execute_batch(
            "INSERT INTO groups (id, team_id, name, gid, kind) VALUES (100, 1, 'gpu', 6501, 'normal');
             INSERT INTO resources (id, name, org_id, team_id, group_id) VALUES (7, 'printer', 1, 1, 100);",
        )
        .unwrap();
        assert!(err(&conn, "UPDATE resources SET team_id = NULL WHERE id = 7").contains("group not in resource team"));
        conn.execute_batch("UPDATE resources SET team_id = NULL, group_id = NULL WHERE id = 7")
            .unwrap();
    }

    #[test]
    fn volumes_follow_the_storage_invariants() {
        let conn = db();
        conn.execute_batch(
            "INSERT INTO groups (id, team_id, name, gid, kind) VALUES (100, 1, 'llm-proj', 6501, 'normal');
             INSERT INTO resources (id, name, kind, org_id, team_id, meta) VALUES (1, 'nas07', 'storage', 1, 1, '{\"nfs_host\":\"10.0.0.7\",\"nfs_path\":\"/mnt/MainPool/Storage\"}');
             INSERT INTO volumes (id, resource_id, group_id, template, name, path, group_mode, other_mode)
               VALUES (1, 1, 100, 'dataset', 'imagenet', 'Dataset/imagenet', 'rw', 'ro');",
        )
        .unwrap();
        assert!(err(
            &conn,
            "INSERT INTO resources (name, kind, org_id) VALUES ('nas08', 'storage', 1)"
        )
        .contains("CHECK"));
        assert!(err(&conn, "INSERT INTO volumes (resource_id, group_id, template, name, path, group_mode, other_mode) VALUES (1, 100, '', 'x', 'Other/x', 'ro', 'rw')").contains("CHECK"));
        // The path has no group in it: a name is taken for every group on the storage.
        conn.execute_batch(
            "INSERT INTO groups (id, team_id, name, gid, kind) VALUES (101, 1, 'vision', 6502, 'normal')",
        )
        .unwrap();
        assert!(err(&conn, "INSERT INTO volumes (resource_id, group_id, template, name, path, group_mode, other_mode) VALUES (1, 101, 'dataset', 'imagenet', 'Dataset/imagenet', 'rw', 'ro')").contains("UNIQUE"));
        // A group with a live volume cannot be deleted; neither can the storage or its team.
        assert!(err(&conn, "DELETE FROM groups WHERE id = 100").contains("CHECK"));
        assert!(err(&conn, "DELETE FROM resources WHERE id = 1").contains("FOREIGN KEY"));
        assert!(conn.execute_batch("DELETE FROM teams WHERE id = 1").is_err());
        // An archived volume keeps its group, and only loses it when the group is deleted.
        conn.execute_batch("UPDATE volumes SET archived_at = 1 WHERE id = 1; DELETE FROM groups WHERE id = 100;")
            .unwrap();
        assert_eq!(
            one::<Option<i64>>(&conn, "SELECT group_id FROM volumes WHERE id = 1"),
            None
        );
    }
}
