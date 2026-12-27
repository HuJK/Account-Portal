//! Storages, templates and volumes (DESIGN §10).

use std::collections::BTreeSet;

use portal_types::jobs::JobKind;
use portal_types::storage::Visibility;
use serde_json::json;

use crate::authz::{authorize, Action, Actor, TeamScope};
use crate::entity::*;
use crate::error::{conflict, invalid, DomainError, Result};
use crate::ports::{VolumePlace, VolumeQuery, VolumeRow};
use crate::storage::{
    check_modes, effective_access, nfs_target, volume_path, Access, OtherMode, Rw, SubSpec, TemplateSpec,
    MAX_TEMPLATE_DEPTH,
};
use crate::vo::{check_label, check_text};

use super::group::{GroupService, NewGroup};
use super::job::JobService;
use super::{AuditScope, Cx};

pub struct StorageService;

impl StorageService {
    /// Address and path the way the list for the kernel module spells them.
    pub(crate) fn canonical(host: &str, path: &str) -> Result<(String, String)> {
        let target = nfs_target(host, path, "x")?;
        let (addr, rest) = target.rsplit_once(":/").expect("nfs_target always has :/");
        let host = addr.trim_start_matches('[').trim_end_matches(']').to_string();
        let path = format!("/{}", rest.strip_suffix("/x").unwrap_or(""));
        if path == "/" {
            return invalid("a storage cannot be the root of the NAS");
        }
        Ok((host, path))
    }

    /// The team's storages, but not those on a mount point of an identity the actor does
    /// not hold (DESIGN §2.11).
    pub fn list(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<Storage>> {
        authorize(actor, Action::ViewTeam(cx.scope(team)?))?;
        let mut out = Vec::new();
        for s in cx.store.storage_list(team)? {
            if !MountService::hidden(cx, actor, &s)? {
                out.push(s);
            }
        }
        Ok(out)
    }

    pub fn get(cx: &Cx<'_>, actor: &Actor, id: ResourceId) -> Result<Storage> {
        let storage = Self::load_for(cx, actor, id)?;
        authorize(actor, Action::ViewTeam(cx.scope(storage.team_id)?))?;
        Ok(storage)
    }

    /// The storage, or 404 when it is on a mount point the actor's identities do not fit.
    pub(crate) fn load_for(cx: &Cx<'_>, actor: &Actor, id: ResourceId) -> Result<Storage> {
        let storage = cx.store.storage_get(id)?;
        if MountService::hidden(cx, actor, &storage)? {
            return Err(DomainError::NotFound(format!("storage {}", id.0)));
        }
        Ok(storage)
    }

    /// A storage is where it is on the NAS: address and path. Where nodes mount it is
    /// theirs to decide (DESIGN §10.1).
    pub fn register(
        cx: &mut Cx<'_>,
        actor: &Actor,
        team: TeamId,
        name: &str,
        host: &str,
        path: &str,
    ) -> Result<Storage> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::RegisterStorage(scope))?;
        check_label("storage name", name)?;
        let (host, path) = Self::canonical(host, path)?;
        if cx.store.storage_list(team)?.iter().any(|s| s.name == name) {
            return conflict(format!("storage name {name} is taken"));
        }
        let id = cx.store.storage_insert(team, scope.org, name, &host, &path)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "storage.register",
            format!("storage:{name}"),
            json!({ "nfs_host": host, "nfs_path": path }),
        )?;
        cx.store.storage_get(id)
    }

    pub fn update(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: ResourceId,
        name: Option<&str>,
        host: Option<&str>,
        path: Option<&str>,
        server_path: Option<Option<&str>>,
    ) -> Result<Storage> {
        let mut storage = Self::load_for(cx, actor, id)?;
        let scope = cx.scope(storage.team_id)?;
        authorize(actor, Action::RegisterStorage(scope))?;
        let old = storage.name.clone();
        if let Some(name) = name {
            check_label("storage name", name)?;
            let clash = cx.store.storage_list(storage.team_id)?;
            if clash.iter().any(|s| s.name == name && s.id != id) {
                return conflict(format!("storage name {name} is taken"));
            }
            storage.name = name.to_string();
        }
        let (h, p) = Self::canonical(host.unwrap_or(&storage.nfs_host), path.unwrap_or(&storage.nfs_path))?;
        storage.nfs_host = h;
        storage.nfs_path = p;
        if let Some(at) = server_path {
            storage.server_path = at.map(Self::server_path).transpose()?.flatten();
        }
        cx.store.storage_update(&storage)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "storage.update",
            format!("storage:{old}"),
            json!({ "name": storage.name, "nfs_host": storage.nfs_host, "nfs_path": storage.nfs_path,
                    "server_path": storage.server_path }),
        )?;
        cx.store.storage_get(id)
    }

    /// Where the storage is on the servers: an absolute path, written plainly; empty for none.
    fn server_path(path: &str) -> Result<Option<String>> {
        let path = path.trim();
        if path.is_empty() {
            return Ok(None);
        }
        let parts: Vec<&str> = path.split('/').skip(1).filter(|p| !p.is_empty()).collect();
        let plain = path.starts_with('/')
            && path.len() <= 1024
            && !parts.is_empty()
            && !path.chars().any(char::is_control)
            && parts.iter().all(|p| *p != "." && *p != "..");
        if !plain {
            return invalid("the path on the servers is an absolute path such as /data/nas07");
        }
        Ok(Some(format!("/{}", parts.join("/"))))
    }

    /// Who may create volumes directly in the storage, and with which template by default
    /// (DESIGN §10.2). A storage has no group, so it is team admins or everyone.
    pub fn set_children(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: ResourceId,
        policy: Option<ChildPolicy>,
        template: Option<Option<String>>,
    ) -> Result<Storage> {
        let mut storage = Self::load_for(cx, actor, id)?;
        let scope = cx.scope(storage.team_id)?;
        authorize(actor, Action::ManageGroups(scope))?;
        if let Some(policy) = policy {
            if policy == ChildPolicy::Members {
                return invalid("a storage has no members: child_policy is managers or everyone");
            }
            storage.child_policy = policy;
        }
        if let Some(template) = template {
            if let Some(key) = &template {
                cx.store.template_get(key)?;
            }
            storage.child_template = template;
        }
        cx.store.storage_update(&storage)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "storage.children",
            format!("storage:{}", storage.name),
            json!({ "child_policy": storage.child_policy.as_str(), "child_template": storage.child_template }),
        )?;
        cx.store.storage_get(id)
    }

    /// Refused while a volume on it is still live (DESIGN §10.6 invariant 3). Records of
    /// archived volumes go with it; nothing on the NAS is touched.
    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, id: ResourceId) -> Result<()> {
        let storage = Self::load_for(cx, actor, id)?;
        let scope = cx.scope(storage.team_id)?;
        authorize(actor, Action::RegisterStorage(scope))?;
        let mut volumes = cx.store.volumes_of_storage(id)?;
        if volumes.iter().any(|v| !v.is_archived()) {
            return conflict("the storage still has volumes that are not archived");
        }
        // Children before parents: each round, the ones nothing left points to.
        while !volumes.is_empty() {
            let parents: BTreeSet<VolumeId> = volumes.iter().filter_map(|v| v.parent).collect();
            let (leaves, rest): (Vec<Volume>, Vec<Volume>) =
                volumes.into_iter().partition(|v| !parents.contains(&v.id));
            for v in &leaves {
                cx.store.volume_delete(v.id)?;
            }
            volumes = rest;
        }
        cx.store.storage_delete(id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "storage.delete",
            format!("storage:{}", storage.name),
            json!({ "archived_volumes": volumes.len() }),
        )
    }
}

