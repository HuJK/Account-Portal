//! Space quotas per user and per project on the ZFS dataset behind a mount point
//! (DESIGN §10.11). Each mount point has its own defaults, so one share can give everybody
//! 200 GB while another limits nobody unless a project or a person is given a limit.
//! The portal keeps what should be; a machine sets it on the NAS and reports what is used.

use std::collections::BTreeMap;

use portal_types::quota::{dataset_ok, QuotaKind, QuotaLimit, QuotaOrder, QuotaReport, QuotaUsage};
use portal_types::storage::Visibility;
use serde_json::json;

use crate::authz::{authorize, Action, Actor};
use crate::entity::*;
use crate::error::{invalid, DomainError, Result};

use super::volume::MountService;
use super::{AuditScope, Cx, GroupService};

#[derive(Default)]
pub struct QuotaSettings {
    /// System admin: the ZFS dataset behind the mount point; `Some(None)`: none, no quotas.
    pub dataset: Option<Option<String>>,
    pub mode: Option<QuotaMode>,
    /// `Some(None)`: no limit by default.
    pub user_default: Option<Option<u64>>,
    pub group_default: Option<Option<u64>>,
    /// What the quotas here cover.
    pub users: Option<bool>,
    pub projects: Option<bool>,
    pub user_groups: Option<bool>,
}

/// What one user or project is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// Whatever the mount point's default is.
    Default,
    Unlimited,
    Bytes(u64),
}

/// One user or project group as the quota page shows it.
#[derive(Debug, Clone)]
pub struct QuotaRow {
    pub kind: QuotaKind,
    /// User id or group id.
    pub subject: i64,
    pub name: String,
    pub label: String,
    /// uid or gid.
    pub xid: u32,
    /// What the portal wants: `None` is no limit.
    pub limit: Option<u64>,
    /// Whether that is a limit of its own rather than the default.
    pub own: bool,
    /// What the NAS reported last: bytes used and the quota in force there (0: none).
    pub used: Option<u64>,
    pub on_nas: Option<u64>,
    /// A person's own group: whose.
    pub personal: Option<UserId>,
    /// A private group: seen only by those in it and those who see every group.
    pub private: bool,
}

pub struct QuotaView {
    pub mount: MountPoint,
    /// Whether the asker sees and changes everybody's (a team admin), or sees the groups they
    /// may see and only their own row as a user.
    pub all: bool,
    pub rows: Vec<QuotaRow>,
}

/// How many rows of one kind the asker sees on a mount point, and what they use together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    /// Without other people's own groups, which are listed only when asked for.
    pub count: u64,
    /// Other people's own groups.
    pub others: u64,
    /// Bytes, every row seen counted, other people's own groups too.
    pub used: u64,
}

/// A mount point without its rows: what the usage page shows before any is listed (§10.11).
pub struct UsageSummary {
    pub mount: MountPoint,
    pub all: bool,
    pub users: Tally,
    pub groups: Tally,
}

/// One page of a mount point's usage list.
pub struct UsageAsk {
    pub kind: QuotaKind,
    /// In the name or the label, or the uid / gid itself.
    pub text: Option<String>,
    /// Other people's own groups too; one's own is always listed.
    pub others: bool,
    /// Only those using more than this by the default: no limit of their own, and not a
    /// person's own group (whose limit is not the mount point's default).
    pub above: Option<u64>,
    pub limit: usize,
    pub offset: usize,
}

pub struct UsagePage {
    /// Largest first.
    pub rows: Vec<QuotaRow>,
    /// How many match, of which `rows` is one page.
    pub total: u64,
}

pub struct QuotaService;

impl QuotaService {
    /// The smallest limit that makes sense to set: below it nothing can be written at all.
    const MIN: u64 = 1 << 20;

    fn check(limit: Option<u64>) -> Result<()> {
        match limit {
            Some(b) if b < Self::MIN => {
                invalid("a quota below 1 MiB would only lock the owner out; leave it unlimited or set more")
            }
            _ => Ok(()),
        }
    }

