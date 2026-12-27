//! Ports: what the domain needs from the outside (DESIGN §9.2). The SQLite implementation
//! lives in portal-server.
//!
//! [`Store`] is the unit of work: one use case runs against one `Store`, which the server
//! backs with one `BEGIN IMMEDIATE` transaction and commits when the service returns `Ok`.
//! The sections follow the repositories named in the design (OrgRepo, TeamRepo, …).

use std::collections::BTreeSet;

use portal_types::HostGroup;

use crate::entity::*;
use crate::error::Result;
use crate::storage::{OtherMode, Rw, TemplateSpec};
use crate::vo::{CryptHash, Gid, RangeSet, Uid};

/// SHA-256 of a bearer token or session id. Plaintext is never stored (DESIGN §4.2).
pub type TokenHash = [u8; 32];

/// Columns of a new `users` row. The user group is created by the database (DESIGN §7.3 b).
#[derive(Debug, Clone)]
pub struct UserRow {
    pub team_id: TeamId,
    pub account_id: Option<AccountId>,
    pub username: String,
    pub uid: Uid,
    pub gid: Gid,
    pub crypt_hash: CryptHash,
    pub locked: bool,
    pub home: Option<String>,
    pub shell: Option<String>,
    pub password_changed_at: Option<i64>,
    pub profile: Profile,
    pub admin_extra: serde_json::Value,
}

/// Which volumes of a storage a list wants (DESIGN §10.9).
#[derive(Debug, Clone)]
pub struct VolumeQuery {
    pub storage: ResourceId,
    pub place: VolumePlace,
    /// Name, path or group contains this, whatever the case.
    pub text: Option<String>,
    /// The text matches a private group's names only for these groups, the ones the asker
    /// may see; `None`: any group's.
    pub named: Option<Vec<GroupId>>,
    /// Only volumes of these groups.
    pub groups: Option<Vec<GroupId>>,
    /// Only places a project's volume can be created in by more than its managers.
    pub open: bool,
    pub archived: bool,
    /// Leave out what is below a volume others may not enter (`other_mode` none), at any
    /// depth, unless that volume is of one of these groups; volumes of these groups stay
    /// wherever they are. `None`: leave nothing out.
    pub looked_into: Option<Vec<GroupId>>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub enum VolumePlace {
    /// Directly in the storage.
    Top,
    /// Directly below this volume.
    Children(VolumeId),
    /// Anywhere below this path, at any depth.
    Under(String),
    Anywhere,
}

#[derive(Debug, Clone)]
pub struct VolumeListed {
    pub volume: Volume,
    pub group: Option<Group>,
    /// Live volumes directly below it.
    pub children: u64,
}

/// A user whose home is to be made (DESIGN §6.4).
#[derive(Debug, Clone)]
pub struct PendingHome {
    pub user: UserId,
    pub username: String,
    pub uid: u32,
    pub gid: u32,
    /// Their own home, when they have one.
    pub home: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewJob {
    pub team: TeamId,
    pub volume: VolumeId,
    pub kind: portal_types::jobs::JobKind,
    pub source: Option<String>,
    pub mode: Option<portal_types::jobs::ImportMode>,
    pub owner_uid: Option<u32>,
    pub then_repair: bool,
    /// Rename, archive, restore: where the directory goes, relative to the storage root.
    pub target: Option<String>,
    pub created_by: Option<AccountId>,
    pub now: i64,
}

#[derive(Debug, Clone)]
pub struct VolumeRow {
    pub storage: ResourceId,
    pub group: GroupId,
    pub parent: Option<VolumeId>,
    pub template: String,
    pub name: String,
    pub path: String,
    pub group_mode: Rw,
    pub other_mode: OtherMode,
    pub child_policy: ChildPolicy,
    pub child_owner: ChildOwner,
    pub child_template: Option<String>,
    pub created_by: Option<UserId>,
}

/// Group roles of a set of users, for [`crate::authz::Actor`].
#[derive(Debug, Clone, Default)]
pub struct GroupRoles {
    pub owner_of: BTreeSet<GroupId>,
    pub admin_of: BTreeSet<GroupId>,
    pub member_of: BTreeSet<GroupId>,
    /// Groups with the entitlement `plans` (DESIGN §11.2).
    pub plans_of: BTreeSet<GroupId>,
}

#[derive(Debug, Clone)]
pub struct NewAudit<'a> {
    pub at: i64,
    pub account: Option<AccountId>,
    pub org: Option<OrgId>,
    pub team: Option<TeamId>,
    pub action: &'a str,
    pub target: String,
    /// Never hashes, never pasted import text (DESIGN §5.3, §8).
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    /// `None` = everything (system admin).
    pub orgs: Option<Vec<OrgId>>,
    pub teams: Option<Vec<TeamId>>,
    pub before_id: Option<i64>,
    pub limit: u32,
}

pub trait Store {
    // ---- orgs ---------------------------------------------------------------------------
    fn org_get(&self, id: OrgId) -> Result<Org>;
    fn org_list(&self) -> Result<Vec<Org>>;
    fn org_insert(&mut self, name: &str) -> Result<OrgId>;
    fn org_rename(&mut self, id: OrgId, name: &str) -> Result<()>;
    /// Refused while the org has teams (DESIGN §2.5).
    fn org_delete(&mut self, id: OrgId) -> Result<()>;
    /// The identity every member of the org holds; nodes and mount points given it so far
    /// go back to no identity, which is the default's (DESIGN §2.11).
    fn org_set_default_identity(&mut self, id: OrgId, identity: Option<IdentityId>) -> Result<()>;
    fn org_admins(&self, id: OrgId) -> Result<Vec<Account>>;
    fn org_set_admins(&mut self, id: OrgId, accounts: &[AccountId]) -> Result<()>;