/// The NFS shares machines mount (DESIGN §10.8). Nothing is checked against the storages:
/// a share that covers none simply has no effect yet. Everybody of the team sees the list;
/// only a system admin changes it, since it says what gets mounted on the portal's side.
pub struct MountService;

impl MountService {
    fn parts(path: &str) -> Vec<&str> {
        path.split('/').filter(|p| !p.is_empty()).collect()
    }

    /// The team's mount points the actor's identities fit (DESIGN §2.11).
    pub fn list(cx: &Cx<'_>, actor: &Actor, team: TeamId) -> Result<Vec<MountPoint>> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::ViewTeam(scope))?;
        Ok(cx
            .store
            .mount_list(team)?
            .into_iter()
            .filter(|m| actor.fits(scope.org, m.identity, cx.now))
            .collect())
    }

    /// The mount point, or 404 when it belongs to an identity the actor does not hold.
    pub fn get_for(cx: &Cx<'_>, actor: &Actor, id: MountId) -> Result<MountPoint> {
        let m = cx.store.mount_get(id)?;
        let scope = cx.scope(m.team_id)?;
        if !actor.fits(scope.org, m.identity, cx.now) {
            return Err(DomainError::NotFound(format!("mount point {}", id.0)));
        }
        Ok(m)
    }

    /// Whether the storage is on a mount point of an identity the actor does not hold.
    pub fn hidden(cx: &Cx<'_>, actor: &Actor, storage: &Storage) -> Result<bool> {
        let Some(m) = Self::covering(cx, storage)? else {
            return Ok(false);
        };
        let scope = cx.scope(m.team_id)?;
        Ok(!actor.fits(scope.org, m.identity, cx.now))
    }

    /// Gives the mount point to an identity of the team's org, or to nobody: the org admin.
    pub fn set_identity(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: MountId,
        identity: Option<IdentityId>,
    ) -> Result<MountPoint> {
        let m = cx.store.mount_get(id)?;
        let scope = cx.scope(m.team_id)?;
        authorize(actor, Action::ManageIdentities { org: scope.org })?;
        let key = match identity {
            Some(i) => {
                let identity = cx.store.identity_get(i)?;
                if identity.org_id != scope.org {
                    return Err(DomainError::NotFound(format!("identity {}", i.0)));
                }
                Some(identity.key)
            }
            None => None,
        };
        // The default identity is what no identity means for a mount point (§2.11).
        let default = cx.store.org_get(scope.org)?.default_identity;
        cx.store
            .mount_set_identity(id, identity.filter(|i| Some(*i) != default))?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "mount.identity",
            format!("mount:{}:{}", m.nfs_host, m.nfs_path),
            json!({ "identity": key }),
        )?;
        cx.store.mount_get(id)
    }

    pub fn add(cx: &mut Cx<'_>, actor: &Actor, team: TeamId, host: &str, path: &str) -> Result<MountPoint> {
        let scope = cx.scope(team)?;
        authorize(actor, Action::ManageMountPoints)?;
        let (host, path) = StorageService::canonical(host, path)?;
        if cx
            .store
            .mount_list(team)?
            .iter()
            .any(|m| m.nfs_host == host && m.nfs_path == path)
        {
            return conflict(format!("{host}:{path} is already a mount point"));
        }
        let id = cx.store.mount_insert(team, &host, &path)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "mount.add",
            format!("mount:{host}:{path}"),
            json!({}),
        )?;
        cx.store.mount_get(id)
    }

    pub fn remove(cx: &mut Cx<'_>, actor: &Actor, id: MountId) -> Result<()> {
        let mount = cx.store.mount_get(id)?;
        let scope = cx.scope(mount.team_id)?;
        authorize(actor, Action::ManageMountPoints)?;
        cx.store.mount_delete(id)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "mount.remove",
            format!("mount:{}:{}", mount.nfs_host, mount.nfs_path),
            json!({}),
        )
    }

    /// The share the storage is in: on the same NAS, a directory above the storage. The
    /// deepest one when several are.
    pub fn covering(cx: &Cx<'_>, storage: &Storage) -> Result<Option<MountPoint>> {
        let root = Self::parts(&storage.nfs_path);
        Ok(cx
            .store
            .mount_list(storage.team_id)?
            .into_iter()
            .filter(|m| {
                let share = Self::parts(&m.nfs_path);
                m.nfs_host == storage.nfs_host && share.len() < root.len() && root.starts_with(&share)
            })
            .max_by_key(|m| m.nfs_path.len()))
    }
}

pub struct TemplateService;

