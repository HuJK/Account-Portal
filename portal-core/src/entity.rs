//! Entities (DESIGN §9.2). Plain data; rules live in services and in `match` on the sum types.

use std::collections::BTreeSet;

use portal_types::HostGroup;

use crate::storage::{OtherMode, Rw};
use crate::vo::{CryptHash, Gid, GroupName, Uid, Username};

macro_rules! id {
    ($($name:ident),*) => {$(
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub i64);
    )*};
}
id!(
    OrgId,
    TeamId,
    AccountId,
    UserId,
    GroupId,
    ResourceId,
    VolumeId,
    TokenId,
    RegistrationId,
    JobId,
    MountId,
    DraftId,
    IdentityId,
    IdentityRequestId,
    NodeId,
    GpuId,
    GpuRequestId
);

#[derive(Debug, Clone)]
pub struct Org {
    pub id: OrgId,
    pub name: String,
    /// Every member of the org holds it (DESIGN §2.11).
    pub default_identity: Option<IdentityId>,
}

#[derive(Debug, Clone)]
pub struct Team {
    pub id: TeamId,
    pub org_id: OrgId,
    pub name: String,
    pub serial: u64,
    pub home_pattern: String,
    pub default_shell: String,
    pub registration_mode: RegistrationMode,
    pub registration_code: Option<String>,
    pub max_owned_groups: u32,
    pub max_groups_per_user: Option<u32>,
    /// A project group somebody creates for themselves waits for approval (DESIGN §2.9).
    pub group_approval: bool,
    /// Where homes are made on the NAS, `address:/path`: the directory that holds what
    /// `home_pattern` names up to `{username}`. `None`: homes are not made (DESIGN §6.4).
    pub home_nfs: Option<String>,
    /// What a new home gets, a directory on the machine that makes it.
    pub home_skel: String,
    /// Octal, e.g. `0750`.
    pub home_mode: String,
    /// What the team tells its people about projects, Markdown per language (`zh`, `en`).
    pub project_notes: std::collections::BTreeMap<String, String>,
    /// The request rules (DESIGN §11.2): what is asked for is turned down on the spot, approved
    /// on its own, or waits for whoever approves.
    pub gpu_rules: crate::gpu_rules::GpuRules,
    /// team-everyone (DESIGN §2.4): the special group made with the team, which has everybody of
    /// the team in it. It holds new nodes (§11.1); for volumes and GPUs it is a group like any
    /// other. `None` only for a team from before that nobody has given one yet.
    pub everyone_group: Option<GroupId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationMode {
    Closed,
    Approval,
    Open,
}

/// Portal login identity (a person). Carries roles, has no uid (DESIGN §2.1).
#[derive(Debug, Clone)]
pub struct Account {
    pub id: AccountId,
    pub login: String,
    pub password_hash: CryptHash,
    pub display_name: String,
    pub is_system_admin: bool,
    /// Since when it is disabled: no portal sign-in, its users locked on the machines
    /// (DESIGN §2.1). `None`: in use.
    pub disabled_at: Option<i64>,
}

/// POSIX account inside one team (DESIGN §2.1, §2.6).
#[derive(Debug, Clone)]
pub struct User {
    pub id: UserId,
    pub team_id: TeamId,
    pub account_id: Option<AccountId>,
    pub username: Username,
    pub uid: Uid,
    pub gid: Gid,
    pub crypt_hash: CryptHash,
    pub locked: bool,
    /// `None` → team.home_pattern.
    pub home: Option<String>,
    /// `None` → team.default_shell.
    pub shell: Option<String>,
    pub password_changed_at: Option<i64>,
    pub profile: Profile,
    /// Admin-only JSON: note, vpn …
    pub admin_extra: serde_json::Value,
    /// docker / sudo attributes (DESIGN §2.8).
    pub host_groups: BTreeSet<HostGroup>,
    /// The account it is linked to is disabled (read along, never written with the user).
    pub account_disabled: bool,
}

impl User {
    /// Locked on the machines: by itself, or because its account is disabled (DESIGN §2.1).
    /// `locked` alone is what the user's own setting says.
    pub fn locked_out(&self) -> bool {
        self.locked || self.account_disabled
    }
}

/// The user-editable whitelist.
#[derive(Debug, Clone, Default)]
pub struct Profile {
    pub full_name: String,
    pub student_id: String,
    pub email: String,
    pub phone: String,
    /// line_id, telegram_id …
    pub extra: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct Group {
    pub id: GroupId,
    pub team_id: TeamId,
    pub name: GroupName,
    /// What people call the project; free text. Empty: `name` is shown.
    pub display_name: String,
    /// Default `other_mode` of the volumes created for it (DESIGN §10.2).
    pub visibility: portal_types::storage::Visibility,
    pub gid: Gid,
    pub kind: GroupKind,
    pub status: GroupStatus,
    /// Why it was rejected.
    pub status_reason: String,
    /// What the project is for, in its owner's words.
    pub description: String,
    /// Bytes the project may use on a dataset unless a mount point says otherwise
    /// (DESIGN §10.11); `None`: no limit.
    pub quota: Option<u64>,
    /// The project group it is a subgroup of (DESIGN §2.12): its members are in that one too.
    pub parent: Option<GroupId>,
}

/// A project as it is being drafted (DESIGN §2.9): what the project group is to be and the
/// volumes it is to get. It holds nothing on the machines or the NAS, not even its name or a
/// gid, until it is created or approved; everything is checked again then.
#[derive(Debug, Clone)]
pub struct Draft {
    pub id: DraftId,
    pub team_id: TeamId,
    /// Whose project it becomes: the owner and first member.
    pub owner: UserId,
    /// Who drafted it: where its volumes may go is decided with their permissions.
    pub account: Option<AccountId>,
    /// The group name it is to get. Not reserved: another may take it first.
    pub name: String,
    pub display_name: String,
    pub visibility: portal_types::storage::Visibility,
    pub description: String,
    /// `None`: no limit.
    pub quota: Option<u64>,
    /// Besides the owner.
    pub members: Vec<UserId>,
    pub status: DraftStatus,
    /// Why it was sent back.
    pub reason: String,
    pub created_at: i64,
    pub submitted_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftStatus {
    /// Its owner is still writing it.
    Draft,
    /// Waits for somebody who approves project groups.
    Submitted,
    /// Sent back with a reason; its owner may change it and submit it again.
    Rejected,
}

impl DraftStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            DraftStatus::Draft => "draft",
            DraftStatus::Submitted => "submitted",
            DraftStatus::Rejected => "rejected",
        }
    }
}