    /// The dataset is the system admin's, like the mount point; mode and defaults are the
    /// team's.
    pub fn configure(cx: &mut Cx<'_>, actor: &Actor, id: MountId, new: QuotaSettings) -> Result<MountPoint> {
        let mut mount = MountService::get_for(cx, actor, id)?;
        let scope = cx.scope(mount.team_id)?;
        if let Some(dataset) = new.dataset {
            authorize(actor, Action::ManageMountPoints)?;
            let dataset = dataset.map(|d| d.trim().to_string()).filter(|d| !d.is_empty());
            if dataset.as_deref().is_some_and(|d| !dataset_ok(d)) {
                return invalid("a ZFS dataset is named like MainPool/DS: letters, digits and _ . : - between slashes");
            }
            mount.dataset = dataset;
        }
        if new.mode.is_some()
            || new.user_default.is_some()
            || new.group_default.is_some()
            || new.users.is_some()
            || new.projects.is_some()
            || new.user_groups.is_some()
        {
            authorize(actor, Action::ManageGroups(scope))?;
        }
        if let Some(mode) = new.mode {
            mount.quota_mode = mode;
        }
        if let Some(d) = new.user_default {
            Self::check(d)?;
            mount.quota_user_default = d;
        }
        if let Some(d) = new.group_default {
            Self::check(d)?;
            mount.quota_group_default = d;
        }
        if let Some(on) = new.users {
            mount.quota_users = on;
        }
        if let Some(on) = new.projects {
            mount.quota_projects = on;
        }
        if let Some(on) = new.user_groups {
            mount.quota_user_groups = on;
        }
        cx.store.mount_set_quota(&mount)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "quota.configure",
            format!("mount:{}:{}", mount.nfs_host, mount.nfs_path),
            json!({ "dataset": mount.dataset, "mode": mount.quota_mode.as_str(),
                    "user_default": mount.quota_user_default, "group_default": mount.quota_group_default,
                    "users": mount.quota_users, "projects": mount.quota_projects,
                    "user_groups": mount.quota_user_groups }),
        )?;
        cx.store.mount_get(id)
    }

    /// A limit of its own for one user or one project group of the mount point's team.
    pub fn set(cx: &mut Cx<'_>, actor: &Actor, id: MountId, kind: QuotaKind, subject: i64, limit: Limit) -> Result<()> {
        let mount = MountService::get_for(cx, actor, id)?;
        let scope = cx.scope(mount.team_id)?;
        authorize(actor, Action::ManageGroups(scope))?;
        let name = match kind {
            QuotaKind::User => {
                let u = cx.store.user_get(UserId(subject))?;
                if u.team_id != mount.team_id || !mount.quota_users {
                    return Err(DomainError::NotFound(format!("user {subject}")));
                }
                u.username.as_str().to_string()
            }
            QuotaKind::Group => {
                let g = cx.store.group_get(GroupId(subject))?;
                let personal = matches!(g.kind, GroupKind::User { .. });
                let covered = if personal {
                    mount.quota_user_groups
                } else {
                    mount.quota_projects
                };
                if g.team_id != mount.team_id || !covered {
                    return Err(DomainError::NotFound(format!("project group {subject}")));
                }
                g.name.as_str().to_string()
            }
        };
        let (bytes, keep) = match limit {
            Limit::Default => (None, false),
            Limit::Unlimited => (None, true),
            Limit::Bytes(b) => {
                Self::check(Some(b))?;
                (Some(b), true)
            }
        };
        cx.store
            .quota_override_set(id, QuotaOverride { kind, subject, bytes }, keep)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "quota.set",
            format!("mount:{}:{}/{}:{name}", mount.nfs_host, mount.nfs_path, kind.as_str()),
            json!({ "limit": match limit { Limit::Default => json!("default"), Limit::Unlimited => json!(null), Limit::Bytes(b) => json!(b) } }),
        )
    }

    /// Every user and project group of the team with what it is given on this mount point.
    fn rows(cx: &Cx<'_>, mount: &MountPoint) -> Result<Vec<QuotaRow>> {
        let own: BTreeMap<(QuotaKind2, i64), Option<u64>> = cx
            .store
            .quota_overrides(mount.id)?
            .into_iter()
            .map(|o| ((QuotaKind2::of(o.kind), o.subject), o.bytes))
            .collect();
        let seen: BTreeMap<(QuotaKind2, u32), QuotaUsage> = cx
            .store
            .quota_usage(mount.id)?
            .into_iter()
            .map(|u| ((QuotaKind2::of(u.kind), u.id), u))
            .collect();
        let mut rows = Vec::new();
        let mut push = |kind: QuotaKind,
                        subject: i64,
                        name: String,
                        label: String,
                        xid: u32,
                        default: Option<u64>,
                        personal: Option<UserId>,
                        private: bool| {
            let k = QuotaKind2::of(kind);
            let mine = own.get(&(k, subject));
            let usage = seen.get(&(k, xid));
            rows.push(QuotaRow {
                kind,
                subject,
                name,
                label,
                xid,
                limit: mine.copied().unwrap_or(default),
                own: mine.is_some(),
                used: usage.map(|u| u.used),
                on_nas: usage.map(|u| u.quota),
                personal,
                private,
            });
        };
        let users = if mount.quota_users {
            cx.store.user_list(mount.team_id)?
        } else {
            Vec::new()
        };
        for u in users {
            let name = u.username.as_str().to_string();
            push(
                QuotaKind::User,
                u.id.0,
                name.clone(),
                name,
                u.uid.0,
                mount.quota_user_default,
                None,
                false,
            );
        }
        // A person's own group only where the mount point says so: every file with that gid
        // counts, home folders included.
        for g in cx.store.group_list(mount.team_id)? {
            let private = g.visibility == Visibility::Private;
            if let GroupKind::User { user_id } = g.kind {
                if mount.quota_user_groups {
                    let name = g.name.as_str().to_string();
                    push(
                        QuotaKind::Group,
                        g.id.0,
                        name.clone(),
                        name,
                        g.gid.0,
                        g.quota,
                        Some(user_id),
                        private,
                    );
                }
                continue;
            }
            if mount.quota_projects {
                let label = if g.display_name.is_empty() {
                    g.name.as_str().to_string()
                } else {
                    g.display_name.clone()
                };
                push(
                    QuotaKind::Group,
                    g.id.0,
                    g.name.as_str().to_string(),
                    label,
                    g.gid.0,
                    // What the project was given goes before what the mount point gives
                    // every project.
                    g.quota.or(mount.quota_group_default),
                    None,
                    private,
                );
            }
        }
        Ok(rows)
    }

    /// A team admin sees everybody. Anybody else sees the groups they may see on the group
    /// list (DESIGN §2.9) and, of the users, only themselves.
    pub fn view(cx: &Cx<'_>, actor: &Actor, id: MountId) -> Result<QuotaView> {
        let mount = MountService::get_for(cx, actor, id)?;
        let (all, rows) = Self::visible(cx, actor, &mount)?;
        Ok(QuotaView { mount, all, rows })
    }

    fn visible(cx: &Cx<'_>, actor: &Actor, mount: &MountPoint) -> Result<(bool, Vec<QuotaRow>)> {
        let scope = cx.scope(mount.team_id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        let all = authorize(actor, Action::ManageGroups(scope)).is_ok();
        let me = actor.user_in(mount.team_id);
        let mut rows = Self::rows(cx, mount)?;
        if !all {
            let sees = GroupService::sees_all(actor, scope);
            rows.retain(|r| match r.kind {
                QuotaKind::User => Some(UserId(r.subject)) == me,
                QuotaKind::Group => GroupService::may_see(actor, sees, GroupId(r.subject), r.private),
            });
        }
        Ok((all, rows))
    }

    fn measured(mount: &MountPoint) -> bool {
        mount.dataset.is_some() && mount.quota_mode != QuotaMode::Off
    }

    /// Somebody else's own group: listed only when asked for.
    fn other_persons(actor: &Actor, mount: &MountPoint, r: &QuotaRow) -> bool {
        r.personal.is_some() && r.personal != actor.user_in(mount.team_id)
    }

    /// A mount point with how many rows the asker may see there and what they use together,
    /// without the rows: those come a page at a time ([`Self::page`]).
    pub fn summary(cx: &Cx<'_>, actor: &Actor, mount: MountPoint) -> Result<UsageSummary> {
        let scope = cx.scope(mount.team_id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        let all = authorize(actor, Action::ManageGroups(scope)).is_ok();
        let (mut users, mut groups) = (Tally::default(), Tally::default());
        if Self::measured(&mount) {
            for r in Self::visible(cx, actor, &mount)?.1 {
                let tally = match r.kind {
                    QuotaKind::User => &mut users,
                    QuotaKind::Group => &mut groups,
                };
                if Self::other_persons(actor, &mount, &r) {
                    tally.others += 1;
                } else {
                    tally.count += 1;
                }
                tally.used += r.used.unwrap_or(0);
            }
        }
        Ok(UsageSummary {
            mount,
            all,
            users,
            groups,
        })
    }

    pub fn mount_summary(cx: &Cx<'_>, actor: &Actor, id: MountId) -> Result<UsageSummary> {
        let mount = MountService::get_for(cx, actor, id)?;
        Self::summary(cx, actor, mount)
    }

    /// Every mount point of the team, each with what the asker may see of it; the ones that
    /// measure nothing (no dataset, or quotas off) count nothing.
    pub fn team(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<UsageSummary>> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::ViewTeam(scope))?;
        cx.store
            .mount_list(team)?
            .into_iter()
            .filter(|m| actor.fits(scope.org, m.identity, cx.now))
            .map(|m| Self::summary(cx, actor, m))
            .collect()
    }

    /// One page of the users or the groups of a mount point the asker may see, largest
    /// first, so thousands of projects never go out at once.
    pub fn page(cx: &Cx<'_>, actor: &Actor, id: MountId, ask: UsageAsk) -> Result<UsagePage> {
        let mount = MountService::get_for(cx, actor, id)?;
        let (_, rows) = Self::visible(cx, actor, &mount)?;
        if !Self::measured(&mount) {
            return Ok(UsagePage {
                rows: Vec::new(),
                total: 0,
            });
        }
        let text = ask
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_lowercase);
        let mut rows: Vec<QuotaRow> = rows
            .into_iter()
            .filter(|r| r.kind == ask.kind)
            .filter(|r| ask.others || !Self::other_persons(actor, &mount, r))
            .filter(|r| {
                text.as_deref().is_none_or(|t| {
                    r.name.to_lowercase().contains(t) || r.label.to_lowercase().contains(t) || r.xid.to_string() == t
                })
            })
            .filter(|r| {
                ask.above
                    .is_none_or(|b| !r.own && r.personal.is_none() && r.used.is_some_and(|u| u > b))
            })
            .collect();
        rows.sort_by(|a, b| {
            b.used
                .unwrap_or(0)
                .cmp(&a.used.unwrap_or(0))
                .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
        });
        let total = rows.len() as u64;
        let rows = rows.into_iter().skip(ask.offset).take(ask.limit).collect();
        Ok(UsagePage { rows, total })
    }

    /// One group on every mount point that measures it (§10.11): what the project page shows.
    pub fn group(cx: &Cx<'_>, actor: &Actor, id: GroupId) -> Result<Vec<(MountPoint, QuotaRow)>> {
        let g = cx.store.group_get(id)?;
        let scope = cx.scope(g.team_id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        GroupService::check_visible(actor, scope, &g)?;
        let personal = matches!(g.kind, GroupKind::User { .. });
        let mut out = Vec::new();
        for mount in cx.store.mount_list(g.team_id)? {
            if !actor.fits(scope.org, mount.identity, cx.now) {
                continue;
            }
            let covered = if personal {
                mount.quota_user_groups
            } else {
                mount.quota_projects
            };
            if !Self::measured(&mount) || !covered {
                continue;
            }
            let row = Self::rows(cx, &mount)?
                .into_iter()
                .find(|r| r.kind == QuotaKind::Group && r.subject == id.0);
            if let Some(row) = row {
                out.push((mount, row));
            }
        }
        Ok(out)
    }

    /// Where files on the NAS still have `id` as their owner (`User`) or group (`Group`),
    /// going by what the NAS last reported: a deleted uid or gid is free again, and whoever
    /// is given it next would own them (§2.5). `covered` says which mount points read it.
    /// What `archived` (volumes of that group) holds is in the trash, out of everybody's
    /// reach, and does not count. A mount point that does not read it cannot tell, and
    /// neither can one whose archived volumes are not measured yet.
    pub(crate) fn files_left(
        cx: &Cx<'_>,
        team: TeamId,
        kind: QuotaKind,
        id: u32,
        covered: impl Fn(&MountPoint) -> bool,
        archived: &[Volume],
    ) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for mount in cx.store.mount_list(team)? {
            if !Self::measured(&mount) || !covered(&mount) {
                continue;
            }
            let used = cx
                .store
                .quota_usage(mount.id)?
                .into_iter()
                .find(|u| u.kind == kind && u.id == id)
                .map_or(0, |u| u.used);
            if used == 0 {
                continue;
            }
            let mut trash = Some(0u64);
            for v in archived.iter().filter(|v| v.is_archived()) {
                let storage = cx.store.storage_get(v.storage)?;
                if MountService::covering(cx, &storage)?.is_some_and(|m| m.id == mount.id) {
                    trash = trash.zip(v.trash_bytes).map(|(a, b)| a + b);
                }
            }
            let Some(trash) = trash else { continue };
            // The NAS and a walk of the directory count a little differently.
            let slack = if trash == 0 { 0 } else { trash / 100 + (1 << 20) };
            if used.saturating_sub(trash) <= slack {
                continue;
            }
            let ago = mount.quota_seen_at.map_or(String::new(), |at| {
                format!(", read {} min ago", (cx.now - at).max(0) / 60)
            });
            let trash = if trash == 0 {
                String::new()
            } else {
                format!(", {} of it in its archived volumes", size(trash))
            };
            out.push(format!(
                "{} on {}:{}{trash}{ago}",
                size(used),
                mount.nfs_host,
                mount.nfs_path
            ));
        }
        Ok(out)
    }

    /// The asker's own rows on every mount point of their teams that has a dataset: their
    /// user, their own group and the projects they are in.
    pub fn mine(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<QuotaView>> {
        let mut out = Vec::new();
        for (team, _) in &actor.posix_users {
            for mount in cx.store.mount_list(*team)? {
                let org = cx.scope(*team)?.org;
                if mount.dataset.is_some()
                    && mount.quota_mode != QuotaMode::Off
                    && actor.fits(org, mount.identity, cx.now)
                {
                    let mut view = Self::view(cx, actor, mount.id)?;
                    let me = actor.user_in(*team);
                    view.rows.retain(|r| match r.kind {
                        QuotaKind::User => Some(UserId(r.subject)) == me,
                        QuotaKind::Group if r.personal.is_some() => r.personal == me,
                        QuotaKind::Group => {
                            let g = GroupId(r.subject);
                            actor.member_of.contains(&g) || actor.owner_of.contains(&g)
                        }
                    });
                    out.push(view);
                }
            }
        }
        Ok(out)
    }

    // ---- the machine's side -------------------------------------------------------------

    /// What a machine is to make of the team's datasets.
    pub fn orders(cx: &Cx<'_>, team: TeamId) -> Result<Vec<QuotaOrder>> {
        let mut out = Vec::new();
        for mount in cx.store.mount_list(team)? {
            let Some(dataset) = mount.dataset.clone().filter(|_| mount.quota_mode != QuotaMode::Off) else {
                continue;
            };
            let rows = Self::rows(cx, &mount)?;
            let limits = |kind: QuotaKind| {
                rows.iter()
                    .filter(|r| r.kind == kind)
                    .map(|r| QuotaLimit {
                        id: r.xid,
                        bytes: r.limit.unwrap_or(0),
                    })
                    .collect()
            };
            out.push(QuotaOrder {
                mount_id: mount.id.0,
                nfs_host: mount.nfs_host.clone(),
                dataset,
                enforce: mount.quota_mode == QuotaMode::Enforce,
                users: limits(QuotaKind::User),
                groups: limits(QuotaKind::Group),
            });
        }
        Ok(out)
    }

    pub fn report(cx: &mut Cx<'_>, machine: &MachineToken, id: MountId, mut report: QuotaReport) -> Result<()> {
        let mount = cx.store.mount_get(id)?;
        if mount.team_id != machine.team_id {
            return Err(DomainError::NotFound(format!("mount point {}", id.0)));
        }
        if report.problem.len() > 1000 {
            let cut = (0..=1000)
                .rev()
                .find(|i| report.problem.is_char_boundary(*i))
                .unwrap_or(0);
            report.problem.truncate(cut);
        }
        cx.store
            .quota_usage_replace(id, &report.rows, &report.problem, report.space, cx.now)
    }
}

/// `QuotaKind` as a map key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum QuotaKind2 {
    User,
    Group,
}

impl QuotaKind2 {
    fn of(k: QuotaKind) -> Self {
        match k {
            QuotaKind::User => Self::User,
            QuotaKind::Group => Self::Group,
        }
    }
}

/// Bytes the way people read them: `512 B`, `3.5 GB` (1 GB = 1024 MB).
fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}