impl TemplateService {
    pub fn list(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<TemplateSpec>> {
        actor.account_id.ok_or(DomainError::Unauthenticated)?;
        cx.store.template_list()
    }

    fn check(spec: &TemplateSpec) -> Result<()> {
        let key_ok = !spec.key.is_empty()
            && spec.key.len() <= 32
            && spec
                .key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !key_ok {
            return invalid("template key must be 1 to 32 characters of a-z, 0-9 and -");
        }
        if spec.name.is_empty() {
            return invalid("template name must not be empty");
        }
        check_text("template name", &spec.name, 64)?;
        Self::check_subs(&spec.subs, 1)
    }

    fn check_subs(subs: &[SubSpec], depth: usize) -> Result<()> {
        if !subs.is_empty() && depth > MAX_TEMPLATE_DEPTH {
            return invalid(format!("a template nests at most {MAX_TEMPLATE_DEPTH} levels"));
        }
        let mut seen = Vec::new();
        for sub in subs {
            volume_path("x", &sub.name)?;
            if seen.contains(&&sub.name) {
                return invalid(format!("{} appears twice", sub.name));
            }
            seen.push(&sub.name);
            Self::check_subs(&sub.subs, depth + 1)?;
        }
        Ok(())
    }

    /// Creates or replaces a template. Existing volumes are copies and do not change.
    pub fn put(cx: &mut Cx<'_>, actor: &Actor, spec: &TemplateSpec) -> Result<()> {
        authorize(actor, Action::ManageVolumeTemplates)?;
        Self::check(spec)?;
        cx.store.template_put(spec)?;
        cx.audit(
            actor,
            AuditScope::Global,
            "template.put",
            format!("template:{}", spec.key),
            serde_json::to_value(spec).unwrap_or_default(),
        )
    }

    pub fn delete(cx: &mut Cx<'_>, actor: &Actor, key: &str) -> Result<()> {
        authorize(actor, Action::ManageVolumeTemplates)?;
        cx.store.template_get(key)?;
        cx.store.template_delete(key)?;
        cx.audit(
            actor,
            AuditScope::Global,
            "template.delete",
            format!("template:{key}"),
            json!({}),
        )
    }
}

/// Where a new volume goes: directly in a storage, or below another volume.
#[derive(Debug, Clone, Copy)]
pub enum Place {
    Storage(ResourceId),
    Below(VolumeId),
}

/// Whose the new volume is. Every volume belongs to one group (DESIGN §10.2).
#[derive(Default)]
pub enum GroupChoice {
    /// What the place prescribes: the creator's own user group where it says so.
    #[default]
    Default,
    Existing(GroupId),
    /// A project made on the spot; the creator owns it.
    New(NewGroup),
}

#[derive(Default)]
pub enum TemplateChoice {
    /// The place's default template where others are invited to create, otherwise none.
    #[default]
    Default,
    None,
    Key(String),
}

#[derive(Default)]
pub struct NewVolume {
    pub name: String,
    pub group: GroupChoice,
    pub template: TemplateChoice,
    /// Default: the template's, or read-write.
    pub group_mode: Option<Rw>,
    /// Default: what the group's visibility gives.
    pub other_mode: Option<OtherMode>,
}

#[derive(Default)]
pub struct VolumePatch {
    /// Handing the volume to another group: owners only, of both groups.
    pub group: Option<GroupId>,
    pub group_mode: Option<Rw>,
    pub other_mode: Option<OtherMode>,
    /// Who may create volumes below it in the portal, apart from read / write: writable
    /// without it means plain mkdir, a directory of this volume's group.
    pub child_policy: Option<ChildPolicy>,
    pub child_owner: Option<ChildOwner>,
    /// `Some(None)`: no default template.
    pub child_template: Option<Option<String>>,
}

/// A volume as a list shows it to one person (DESIGN §10.9).
pub struct Listed {
    pub volume: Volume,
    /// `None`: archived, and its group is gone.
    pub group: Option<Group>,
    /// What this person may do in it on the NAS.
    pub access: Access,
    /// Whether they may look inside it in the portal: its page, what is below it. Team
    /// admins and reviewers may wherever the NAS would not let them in.
    pub enters: bool,
    /// Live volumes directly below it; 0 for one they may not look inside.
    pub children: u64,
    pub pinned: bool,
    /// Its group is a private one they may not see (DESIGN §2.9): `group` is left out and
    /// it reads "another project".
    pub group_hidden: bool,
}

/// One row of the overview: a volume of a group the person is in, or one they pinned.
pub struct MyVolume {
    pub storage: Storage,
    pub listed: Listed,
}

/// What a list of a storage's volumes is asked for.
#[derive(Default)]
pub struct Browse {
    /// The level to look at; `None`: the storage's top level.
    pub parent: Option<VolumeId>,
    /// Name, path or group contains this. With it the search goes through everything
    /// below `parent`, or the whole storage.
    pub text: Option<String>,
    /// Only volumes of groups the asker is in.
    pub mine: bool,
    /// Only places where others than the managers may create a project's volume: the
    /// categories. Searches every level.
    pub open: bool,
    pub archived: bool,
    pub limit: usize,
    pub offset: usize,
}

pub struct Page {
    pub items: Vec<Listed>,
    /// How many match, of which `items` is one page.
    pub total: u64,
}

/// Rows a list hands out at most at once.
pub const MAX_PAGE: usize = 200;

/// Whose member the asker is on the machines: that, not a role in the portal, is what
/// the NAS goes by.
struct Membership {
    groups: std::collections::BTreeSet<GroupId>,
    users: Vec<UserId>,
    gids: Vec<u32>,
}

impl Membership {
    fn of(cx: &Cx<'_>, actor: &Actor) -> Result<Self> {
        let mut gids = Vec::new();
        for (_, user) in &actor.posix_users {
            gids.push(cx.store.user_get(*user)?.gid.0);
        }
        Ok(Self {
            groups: actor.member_of.clone(),
            users: actor.posix_users.iter().map(|(_, u)| *u).collect(),
            gids,
        })
    }

    fn has(&self, g: &Group) -> bool {
        self.groups.contains(&g.id)
            || self.gids.contains(&g.gid.0)
            || matches!(g.kind, GroupKind::User { user_id } if self.users.contains(&user_id))
    }

    fn access(&self, volume: &Volume, group: Option<&Group>) -> Access {
        match group {
            Some(g) if !volume.is_archived() => effective_access(self.has(g), volume.group_mode, volume.other_mode),
            _ => Access::None,
        }
    }
}

/// Which volumes the asker may look inside, on their page and in lists: the ones the
/// machines would let them into (DESIGN §10.9), like the file browser (§10.10). Whoever
/// sees every group of the team (team admins, reviewers) looks inside all of them;
/// anybody else inside those others may enter and those of the groups they are in, own or
/// run. A volume that lets them in shows its name; what is below one that does not is
/// not there for them.
struct Inside {
    all: bool,
    groups: BTreeSet<GroupId>,
}

impl Inside {
    fn of(cx: &Cx<'_>, actor: &Actor, scope: TeamScope) -> Result<Self> {
        let all = GroupService::sees_all(actor, scope);
        let mut groups: BTreeSet<GroupId> = actor
            .member_of
            .iter()
            .chain(&actor.owner_of)
            .chain(&actor.admin_of)
            .copied()
            .collect();
        if !all {
            // Their own user group and the group of their primary gid, as Membership.
            for (team, id) in &actor.posix_users {
                let user = cx.store.user_get(*id)?;
                for gid in [user.gid, crate::vo::Gid(user.uid.0)] {
                    if let Some(g) = cx.store.group_find_by_gid(*team, gid)? {
                        if g.gid == user.gid || matches!(g.kind, GroupKind::User { user_id } if user_id == *id) {
                            groups.insert(g.id);
                        }
                    }
                }
            }
        }
        Ok(Self { all, groups })
    }

    fn enters(&self, v: &Volume) -> bool {
        self.all || v.other_mode != OtherMode::None || v.group.is_some_and(|g| self.groups.contains(&g))
    }

    /// Whether `v` is there for them at all: every volume above it lets them in, or it is
    /// of a group they are in, own or run (theirs to look after even where a volume above
    /// was closed after it was made).
    fn reaches(&self, cx: &Cx<'_>, v: &Volume) -> Result<bool> {
        if v.group.is_some_and(|g| self.groups.contains(&g)) {
            return Ok(true);
        }
        let mut next = v.parent;
        while let Some(p) = next.filter(|_| !self.all) {
            let parent = cx.store.volume_get(p)?;
            if !self.enters(&parent) {
                return Ok(false);
            }
            next = parent.parent;
        }
        Ok(true)
    }

    /// A volume's page, or the level below it: 404 when it is not there for them, 403
    /// when they may not look inside.
    fn check(&self, cx: &Cx<'_>, v: &Volume) -> Result<()> {
        if !self.reaches(cx, v)? {
            return Err(DomainError::NotFound(format!("volume {}", v.id.0)));
        }
        if !self.enters(v) {
            return Err(DomainError::Forbidden);
        }
        Ok(())
    }