    // ---- teams --------------------------------------------------------------------------
    fn team_get(&self, id: TeamId) -> Result<Team>;
    fn team_list(&self, org: Option<OrgId>) -> Result<Vec<Team>>;
    fn team_insert(&mut self, org: OrgId, name: &str) -> Result<TeamId>;
    /// Every column but `id`, `org_id` and `serial`.
    /// Writes everything but team-everyone, which is named once ([`Self::team_set_everyone`]).
    fn team_update(&mut self, team: &Team) -> Result<()>;
    fn team_set_everyone(&mut self, id: TeamId, group: GroupId) -> Result<()>;
    fn team_delete(&mut self, id: TeamId) -> Result<()>;
    fn team_ranges(&self, id: TeamId) -> Result<RangeSet>;
    fn team_set_ranges(&mut self, id: TeamId, ranges: &RangeSet) -> Result<()>;
    fn team_admins(&self, id: TeamId) -> Result<Vec<Account>>;
    fn team_set_admins(&mut self, id: TeamId, accounts: &[AccountId]) -> Result<()>;

    // ---- accounts and sessions ----------------------------------------------------------
    fn account_get(&self, id: AccountId) -> Result<Account>;
    fn account_find_by_login(&self, login: &str) -> Result<Option<Account>>;
    fn account_list(&self) -> Result<Vec<Account>>;
    fn account_insert(&mut self, login: &str, hash: &CryptHash, display_name: &str, system: bool) -> Result<AccountId>;
    fn account_update(&mut self, id: AccountId, display_name: &str, system: bool) -> Result<()>;
    fn account_set_password(&mut self, id: AccountId, hash: &CryptHash) -> Result<()>;
    fn account_delete(&mut self, id: AccountId) -> Result<()>;
    /// (orgs, teams) the account administers.
    fn account_roles(&self, id: AccountId) -> Result<(BTreeSet<OrgId>, BTreeSet<TeamId>)>;
    /// System admins that are not disabled.
    fn system_admin_count(&self) -> Result<u32>;
    /// `Some(at)`: disabled since then; `None`: in use again.
    fn account_set_disabled(&mut self, id: AccountId, at: Option<i64>) -> Result<()>;

    fn session_insert(&mut self, hash: &TokenHash, account: AccountId, now: i64, expires_at: i64) -> Result<()>;
    /// The account of a session that has not expired.
    fn session_find(&self, hash: &TokenHash, now: i64) -> Result<Option<AccountId>>;
    fn session_delete(&mut self, hash: &TokenHash) -> Result<()>;
    /// Every session of the account except `keep`; also drops expired sessions of anybody.
    fn session_delete_others(&mut self, account: AccountId, keep: Option<&TokenHash>, now: i64) -> Result<()>;