/// A volume a draft is to get. The place is kept by id; one that is gone by the time the
/// draft is applied is reported.
#[derive(Debug, Clone)]
pub struct DraftVolume {
    pub id: i64,
    pub draft: DraftId,
    pub storage: ResourceId,
    /// `None`: the storage's top level.
    pub parent: Option<VolumeId>,
    pub name: String,
    /// `None`: the place's default template; `Some("")`: none.
    pub template: Option<String>,
}

/// Only an active group exists on the machines and can be given volumes. A pending one
/// holds its name and gid until somebody decides (DESIGN §2.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupStatus {
    Active,
    Pending,
    Rejected,
}

impl GroupStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GroupStatus::Active => "active",
            GroupStatus::Pending => "pending",
            GroupStatus::Rejected => "rejected",
        }
    }
}

/// A named set of permissions (DESIGN §3.1).
#[derive(Debug, Clone)]
pub struct Role {
    pub key: String,
    pub name: String,
    pub description: String,
    pub permissions: Vec<crate::authz::Permission>,
    pub builtin: bool,
}

/// A sum type, not inheritance: the difference between them is rules, not behaviour. The two
/// special ones (User, Everyone) differ only in who is in them and who owns them, which nobody
/// manages; volumes, GPUs and quota take every kind the same way (DESIGN §2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupKind {
    /// gid == uid, cannot be deleted, owned by its user, nobody else in it.
    User {
        user_id: UserId,
    },
    /// team-everyone: made with the team, cannot be deleted, owned by root (nobody of the
    /// team), everybody of the team in it.
    Everyone,
    Normal {
        owner: Option<UserId>,
    },
}