    /// What the store leaves out below the volumes others may not enter: those of these
    /// groups are looked into still. `None`: nothing is left out.
    fn query(&self) -> Option<Vec<GroupId>> {
        (!self.all).then(|| self.groups.iter().copied().collect())
    }
}

/// The place a volume is created in, storage root or volume alike.
struct Spot {
    storage: Storage,
    scope: TeamScope,
    parent: Option<VolumeId>,
    /// `None`: the storage itself, which has no group.
    group: Option<GroupId>,
    path: String,
    other_mode: OtherMode,
    policy: ChildPolicy,
    owner: ChildOwner,
    template: Option<String>,
}

pub struct VolumeService;

impl VolumeService {
    fn target(storage: &Storage, path: &str) -> String {
        format!("storage:{}/{path}", storage.name)
    }

    fn load(cx: &Cx<'_>, id: VolumeId) -> Result<(Volume, Storage, TeamScope)> {
        let volume = cx.store.volume_get(id)?;
        let storage = cx.store.storage_get(volume.storage)?;
        let scope = cx.scope(storage.team_id)?;
        Ok((volume, storage, scope))
    }

    /// The same for a person: 404 when the volume is on a mount point of an identity they
    /// do not hold (DESIGN §2.11).
    pub(crate) fn load_for(cx: &Cx<'_>, actor: &Actor, id: VolumeId) -> Result<(Volume, Storage, TeamScope)> {
        let (volume, storage, scope) = Self::load(cx, id)?;
        if MountService::hidden(cx, actor, &storage)? {
            return Err(DomainError::NotFound(format!("volume {}", id.0)));
        }
        Ok((volume, storage, scope))
    }

    fn live_group(volume: &Volume) -> Result<GroupId> {
        match volume.group {
            Some(g) if !volume.is_archived() => Ok(g),
            _ => conflict("the volume is archived"),
        }
    }

    fn spot(cx: &Cx<'_>, place: Place) -> Result<Spot> {
        match place {
            Place::Storage(id) => {
                let storage = cx.store.storage_get(id)?;
                Ok(Spot {
                    scope: cx.scope(storage.team_id)?,
                    parent: None,
                    group: None,
                    path: String::new(),
                    // Everybody of the team may enter the storage root.
                    other_mode: OtherMode::Ro,
                    policy: storage.child_policy,
                    owner: ChildOwner::Project,
                    template: storage.child_template.clone(),
                    storage,
                })
            }
            Place::Below(id) => {
                let (volume, storage, scope) = Self::load(cx, id)?;
                Ok(Spot {
                    storage,
                    scope,
                    parent: Some(volume.id),
                    group: Some(Self::live_group(&volume)?),
                    path: volume.path,
                    other_mode: volume.other_mode,
                    policy: volume.child_policy,
                    owner: volume.child_owner,
                    template: volume.child_template,
                })
            }
        }
    }

    /// A volume must be reachable: below a parent that others cannot enter, only the
    /// parent's own group gets in, and so do its subgroups, whose members are in it too
    /// (DESIGN §2.12), and a member's own user group, since that member passes through the
    /// parent as a member (DESIGN §10.2).
    fn check_reachable(
        cx: &Cx<'_>,
        parent_other: OtherMode,
        parent_group: GroupId,
        child_group: GroupId,
    ) -> Result<()> {
        if parent_other != OtherMode::None || parent_group == child_group {
            return Ok(());
        }
        if cx.store.group_below(parent_group)?.contains(&child_group) {
            return Ok(());
        }
        if let GroupKind::User { user_id } = cx.store.group_get(child_group)?.kind {
            if cx.store.group_members_all(parent_group)?.contains(&user_id) {
                return Ok(());
            }
        }
        invalid("below a volume with other_mode none, a volume must use the same group, one of its subgroups, or the user group of one of its members")
    }

    /// After who is in which group changed shape (a subgroup moved, DESIGN §2.12): every
    /// live volume of the team must still be reachable from the one above it.
    pub(crate) fn check_all_reachable(cx: &Cx<'_>, team: TeamId) -> Result<()> {
        for storage in cx.store.storage_list(team)? {
            let volumes = cx.store.volumes_of_storage(storage.id)?;
            let by_id: std::collections::BTreeMap<VolumeId, &Volume> = volumes.iter().map(|v| (v.id, v)).collect();
            for v in volumes.iter().filter(|v| !v.is_archived()) {
                let (Some(group), Some(parent)) = (v.group, v.parent.and_then(|p| by_id.get(&p))) else {
                    continue;
                };
                if let Some(pg) = parent.group.filter(|_| !parent.is_archived()) {
                    Self::check_reachable(cx, parent.other_mode, pg, group)
                        .map_err(|_| DomainError::Conflict(format!("{} would become unreachable", v.path)))?;
                }
            }
        }
        Ok(())
    }

    /// Only an approved group exists on the machines, so only that can be given volumes.
    fn check_active(g: &Group) -> Result<()> {
        match g.status {
            GroupStatus::Active => Ok(()),
            GroupStatus::Pending => conflict(format!("project group {} is waiting for approval", g.name.as_str())),
            GroupStatus::Rejected => conflict(format!("project group {} was not approved", g.name.as_str())),
        }
    }

    /// The most `other_mode` a volume of this group may have. User groups have no ceiling.
    fn ceiling(g: &Group) -> OtherMode {
        match g.kind {
            GroupKind::User { .. } => OtherMode::Rw,
            GroupKind::Everyone | GroupKind::Normal { .. } => g.visibility.max_other(),
        }
    }

    /// `other` within the visibility of the volume's group.
    fn check_ceiling(cx: &Cx<'_>, other: OtherMode, group: GroupId) -> Result<()> {
        let g = cx.store.group_get(group)?;
        let max = Self::ceiling(&g);
        if other > max {
            return invalid(format!(
                "group {} is {}: other_mode may be at most {}",
                g.name.as_str(),
                g.visibility.as_str(),
                max.as_str()
            ));
        }
        Ok(())
    }

    /// What others get in a new volume of `g` when nobody says: what the project's
    /// visibility gives; for somebody's own user group, what the place above gives.
    fn default_other(g: &Group, group_mode: Rw, above: OtherMode) -> OtherMode {
        match g.kind {
            GroupKind::Everyone | GroupKind::Normal { .. } => g.visibility.other_mode(group_mode),
            GroupKind::User { .. } if group_mode == Rw::Ro => above.min(OtherMode::Ro),
            GroupKind::User { .. } => above,
        }
    }

    /// After a group's visibility became stricter: every live volume of the group drops to
    /// `max` (DESIGN §10.2). Returns how many changed.
    pub(crate) fn lower_to(cx: &mut Cx<'_>, group: GroupId, max: OtherMode) -> Result<usize> {
        let mut changed = 0;
        for v in cx.store.volumes_of_group(group)? {
            if v.is_archived() {
                continue;
            }
            if v.other_mode > max {
                // What other groups keep below it must stay reachable.
                for child in cx.store.volume_children(v.id)?.iter().filter(|c| !c.is_archived()) {
                    if let Some(cg) = child.group {
                        Self::check_reachable(cx, max, group, cg)
                            .map_err(|_| DomainError::Conflict(format!("{} would become unreachable", child.path)))?;
                    }
                }
                cx.store.volume_update(v.id, group, v.group_mode, max)?;
                changed += 1;
            }
            // Nobody outside the group can enter any more, so "everyone" means its members.
            if max == OtherMode::None && v.child_policy == ChildPolicy::Everyone {
                cx.store
                    .volume_set_children(v.id, ChildPolicy::Members, v.child_owner, v.child_template.as_deref())?;
            }
        }
        Ok(changed)
    }