    // ---- passkeys (DESIGN §8) -----------------------------------------------------------
    /// The account's user handle for passkeys: random, made with its first passkey.
    fn account_webauthn_id(&self, id: AccountId) -> Result<Option<Vec<u8>>>;
    fn account_set_webauthn_id(&mut self, id: AccountId, handle: &[u8]) -> Result<()>;
    fn passkey_insert(&mut self, p: &Passkey) -> Result<i64>;
    fn passkey_by_credential(&self, credential_id: &[u8]) -> Result<Option<Passkey>>;
    fn passkeys_of_account(&self, account: AccountId) -> Result<Vec<Passkey>>;
    /// After a sign-in with it.
    fn passkey_used(&mut self, id: i64, sign_count: u32, backed_up: bool, now: i64) -> Result<()>;
    /// NotFound unless it is the account's.
    fn passkey_rename(&mut self, account: AccountId, id: i64, name: &str) -> Result<()>;
    fn passkey_delete(&mut self, account: AccountId, id: i64) -> Result<()>;
    /// All of an account's; how many there were.
    fn passkeys_delete_of_account(&mut self, account: AccountId) -> Result<usize>;
    /// A challenge handed out for making a passkey (`account`) or signing in (`None`).
    fn webauthn_challenge_insert(
        &mut self,
        challenge: &[u8],
        account: Option<AccountId>,
        purpose: &str,
        expires_at: i64,
    ) -> Result<()>;
    /// Used up: whose it was (`Some(None)` for signing in), or `None` when there is no such
    /// challenge for `purpose` that has not expired.
    fn webauthn_challenge_take(
        &mut self,
        challenge: &[u8],
        purpose: &str,
        now: i64,
    ) -> Result<Option<Option<AccountId>>>;
    /// Drops expired challenges; how many are left.
    fn webauthn_challenges_purge(&mut self, now: i64) -> Result<usize>;

    // ---- users --------------------------------------------------------------------------
    fn user_get(&self, id: UserId) -> Result<User>;
    fn user_find_by_username(&self, team: TeamId, username: &str) -> Result<Option<User>>;
    fn user_list(&self, team: TeamId) -> Result<Vec<User>>;
    fn users_of_account(&self, account: AccountId) -> Result<Vec<User>>;
    fn user_insert(&mut self, row: &UserRow) -> Result<UserId>;
    /// Every mutable column; the user group follows through the triggers.
    fn user_update(&mut self, user: &User) -> Result<()>;
    fn user_delete(&mut self, id: UserId) -> Result<()>;
    fn user_set_password(&mut self, id: UserId, hash: &CryptHash, now: i64) -> Result<()>;
    fn user_set_host_groups(&mut self, id: UserId, groups: &BTreeSet<HostGroup>) -> Result<()>;
    fn user_set_primary_gid(&mut self, id: UserId, gid: Gid) -> Result<()>;
    fn ssh_keys(&self, user: UserId) -> Result<Vec<SshKey>>;
    /// All keys of a team, for the snapshot.
    fn ssh_keys_of_team(&self, team: TeamId) -> Result<Vec<SshKey>>;
    fn ssh_key_insert(&mut self, user: UserId, key: &str, comment: &str) -> Result<i64>;
    fn ssh_key_delete(&mut self, user: UserId, key_id: i64) -> Result<()>;