impl GroupKind {
    /// Who is in it, and who owns it, are not anybody's to change.
    pub fn special(self) -> bool {
        !matches!(self, GroupKind::Normal { .. })
    }
}

#[derive(Debug, Clone)]
pub struct SshKey {
    pub id: i64,
    pub user_id: UserId,
    pub key: String,
    pub comment: String,
}

#[derive(Debug, Clone)]
pub struct Resource {
    pub id: ResourceId,
    pub name: String,
    pub kind: ResourceKind,
    pub org_id: Option<OrgId>,
    pub team_id: Option<TeamId>,
    pub group_id: Option<GroupId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceKind {
    Generic,
    /// A storage pool, named the way the NAS exports it, e.g. `10.0.0.7` and
    /// `/mnt/MainPool/Storage` (DESIGN §10.1). Where a compute node mounts it is that
    /// node's own business; the storage only says where people find it there, for show.
    Storage {
        nfs_host: String,
        nfs_path: String,
    },
}

/// A `resources` row of kind storage, with its meta unpacked (DESIGN §10.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Storage {
    pub id: ResourceId,
    pub org_id: OrgId,
    pub team_id: TeamId,
    pub name: String,
    pub nfs_host: String,
    pub nfs_path: String,
    /// Where people find it on the servers, e.g. `/data/nas07`: shown with every volume, so
    /// they know where to look. Nothing mounts by it.
    pub server_path: Option<String>,
    /// Who may create volumes directly in the storage: team admins (`Managers`), or
    /// everyone in the team.
    pub child_policy: ChildPolicy,
    /// Template a volume created directly in the storage gets by default.
    pub child_template: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Volume {
    pub id: VolumeId,
    pub storage: ResourceId,
    /// Kept when archived, so its managers can restore it; `None` only for an archived
    /// volume whose group was deleted since.
    pub group: Option<GroupId>,
    /// `None`: directly in the storage.
    pub parent: Option<VolumeId>,
    /// Template key it was created with, or empty; informational.
    pub template: String,
    pub name: String,
    pub path: String,
    pub group_mode: Rw,
    pub other_mode: OtherMode,
    /// Who may create volumes below this one, besides its managers.
    pub child_policy: ChildPolicy,
    /// Whose a volume created below is by default.
    pub child_owner: ChildOwner,
    /// Template a volume created below gets by default.
    pub child_template: Option<String>,
    pub created_by: Option<UserId>,
    pub archived_at: Option<i64>,
    /// Archived: bytes its directory holds in the trash, once measured.
    pub trash_bytes: Option<u64>,
}

impl Volume {
    pub fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChildPolicy {
    Managers,
    Members,
    Everyone,
}

/// Whose a volume is by default when it is created below one: a project's (the creator
/// picks or makes one), or the creator's own user group (DESIGN §10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChildOwner {
    #[default]
    Project,
    Creator,
}

impl ChildOwner {
    pub fn as_str(self) -> &'static str {
        match self {
            ChildOwner::Project => "project",
            ChildOwner::Creator => "creator",
        }
    }
}