    /// Every volume of the group, archived ones included, and whether the actor may look
    /// inside it; not the ones below a volume they may not (DESIGN §10.9).
    pub fn list_for_group(cx: &Cx<'_>, actor: &Actor, group: GroupId) -> Result<Vec<(Volume, bool)>> {
        let g = cx.store.group_get(group)?;
        let scope = cx.scope(g.team_id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        GroupService::check_visible(actor, scope, &g)?;
        let inside = Inside::of(cx, actor, scope)?;
        let mut out = Vec::new();
        for v in cx.store.volumes_of_group(group)? {
            if !MountService::hidden(cx, actor, &cx.store.storage_get(v.storage)?)? && inside.reaches(cx, &v)? {
                let enters = inside.enters(&v);
                out.push((v, enters));
            }
        }
        Ok(out)
    }

    pub fn get(cx: &Cx<'_>, actor: &Actor, id: VolumeId) -> Result<(Volume, Storage)> {
        let (volume, storage, scope) = Self::load_for(cx, actor, id)?;
        Self::check_inside(cx, actor, scope, &volume)?;
        Ok((volume, storage))
    }

    /// The actor is in the team and may look inside the volume (DESIGN §10.9).
    pub(crate) fn check_inside(cx: &Cx<'_>, actor: &Actor, scope: TeamScope, volume: &Volume) -> Result<()> {
        authorize(actor, Action::ViewTeam(scope))?;
        Inside::of(cx, actor, scope)?.check(cx, volume)
    }

    /// Whether `actor` could create a volume called `name` at `place` of `team` right now
    /// for a project that does not exist yet: how a draft's volumes are checked (DESIGN
    /// §2.9). Such a project is neither the group of the volume above nor anybody's user
    /// group, so below a volume others cannot enter it could never be reached
    /// ([`Self::check_reachable`]). The path it would get, or what is in the way as a code
    /// and a message.
    pub fn precheck(
        cx: &Cx<'_>,
        actor: &Actor,
        team: TeamId,
        place: Place,
        name: &str,
    ) -> std::result::Result<String, (&'static str, String)> {
        let gone = match place {
            Place::Storage(_) => "storage_gone",
            Place::Below(_) => "parent_gone",
        };
        let spot = match Self::spot(cx, place) {
            Ok(s) if MountService::hidden(cx, actor, &s.storage).unwrap_or(true) => {
                return Err((gone, "the place is gone".into()))
            }
            Ok(s) if s.scope.team == team => s,
            Ok(_) => return Err((gone, "the place is not in this team".into())),
            Err(DomainError::NotFound(what)) => return Err((gone, format!("{what} is gone"))),
            Err(e) => return Err(("parent_archived", e.to_string())),
        };
        if authorize(
            actor,
            Action::CreateChildVolume {
                scope: spot.scope,
                group: spot.group,
                policy: spot.policy,
            },
        )
        .is_err()
        {
            return Err((
                "not_allowed",
                format!("volumes may not be created in {}:/{}", spot.storage.name, spot.path),
            ));
        }
        if spot.group.is_some() && spot.other_mode == OtherMode::None {
            return Err((
                "closed_above",
                format!(
                    "{}:/{} lets nobody else in (other_mode none), so the project could not reach a volume below it: plan it somewhere else, or let others read it first",
                    spot.storage.name, spot.path
                ),
            ));
        }
        let path = volume_path(&spot.path, name).map_err(|e| ("volume_name_invalid", e.to_string()))?;
        match cx.store.volume_path_taken(spot.storage.id, &path) {
            Ok(false) => Ok(path),
            Ok(true) => Err((
                "volume_taken",
                format!("{}:/{path} is already taken", spot.storage.name),
            )),
            Err(e) => Err(("volume_taken", e.to_string())),
        }
    }

    /// Creates a volume in a storage or below another volume, with what its template
    /// brings; the new volume first. Two things are needed (DESIGN §10.2): the place lets
    /// the actor create there, and the actor speaks for the group the volume will belong
    /// to: their own user group, a group they own or are an admin of, or a project made
    /// right here.
    pub fn create(cx: &mut Cx<'_>, actor: &Actor, place: Place, new: NewVolume) -> Result<Vec<Volume>> {
        let spot = Self::spot(cx, place)?;
        if MountService::hidden(cx, actor, &spot.storage)? {
            return Err(DomainError::NotFound("the place to create in".into()));
        }
        let scope = spot.scope;
        authorize(
            actor,
            Action::CreateChildVolume {
                scope,
                group: spot.group,
                policy: spot.policy,
            },
        )?;
        let me = actor.user_in(scope.team);
        let group = match new.group {
            // Where the team reviews new projects this is refused (they are drafted), and the
            // request takes nothing with it: it is one transaction.
            GroupChoice::New(g) => GroupService::create(cx, actor, scope.team, g)?.id,
            GroupChoice::Existing(g) => {
                if cx.store.group_get(g)?.team_id != scope.team {
                    return Err(DomainError::NotFound(format!("group {}", g.0)));
                }
                authorize(actor, Action::ManageVolumes { scope, group: g })?;
                g
            }
            GroupChoice::Default => {
                let Some(me) = me.filter(|_| spot.owner == ChildOwner::Creator) else {
                    return invalid("name the group the volume is for");
                };
                let user = cx.store.user_get(me)?;
                cx.store
                    .group_find_by_name(scope.team, user.username.as_str())?
                    .ok_or_else(|| DomainError::Internal(format!("user {} has no user group", me.0)))?
                    .id
            }
        };
        let g = cx.store.group_get(group)?;
        Self::check_active(&g)?;
        let template = match new.template {
            TemplateChoice::None => None,
            TemplateChoice::Key(key) => Some(cx.store.template_get(&key)?),
            // A template that was deleted since is no default any more.
            TemplateChoice::Default => match &spot.template {
                Some(key) if spot.policy != ChildPolicy::Managers => cx.store.template_get(key).ok(),
                _ => None,
            },
        };
        let group_mode = new
            .group_mode
            .or(template.as_ref().map(|t| t.group_mode))
            .unwrap_or(Rw::Rw);
        let other_mode = new
            .other_mode
            .unwrap_or_else(|| Self::default_other(&g, group_mode, spot.other_mode));
        check_modes(group_mode, other_mode)?;
        Self::check_ceiling(cx, other_mode, group)?;
        if let Some(above) = spot.group {
            Self::check_reachable(cx, spot.other_mode, above, group)?;
        }
        let path = volume_path(&spot.path, &new.name)?;
        if cx.store.volume_path_taken(spot.storage.id, &path)? {
            return conflict(format!(
                "{path} is already taken on storage {} (or a volume is about to be renamed or restored there)",
                spot.storage.name
            ));
        }
        let key = template.as_ref().map(|t| t.key.clone()).unwrap_or_default();
        let top = VolumeRow {
            storage: spot.storage.id,
            group,
            parent: spot.parent,
            template: key.clone(),
            name: new.name,
            path: path.clone(),
            group_mode,
            other_mode,
            child_policy: ChildPolicy::Managers,
            child_owner: ChildOwner::Project,
            // Made plain, it passes the place's default on: set once on `Dataset`, it holds
            // for the categories below. Made from a template, it is what the template says.
            child_template: if template.is_some() { None } else { spot.template },
            created_by: me,
        };
        let id = cx.store.volume_insert(&top)?;
        let mut ids = vec![id];
        if let Some(t) = &template {
            Self::insert_subs(cx, &g, &top, id, &t.subs, &mut ids)?;
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "volume.create",
            Self::target(&spot.storage, &path),
            json!({ "group": g.name.as_str(), "template": key, "group_mode": group_mode.as_str(),
                    "other_mode": other_mode.as_str(), "with": ids.len() - 1 }),
        )?;
        ids.into_iter().map(|id| cx.store.volume_get(id)).collect()
    }

    /// The volumes a template puts below `above`: same group, never more open than it.
    fn insert_subs(
        cx: &mut Cx<'_>,
        g: &Group,
        above: &VolumeRow,
        above_id: VolumeId,
        subs: &[SubSpec],
        ids: &mut Vec<VolumeId>,
    ) -> Result<()> {
        for sub in subs {
            let other_mode = Self::default_other(g, sub.group_mode, above.other_mode).min(above.other_mode);
            let (create, owner) = match sub.children {
                Some(c) => (c.create, c.owner),
                None => (ChildPolicy::Managers, ChildOwner::Project),
            };
            let row = VolumeRow {
                parent: Some(above_id),
                name: sub.name.clone(),
                path: volume_path(&above.path, &sub.name)?,
                group_mode: sub.group_mode,
                other_mode,
                // Nobody outside the group gets in, so "everyone" means its members.
                child_policy: match create {
                    ChildPolicy::Everyone if other_mode == OtherMode::None => ChildPolicy::Members,
                    p => p,
                },
                child_owner: owner,
                child_template: None,
                ..above.clone()
            };
            let id = cx.store.volume_insert(&row)?;
            ids.push(id);
            Self::insert_subs(cx, g, &row, id, &sub.subs, ids)?;
        }
        Ok(())
    }

    /// Modes and what goes for volumes below it: its managers. Handing it to another group:
    /// the owners of both groups.
    pub fn update(cx: &mut Cx<'_>, actor: &Actor, id: VolumeId, patch: VolumePatch) -> Result<Volume> {
        let (volume, storage, scope) = Self::load_for(cx, actor, id)?;
        let old_group = Self::live_group(&volume)?;
        authorize(
            actor,
            Action::ManageVolumes {
                scope,
                group: old_group,
            },
        )?;
        let group = patch.group.unwrap_or(old_group);
        if group != old_group {
            if cx.store.group_get(group)?.team_id != scope.team {
                return Err(DomainError::NotFound(format!("group {}", group.0)));
            }
            authorize(
                actor,
                Action::TransferVolume {
                    scope,
                    group: old_group,
                },
            )?;
            authorize(actor, Action::TransferVolume { scope, group })?;
            Self::check_active(&cx.store.group_get(group)?)?;
        }
        let group_mode = patch.group_mode.unwrap_or(volume.group_mode);
        let other_mode = patch.other_mode.unwrap_or(volume.other_mode);
        check_modes(group_mode, other_mode)?;
        Self::check_ceiling(cx, other_mode, group)?;
        if let Some(parent) = volume.parent {
            let parent = cx.store.volume_get(parent)?;
            if let Some(pg) = parent.group {
                Self::check_reachable(cx, parent.other_mode, pg, group)?;
            }
        }
        for child in cx.store.volume_children(id)?.iter().filter(|c| !c.is_archived()) {
            if let Some(cg) = child.group {
                Self::check_reachable(cx, other_mode, group, cg)
                    .map_err(|_| DomainError::Conflict(format!("{} would become unreachable", child.path)))?;
            }
        }
        if patch.child_policy == Some(ChildPolicy::Everyone) && other_mode == OtherMode::None {
            return invalid(
                "others cannot enter this volume (other_mode none): only its members may create volumes below it",
            );
        }
        // Others who can no longer enter lose it; the rest is kept.
        let mut policy = patch.child_policy.unwrap_or(volume.child_policy);
        if policy == ChildPolicy::Everyone && other_mode == OtherMode::None {
            policy = ChildPolicy::Members;
        }
        let owner = patch.child_owner.unwrap_or(volume.child_owner);
        let template = match patch.child_template {
            Some(t) => {
                if let Some(key) = &t {
                    cx.store.template_get(key)?;
                }
                t
            }
            None => volume.child_template.clone(),
        };
        cx.store.volume_update(id, group, group_mode, other_mode)?;
        if (policy, owner, &template) != (volume.child_policy, volume.child_owner, &volume.child_template) {
            cx.store.volume_set_children(id, policy, owner, template.as_deref())?;
        }
        if group != old_group {
            JobService::repair_after_handover(cx, actor, &volume)?;
        }
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "volume.update",
            Self::target(&storage, &volume.path),
            json!({ "group": cx.store.group_get(group)?.name.as_str(),
                    "group_mode": group_mode.as_str(), "other_mode": other_mode.as_str(),
                    "child_policy": policy.as_str(), "child_owner": owner.as_str(), "child_template": template }),
        )?;
        cx.store.volume_get(id)
    }