    // ---- groups -------------------------------------------------------------------------
    fn group_get(&self, id: GroupId) -> Result<Group>;
    fn group_find_by_name(&self, team: TeamId, name: &str) -> Result<Option<Group>>;
    fn group_find_by_gid(&self, team: TeamId, gid: Gid) -> Result<Option<Group>>;
    fn group_list(&self, team: TeamId) -> Result<Vec<Group>>;
    fn group_insert(
        &mut self,
        team: TeamId,
        name: &str,
        display_name: &str,
        visibility: portal_types::storage::Visibility,
        gid: Gid,
        owner: Option<UserId>,
    ) -> Result<GroupId>;
    /// What the owner may change: the display name and the visibility.
    fn group_set_profile(
        &mut self,
        id: GroupId,
        display_name: &str,
        visibility: portal_types::storage::Visibility,
    ) -> Result<()>;
    /// Name and gid of a normal group.
    fn group_update(&mut self, id: GroupId, name: &str, gid: Gid) -> Result<()>;
    fn group_set_owner(&mut self, id: GroupId, owner: Option<UserId>) -> Result<()>;
    fn group_delete(&mut self, id: GroupId) -> Result<()>;
    /// The group's own members, by username: the list that is edited.
    fn group_members(&self, id: GroupId) -> Result<Vec<UserId>>;
    /// Who is in the group: its own members and those of its subgroups at any depth
    /// (DESIGN §2.12), by username. This is what the machines get.
    fn group_members_all(&self, id: GroupId) -> Result<Vec<UserId>>;
    /// The group and every group below it, at any depth.
    fn group_below(&self, id: GroupId) -> Result<Vec<GroupId>>;
    /// Its subgroups one level down, by name.
    fn group_children(&self, id: GroupId) -> Result<Vec<Group>>;
    /// Puts a project group below another one, or (`None`) at the top. The database refuses
    /// a group below itself and the special groups.
    fn group_set_parent(&mut self, id: GroupId, parent: Option<GroupId>) -> Result<()>;
    fn group_set_members(&mut self, id: GroupId, members: &[UserId]) -> Result<()>;
    fn group_admins(&self, id: GroupId) -> Result<Vec<UserId>>;
    fn group_set_admins(&mut self, id: GroupId, admins: &[UserId]) -> Result<()>;
    /// Invitations into a group (DESIGN §2.4); asking again keeps the first one. Becoming a
    /// member takes the invitation away.
    fn invitation_insert(&mut self, group: GroupId, user: UserId, by: Option<AccountId>, now: i64) -> Result<()>;
    fn invitation_get(&self, group: GroupId, user: UserId) -> Result<Option<Invitation>>;
    /// Whether there was one.
    fn invitation_delete(&mut self, group: GroupId, user: UserId) -> Result<bool>;
    /// By username.
    fn invitations_of_group(&self, group: GroupId) -> Result<Vec<Invitation>>;
    /// Oldest first.
    fn invitations_of_user(&self, user: UserId) -> Result<Vec<Invitation>>;
    /// Members given an entitlement of the group (DESIGN §11.2), and setting them: only
    /// members; leaving the group takes it away.
    fn group_entitled(&self, id: GroupId, entitlement: &str) -> Result<Vec<UserId>>;
    fn group_set_entitled(&mut self, id: GroupId, entitlement: &str, users: &[UserId]) -> Result<()>;
    /// (group, member) pairs of a whole team, for the snapshot: members of subgroups count
    /// for the groups above them.
    fn memberships_of_team(&self, team: TeamId) -> Result<Vec<(GroupId, UserId)>>;
    /// Normal groups the user owns.
    fn groups_owned_count(&self, user: UserId) -> Result<u32>;
    /// Groups the user is in, those they are in through a subgroup too.
    fn memberships_count(&self, user: UserId) -> Result<u32>;
    fn users_with_primary_gid(&self, team: TeamId, gid: Gid) -> Result<Vec<UserId>>;
    fn group_roles(&self, users: &[UserId]) -> Result<GroupRoles>;

    // ---- machine tokens -----------------------------------------------------------------
    fn token_insert(
        &mut self,
        team: TeamId,
        resource: Option<ResourceId>,
        name: &str,
        hash: &TokenHash,
    ) -> Result<TokenId>;
    fn token_get(&self, id: TokenId) -> Result<MachineToken>;
    fn token_list(&self, team: TeamId) -> Result<Vec<MachineToken>>;
    fn token_find_by_hash(&self, hash: &TokenHash) -> Result<Option<MachineToken>>;
    fn token_revoke(&mut self, id: TokenId, now: i64) -> Result<()>;
    fn token_touch(&mut self, id: TokenId, now: i64) -> Result<()>;