impl ChildPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            ChildPolicy::Managers => "managers",
            ChildPolicy::Members => "members",
            ChildPolicy::Everyone => "everyone",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MachineToken {
    pub id: TokenId,
    pub team_id: TeamId,
    /// `Some` = storage token for portal-nasd.
    pub resource_id: Option<ResourceId>,
    pub name: String,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct AuditEntry {
    pub id: i64,
    pub at: i64,
    pub account_id: Option<AccountId>,
    pub org_id: Option<OrgId>,
    pub team_id: Option<TeamId>,
    pub action: String,
    pub target: String,
    pub detail: serde_json::Value,
}

/// A request to join a team (DESIGN §2.7).
#[derive(Debug, Clone)]
pub struct RegistrationRequest {
    pub id: RegistrationId,
    pub team_id: TeamId,
    pub account_id: AccountId,
    /// Login of the account that applied.
    pub login: String,
    /// The username asked for; the admin may change it when approving.
    pub username: String,
    /// What the applicant filled in: profile fields, contacts (`extra`) and a note.
    pub detail: serde_json::Value,
    pub status: RegistrationStatus,
    pub created_at: i64,
    pub decided_at: Option<i64>,
    pub decided_by: Option<AccountId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrationStatus {
    Pending,
    /// `None` once the user has been deleted.
    Approved {
        user_id: Option<UserId>,
    },
    Rejected {
        reason: String,
    },
}

impl RegistrationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved { .. } => "approved",
            Self::Rejected { .. } => "rejected",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    Running,
    Done,
    /// It ran, and something could not be done; `problems` and `message` say what.
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }

    pub fn is_open(self) -> bool {
        matches!(self, JobStatus::Queued | JobStatus::Running)
    }
}

/// Work on the NAS for one volume, done by a machine running `portal-agent jobs`
/// (DESIGN §10.8).
#[derive(Debug, Clone)]
pub struct Job {
    pub id: JobId,
    pub team_id: TeamId,
    pub volume: VolumeId,
    pub kind: portal_types::jobs::JobKind,
    /// Import: the old directory, an absolute path on the NAS.
    pub source: Option<String>,
    pub mode: Option<portal_types::jobs::ImportMode>,
    /// Import: the uid the old directory has to belong to; `None` when a team admin asked.
    pub owner_uid: Option<u32>,
    /// Import: once it is done, queue a repair of the volume.
    /// Rename, archive, restore: where the directory goes, relative to the storage root.
    pub target: Option<String>,
    pub then_repair: bool,
    pub status: JobStatus,
    pub cancel_requested: bool,
    pub scanned: u64,
    pub changed: u64,
    pub problems: Vec<String>,
    pub message: String,
    pub created_by: Option<AccountId>,
    /// The machine doing it.
    pub worker: Option<TokenId>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    /// When its machine last reported.
    pub heartbeat_at: Option<i64>,
    pub finished_at: Option<i64>,
}

/// An NFS share of a NAS as machines mount it, e.g. `10.0.0.7` and `/mnt/MainPool/DS`
/// (DESIGN §10.8). A storage whose path lies below one on the same NAS is covered by it:
/// old data elsewhere in the share can be moved into the storage's volumes by a rename, and
/// the managers of a volume may do that with directories of their own. One that covers no
/// storage has no effect; a storage registered later is covered from then on.
#[derive(Debug, Clone)]
pub struct MountPoint {
    pub id: MountId,
    pub team_id: TeamId,
    pub nfs_host: String,
    pub nfs_path: String,
    /// The ZFS dataset behind it, e.g. `MainPool/DS`; `None`: no quotas here (§10.11).
    pub dataset: Option<String>,
    pub quota_mode: QuotaMode,
    /// Bytes a user may use unless they have a limit of their own; `None`: no limit.
    pub quota_user_default: Option<u64>,
    /// The same for a project group.
    pub quota_group_default: Option<u64>,
    /// When a machine last reported usage, and what it could not do.
    /// What the quotas here cover: users (userquota), project groups and people's own
    /// groups (groupquota). A group quota counts every file with that gid on the dataset,
    /// and a person's own group is their primary group: their home counts too. What is not
    /// covered is left alone on the NAS.
    pub quota_users: bool,
    pub quota_projects: bool,
    pub quota_user_groups: bool,
    pub quota_seen_at: Option<i64>,
    pub quota_problem: String,
    /// The dataset as a whole at the last report; `None`: not read yet.
    pub space: Option<portal_types::quota::DatasetSpace>,
    /// Only for the members of this identity (DESIGN §2.11); `None`: anybody of the team.
    pub identity: Option<IdentityId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaMode {
    Off,
    /// Read what is used and what is set on the NAS; change nothing there.
    Observe,
    /// Also set the quotas on the NAS.
    Enforce,
}

impl QuotaMode {
    pub fn as_str(self) -> &'static str {
        match self {
            QuotaMode::Off => "off",
            QuotaMode::Observe => "observe",
            QuotaMode::Enforce => "enforce",
        }
    }
}