    /// Where an archived volume's directory goes: the storage's trash, `.trash/<id>-<name>`
    /// below its root (DESIGN §10.4). Volume names never start with a dot, so the trash is
    /// never somebody's volume.
    pub fn trash_path(v: &Volume) -> String {
        format!(".trash/{}-{}", v.id.0, v.name)
    }

    fn path_free(cx: &Cx<'_>, storage: &Storage, path: &str) -> Result<()> {
        if cx.store.volume_path_taken(storage.id, path)? {
            return conflict(format!(
                "{path} is taken: there is a volume there, or one is about to go there"
            ));
        }
        Ok(())
    }

    fn parent_path(cx: &Cx<'_>, volume: &Volume) -> Result<String> {
        match volume.parent {
            None => Ok(String::new()),
            Some(p) => {
                let parent = cx.store.volume_get(p)?;
                if parent.is_archived() {
                    return conflict("the volume above it is archived");
                }
                Ok(parent.path)
            }
        }
    }

    /// Another name for a volume, another place in its storage, or both; what is below it
    /// moves along. The machine renames the directory, one rename within the storage, and
    /// the record follows once it has (DESIGN §10.4). A volume directly in the storage (a
    /// partition) is renamed or moved by a team admin only: many depend on its path. Moving
    /// takes what creating at the new place takes.
    ///
    /// `parent`: `None` stays where it is; `Some(None)` goes directly into the storage.
    pub fn rename(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: VolumeId,
        name: Option<&str>,
        parent: Option<Option<VolumeId>>,
    ) -> Result<Job> {
        let (volume, storage, scope) = Self::load_for(cx, actor, id)?;
        let group = Self::live_group(&volume)?;
        if volume.parent.is_none() {
            authorize(actor, Action::ManageGroups(scope))?;
        } else {
            authorize(actor, Action::ManageVolumes { scope, group })?;
        }
        if name.is_none() && parent.is_none() {
            return invalid("say where it goes: a new name, another parent, or both");
        }
        let moving = parent.is_some_and(|p| p != volume.parent);
        let above = match parent {
            Some(p) if moving => {
                let spot = Self::spot(
                    cx,
                    match p {
                        None => Place::Storage(storage.id),
                        Some(p) => Place::Below(p),
                    },
                )?;
                if spot.storage.id != storage.id {
                    return invalid(
                        "a volume moves only within its own storage: the directory is renamed on the NAS, nothing is copied",
                    );
                }
                if spot.path == volume.path || spot.path.starts_with(&format!("{}/", volume.path)) {
                    return invalid("a volume cannot go below itself");
                }
                authorize(
                    actor,
                    Action::CreateChildVolume {
                        scope,
                        group: spot.group,
                        policy: spot.policy,
                    },
                )?;
                if let Some(above) = spot.group {
                    Self::check_reachable(cx, spot.other_mode, above, group)?;
                }
                spot.path
            }
            _ => Self::parent_path(cx, &volume)?,
        };
        let name = name.map(str::trim).unwrap_or(&volume.name);
        let path = volume_path(&above, name)?;
        if path == volume.path {
            return conflict("that is its name and place already");
        }
        Self::path_free(cx, &storage, &path)?;
        let job = JobService::enqueue(cx, actor, &volume, JobKind::Rename, Some(path.clone()))?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            if moving { "volume.move" } else { "volume.rename" },
            Self::target(&storage, &volume.path),
            json!({ "to": path }),
        )?;
        Ok(job)
    }