    // ---- storage ------------------------------------------------------------------------
    fn storage_get(&self, id: ResourceId) -> Result<Storage>;
    fn storage_list(&self, team: TeamId) -> Result<Vec<Storage>>;
    fn storage_insert(&mut self, team: TeamId, org: OrgId, name: &str, host: &str, path: &str) -> Result<ResourceId>;
    fn storage_update(&mut self, storage: &Storage) -> Result<()>;
    fn storage_delete(&mut self, id: ResourceId) -> Result<()>;
    fn template_get(&self, key: &str) -> Result<TemplateSpec>;
    fn template_list(&self) -> Result<Vec<TemplateSpec>>;
    fn template_put(&mut self, spec: &TemplateSpec) -> Result<()>;
    fn template_delete(&mut self, key: &str) -> Result<()>;
    fn volume_get(&self, id: VolumeId) -> Result<Volume>;
    fn volume_find_by_path(&self, storage: ResourceId, path: &str) -> Result<Option<Volume>>;
    fn volume_children(&self, id: VolumeId) -> Result<Vec<Volume>>;
    fn volumes_of_storage(&self, storage: ResourceId) -> Result<Vec<Volume>>;
    /// Every volume of the group, archived ones included.
    fn volumes_of_group(&self, group: GroupId) -> Result<Vec<Volume>>;
    fn volume_insert(&mut self, row: &VolumeRow) -> Result<VolumeId>;
    fn volume_update(&mut self, id: VolumeId, group: GroupId, group_mode: Rw, other_mode: OtherMode) -> Result<()>;
    /// Who may create volumes below it, whose they are and with which template by default.
    fn volume_set_children(
        &mut self,
        id: VolumeId,
        policy: ChildPolicy,
        owner: ChildOwner,
        template: Option<&str>,
    ) -> Result<()>;
    /// Live again, with this group, under this name at this path.
    fn volume_restore(&mut self, id: VolumeId, group: GroupId, name: &str, path: &str) -> Result<()>;
    /// Sets `archived_at`, and the path to where it is in the trash; the group stays, so its
    /// managers can restore it.
    fn volume_archive(&mut self, id: VolumeId, now: i64, trash: &str) -> Result<()>;
    /// Removes the record of a volume; nothing on the NAS is touched.
    fn volume_delete(&mut self, id: VolumeId) -> Result<()>;
    /// A new place, name and path, and the live volumes below it follow.
    fn volume_move(&mut self, id: VolumeId, parent: Option<VolumeId>, name: &str, path: &str) -> Result<()>;
    fn volume_set_trash_bytes(&mut self, id: VolumeId, bytes: u64) -> Result<()>;
    /// Keeps only the newest `keep` of the account.
    #[allow(clippy::too_many_arguments)]
    fn notification_insert(
        &mut self,
        account: AccountId,
        team: Option<TeamId>,
        kind: &str,
        data: &serde_json::Value,
        link: &str,
        now: i64,
        keep: usize,
    ) -> Result<()>;
    /// Newest first; `before`: only those with a smaller id.
    fn notifications(&self, account: AccountId, limit: usize, before: Option<i64>) -> Result<Vec<Notification>>;
    fn notifications_unread(&self, account: AccountId) -> Result<u64>;
    // ---- browser notifications (Web Push, DESIGN §2.10) ---------------------------------
    /// The server's VAPID key (PKCS#8), once made.
    fn push_key(&self) -> Result<Option<Vec<u8>>>;
    fn push_key_set(&mut self, pkcs8: &[u8]) -> Result<()>;
    /// Adds the browser, or replaces what is known of it (by endpoint); an account keeps
    /// its newest `keep`.
    fn push_subscribe(&mut self, s: &PushSubscription, now: i64, keep: usize) -> Result<()>;
    fn push_unsubscribe(&mut self, account: AccountId, endpoint: &str) -> Result<()>;
    fn push_subscriptions(&self, account: AccountId) -> Result<Vec<PushSubscription>>;
    /// A browser the push service no longer knows, or that failed `give_up` times in a row,
    /// goes; one that worked starts counting again.
    fn push_result(&mut self, endpoint: &str, ok: bool, gone: bool, give_up: u32) -> Result<()>;
    /// Notifications not sent to browsers yet, oldest first, with their account. Those of
    /// accounts without a browser, and those older than `stale`, are marked sent instead.
    fn push_pending(&mut self, now: i64, stale: i64, limit: usize) -> Result<Vec<(AccountId, Notification)>>;
    fn push_sent(&mut self, id: i64, now: i64) -> Result<()>;
    // ---- project drafts (DESIGN §2.9) ----------------------------------------------------
    fn draft_insert(&mut self, d: &Draft) -> Result<DraftId>;
    fn draft_get(&self, id: DraftId) -> Result<Draft>;
    /// Everything but the id, the team and when it was made.
    fn draft_update(&mut self, d: &Draft) -> Result<()>;
    fn draft_delete(&mut self, id: DraftId) -> Result<()>;
    fn drafts_of_team(&self, team: TeamId) -> Result<Vec<Draft>>;
    fn drafts_of_owner(&self, owner: UserId) -> Result<Vec<Draft>>;
    fn draft_volumes(&self, draft: DraftId) -> Result<Vec<DraftVolume>>;
    fn draft_volume_insert(&mut self, v: &DraftVolume) -> Result<i64>;
    fn draft_volume_rename(&mut self, draft: DraftId, id: i64, name: &str) -> Result<()>;
    fn draft_volume_delete(&mut self, draft: DraftId, id: i64) -> Result<()>;