/// A limit of its own for one user (`subject` is a user id) or one project (a group id).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaOverride {
    pub kind: portal_types::quota::QuotaKind,
    pub subject: i64,
    /// `None`: no limit for this one.
    pub bytes: Option<u64>,
}

/// Somebody asked into a project group, waiting for their yes (DESIGN §2.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invitation {
    pub group: GroupId,
    pub user: UserId,
    pub invited_by: Option<AccountId>,
    pub created_at: i64,
}

/// One thing a person was told (DESIGN §2.10).
#[derive(Debug, Clone)]
pub struct Notification {
    pub id: i64,
    pub team_id: Option<TeamId>,
    pub kind: String,
    pub data: serde_json::Value,
    pub link: String,
    pub created_at: i64,
    pub read_at: Option<i64>,
}

/// A browser a person allowed to show their notifications (Web Push, DESIGN §2.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushSubscription {
    pub account: AccountId,
    /// The push service's URL for this browser.
    pub endpoint: String,
    /// The browser's P-256 public key, uncompressed (65 octets).
    pub p256dh: Vec<u8>,
    /// Its authentication secret (16 octets).
    pub auth: Vec<u8>,
    /// `zh` or `en`: what the notification is written in.
    pub lang: String,
    /// Where the page was when it was allowed (`https://host`).
    pub origin: String,
}

// ---- identities (DESIGN §2.11) -----------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Identity {
    pub id: IdentityId,
    pub org_id: OrgId,
    /// `^[a-z][a-z0-9_-]{0,28}$`; `id-<key>` on the nodes.
    pub key: String,
    pub gid: u32,
    pub name_zh: String,
    pub name_en: String,
    pub description: String,
    /// Offered on the registration form and the account page.
    pub public: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct IdentityMember {
    pub identity: IdentityId,
    pub account: AccountId,
    pub login: String,
    pub display_name: String,
    /// `None`: no end.
    pub expires_at: Option<i64>,
    pub note: String,
    /// Login of whoever added them.
    pub added_by: Option<String>,
    pub added_at: i64,
    pub warned_at: Option<i64>,
}

impl IdentityMember {
    pub fn current(&self, now: i64) -> bool {
        self.expires_at.is_none_or(|e| now < e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestStatus {
    Pending,
    Approved,
    Rejected,
    Cancelled,
}

impl RequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RequestStatus::Pending => "pending",
            RequestStatus::Approved => "approved",
            RequestStatus::Rejected => "rejected",
            RequestStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone)]
pub struct IdentityRequest {
    pub id: IdentityRequestId,
    pub identity: IdentityId,
    pub account: AccountId,
    pub login: String,
    pub display_name: String,
    pub registration: Option<RegistrationId>,
    pub note: String,
    pub status: RequestStatus,
    pub reason: String,
    pub decided_by: Option<AccountId>,
    pub created_at: i64,
    pub decided_at: Option<i64>,
}

// ---- compute nodes and GPUs (DESIGN §11) -------------------------------------------------

pub use portal_types::access::GpuMode;

#[derive(Debug, Clone)]
pub struct Node {
    pub id: NodeId,
    pub team_id: TeamId,
    pub token_id: TokenId,
    pub hostname: String,
    pub seen_at: Option<i64>,
    pub identity: Option<IdentityId>,
    /// docker / sudo of its own instead of the default (DESIGN §2.8).
    pub own_host_groups: bool,
}

#[derive(Debug, Clone)]
pub struct Gpu {
    pub id: GpuId,
    pub node: NodeId,
    pub uuid: String,
    pub index: u32,
    pub model: String,
    pub memory_mb: u64,
    pub present: bool,
    /// Its own identity; `None`: the node's.
    pub identity: Option<IdentityId>,
    /// What the request rules may ask about it (DESIGN §11.2).
    pub tags: crate::tag::Tags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuRequestStatus {
    Pending,
    Approved,
    Rejected,
    Withdrawn,
    Released,
}

impl GpuRequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GpuRequestStatus::Pending => "pending",
            GpuRequestStatus::Approved => "approved",
            GpuRequestStatus::Rejected => "rejected",
            GpuRequestStatus::Withdrawn => "withdrawn",
            GpuRequestStatus::Released => "released",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => GpuRequestStatus::Pending,
            "approved" => GpuRequestStatus::Approved,
            "rejected" => GpuRequestStatus::Rejected,
            "withdrawn" => GpuRequestStatus::Withdrawn,
            "released" => GpuRequestStatus::Released,
            _ => return None,
        })
    }
}