    /// The live volume a path inside the storage goes into: `Ok(None)` directly in the
    /// storage, `Err` when nothing is there any more.
    pub(crate) fn above(cx: &Cx<'_>, storage: ResourceId, path: &str) -> Result<Option<VolumeId>> {
        let Some((dir, _)) = path.rsplit_once('/') else {
            return Ok(None);
        };
        match cx.store.volume_find_by_path(storage, dir)? {
            Some(v) if !v.is_archived() => Ok(Some(v.id)),
            _ => conflict(format!("{dir} is not there any more")),
        }
    }

    /// Removes an empty volume: its directory and its record. The machine only removes an
    /// empty directory, so nothing in it can be lost; one with something in it is archived
    /// instead. The managers of its group may.
    pub fn remove(cx: &mut Cx<'_>, actor: &Actor, id: VolumeId) -> Result<Job> {
        let (volume, storage, scope) = Self::load_for(cx, actor, id)?;
        let group = Self::live_group(&volume)?;
        authorize(actor, Action::ManageVolumes { scope, group })?;
        let below: Vec<String> = cx.store.volume_children(id)?.into_iter().map(|c| c.name).collect();
        if !below.is_empty() {
            return conflict(format!(
                "there are volumes below it ({below:?}): remove them, or have the archived ones purged, first"
            ));
        }
        let job = JobService::enqueue(cx, actor, &volume, JobKind::Remove, None)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "volume.remove",
            Self::target(&storage, &volume.path),
            json!({}),
        )?;
        Ok(job)
    }

    /// Archives a volume: the machine moves its directory into the storage's trash, with
    /// everything in it, and the name is free again (DESIGN §10.4). Nothing is deleted.
    pub fn archive(cx: &mut Cx<'_>, actor: &Actor, id: VolumeId) -> Result<Job> {
        let (volume, storage, scope) = Self::load_for(cx, actor, id)?;
        let group = Self::live_group(&volume)?;
        authorize(actor, Action::ManageVolumes { scope, group })?;
        let live: Vec<String> = cx
            .store
            .volume_children(id)?
            .into_iter()
            .filter(|c| !c.is_archived())
            .map(|c| c.path)
            .collect();
        if !live.is_empty() {
            return conflict(format!("archive what is below it first: {live:?}"));
        }
        let job = JobService::enqueue(cx, actor, &volume, JobKind::Archive, Some(Self::trash_path(&volume)))?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "volume.archive",
            Self::target(&storage, &volume.path),
            json!({}),
        )?;
        Ok(job)
    }

    /// Undoes an archive: the machine moves the directory back from the trash, under its
    /// old name or another, and its group and modes are set again (DESIGN §10.4). The
    /// managers of its group do this. Giving it to another group, or to any group once its
    /// own was deleted, takes a team admin.
    pub fn restore(
        cx: &mut Cx<'_>,
        actor: &Actor,
        id: VolumeId,
        group: Option<GroupId>,
        name: Option<&str>,
    ) -> Result<Job> {
        let (volume, storage, scope) = Self::load_for(cx, actor, id)?;
        if !volume.is_archived() {
            return conflict("the volume is not archived");
        }
        let Some(group) = group.or(volume.group) else {
            authorize(actor, Action::ManageGroups(scope))?;
            return invalid("its group was deleted: name the group it belongs to now");
        };
        if Some(group) == volume.group {
            authorize(actor, Action::ManageVolumes { scope, group })?;
        } else {
            authorize(actor, Action::ManageGroups(scope))?;
            if cx.store.group_get(group)?.team_id != scope.team {
                return Err(DomainError::NotFound(format!("group {}", group.0)));
            }
        }
        Self::check_ceiling(cx, volume.other_mode, group)?;
        let parent = match volume.parent {
            None => String::new(),
            Some(p) => {
                let parent = cx.store.volume_get(p)?;
                let Some(pg) = parent.group.filter(|_| !parent.is_archived()) else {
                    return conflict(format!("restore {} first", parent.name));
                };
                Self::check_reachable(cx, parent.other_mode, pg, group)?;
                parent.path
            }
        };
        let name = name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(&volume.name);
        let path = volume_path(&parent, name)?;
        Self::path_free(cx, &storage, &path)?;
        if Some(group) != volume.group {
            cx.store.volume_set_archived_group(id, group)?;
        }
        let job = JobService::enqueue(cx, actor, &volume, JobKind::Restore, Some(path.clone()))?;
        let job = if Some(group) != volume.group {
            JobService::repair_after_handover(cx, actor, &volume)?;
            cx.store.job_get(job.id)?
        } else {
            job
        };
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "volume.restore",
            Self::target(&storage, &path),
            json!({ "group": cx.store.group_get(group)?.name.as_str() }),
        )?;
        Ok(job)
    }

    /// Deletes an archived volume for good: the machine deletes its directory in the trash
    /// with everything in it, then the record goes. Team admins only; this is the one place
    /// where data is deleted (DESIGN §10.4).
    pub fn purge(cx: &mut Cx<'_>, actor: &Actor, id: VolumeId) -> Result<Job> {
        let (volume, storage, scope) = Self::load_for(cx, actor, id)?;
        authorize(actor, Action::ManageGroups(scope))?;
        if !volume.is_archived() {
            return conflict("archive the volume first");
        }
        let below: Vec<String> = cx.store.volume_children(id)?.into_iter().map(|c| c.name).collect();
        if !below.is_empty() {
            return conflict(format!("purge what was below it first: {below:?}"));
        }
        let job = JobService::enqueue(cx, actor, &volume, JobKind::Purge, None)?;
        cx.audit(
            actor,
            AuditScope::Team(scope),
            "volume.purge",
            Self::target(&storage, &volume.path),
            json!({ "archived_at": volume.archived_at, "bytes": volume.trash_bytes }),
        )?;
        Ok(job)
    }

    /// One level of a storage, or a search through it, a page at a time (DESIGN §10.9).
    pub fn page(cx: &Cx<'_>, actor: &Actor, storage: ResourceId, ask: Browse) -> Result<Page> {
        let storage = StorageService::load_for(cx, actor, storage)?;
        let scope = cx.scope(storage.team_id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        let inside = Inside::of(cx, actor, scope)?;
        let text = ask.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
        let place = match (ask.parent, text) {
            (None, None) if ask.open => VolumePlace::Anywhere,
            (None, None) => VolumePlace::Top,
            (None, Some(_)) => VolumePlace::Anywhere,
            (Some(p), found) => {
                let parent = cx.store.volume_get(p)?;
                if parent.storage != storage.id {
                    return Err(DomainError::NotFound(format!("volume {}", p.0)));
                }
                inside.check(cx, &parent)?;
                match found {
                    None => VolumePlace::Children(p),
                    Some(_) => VolumePlace::Under(parent.path),
                }
            }
        };
        let mut groups: Vec<GroupId> = actor
            .member_of
            .iter()
            .chain(&actor.owner_of)
            .chain(&actor.admin_of)
            .copied()
            .collect();
        groups.sort();
        groups.dedup();
        let sees_all = GroupService::sees_all(actor, scope);
        let (rows, total) = cx.store.volume_page(&VolumeQuery {
            storage: storage.id,
            place,
            text: text.map(str::to_string),
            named: (!sees_all).then(|| groups.clone()),
            groups: ask.mine.then_some(groups),
            open: ask.open,
            archived: ask.archived,
            looked_into: inside.query(),
            limit: ask.limit.clamp(1, MAX_PAGE),
            offset: ask.offset,
        })?;
        let mine = Membership::of(cx, actor)?;
        let pins = match actor.account_id {
            Some(a) => cx.store.pins_of(a)?,
            None => Vec::new(),
        };
        let items = rows
            .into_iter()
            .map(|r| {
                let enters = inside.enters(&r.volume);
                let group_hidden = r.group.as_ref().is_some_and(|g| {
                    !GroupService::may_see(actor, sees_all, g.id, g.visibility == Visibility::Private)
                });
                Listed {
                    access: mine.access(&r.volume, r.group.as_ref()),
                    enters,
                    pinned: pins.contains(&r.volume.id),
                    children: if enters { r.children } else { 0 },
                    group: if group_hidden { None } else { r.group },
                    group_hidden,
                    volume: r.volume,
                }
            })
            .collect();
        Ok(Page { items, total })
    }

    /// One volume as its own page shows it, with the levels above it, the storage's top
    /// level first.
    pub fn one(cx: &Cx<'_>, actor: &Actor, id: VolumeId) -> Result<(Listed, Storage, Vec<Volume>)> {
        let (volume, storage, scope) = Self::load_for(cx, actor, id)?;
        Self::check_inside(cx, actor, scope, &volume)?;
        let mut above = Vec::new();
        let mut next = volume.parent;
        while let Some(p) = next {
            let parent = cx.store.volume_get(p)?;
            next = parent.parent;
            above.push(parent);
        }
        above.reverse();
        let group = match volume.group {
            Some(g) => Some(cx.store.group_get(g)?),
            None => None,
        };
        let children = cx
            .store
            .volume_children(id)?
            .iter()
            .filter(|c| !c.is_archived())
            .count() as u64;
        let pinned = match actor.account_id {
            Some(a) => cx.store.pins_of(a)?.contains(&id),
            None => false,
        };
        let listed = Listed {
            access: Membership::of(cx, actor)?.access(&volume, group.as_ref()),
            enters: true,
            pinned,
            children,
            group,
            group_hidden: false,
            volume,
        };
        Ok((listed, storage, above))
    }

    /// Keeps a volume on the asker's overview, or takes it off again.
    pub fn pin(cx: &mut Cx<'_>, actor: &Actor, id: VolumeId, on: bool) -> Result<()> {
        let (volume, _, scope) = Self::load_for(cx, actor, id)?;
        authorize(actor, Action::ViewTeam(scope))?;
        let account = actor.account_id.ok_or(DomainError::Unauthenticated)?;
        if on {
            Inside::of(cx, actor, scope)?.check(cx, &volume)?;
            cx.store.pin_set(account, id, cx.now)
        } else {
            cx.store.pin_unset(account, id)
        }
    }

    /// The overview: the live volumes of the groups the actor is in, and the ones they
    /// pinned, with what they may do in each. Its size follows the person's own projects,
    /// not the number of volumes there are.
    pub fn mine(cx: &Cx<'_>, actor: &Actor) -> Result<Vec<MyVolume>> {
        let membership = Membership::of(cx, actor)?;
        let pins = match actor.account_id {
            Some(a) => cx.store.pins_of(a)?,
            None => Vec::new(),
        };
        let mut groups: Vec<GroupId> = actor
            .member_of
            .iter()
            .chain(&actor.owner_of)
            .chain(&actor.admin_of)
            .copied()
            .collect();
        groups.sort();
        groups.dedup();
        let mut volumes = Vec::new();
        for g in groups {
            volumes.extend(cx.store.volumes_of_group(g)?.into_iter().filter(|v| !v.is_archived()));
        }
        for id in &pins {
            if !volumes.iter().any(|v| v.id == *id) {
                // A pin on a volume of a team the actor has left, or one they may no
                // longer look inside, is not shown.
                if let Ok(v) = cx.store.volume_get(*id) {
                    let team = cx.store.storage_get(v.storage)?.team_id;
                    if Self::check_inside(cx, actor, cx.scope(team)?, &v).is_ok() {
                        volumes.push(v);
                    }
                }
            }
        }
        volumes.sort_by(|a, b| (a.storage, &a.path).cmp(&(b.storage, &b.path)));
        let mut out = Vec::with_capacity(volumes.len());
        for volume in volumes {
            if MountService::hidden(cx, actor, &cx.store.storage_get(volume.storage)?)? {
                continue;
            }
            let group = match volume.group {
                Some(g) => Some(cx.store.group_get(g)?),
                None => None,
            };
            out.push(MyVolume {
                storage: cx.store.storage_get(volume.storage)?,
                listed: Listed {
                    access: membership.access(&volume, group.as_ref()),
                    enters: true,
                    pinned: pins.contains(&volume.id),
                    children: 0,
                    group,
                    group_hidden: false,
                    volume,
                },
            });
        }
        Ok(out)
    }
}