    /// Users of the team whose home is to be made.
    fn homes_pending(&self, team: TeamId) -> Result<Vec<PendingHome>>;
    /// `None`: nothing to do; otherwise `pending`, `done` or `failed`, and a message.
    fn home_state(&self, user: UserId) -> Result<(Option<String>, String)>;
    fn home_set_state(&mut self, user: UserId, state: Option<&str>, message: &str) -> Result<()>;
    /// `None`: all of them.
    fn notifications_read(&mut self, account: AccountId, ids: Option<&[i64]>, now: i64) -> Result<()>;
    /// The group an archived volume comes back to.
    fn volume_set_archived_group(&mut self, id: VolumeId, group: GroupId) -> Result<()>;
    /// Whether `path` of the storage is a live volume's, or an open job is about to put a
    /// directory there.
    fn volume_path_taken(&self, storage: ResourceId, path: &str) -> Result<bool>;

    /// One page of a storage's volumes with what a list shows of each, and how many match.
    fn volume_page(&self, q: &VolumeQuery) -> Result<(Vec<VolumeListed>, u64)>;
    /// Live and archived volumes of a storage.
    fn storage_counts(&self, storage: ResourceId) -> Result<(u64, u64)>;
    fn pin_set(&mut self, account: AccountId, volume: VolumeId, now: i64) -> Result<()>;
    fn pin_unset(&mut self, account: AccountId, volume: VolumeId) -> Result<()>;
    /// Oldest first.
    fn pins_of(&self, account: AccountId) -> Result<Vec<VolumeId>>;

    // ---- roles (DESIGN §3.1) ------------------------------------------------------------
    fn role_list(&self) -> Result<Vec<Role>>;
    /// The permissions an account's roles give it, per team.
    fn account_permissions(&self, account: AccountId) -> Result<Vec<(TeamId, crate::authz::Permission)>>;
    /// (role key, account, login) of a team, by role then login.
    fn role_bindings(&self, team: TeamId) -> Result<Vec<(String, AccountId, String)>>;
    fn role_bind(&mut self, role: &str, account: AccountId, team: TeamId, now: i64) -> Result<()>;
    fn role_unbind(&mut self, role: &str, account: AccountId, team: TeamId) -> Result<()>;
    fn group_set_status(&mut self, id: GroupId, status: GroupStatus, reason: &str) -> Result<()>;
    /// Description and quota (`None`: no limit).
    fn group_set_details(&mut self, id: GroupId, description: &str, quota: Option<u64>) -> Result<()>;

    // ---- mount points (DESIGN §10.8) ----------------------------------------------------
    fn mount_list(&self, team: TeamId) -> Result<Vec<MountPoint>>;
    fn mount_get(&self, id: MountId) -> Result<MountPoint>;
    fn mount_insert(&mut self, team: TeamId, host: &str, path: &str) -> Result<MountId>;
    fn mount_delete(&mut self, id: MountId) -> Result<()>;
    /// Dataset, mode and default limits.
    fn mount_set_quota(&mut self, mount: &MountPoint) -> Result<()>;
    fn quota_overrides(&self, mount: MountId) -> Result<Vec<QuotaOverride>>;
    /// `keep` false takes the limit of its own away: the default applies again.
    fn quota_override_set(&mut self, mount: MountId, o: QuotaOverride, keep: bool) -> Result<()>;
    fn quota_usage(&self, mount: MountId) -> Result<Vec<portal_types::quota::QuotaUsage>>;
    /// Replaces what was reported before.
    fn quota_usage_replace(
        &mut self,
        mount: MountId,
        rows: &[portal_types::quota::QuotaUsage],
        problem: &str,
        space: Option<portal_types::quota::DatasetSpace>,
        now: i64,
    ) -> Result<()>;

    // ---- jobs (DESIGN §10.8) ------------------------------------------------------------
    fn job_insert(&mut self, job: &NewJob) -> Result<JobId>;
    fn job_get(&self, id: JobId) -> Result<Job>;
    /// Newest first.
    fn jobs_of_volume(&self, volume: VolumeId, limit: usize) -> Result<Vec<Job>>;
    /// The queued or running job of the volume; there is at most one.
    fn job_open_of_volume(&self, volume: VolumeId) -> Result<Option<Job>>;
    /// What `worker` is to do next in `team`: a job it was already running (it restarted),
    /// one whose machine has not reported since `stale_before`, or the oldest queued one.
    /// Never one of `skip` (what the worker has in hand); imports go before repairs, which
    /// take long; `imports_only` leaves the repairs for later.
    fn job_next(
        &self,
        team: TeamId,
        worker: TokenId,
        stale_before: i64,
        skip: &[i64],
        imports_only: bool,
    ) -> Result<Option<Job>>;
    fn job_start(&mut self, id: JobId, worker: TokenId, now: i64) -> Result<()>;
    fn job_progress(&mut self, id: JobId, scanned: u64, changed: u64, now: i64) -> Result<()>;
    fn job_finish(
        &mut self,
        id: JobId,
        status: JobStatus,
        report: &portal_types::jobs::JobReport,
        now: i64,
    ) -> Result<()>;
    fn job_request_cancel(&mut self, id: JobId) -> Result<()>;
    /// A repair follows the open job `id` once it is done.
    fn job_then_repair(&mut self, id: JobId) -> Result<()>;