/// A plan (DESIGN §11.2): a group holds some servers, and some GPUs on them (none: logging in
/// only), for a time; asked for and approved, or given at once by whoever approves. With
/// `change_of` it is instead a change of that plan asked for: the whole new version.
#[derive(Debug, Clone)]
pub struct GpuRequest {
    pub id: GpuRequestId,
    pub team_id: TeamId,
    /// A project group, a user's own group, or the team's team-everyone.
    pub group: GroupId,
    /// The servers: logging in there. Never empty; every GPU's server is among them.
    pub nodes: Vec<NodeId>,
    pub gpus: Vec<GpuId>,
    pub start_at: i64,
    /// [`GpuRequest::FOREVER`]: an allocation with no end.
    pub end_at: i64,
    pub purpose: String,
    pub status: GpuRequestStatus,
    /// The plan this is a change of, waiting for a decision (or decided against).
    pub change_of: Option<GpuRequestId>,
    pub requested_by: Option<AccountId>,
    pub decided_by: Option<AccountId>,
    pub reason: String,
    pub created_at: i64,
    pub decided_at: Option<i64>,
    pub released_at: Option<i64>,
    /// Reminders sent: 1 a day before the end, 2 an hour before, 3 ended.
    pub told: u8,
    /// What the request rules may ask about it when somebody else asks (DESIGN §11.2).
    pub tags: crate::tag::Tags,
}

impl GpuRequest {
    /// The end of an allocation that has none (DESIGN §11.2): 9999-12-31 23:59:59 UTC. A real
    /// time rather than NULL, so that every overlap check, the agents of any version and the
    /// reminders treat it as an end that never comes; the API says `null`.
    pub const FOREVER: i64 = 253_402_300_799;

    pub fn forever(&self) -> bool {
        self.end_at >= Self::FOREVER
    }

    /// Approved and running at `t`.
    pub fn active(&self, t: i64) -> bool {
        self.status == GpuRequestStatus::Approved && self.start_at <= t && t < self.end_at
    }

    /// Approved and not ended at `t`.
    pub fn live(&self, t: i64) -> bool {
        self.status == GpuRequestStatus::Approved && t < self.end_at
    }

    /// One of its servers.
    pub fn on(&self, node: NodeId) -> bool {
        self.nodes.contains(&node)
    }

    /// Nothing in `self` that `of` does not have: the same servers and GPUs or fewer, a time
    /// within its time. Taking from a plan needs nobody's approval (§11.2).
    pub fn within(&self, of: &GpuRequest) -> bool {
        self.nodes.iter().all(|n| of.nodes.contains(n))
            && self.gpus.iter().all(|g| of.gpus.contains(g))
            && self.start_at >= of.start_at
            && self.end_at <= of.end_at
    }
}

/// A passkey of a portal account (DESIGN §8): signing in with it instead of the password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passkey {
    pub id: i64,
    pub account: AccountId,
    pub credential_id: Vec<u8>,
    /// The COSE_Key as the authenticator sent it.
    pub public_key: Vec<u8>,
    pub alg: i64,
    pub sign_count: u32,
    pub name: String,
    /// How the browser may reach it (`internal`, `hybrid`, `usb`, …), as it said.
    pub transports: Vec<String>,
    /// Synced to the maker's cloud.
    pub backed_up: bool,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}