    // ---- registration requests ----------------------------------------------------------
    /// A pending request; a second pending one of the same account and team is a conflict.
    fn registration_insert(
        &mut self,
        team: TeamId,
        account: AccountId,
        username: &str,
        detail: &serde_json::Value,
        now: i64,
    ) -> Result<RegistrationId>;
    fn registration_get(&self, id: RegistrationId) -> Result<RegistrationRequest>;
    /// Newest first.
    fn registration_list(&self, team: TeamId, pending_only: bool) -> Result<Vec<RegistrationRequest>>;
    fn registrations_of_account(&self, account: AccountId) -> Result<Vec<RegistrationRequest>>;
    fn registration_pending_count(&self, team: TeamId) -> Result<u32>;
    fn registration_decide(
        &mut self,
        id: RegistrationId,
        status: &RegistrationStatus,
        by: Option<AccountId>,
        now: i64,
    ) -> Result<()>;

    // ---- audit --------------------------------------------------------------------------
    fn audit_insert(&mut self, entry: &NewAudit<'_>) -> Result<()>;
    fn audit_list(&self, filter: &AuditFilter) -> Result<Vec<AuditEntry>>;

    // ---- identities (DESIGN §2.11) --------------------------------------------------------
    /// The org's identity gid range.
    fn org_identity_range(&self, org: OrgId) -> Result<Option<(u32, u32)>>;
    fn org_set_identity_range(&mut self, org: OrgId, range: Option<(u32, u32)>) -> Result<()>;
    fn identity_list(&self, org: OrgId) -> Result<Vec<Identity>>;
    fn identity_get(&self, id: IdentityId) -> Result<Identity>;
    fn identity_find(&self, org: OrgId, key: &str) -> Result<Option<Identity>>;
    fn identity_insert(&mut self, i: &Identity) -> Result<IdentityId>;
    fn identity_update(&mut self, i: &Identity) -> Result<()>;
    fn identity_delete(&mut self, id: IdentityId) -> Result<()>;
    /// What still belongs to it: nodes, GPUs, mount points.
    fn identity_resources(&self, id: IdentityId) -> Result<u64>;
    fn identity_admins(&self, id: IdentityId) -> Result<Vec<Account>>;
    fn identity_set_admins(&mut self, id: IdentityId, accounts: &[AccountId]) -> Result<()>;
    /// The identities this account is an admin of.
    fn identities_administered(&self, account: AccountId) -> Result<Vec<IdentityId>>;
    fn identity_members(&self, id: IdentityId) -> Result<Vec<IdentityMember>>;
    /// Every membership of the account, ended ones too.
    fn identity_memberships(&self, account: AccountId) -> Result<Vec<IdentityMember>>;
    /// Adds the member, or changes the end and note of one who is.
    fn identity_member_put(
        &mut self,
        id: IdentityId,
        account: AccountId,
        expires_at: Option<i64>,
        note: &str,
        by: Option<AccountId>,
        now: i64,
    ) -> Result<()>;
    fn identity_member_remove(&mut self, id: IdentityId, account: AccountId) -> Result<()>;
    /// Memberships ending between `from` and `to` that nobody was told about.
    fn identity_members_ending(&self, from: i64, to: i64) -> Result<Vec<IdentityMember>>;
    fn identity_member_warned(&mut self, id: IdentityId, account: AccountId, now: i64) -> Result<()>;
    /// Memberships that ended by `now` and were not noted yet; noting one moves the serial
    /// of the org's teams, whose nodes may now lock the person out (§2.11).
    fn identity_members_ended(&self, now: i64) -> Result<Vec<(IdentityId, AccountId)>>;
    fn identity_member_ended_seen(&mut self, id: IdentityId, account: AccountId, now: i64) -> Result<()>;
    fn identity_request_insert(
        &mut self,
        id: IdentityId,
        account: AccountId,
        registration: Option<RegistrationId>,
        note: &str,
        now: i64,
    ) -> Result<IdentityRequestId>;
    fn identity_request_get(&self, id: IdentityRequestId) -> Result<IdentityRequest>;
    /// Of one identity, or of every identity of the org; pending ones only when asked.
    fn identity_requests(&self, identity: IdentityId, pending_only: bool) -> Result<Vec<IdentityRequest>>;
    fn identity_requests_of_account(&self, account: AccountId) -> Result<Vec<IdentityRequest>>;
    fn identity_request_decide(
        &mut self,
        id: IdentityRequestId,
        status: RequestStatus,
        reason: &str,
        by: Option<AccountId>,
        now: i64,
    ) -> Result<()>;
    /// The pending requests sent with a registration.
    fn identity_requests_of_registration(&self, registration: RegistrationId) -> Result<Vec<IdentityRequest>>;
    fn mount_set_identity(&mut self, id: MountId, identity: Option<IdentityId>) -> Result<()>;

    // ---- compute nodes and GPUs (DESIGN §11) ----------------------------------------------
    fn node_of_token(&self, token: TokenId) -> Result<Option<Node>>;
    fn node_insert(&mut self, team: TeamId, token: TokenId, hostname: &str, now: i64) -> Result<NodeId>;
    fn node_seen(&mut self, id: NodeId, hostname: &str, now: i64) -> Result<()>;
    /// A reinstalled machine with a new token keeps its node.
    fn node_set_token(&mut self, id: NodeId, token: TokenId) -> Result<()>;
    fn node_get(&self, id: NodeId) -> Result<Node>;
    fn node_list(&self, team: TeamId) -> Result<Vec<Node>>;
    fn node_update(&mut self, node: &Node) -> Result<()>;
    fn gpus_of_node(&self, node: NodeId) -> Result<Vec<Gpu>>;
    /// Switches the node to docker / sudo of its own (a copy of the default to start from),
    /// or back to the default (its own list goes).
    fn node_set_own_host_groups(&mut self, id: NodeId, own: bool) -> Result<()>;
    /// The node's own docker / sudo: who has which.
    fn node_host_groups(&self, id: NodeId) -> Result<Vec<(UserId, HostGroup)>>;
    /// Replaces who has `group` on the node.
    fn node_host_group_set(&mut self, id: NodeId, group: HostGroup, users: &[UserId]) -> Result<()>;
    fn gpu_get(&self, id: GpuId) -> Result<Gpu>;
    /// Adds GPUs seen for the first time, refreshes the rest, marks those missing absent.
    fn gpus_sync(&mut self, node: NodeId, seen: &[portal_types::access::ReportedGpu]) -> Result<()>;
    fn gpu_set_identity(&mut self, id: GpuId, identity: Option<IdentityId>) -> Result<()>;
    fn gpu_set_tags(&mut self, id: GpuId, tags: &crate::tag::Tags) -> Result<()>;
    fn gpu_request_insert(&mut self, r: &GpuRequest) -> Result<GpuRequestId>;
    fn gpu_request_get(&self, id: GpuRequestId) -> Result<GpuRequest>;
    fn gpu_request_update(&mut self, r: &GpuRequest) -> Result<()>;
    fn gpu_request_delete(&mut self, id: GpuRequestId) -> Result<()>;
    fn gpu_requests_of_group(&self, group: GroupId) -> Result<Vec<GpuRequest>>;
    /// Plans (and changes of them) with the node among their servers that end after `from`,
    /// whatever their state.
    fn gpu_requests_of_node(&self, node: NodeId, from: i64) -> Result<Vec<GpuRequest>>;
    /// Approved plans (not changes) an account asked for that end after `from`.
    fn gpu_requests_of_requester(&self, account: AccountId, from: i64) -> Result<Vec<GpuRequest>>;
    fn gpu_requests_pending(&self, team: TeamId) -> Result<Vec<GpuRequest>>;
    /// Approved requests with reminders still to send: ending before `to`, `told` below 3.
    fn gpu_requests_to_tell(&self, to: i64) -> Result<Vec<GpuRequest>>;
    /// Approved claims that started or ended by `now` and have not been noted as such.
    fn gpu_requests_to_see(&self, now: i64) -> Result<Vec<GpuRequestId>>;
    /// Notes what of it has started or ended by `now`; that moves the team's serial.
    fn gpu_request_seen(&mut self, id: GpuRequestId, now: i64) -> Result<()>;
}
