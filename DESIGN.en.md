# Account Portal — Architecture Design

A centralized account system for a fleet of machines: a central portal manages
orgs / teams / groups / users, and a Linux client periodically pulls its team's
snapshot and merges it into the local `passwd` / `shadow` / `group` /
`authorized_keys` files.

> English version of `DESIGN.md` (v0.27). The Chinese document is authoritative
> when the two diverge.

---

## 1. Goals & Scope

- **Server**: a single binary exposing a Management API (portal UI + admin
  operations) and a Sync API (machines pulling account data).
- **Client** (Linux agent): a single static binary + systemd timer that pulls a
  snapshot and merges it into local files, scoped to the managed ranges.
- **NAS daemon** (`portal-nasd`, v0.4): runs on the NAS; syncs accounts and groups,
  provisions volume directories and repairs permissions (§10).
- **Database**: a single SQLite file (§7). One writer, low write volume, reads
  are N machines polling — squarely in SQLite's sweet spot.

Non-goals (not in v1): live NSS/PAM lookups, cross-team account sharing,
managing sudoers files (docker / sudo only manage local group membership, §2.8), HA multi-writer.

---

## 2. Core Concepts & Data Model

### 2.1 Two tiers of account: Account and User

This is the most important split in the design. The original requirements used
"user" for two different things:

| Concept | What it is | Uniqueness |
|---|---|---|
| **Account** | Portal login identity (a person). Carries roles: system admin / org admin / team admin | Globally unique login |
| **User** | POSIX account resource inside a team: username / uid / gid / crypt hash / ssh keys | Username and uid unique per team |

Rationale:

- Org admins and system admins belong to no team and have no uid; they cannot
  live in a posix-user table.
- Users bulk-imported from passwd files have no email and have never logged in
  to the portal; they must be able to exist standalone.
- The same person can have one posix user in each of several teams
  (`users.account_id` links them, nullable).

A User's password is the machine login password (stored as a crypt(3)-compatible
hash, emitted directly into shadow). A user linked to an Account manages their
password / ssh keys / profile through portal self-service; unlinked users are
managed by the team admin, and can later be "claimed" by binding an Account.

Password algorithm (since v0.2): both Account and User passwords are stored in
crypt(3) format, and everything the system generates is yescrypt (§8). Bulk
import can create User only, or Account + User bound together (§5).

**Disabling an account (v0.39)**: a system admin disables a person on the Portal accounts page. It stops the portal and the nodes alike, and deletes nothing.
- **The portal**: neither a password nor a passkey signs in. Only a right password or passkey is told "this account is disabled" (409); a wrong one is still 401. Every session of it ends, the ones not yet expired too.
- **The nodes**: every user linked to it counts as locked on the nodes (`locked` in the snapshot), so its GPUs and NAS mounts go too (§2.11, §11). When an account's disabled state changes, the serial of every team with one of its users goes up, so the nodes follow within about a second.
- **Enabled again**: each user is as its own Locked setting says. While the account is disabled the users' `locked` is not touched, so a user that was locked by itself stays locked. The user API also carries `account_disabled`, and the pages mark it "account disabled".
- **Limits**: not one's own account, and not the last system admin in use. A disabled system admin does not count towards "at least one", nor holds up deleting or demoting it. `portal-server admin <login>` on the command line enables that account again, the way back in for a system admin.
- **Audit**: `account.disable`, `account.enable` (with the users linked to it).

### 2.2 Entities and hierarchy

```
Org ──< Team ──< User ──(1:1)── UserGroup (special group)
              └─< Group (normal) ──< members / admins (all Users of the same team)
Resource (org_id / team_id / group_id, all nullable; kind='storage' is a resource pool, §10)
Storage ──< Volume ──< Volume ──< …       a tree; every Volume belongs to one Group of the same team
Org ──< Identity (§2.11) ──< members / admins (all Accounts)
Team ──(1:1)── team-everyone (special group): made with the team, with every user of the team in it (v0.32)
Team ──< Node ──< GPU (§11); a plan (§11.2) belongs to a group: a project group, a person's own user group or team-everyone
```

### 2.3 Team ranges

- `team_ranges(team_id, kind: 'uid'|'gid', lo, hi)`; a team may have several
  segments (v1 UI may restrict to one per kind).
- **All ranges of a team are pairwise disjoint, regardless of kind.** A user
  group's gid == uid, so the uid range doubles as the "user gid space";
  overlapping uid/gid ranges necessarily collide.
- Hard floor `lo >= 1000` (protects system accounts; a global constant).
- Shrinking a range is rejected while existing uids/gids would fall outside
  (clean up first, then shrink).
- Ranges of **different teams may overlap**: teams are independent namespaces
  and a machine subscribes to exactly one team.

### 2.4 Invariants

All enforced by DB constraints + triggers (§7); the app layer is the first
line, the DB is the backstop:

1. `UNIQUE(team_id, uid)` and `UNIQUE(team_id, username)` on users;
   `UNIQUE(team_id, gid)` and `UNIQUE(team_id, name)` on groups. User groups
   are rows of the groups table too, so "user-group gid vs normal-group gid"
   and "username vs group name" collisions are caught by the same unique
   indexes.
2. `user.uid` ∈ the team's uid ranges; a normal group's `gid` ∈ the gid ranges.
3. `user.gid` == the user's own uid (the default: user private group) **or**
   the gid of a normal group in the same team. Pointing at someone else's user
   group is not allowed.
4. **User group**: created automatically with the user
   (`name=username, gid=uid, kind='user', owner=the user`); renames of
   username/uid propagate to the group name/gid (and to user.gid when it
   equaled the old uid); cannot be deleted or have gid/owner changed while the
   user exists; deleted automatically with the user. Its member is its user:
   nobody is added as a member or an admin (since v0.32; members could be added before).
   To share with others, make a project group.
5. Group members / admins / owner must be users of the **same team**.
6. A normal group's owner is nullable; when the owner user is deleted →
   `SET NULL`, and the team admin reassigns (same dangling semantics as
   resources).
7. Deleting a normal group is rejected while any user has it as primary gid;
   `force` mode first resets those users' gid to their own uid, then deletes.
8. Resource scope chain: `group_id` non-null ⇒ `team_id` = that group's team;
   `team_id` non-null ⇒ `org_id` = that team's org. When a parent is deleted →
   the corresponding column goes `SET NULL` ("no crossing" follows from this).
9. Identities (v0.27, §2.11): the gid lies in the org's identity range; the org's identity range
   overlaps no range of a team in the org; names starting with `id-` are kept for identities and
   cannot be usernames or group names.
10. **team-everyone** (a group since v0.31, a special group since v0.32): a special group, as a user
    group is. It is made with the team: named `team-everyone`, with the lowest free gid of the gid
    ranges (a team without a gid range cannot be made), and recorded in `teams.everyone_group_id`,
    which never changes or goes away after. Every user of the team is a member, each user made later
    joins, and nobody is taken out while still in the team (deleting the user or the team cascades as
    usual). Its owner is root (nobody of the team owns it) and it has no admins, so team admins manage
    it. It cannot be deleted or renamed; its gid may move as any group's (to clear an import, say).
    The database keeps it as `kind='normal'` marked by `teams.everyone_group_id`; the code has
    `GroupKind::Everyone`, and the API's `kind` is `everyone`. Teams from before v0.32 name theirs by hand
    in the database.

    **Rules of the special groups** (user groups and team-everyone): whatever is about members, admins
    and the owner is locked; whatever is about resources (volumes, plans for servers and GPUs, quota, visibility,
    description) is as for any group, with one set of permission checks. As a meaning: what is for one
    person belongs to their user group, what is for everybody in the team belongs to team-everyone.
11. **Subgroups** (v0.42, §2.12): a subgroup and the group above it are project groups of the same
    team; a group has at most one group above it and is never below itself, however far down. A group
    with subgroups is not deleted.

### 2.5 Deletion semantics

| Operation | Behavior |
|---|---|
| Delete org | Rejected while it has teams (RESTRICT); resource.org_id → NULL |
| Delete team | CASCADE deletes users/groups/ranges/machine tokens; resource.team_id → NULL (group_id nulled via group deletion). UI requires typing the team name to confirm |
| Delete user | CASCADE deletes the user group, ssh keys, group memberships; group.owner → NULL; the Account is untouched. Refused while the user group owns volumes that are not archived (§10.6); **also refused while files on the NAS still have the uid or the user group's gid** (v0.26): a deleted uid is given to a new user later, who would take those files over, the home folder too. The uid is checked on the mount points that measure users, the gid on those that measure user groups, by the same rule as the next row; but the uid's files count wherever they are, archived volumes included, since a restore does not change owners. The data has to be moved away or given to somebody else first; to only keep the person from logging in, lock the user. In a bulk delete one refusal stops the whole batch, and the error names the user |
| Delete group | See invariant 7; memberships CASCADE; resource.group_id → NULL. Refused while it owns volumes that are not archived (§10.6); **also refused while files on the NAS still have its gid** (v0.26): a deleted gid is given to a new project later (the lowest free one in the range), which would take those files over. It goes by the group usage each mount point last reported (§10.11, about every 5 minutes), on the mount points that measure projects; archived volumes are in the trash, out of everybody's reach, so their measured size (`trash_bytes`) is taken off, and a mount point whose archived volumes are not measured yet is not checked this time. The error lists the usage on each mount point and how long ago it was read. Also refused while it has approved plans (servers, GPUs) that have not ended (v0.27, §11.2). User groups and team-everyone cannot be deleted (invariants 4, 10); team-everyone goes with its team |
| Delete identity | Refused while resources (nodes, GPUs, mount points) belong to it; members, identity admins and identity requests CASCADE (v0.27, §2.11) |
| Delete account | posix users' account_id → SET NULL (the posix account survives, back to unclaimed) |

### 2.6 User fields

```
username, uid, gid, crypt_hash, locked(bool),
home  (nullable → team.home_pattern, e.g. /home/{username}),
shell (nullable → team.default_shell),
password_changed_at (→ shadow lastchg),
-- user editable (whitelist):
full_name, student_id, email, phone,
extra(JSON: contacts line_id, line_display_name, facebook_id, telegram_id, whatsapp_id …)
-- admin only (readable and writable by team admin and above):
admin_extra(JSON: note, submitted_at (when the form was filled), vpn …), host_groups(docker / sudo, §2.8)
```

> The five contact keys of extra have fixed names (`portal-types::profile::CONTACT_KEYS`), shared by
> the page, the registration form and the sheet import; other keys may be stored too, the page just
> does not show them one by one. The set comes from the lab's hand-kept Google Form.
>
> The original requirements did not mention home/shell, but the client cannot
> generate passwd lines without them. Designed as team-level defaults +
> per-user override; passwd import preserves the original values (stored as
> NULL when equal to the default).

**Student / employee ID** (v0.12): the lab has always used it as the uid, so it follows the uid's rules: required, digits only,
inside the team's uid ranges, neither another user's ID in the team nor a uid / gid somebody already has.
It is checked on self-registration, when an admin adds a user, and when the field is changed; an unchanged one is not
(an empty one left by import does not block saving other fields). A registration may not repeat one that is still waiting for approval.
On approval and when an admin adds a user, **the uid defaults to the ID**; another may be given.
Automatic uids skip numbers that are somebody's ID. Bulk import does not check (the old roster has letters and out-of-range values, §5.4).

**File-injection defense**: every field that ends up in passwd/group is
strictly validated — username/group name must match
`^[a-z_][a-z0-9_-]{0,31}$`; GECOS (derived from full_name) strips `:`,
newlines, and control characters. This is not pedantry: a single newline in
GECOS forges an arbitrary account line in the downstream passwd.

### 2.7 Self-registration (opt-in per team)

`teams.registration_mode`: `closed` (default) / `approval` / `open`;
optionally `registration_code` (invite code, required at signup when non-NULL).

Flow (approval mode):

1. The applicant opens the team's signup page `/register/{team}` (404 when
   closed). A visitor without an account fills in login, password (hashed with
   yescrypt immediately; plaintext never stored), desired username, and basic
   profile, creating an Account; an existing Account holder signs in and files
   the request directly.
2. One pending row is created in `registration_requests`; at most one pending
   request per (account, team), enforced by a partial unique index. **No User
   exists yet and no uid is taken.**
3. The team admin reviews the queue: may edit the username, pick or auto-assign
   a uid → approve. Approval calls exactly the same service as manual user
   creation (including account binding), and copies the Account's yescrypt hash
   as the User's initial crypt_hash — the password chosen at signup logs into
   machines directly. Reject: reason recorded; the Account survives (may apply
   to other teams).
4. `open` mode: step 2 auto-approves (auto-assigned uid), still through the
   same service path.

Abuse control: rate limit on the signup endpoint (10 per client address per 5
minutes), `registration_code`, and a per-team cap on pending requests (fixed at
200 in v1).

Implementation details (v0.11):

- The form is at `/#/register/{team}`; the team's settings page shows the link
  and the invitation code. Its fields match the old Google Form: username,
  password, name, student ID, phone, email, Line ID, Line display name,
  Facebook ID, Telegram ID, WhatsApp ID, note. Username, password, name,
  student / employee ID (v0.12, rules in §2.6) and email are required.
- Without a session the new Account's **login is the username**, not asked
  separately; if an Account of that name exists, the applicant is told to log
  in first. After submitting, the applicant is logged in to the new account and
  sees the request's status (and a rejection reason) on the overview.
  Submitted from outside the trusted networks (v0.30, §8) there is no login, and a session
  brought along is not used: the page asks the applicant to sign in later from inside.
- With a session no password is asked; approval copies that Account's hash.
- Contacts go to `extra`; the note to `admin_extra.note`, the time of the
  request to `admin_extra.submitted_at`.
- Auto-approval in `open` mode is audited as "system" (no account).
- **Identities** (v0.27): the form lists the public identities of the team's org, any number of which can be picked; each one picked becomes an identity request, decided by that identity's admins rather than by whoever decides the registration (§2.11). Identities that are not public are never on the form.

### 2.8 Host-group attributes: docker and sudo

Team admins and above can tick two attributes on a user: `docker` and `sudo`. They are not
groups of the team and have no gid; they only mean "on compute nodes, add this person to the
matching local group":

| Attribute | Local group joined on the node | Effect |
|---|---|---|
| `docker` | `docker` | Can use Docker without sudo |
| `sudo` | `sudo` (Ubuntu) or `wheel` (Fedora) | Can sudo |

- The attributes travel in the snapshot. On each node the agent looks for the matching local group: **if it exists the user is added, if not it is skipped**; the agent never creates the group (§6.3).
- Both attributes are equivalent to root on that node (the docker group can mount the host root into a container). So only team admins and above can set them, every change is audited, and self-registration, bulk import and the user themself cannot.
- The attributes are team-wide: once ticked they apply on every node of the team. To exclude a node, turn the attribute off in that node's agent config (§6.1).
- `docker`, `sudo` and `wheel` are reserved names and cannot be used as a username or group name; otherwise a node's `/etc/group` would end up with two groups of the same name.

**Per machine (v0.27)**

- Each user's docker / sudo attributes are the **default machine**: every machine without a list of its own goes by them, machines that never reported to the portal included. What was set before the upgrade is there.
- A node (§11.1) can be given **a list of its own**: it starts as a copy of the default, so the switch itself changes nothing on the machine, and is edited from there; switching back to the default drops it.
- Set on the team's Servers tab, with the same permission as the default (`users.host_groups`, team admins). A node of an identity is seen and changed only by those whose identities fit it (§2.11).
- The snapshot gained `machines`: hostname → the rules of that machine, `host_groups` being who has which group there, `only` see §2.11. The agent picks the row of its own hostname (`/proc/sys/kernel/hostname`), or goes by each user's attributes. There is still one snapshot per team, cached as before.
- Changing a node's list, identity or hostname moves the team serial.

```
GET    /teams/{team}/servers                     # {default: {docker, sudo}, servers: [{id, hostname, seen_at, identity, gpus,
                                                 #   own_host_groups, docker, sudo}]}: users.host_groups
PUT    /nodes/{n}/host-groups                    # {own: true|false}: a list of its own (a copy of the default), or the default again
PUT    /nodes/{n}/host-groups/{docker|sudo}      # {users: [username]}: replaces the list; nodes with their own only
```

### 2.9 Drafting and approving projects

A project is made in two steps (since v0.25): first a **draft**, then it is **created** or **submitted for review**. Up to v0.24 a "waiting for approval" group was made right away; it held its name and gid before anybody decided, and could not get volumes.

- **What a draft is**: a draft (`project_drafts`) is what the project group is to be:
  - name (id), display name, visibility, what it is for, quota, members;
  - the **volumes** it is to get (`draft_volumes`: in which storage or below which volume, name, template). The volumes are part of the project's settings.
- **A draft holds nothing**: no gid, no name kept, no folder on the NAS, nothing synced to the nodes.
  - Two drafts may want the same name or the same place.
  - A draft's volumes are seen by nobody else, and nothing can be planned below them.
- **Planning a volume is checked once already**:
  - the place exists and is not archived;
  - the draft's owner may create there (by the place's "may create below");
  - the volume above lets others in ("others" is not "none"). A new project is neither the group of the volume above nor anybody's user group, so below a volume that lets nobody else in its members could not get in (reachability, §10.2): this is refused when it is planned, not when it is approved;
  - no volume of that name is there yet, and the same draft does not plan it twice.
- **Creating or submitting**:
  - where the team does not review new projects (`teams.group_approval`), or the owner has `groups.manage`: the owner presses "Create";
  - where it does: the owner presses "Submit for review", and whoever has `groups.approve` decides (team admins, reviewers, §3.1);
  - a draft with problems cannot be submitted. Once submitted its owner cannot change it without "Withdraw to change" first.
- **Everything is checked again when it is applied**. Anything in the way stops all of it (one transaction), and the problems are listed:
  - a group already has the name;
  - a volume of that name is at the place already, or the volume above is gone or archived;
  - the place no longer lets one create there, or the volume above no longer lets others in;
  - the owner owns or is in as many groups as allowed;
  - the account that drafted it is gone.
- **Two drafts wanting the same name or place**: once the first is approved and made, approving the second is stopped. Whoever decides may mend the draft (another id, another volume name, drop a volume) or send it back for whoever asked to change.
- **Once approved or created**, in this order:
  1. a gid is given and the project group made (the owner as owner and first member); the draft's other members are invited and join on accepting (v0.38, see "Joining a project group takes the person's yes" below);
  2. each volume is created as **whoever drafted it**, templates and all;
  3. the draft is deleted.

  The volumes' folders are made by the machine doing the jobs (§10.8).
- **Sent back**: with a reason, which whoever asked sees on the draft's page, on the overview and in a notification; they may change it and submit it again. Whoever decides may also approve a draft that was sent back.
- **Deleting**: the owner may delete their draft at any time, and so may whoever has `groups.manage`.
- **One page** (v0.27): a draft and a project have the same page, so it looks the same before and after it is made: the project's settings (a form of the fields one may change, the rest as facts), its members (the owner first), its volumes, and a row of actions at the top. A draft shows the volumes it plans and their state; what only a made project has (gid, usage and quotas, GPUs, project group admins) shows on a project only.
- **Where volumes go** (v0.27): planning a draft's volume and creating a project's go the same way: to the volume browser, opening the category it belongs in level by level, and pressing "Plan it here" or "Create here" at that level; then back to the draft's or the project's page. One level is shown at a time, so nothing grows into a long list as projects are added; whether one may create at a level follows that level's "may create below". Planning a draft, a volume that lets nobody else in shows no "Plan it here", only why.
- **Who sees a draft**: its owner, whoever has `groups.manage`, and, once submitted, whoever has `groups.approve`. For anybody else it answers 404.
- **How many**: at most 20 drafts per person in a team, 50 volumes per draft.
- **Making a group directly**: in a team that reviews new projects, `POST /teams/{team}/groups` is for `groups.manage` only, and so is a project group made on the spot with a volume (`new_group`).
- **On upgrade**: project groups that waited for approval or were sent back become "submitted" or "sent back" drafts (with their members), and the groups are deleted. They never reached the nodes and had no volumes.

```
PATCH  /teams/{team}                             # {group_approval: true|false}: org admin
POST   /teams/{team}/drafts                      # {name, display_name?, visibility?, description?, quota?}: a new draft
GET    /teams/{team}/drafts                      # the drafts one may see
GET    /drafts/{d}                               # the draft, its planned volumes, problems: [{volume?, code, detail}],
                                                 #   may: {edit, submit, withdraw, create, decide, delete}
PATCH  /drafts/{d}                               # {name?, display_name?, visibility?, description?, quota?}
PUT    /drafts/{d}/members                       # {users: [username]}: members besides the owner; invited when it is made (v0.38)
POST   /drafts/{d}/volumes                       # {storage | parent, name, template?}: left out = the place's default, "" = none
PATCH  /drafts/{d}/volumes/{v}                   # {name}
DELETE /drafts/{d}/volumes/{v}
POST   /drafts/{d}/submit                        # the owner: submit for review
POST   /drafts/{d}/withdraw                      # the owner: withdraw to change
POST   /drafts/{d}/create                        # the owner, where no review is needed: the project group made
POST   /drafts/{d}/approve                       # {quota?}: groups.approve; the project group made, 409 with problems
POST   /drafts/{d}/reject                        # {reason?}: send back
DELETE /drafts/{d}
```

**Description and quota (v0.19)**: every project group has two more fields, given when it is created and shown to whoever decides in the list of groups waiting for approval.

- `description`: what the project does and what data it will hold. The owner can change it later.
- `quota`: bytes it may use; **0 = no limit**, left out it is **1 TiB**. A person's own user group gets 100 GiB, which only a team admin changes (§10.11).
- **More than 1 TiB, or no limit, takes somebody's yes**: an admin creating the group may give it; in a team that reviews, a user may ask for any number and whoever approves may give another (`POST /drafts/{d}/approve` with `{quota}`); in a team that does not, what a user creates gets 1 TiB at most and a team admin raises it later. Once it exists only a team admin changes the quota.
- **When sent back**: the draft's `reason` comes back to whoever asked on the draft's page, under "my project groups" on the overview and in the list of groups.
- **Sizes in the forms** (v0.25): `500GB`, `1TB`, `10TB`, `1.5t` or a plain number of GB; 1 TB = 1024 GB; `0` or "no limit" for none. `1024 GB` is filled in to start with.
- How the number reaches the NAS is in §10.11: it is the project's default limit on every mount point.

**Who sees which groups (v0.24)**

- A **private** project group is seen only by its owner, admins and members, and by whoever sees every group. Whoever has `groups.manage` or `groups.approve` sees every group: team admins and reviewers (deciding on a private request takes seeing it).
- Anybody else does not find it on the list of groups; opening its page or its volumes by id answers 404, not giving away that it exists.
- Groups of any other visibility (people's own user groups among them) are seen by everybody in the team, as before.
- The usage page (§10.11) follows the same rule.
- This is what the portal shows, not a secret: `/etc/group` on the nodes lists every group and its members (`getent group`), directory names on the NAS go by the directories' modes, and `ls -l` shows group names. Do not put what nobody may know into a group's name.
- **A private project's id** (v0.42): while the visibility is private, the forms that make a project group (asking for one, a team admin making one, a subgroup, a new group made along with a volume) fill the id with `proj-` and 8 random lower-case letters or digits, which is all the nodes show; the display name is only shown on the portal, to those who may see the group. Back to another visibility, the id follows the name again; once somebody types into the id it is no longer filled in. This is only the web form's default: the API takes any valid id, and volume names (directory names on the NAS) are not affected.
- Drafts go by their own rule (above): their owner, whoever manages groups, and once submitted whoever decides.
- **The order of the list** (v0.40): the team's "Project groups" tab shows first the groups one owns, then those one is an admin of, then those one is a member of, then team-everyone (everybody is in it), and last those one only sees; by name within each. Subgroups (v0.42, §2.12) are indented right below the group above them, on the overview's "My project groups" too; a group with subgroups has a triangle in front that folds all of them away (remembered on this browser). One whose group above is not on the list goes by its own rank.
- **Who somebody is** (v0.41): where an owner is shown, it reads `username(full name)`, e.g. `alice(Alice Wang)`; the username alone when there is no full name. That is the Owner column of the project group list, a draft's asker, "X's project" in a project page's heading, a user group's page, and the owner column of the file browser. Full names are on the team's user list already, for everybody in the team; student ids, email and phone stay hidden from plain members as before.

**Joining a project group takes the person's yes (v0.38)**

- **Invitations**: whoever manages the members (the owner, admins, team admins) invites users of the team. The person is told (`group.invited`), and their to-do list has an item "Invitations to project groups" (§2.10). They become a member only by pressing "Accept"; if they decline, whoever invited them is told.
  - Until it is answered, whoever manages the members may take an invitation back.
  - Inviting somebody already invited tells nobody twice; somebody already a member cannot be invited.
- **Adding directly**: whoever has `groups.add_members` may put people in any project group of the team without asking them (the people `PUT /groups/{g}/members` adds). For now only team admins have it; a role may carry it later (§3.1).
  - Anybody else gets 409 for adding people through that API, with a message to invite them instead.
  - A bulk import (§5) still writes members directly: that is done by whoever has `import.run`.
- **Taking out takes nobody's yes**: whoever manages the members may still take people out, at once.
- **A draft's members** (§2.9): when the project is made only its owner is a member. The others the draft names are invited, as invited by the account that drafted it.
- **Private groups**: somebody invited and not yet answering sees the group's page (name, description, members), but not its volumes and plans. Once they decline or the invitation is taken back, it is hidden from them again.
- **The group limit**: `max_groups_per_user` (§10.5) is checked when they accept.
- **Containers restart** (§11.3): a container maps the group ids its user had when it started, so a change of groups only takes effect when it restarts.
  - **Taken out**: running containers restart **at once**. Otherwise root in the container could still reach the group's files through the old group.
  - **Joined** (by accepting, or added directly): like a change of GPUs, five minutes of grace, and the hub tells the user. The confirmation before accepting says so.
- **On the host**: group membership takes effect at login (§6.3), so ssh sessions already open change only after logging in again.

```
POST   /groups/{g}/invitations                   # {users: [username]}: invite; 409 for members. Returns the group, with invited: [username]
DELETE /groups/{g}/invitations/{username}        # take it back
GET    /me/invitations                           # {invitations: [{group, by, at}]}: where I am invited
POST   /me/invitations/{g}/accept                # accept: become a member; returns the group
POST   /me/invitations/{g}/decline               # decline: 204
PUT    /groups/{g}/members                       # taking out as before; people added take groups.add_members, else 409

CREATE TABLE group_invitations (group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
                                user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                                invited_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
                                created_at INTEGER NOT NULL, PRIMARY KEY (group_id, user_id)) STRICT;
-- triggers: the user and the group in the same team; becoming a member removes the invitation (adding directly too)
```

**Project notes (v0.25)**

- A team may write notes on projects for its people (`teams.project_notes`): how to name them, how volumes are filed, how old data moves over.
- Markdown, one text per language (`zh`, `en`), shown in the interface's language, or in the other one where there is none.
- Opened by the `?` left of "Create project" and on a draft's page.
- Written by whoever has `groups.manage` (team admins) on the team's Settings tab, with a preview. An empty text takes that language away; at most 20000 characters each.
- The page turns the Markdown into headings, paragraphs, lists, quotes, code and links itself. It only ever makes text nodes, and links lead to http(s), mailto or a page of the portal.

```
PUT    /teams/{team}/notes                       # {zh?, en?}: replaces them; groups.manage
GET    /teams/{team}                             # also has project_notes
```

### 2.10 To do and notifications

The sidebar has "To do" and "Notifications", each with a count, refreshed on every page and once a minute.

- **To do** (only for those who may decide: team admins, reviewers): registrations and project drafts waiting for a decision (drafts since v0.25, §2.9). It is not stored but worked out from the requests each time, so once any reviewer decided it is gone for all of them. Project drafts can be approved (with another quota if wanted) or sent back right on the to-do page, or opened to see their planned volumes and problems; registrations link to the team's Registrations tab, where the username and uid can be changed.
  - **Invitations to project groups** (v0.38, §2.9): the to-do of the person invited, accepted or declined right there. So "To do" shows in the sidebar for anybody who has something on it, not only for those who decide.
- **Notifications** (per portal account, kept in `notifications`): my registration approved or rejected (with the reason); a project draft I submitted approved (saying so if the quota was changed; it leads to the group made) or sent back (with the reason; it leads to the draft); I was added to or removed from a project group (saying by whom); I was invited to a project group (`group.invited`), and somebody I invited accepted or declined (`invitation.accepted`, `invitation.declined`, v0.38); NAS work I asked for (rename, remove, archive, restore, purge, import, repair) done, failed or cancelled. The automatic measuring is not reported.
- **Whoever may decide is told when something starts waiting** (v0.33): a registration (`registration.asked`), a project draft submitted for review (`group.asked`), an identity request (`identity.asked`), a GPU plan or change that did not go through on its own (`gpu.asked`, only to those who see the whole plan). By the same checks as the to-do list (worked out for every account from its permissions); whoever asked is not told.
- **Nobody is told what they did themselves**: a reviewer does not hear of their own rejection, for one.
- Each is read or unread; opening one marks it read and goes to the page it is about; all can be marked read at once. The newest 200 of an account are kept.
- **Browser notifications** (v0.33, Web Push): "Turn on browser notifications" on the notifications page makes this browser pop up new notifications, also with the portal closed and outside the network. Each browser is turned on by itself (at most 10 per account).
  - Messages go through the push service of the browser's maker (Google for Chrome, Mozilla for Firefox, Apple for Safari, Microsoft for Edge), so the browser need not reach the portal: one turned on through the internal `sso-in` gets them outside all the same. They are encrypted with the browser's keys (RFC 8291), so the push service cannot read them, and signed with the server's key (VAPID, RFC 8292, made on the first start and kept in `push_key`).
  - **A click** opens the page at `PORTAL_PUBLIC_URL` (the public name); without it, at the address the browser was on when notifications were turned on. Outside the network that shows "sign in from inside"; the notification itself has already said what happened.
  - Every 3 seconds the server sends the notifications not sent yet (`notifications.pushed_at`), skipping accounts without a browser; one older than an hour is not sent any more. A browser the push service no longer knows (404, 410) is dropped, and so is one that failed 20 times in a row.
  - The server sends only to those push services (`fcm.googleapis.com`, `*.notify.windows.com`, `*.push.services.mozilla.com`, `*.push.apple.com`) and refuses any other address, so it cannot be made to call inside the network.
  - In the browser: `/sw.js` (the service worker); the wording is shared with the page in `/assets/notice.js`, in the language set when it was turned on. It needs HTTPS with a proper certificate: not over an IP address; on an iPhone the site has to be added to the home screen first.
- No email yet (accounts have an email field, so it can be added later).
- **Identities and GPUs** (v0.27): identity requests go on the to-do list of that identity's admins; server and GPU requests on the list of those with `gpus.approve` who see the whole request, with their overlaps (§11.4). `/me/todo` gains the kinds `identity` and `gpu`.

```
GET  /me/badges                                   # {unread, todo}: the sidebar's two numbers
GET  /me/todo                                     # {items: [{kind: registration|group|invitation, team, id, name, by, at, detail, link}]}
GET  /me/notifications?limit=50&before=<id>      # {unread, items: [{id, kind, data, link, created_at, read}]}, newest first
POST /me/notifications/read                       # {ids?}: without ids, all of them; answers {unread}
GET  /push/key                                    # {key}: the server's VAPID public key (base64url), for a browser to subscribe
PUT  /me/push                                     # {endpoint, keys: {p256dh, auth}, lang?: zh|en, origin?}: this browser shows notifications
DELETE /me/push                                   # {endpoint}: it stops
GET  /sw.js, /assets/notice.js                    # the service worker and the wording; open from outside, like the page
```

### 2.11 Identities (v0.27)

An **identity** is a special kind of group at the org level, such as master's student, PhD student or sono collaborator. A resource can belong to an identity; then only that identity's members can get it or see it, and being in a project group does not get around that. A person can hold several identities.

> Account and User in §2.1 are the two tiers of account; an identity is something else: what a person qualifies for.

- **Where it lives**: identities and their members are at the org level. Members are portal accounts (Account), not the Users of some team, so a person carries the same identities in every team of the org. They reach Users through `users.account_id`; a User with no account has no identity.
- **gid**: every identity has a gid from the org's identity range (`org_ranges`, set by the org admin on the organization page; it may not overlap any range of a team in the org, which triggers in the database also enforce). On nodes and on the NAS it is named `id-<key>`; names starting with `id-` are kept for identities and cannot be usernames or group names. For now only the portal uses it; it goes to the nodes when the NAS side of mount point isolation (below) is built.
- **Expiry**: a membership can have an end date (graduation, the end of a collaboration). After it the person is no longer a member, with nobody having to remove them. 14 days before, the person and the identity's admins are told, and it can be extended.
- **Default identity** (v0.27): the org admin can make one identity the organization's default (`lab`, say). Every member of the organization (an account with a user in any of its teams) holds it; nobody is added to it or asks for it, and the registration form does not list it. A machine or mount point given no identity is the default's (giving it the default is giving it none), and the pages show its name instead of "anybody"; a single GPU can be given it explicitly, to open one card of a PhD node to everybody, say.

**Who manages what**: kept apart from team admins.

| Capability | system | org admin | identity admin | team admin | anyone |
|---|---|---|---|---|---|
| Add or delete identities; change their names, description, whether public | ✅ | ✅ | | | |
| Appoint identity admins | ✅ | ✅ | | | |
| Add or remove members, set end dates, decide identity requests | ✅ | ✅ | ✅ (the identities they manage) | | |
| Give resources to an identity (GPU nodes, mount points) | ✅ | ✅ | | ✅ (GPUs and nodes only, to identities they hold, §11.1) | |
| Ask for a public identity | | | | | ✅ |

- **Team admins get nothing extra**: a team admin sees and manages only the resources of the identities they hold themselves, and cannot give anybody an identity. When they hold an identity, they can change the settings of the GPUs and nodes that belong to it, including moving them to another identity they hold or opening them to anybody (§11.1). For a team admin to manage an identity's members, the org admin also makes them an admin of that identity.
- **An identity admin** only manages the member list (`identity_admins`, one list per identity) and does not become a member by it; which resources they see still follows membership. They may add themselves as a member.
- **The org admin** (and the system admin) sees every identity and resource of the org, since they are the ones who give resources to identities.

**Public or not**

- Every identity has `public`. **Public** identities are offered on the registration form and under "Ask for an identity" on the account page; the others can only be given directly by the org admin or an identity admin.
- The list of identities is internal. Anybody can open the registration form, so the form and `GET /register/{team}` list only public identities, and only their key and names.
- **Who sees identities**: the org admin sees all of them; an identity admin sees the ones they manage, with the members; everybody else sees the ones they hold and the public ones, without member lists. An identity that is not public is a 404 to everybody else.
- This is visibility on the portal. Once identities go to the nodes (with mount point isolation), `getent group` on a node shows `id-<key>` and its members, like the groups of §2.9.

**Asking for an identity**

- **When registering**: the form lists the public identities of the team's org; any number can be picked, or none. Each one picked becomes an identity request (`identity_requests`) on the to-do list of that identity's admins (§2.10). Whoever decides the registration (team admins, reviewers) does not decide identities.
- When the registration is rejected, the identity requests sent with it are cancelled. An identity request can be approved before the registration: an identity belongs to the account, and the account exists from the moment of registering.
- **On the account page**: people who already have an account can ask for a public identity the same way.
- Approving can set an end date. Rejecting can give a reason, and the person is told.

**How resources use identities**

- A resource can belong to **one** identity (`identity_id`; NULL means anybody), set by the org admin; for GPUs and nodes, also by a team admin who holds that identity (§11.1).
- The rule: a resource of identity X can be had and seen only by X's members (whose membership has not ended); the org admin sees and manages it. Team admins, reviewers and members of project groups get no exception. Opening one you may not see by its id is always a 404.
- The resources that use identities now: machines, GPU nodes and single GPUs (§11), and mount points (below).
- **Machines** (v0.27): a node of identity X is for X's members only. The others' accounts are still synced there (files show their names) but locked on it: `!` before the password, the account expired, no ssh keys, no docker / sudo. The snapshot's `machines` carries `only` (the usernames who may log in there); a change of who holds an identity, or a membership ending, moves the serial of the org's teams (endings are noticed by the server once a minute, `identity_members.ended_seen`). GPUs follow the node's identity as before.

**Isolating a mount point by identity**

- A mount point belongs to at most one identity (`mount_points.identity_id`), set by the org admin (on the team's Storage tab). The unit is the mount point, not the storage: `mv` between storages in the same NFS mount is a rename within one file system and is instant; with one bind per storage, `mv` would copy everything.
- In layers; the portal's side of the first two is built:
  1. **Web** (built): people who are not members do not see the mount point, nor its storages, volumes, NAS jobs, files, usage and quotas; all a 404, team admins included. Drafts cannot plan volumes there.
  2. **A file on the node** (built): `portal-agent` writes `/var/lib/account-agent/mounts.json`: every mount point of the team, where it is mounted on this node (the agent finds it in mountinfo: the mount point itself, or an NFS mount above or below it), and which of them each person may use, by identity and end of membership; locked people none.
  3. **Containers** (not yet): code-server-hub's `conf_storage.py` reads `mounts.json`, binds `/data` whole as now, and covers the mount points a person may not use with an empty directory. Covering only hides them; the container's root lacks `CAP_SYS_ADMIN` and cannot take it off. The hub now works people out again at once only when their GPUs change; a change of mounts waits for its full pass every 10 minutes, so by then a push should be able to say "mounts changed" too.
  4. **NAS** (not yet): the identity's gid goes to the nodes, with the Users of the team whose account holds the identity as members. On the NAS the top directory of the mount point becomes `root:id-<key> 0750`, and the `portal_nfs` list gets one more line so that people in more than 16 groups still get in. That also stops people who log into the host directly.

```
GET    /orgs/{org}/identities                    # the identities one may see: [{id, key, gid, name_zh, name_en, description, public, admin, member, expires_at}]
POST   /orgs/{org}/identities                    # {key, name_zh, name_en, description?, public}: org admin; the gid comes from the org's identity range
PATCH  /identities/{i}                           # {name_zh?, name_en?, description?, public?}: org admin
DELETE /identities/{i}                           # org admin; refused while resources belong to it
PUT    /identities/{i}/admins                    # {accounts: [login]}: replaces the list; org admin
GET    /identities/{i}/members                   # [{login, display_name, expires_at, note, added_by, added_at}]: org admin, the identity's admins
PUT    /identities/{i}/members/{login}           # {expires_at?, note?}: add, or change the end date
DELETE /identities/{i}/members/{login}
POST   /identities/{i}/requests                  # {note?}: ask for a public identity for oneself
GET    /identities/{i}/requests                  # pending identity requests: org admin, the identity's admins
POST   /identity-requests/{r}/approve            # {expires_at?}
POST   /identity-requests/{r}/reject             # {reason?}
PUT    /orgs/{org}/identity-range                # {lo, hi}: org admin; may not overlap the ranges of the org's teams
PUT    /orgs/{org}/default-identity              # {identity: id | null}: org admin; GET /orgs/{org}/identities gains default
GET    /me                                       # adds identities: [id] (held now), identity_admin_of: [id]
GET    /me/identities                            # {managed, held, requests, open}: managed, held, asked for, public ones one may ask for
DELETE /identity-requests/{r}                    # take back one's own waiting request
PATCH  /mounts/{m}                               # {identity: id | null}: org admin
GET    /register/{team}                          # adds identities: [{key, name_zh, name_en}]: public ones only
POST   /register/{team}                          # adds identities: [key]

CREATE TABLE org_ranges (org_id INTEGER PRIMARY KEY REFERENCES orgs(id) ON DELETE CASCADE,
                         lo INTEGER NOT NULL, hi INTEGER NOT NULL, CHECK (lo >= 1000 AND lo <= hi)) STRICT;
CREATE TABLE identities (id INTEGER PRIMARY KEY, org_id INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
                         key TEXT NOT NULL,      -- ^[a-z][a-z0-9_-]{0,28}$; id-<key> on the nodes
                         gid INTEGER NOT NULL, name_zh TEXT NOT NULL, name_en TEXT NOT NULL,
                         description TEXT NOT NULL DEFAULT '', public INTEGER NOT NULL DEFAULT 0,
                         created_at INTEGER NOT NULL, UNIQUE (org_id, key), UNIQUE (org_id, gid)) STRICT;
CREATE TABLE identity_admins (identity_id INTEGER NOT NULL REFERENCES identities(id) ON DELETE CASCADE,
                              account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                              PRIMARY KEY (identity_id, account_id)) STRICT;
CREATE TABLE identity_members (identity_id INTEGER NOT NULL REFERENCES identities(id) ON DELETE CASCADE,
                               account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                               expires_at INTEGER, note TEXT NOT NULL DEFAULT '',
                               added_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL, added_at INTEGER NOT NULL,
                               PRIMARY KEY (identity_id, account_id)) STRICT;
CREATE TABLE identity_requests (id INTEGER PRIMARY KEY,
                                identity_id INTEGER NOT NULL REFERENCES identities(id) ON DELETE CASCADE,
                                account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                                registration_id INTEGER REFERENCES registration_requests(id) ON DELETE SET NULL,
                                note TEXT NOT NULL DEFAULT '',
                                status TEXT NOT NULL CHECK (status IN ('pending','approved','rejected','cancelled')),
                                reason TEXT NOT NULL DEFAULT '', decided_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
                                created_at INTEGER NOT NULL, decided_at INTEGER) STRICT;
CREATE UNIQUE INDEX identity_requests_pending ON identity_requests(identity_id, account_id) WHERE status = 'pending';
```

### 2.12 Subgroups (v0.42)

Use subgroups when a private project splits into teams whose data must stay apart. Example: the private project `antispoof` has a dataset team and a code team. Both teams get into the volumes of `antispoof`, but the dataset team cannot enter the code team's volumes, and the code team cannot enter the dataset team's.

```
AITech/Project0001/Antispoof/      antispoof        others: none; members = its own + both subgroups'
├── Dataset/                       antispoof-data   others: none; the dataset team only
└── Code/                          antispoof-code   others: none; the code team only
```

- **A subgroup is a project group** with a group above it on record (`group_parents`). It has its own gid, members, admins, owner, volumes and plans, and on the nodes it is an ordinary group.
- **Members count upwards**:
  - Whoever is in a subgroup is in the group above it too, and in the group above that, at any depth.
  - On the nodes, the line of the group above in `/etc/group` lists them; the agent is unchanged.
  - In the portal they count as members everywhere: access to volumes, creating where members may create, seeing private groups, plans for servers and GPUs.
  - Not the other way: the group's own members are not put in its subgroups. To see a subgroup's data, add yourself to the subgroup.
- **At most one group above**, so the groups form a tree, and no group goes below itself or one of its subgroups (triggers in the database refuse it).
  - Two groups above, or a cycle, would mean nothing: members count upwards, so A and B as each other's subgroups would be one set of people.
  - The link has a table of its own. Allowing several groups above later means lifting the limit, with no data to move.
- **Project groups only**: user groups and team-everyone have no group above and are no group above. A group waiting for approval, or sent back, gets no subgroups.
- **Who makes subgroups**: the owner and admins of the group above, and team admins.
  - Whoever makes one becomes its owner and first member; a team admin may name another owner, as for any group.
  - **Not reviewed**, even where the team reviews new projects (§2.9): it belongs to a project that was. It still counts toward its maker's `max_owned_groups`.
  - Its visibility is that of the group above unless given.
- **Who manages a subgroup**: its own owner and admins, and the owner and admins of the group above.
  - The latter do for the subgroup what its owner does: admins, members, volumes, handing volumes over. At any depth.
  - The latter also hand the subgroup to another user of the team as owner, within that user's `max_owned_groups`. A subgroup is not left without an owner.
- **Volumes**: below a volume of the group above with others: none, a subgroup's volume may go (§10.2, "must be reachable").
  - The subgroup's members are members of the group above, so they reach it; the subgroup's volume itself lets in its own members only.
  - In the web pages, the other subgroups see its name and cannot open it, as `ls` on the NAS shows (§10.9).
- **Going below another group takes both sides**: the owner of this group, and an owner or admin of the group above; a team admin alone will do.
  - On this group's side an admin is not enough: once below, the managers above do what its owner does, which is not an admin's to give away.
  - In the web pages: "Add an existing group" on the page of the group above, or "Group above" on the group's own page.
  - Once below, its members count as members of the group above without being asked; their running personal containers restart in 5 minutes, as when added directly.
- **Leaving takes either side**: the owner of this group, or an owner or admin of the group above (who do what its owners do anyway), as leaving a group needs nobody's yes. It goes back to the top level, and its members' containers restart at once.
- **Refused while a volume would become unreachable**, on going below another group and on leaving: for example while a subgroup's volume still sits below a private volume of the group it was below.
- **Deleting**: a group with subgroups is not deleted; delete or move its subgroups first. Once a subgroup is deleted, its members no longer count for the groups above through it.
- **Group limit**: `max_groups_per_user` (§10.5) counts groups after expansion. Joining a subgroup joins the groups above it as well, and those count.
- **Nodes and kernel module unchanged**:
  - The node walks a path one directory at a time, and at every step the kernel module puts that directory's group in as primary gid (§10.7); the NAS checks one directory or file per request.
  - So the project and the subgroup may both be past the first 16 supplementary groups and still be entered.
  - Someone in the subgroup but not in the project is stopped at the project's directory, which is why members must count upwards.
  - The module's suite (`kmod/portal_nfs/test/suite.sh`) has this case; it passes on kernels 6.8 and 7.0.
  - An export with `subtree_check` makes the NAS also check every directory above, and then someone in more than 16 groups may be refused. Linux does not set it by default; this case has not been tested.

```
POST   /teams/{team}/groups   {…, parent}        # parent: id of the group above, making a subgroup; visibility defaults to the parent's
PUT    /groups/{g}/parent     {parent: id|null}  # below another project group: the owner of this group and an owner or admin
                                                 # of the new group above; null for the top: either side; team admins either way
PUT    /groups/{g}/owner      {user}             # of a subgroup: also the owner and admins of the group above; not null
GET    /groups/{g}                               # adds parent_id, parent (when visible), subgroups (the visible ones),
                                                 # all_members (its own and its subgroups'); every group in lists has parent_id

CREATE TABLE group_parents (group_id INTEGER PRIMARY KEY REFERENCES groups(id) ON DELETE CASCADE,
                            parent_id INTEGER NOT NULL REFERENCES groups(id)) STRICT;
CREATE VIEW group_below (group_id, below_id) AS …       -- every group with every group below it, itself included
CREATE VIEW group_members_all (group_id, user_id) AS …  -- its own members and those of all its subgroups; what the nodes get
```

---

## 3. Roles & Permission Matrix

Roles inherit downward: an admin at a level holds every capability of the
levels below within their scope.

| Capability | system | org admin | team admin | group owner | group admin | the user |
|---|---|---|---|---|---|---|
| Org CRUD, appoint org admins | ✅ | | | | | |
| Team CRUD, appoint team admins, **set ranges** | ✅ | ✅ | | | | |
| Reassign resource.team_id (after dangling) | ✅ | ✅ | | | | |
| User CRUD (uid/gid assignable), reset password, bind Account | ✅ | ✅ | ✅ | | | |
| Group CRUD, appoint owner/admins, machine tokens, bulk import | ✅ | ✅ | ✅ | | | |
| Review registration requests (approve / reject, edit username, assign uid) | ✅ | ✅ | ✅ | | | |
| Set a user's docker / sudo attributes (§2.8) | ✅ | ✅ | ✅ | | | |
| Reassign resource.group_id (after dangling) | ✅ | ✅ | ✅ | | | |
| Manage a group's admins list | ✅ | ✅ | ✅ | ✅ | | |
| Invite members, take invitations back, take members out (§2.9, v0.38) | ✅ | ✅ | ✅ | ✅ | ✅ | |
| Make subgroups, hand a subgroup to another owner (§2.12, v0.42); then do for subgroups what owners do | ✅ | ✅ | ✅ | ✅ | ✅ | |
| Put a group below another project group (§2.12) | ✅ | ✅ | ✅ | ✅ (both sides: the owner of this group, and an owner or admin of the new group above) | the new group above's side | |
| Take a subgroup back to the top (§2.12) | ✅ | ✅ | ✅ | ✅ (of the subgroup or of the group above) | ✅ (of the group above) | |
| Add members without asking them (`groups.add_members`) | ✅ | ✅ | ✅ | | | |
| Accept or decline an invitation to a project group | | | | | | ✅ |
| Manage the group's volumes: create, change access, archive, restore (§10.6) | ✅ | ✅ | ✅ | ✅ | ✅ | |
| Hand a volume to another group | ✅ | ✅ | ✅ | ✅ (owner of both groups) | | |
| Ask for, edit, withdraw and end the group's plans of servers and GPUs (§11.2) | ✅ | ✅ | ✅ | ✅ | ✅ | their own user group; members given "ask for plans" |
| Change own password / ssh keys / profile | | | | | | ✅ |
| Add or delete identities, appoint identity admins (§2.11) | ✅ | ✅ | | | | |
| Give resources to an identity; change the settings of GPUs and nodes (§11.1) | ✅ | ✅ | ✅ (GPUs and nodes only, identities they hold) | | | |
| Manage an identity's members (identity admins too, for the identities they manage) | ✅ | ✅ | | | | |

Design decision: **ranges are set by the org admin** (at team creation/edit);
the team admin only operates inside them — ranges are a resource the org
allocates to the team, and letting the team admin change them would void the
isolation.

**A group's single entitlements** (v0.34, `group_entitlements`): besides owner, admin and member,
whoever manages the members (the owner, admins, team admins) may give single entitlements to some
members. There is one so far, "ask for plans" (`plans`): those given it ask for the project's plans
of servers and GPUs, and edit, withdraw and end them, as the owner and admins do, but do not manage
members or volumes. Only members get it, and leaving the group takes it away; the special groups (a
user group, team-everyone) have fixed members and give none.

**Identities are kept apart from team admins** (v0.27): a team admin gets nothing extra for
identities; they see only the resources of their own identities and cannot give anybody an
identity. Each identity's members are managed by its own admins (§2.11). When they hold an
identity, they can change the settings of the GPUs and nodes that belong to it (§11.1).

Role storage: `accounts.is_system_admin` flag + `org_admins(org_id,
account_id)` + `team_admins(team_id, account_id)`. Group owner/admins reference
**Users** (they must be team members anyway); their portal permissions take
effect through the user → account link.

### 3.1 Roles: permissions, roles, bindings

Permissions follow the usual three-part model (the shape of Kubernetes RBAC and of cloud IAM): a **permission** is one thing that can be done; a **role** is a named set of permissions; a **binding** gives a role to a portal account within a scope (a team, for now).

- **Permissions** (fixed in the code, added as features are): `users.manage`, `users.host_groups`, `groups.manage`, `groups.approve`, `registrations.decide`, `tokens.manage`, `import.run`, `audit.view`, since v0.27 `gpus.approve` (§11.2), and since v0.38 `groups.add_members` (putting people in project groups without asking them, §2.9). Every action that takes management rights maps to one, and the decision still sits in the one `authorize` function.
- **The admins there were stay as they are**: system, org and team admins are still kept in their own tables and hold every permission within their scope without a binding. The matrix above (§3) holds for them unchanged.
- **Roles** are rows (`roles`), not a fixed enum. Two are built in: `reviewer` (`registrations.decide`, `groups.approve`) and `auditor` (`audit.view`). A role that may only manage users, or only tokens, is one more row and no change to the code.
- **Bindings** (`role_bindings`): role, account, team. The team's admins hand roles out; a role cannot hand out roles. The account need not be a user of that team: holding a role there lets it see the team.
- **Not done yet**: an interface for roles of one's own (the database has to be edited for now); bindings at org scope; splitting `groups.manage` further (volumes, quotas and mount points still come under it or under team admin). The data model has room for all of these.

```
GET    /roles                                    # {roles: [{key, name, description, permissions, builtin}], permissions: [...]}
GET    /teams/{team}/roles                       # {role key: [login, …]}; team admin
PUT    /teams/{team}/roles/{role}                # {accounts: [login, …]}: who holds this role in this team, replacing the list
GET    /me                                       # also carries team_perms: {team id: [permission, …]}

CREATE TABLE roles (key TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
                    permissions TEXT NOT NULL,   -- JSON array
                    builtin INTEGER NOT NULL DEFAULT 0) STRICT;
CREATE TABLE role_bindings (role_key TEXT NOT NULL REFERENCES roles(key) ON DELETE CASCADE,
                            account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                            team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
                            created_at INTEGER NOT NULL, PRIMARY KEY (role_key, account_id, team_id)) STRICT;
```

---

## 4. API Design

### 4.1 Management API (`/api/v1`)

Session cookie or PAT; all RBAC is server-side.

```
POST   /auth/login  /auth/logout
GET/PATCH /me                        # profile
PUT    /me/password                  # change password (old password required)
GET/POST/DELETE /me/ssh-keys
GET/POST/PATCH/DELETE /accounts                  # Accounts (portal logins); system admin. PUT /accounts/{a}/password resets
                                                 #   the portal password and that of the linked machine accounts alike, ending the account's sessions (v0.33);
                                                 #   {password, revoke_passkeys?} may remove their passkeys too (v0.35)
                                                 #   PATCH {disabled: true|false} disables it or enables it again (v0.39, §2.1); answers carry disabled_at
POST   /auth/passkey/options          # a challenge to sign in with: {challenge, rp_id, origins, timeout} (v0.35, §8)
POST   /auth/passkey/login            # {id, client_data_json, authenticator_data, signature, user_handle?} (base64url): as /auth/login
GET    /me/passkeys                   # {enabled, rp_id, origins, passkeys: [{id, name, alg, transports, synced, created_at, last_used_at}]}
POST   /me/passkeys/options           # {password}: the challenge, rp, user, algorithms and exclude to make one
POST   /me/passkeys                   # {client_data_json, attestation_object, transports?, name?}
PATCH/DELETE /me/passkeys/{id}        # {name}: rename; remove

# self-registration (when team registration_mode is enabled, §2.7)
GET    /register/{team}                   # signup page metadata (mode, required fields; v0.30 adds trusted_network)
POST   /register/{team}                   # apply; creates an Account for visitors; outside the trusted networks only these two are open (§8)
GET    /teams/{team}/registrations        # pending queue
POST   /teams/{team}/registrations/{id}   # {action: approve|reject, uid?, username?}

# filtered by the caller's role scope
GET/POST/PATCH/DELETE /orgs
GET/POST/PATCH/DELETE /orgs/{org}/teams          # PATCH includes ranges, home_pattern, default_shell
PUT    /teams/{team}/admins
GET/POST/PATCH/DELETE /teams/{team}/users        # POST may carry uid/gid; omitted → auto-assign (lowest free in range)
PUT    /teams/{team}/users/{u}/password          # admin reset: the machine password only, not the linked portal account (no way into somebody's portal login)
POST   /teams/{team}/users/bulk                 # {action: lock|unlock|delete|link, users: [id…]}, one transaction, all or none; link = bind the account whose login is the username (created if missing, an unused one reclaimed)
PUT    /teams/{team}/users/{u}/host-groups       # {host_groups: ["docker","sudo"]}, team admin and above (§2.8)
PUT    /teams/{team}/users/{u}/account           # {login} links an Account, null unlinks
GET/POST/DELETE /teams/{team}/users/{u}/ssh-keys # keys of a user nobody has claimed
GET/POST/PATCH/DELETE /teams/{team}/groups       # user groups reject DELETE / gid change / owner change; team-everyone DELETE / rename (invariant 10)
                                                 # kind: user | everyone | normal
                                                 # name = the id (group name on the machines, ^[a-z_][a-z0-9_-]{0,31}$); display_name = free text with capitals, spaces, dots, CJK; the owner may change it
PUT    /groups/{g}/members  /groups/{g}/admins  /groups/{g}/owner   # 422 for user groups and team-everyone (v0.32)
PUT    /groups/{g}/parent                        # {parent: id|null}: the group above a subgroup (v0.42, §2.12); going below takes both sides, leaving either
                                                 # adding members takes groups.add_members; others invite (v0.38, §2.9)
GET/POST/PATCH/DELETE /resources                 # assignment checks the scope chain
# endpoints for storages, volumes and templates: see §10.6
GET/POST/DELETE /teams/{team}/tokens             # machine tokens; plaintext shown once
POST   /teams/{team}/import/preview              # body: {source: posix|sheet, …, target}, text pasted into textboxes (§5.1, §5.4)
POST   /teams/{team}/import/commit               # resends the same text + plan_digest + decisions (§5.3)
GET    /audit?scope=...
```

- `{team}`, `{u}` and `{g}` in paths are numeric ids. Collections take `GET` / `POST`; one item is `/…/{id}` with `GET` / `PATCH` / `DELETE`. Members are named by username, Accounts by login.
- A session is a random token: browsers carry it in a cookie (`HttpOnly`, `SameSite=Strict`, `Secure`), scripts may send the same token as `Authorization: Bearer`. The database stores only its SHA-256, and it expires after 12 hours. PATs are not implemented yet.
- `PUT /me/password` changes the Account's password and the machine password of every user linked to it, and ends the other sessions. An admin reset of a user changes the machine password only and leaves the linked Account alone: otherwise a team admin could reset a user and log in to somebody else's portal account.
- Creating a user may carry `new_account`, which creates the Account as well and links it; both get the same password. An Account can be linked to one user per team.

### 4.2 Sync API (for machines, `/sync/v1`)

Bearer team token; a single snapshot endpoint delivers everything:

```
GET /sync/v1/snapshot
Authorization: Bearer apt_xxxxxxxx
If-None-Match: "42"          → 304 Not Modified (serial unchanged)
```

```json
{
  "serial": 42,
  "team": {
    "name": "nlplab",
    "uid_ranges": [[5000, 5999]],
    "gid_ranges": [[6500, 6599]],
    "home_pattern": "/home/{username}",
    "default_shell": "/bin/bash"
  },
  "users": [
    {"username": "alice", "uid": 5001, "gid": 5001,
     "crypt_hash": "$y$...", "locked": false,
     "gecos": "Alice Wang", "home": null, "shell": null,
     "password_changed_days": 20659,
     "ssh_keys": ["ssh-ed25519 AAAA... alice@laptop"],
     "host_groups": ["docker"]}
  ],
  "groups": [
    {"name": "alice", "gid": 5001, "kind": "user",   "members": []},
    {"name": "gpu",   "gid": 6501, "kind": "normal", "members": ["alice", "bob"]}
  ]
}
```

- `serial`: a per-team monotonically increasing version. Any change to
  users/groups/members/ssh_keys/host_groups/ranges bumps it via trigger; it doubles as the
  ETag, making polling nearly free.
- Token: `apt_` + 32 random bytes; the DB stores only the SHA-256; revocable,
  with `last_used_at` for auditing.
- The snapshot carries shadow hashes — **TLS is mandatory end to end**.

---

## 5. Bulk Import (paste a spreadsheet or passwd / shadow / group)

Two phases: `preview` (pure parsing, nothing persisted) → admin ticks the rows
→ `commit` (one transaction). Input is always **plain text pasted into
textboxes**; there is no file-upload endpoint.

There are two sources, switched by tabs on the same page: **passwd / shadow / group** (§5.1–5.3) and **spreadsheet** (§5.4). Both let you pick the import target (User only, or Account + User bound together), and both ask before overwriting a user that already exists (§5.5).

### 5.1 Import page: paste into textboxes

The portal import page `/teams/{team}/import` (team admin and above, §3) has
three textboxes. The admin runs `cat /etc/passwd` and `sudo cat /etc/shadow` on
the old machine and pastes the whole output:

```
Import accounts · team nlplab
════════════════════════════════════════════════════════
/etc/passwd
│ root:x:0:0:root:/root:/bin/bash
│ daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin
│ alice:x:5001:5001:Alice Wang:/home/alice:/bin/bash
│ bob:x:5002:5002::/home/bob:/bin/zsh

/etc/shadow
│ root:*:20000:0:99999:7:::
│ daemon:*:20000:0:99999:7:::
│ alice:$y$j9T$Fq3...$Wk1...:20659:0:99999:7:::
│ bob:!:20400:0:99999:7:::
│ carol:$6$Xy9...                    ← line 5: wrong field count

/etc/group (optional)
│

Import as  (•) User only   ( ) Account + User, bound      [ Preview ]
```

- The three textboxes are independent and any may be empty. The common case is
  passwd + shadow only: with group left empty, each user gets just its own user
  group, and a primary gid other than the user's uid is handled by §5.2 item 4.
- **Paste the whole file; no need to filter first.** System accounts such as
  `root`, `daemon`, `nobody` and any other out-of-range lines are classified
  `skipped_out_of_range` by preview: listed, but not tickable.
- passwd without shadow: every user is imported **without a password** (hash
  `!`) but **not locked**: ssh keys still work, and an admin resets the
  password later.
- A shadow line with no same-named user in this paste's passwd →
  `orphan_shadow`: listed with a warning, not tickable. To update an existing
  user's hash, paste its passwd line too and choose `update_password` on the `conflict` (§5.5).
- passwd field 2 holding a hash instead of `x` (legacy systems without shadow)
  → used as that user's hash; when both exist, shadow wins.
- Files can be dropped onto a textbox: the frontend reads them with FileReader
  into the same textbox. The backend only accepts text; there is no second
  upload path.
- Every textbox sets `spellcheck="false"` and `autocomplete="off"`: browser
  cloud spellcheckers send field contents to a third party, and shadow must not
  leave that way.

**Tolerant parsing**: strip the BOM, CRLF → LF, ignore blank lines and lines
starting with `#`; NIS compat lines (leading `+`/`-`) are skipped with a
warning. A line with the wrong field count does not fail the batch: it is
recorded as `parse_error` with "which textbox, which line", and the UI marks it
next to that textbox.

**Limits**: ≤ 1 MiB and ≤ 20,000 lines across the three textboxes, otherwise
422; the preview endpoint is rate limited.

Preview request and response:

```
POST /api/v1/teams/{team}/import/preview
{
  "source": "posix",
  "passwd": "root:x:0:0:root:/root:/bin/bash\n...\nbob:x:5002:5002::/home/bob:/bin/zsh\n",
  "shadow": "root:*:20000:0:99999:7:::\n...\ncarol:$6$Xy9...\n",
  "group":  "",
  "target": "user_only"
}

200 OK
{
  "plan_digest": "sha256:9f2c...",
  "items": [
    {"id": "passwd:1", "username": "root",  "uid": 0,
     "classification": "skipped_out_of_range", "selectable": false},
    {"id": "passwd:3", "username": "alice", "uid": 5001,
     "classification": "new", "action": "create",
     "hash": {"scheme": "yescrypt", "locked": false}},
    {"id": "passwd:4", "username": "bob",   "uid": 5002,
     "classification": "conflict", "action": "skip", "options": ["skip", "update_password", "update_all"],
     "hash": {"scheme": null, "locked": true},
     "problems": ["username exists (uid 5002)"]}
  ],
  "parse_errors": [
    {"file": "shadow", "line": 5, "reason": "expected 9 fields, got 2"}
  ]
}
```

The response **never echoes the hashes**, only their scheme and locked state;
the hashes stay in the textbox the admin pasted them into.

### 5.2 Preview classification

Processed in order (all three texts may be present; any may be empty):

1. Parse group first, then passwd, then shadow (hashes attached back to users
   by username). Names that differ only in capitals (`Alyson`) are lowered first in all three files alike (usernames, shadow names, group names and members), so shadow lines and memberships still find their user; the home stays as passwd has it (`/home/Alyson`), and the preview notes the rename.
2. **passwd lines**: uid ∉ uid ranges → `skipped_out_of_range` (listed,
   untickable); the username already exists → `conflict`, default skip, may be switched to `update_password` or `update_all` (§5.5); the username is new but its uid is held by another user → `conflict`, skip only.
3. **group lines**:
   - gid ∈ gid ranges → normal-group candidate.
   - gid ∈ uid ranges and `name == some imported/existing user's username` and
     `gid == that user's uid` → treated as that user's **user group** (no extra
     group created). Other members on the line are not imported (a user group has its user only,
     v0.32); the preview says so.
   - anything else inside the uid ranges → `skipped_out_of_range`.
4. **A user's gid**: == own uid ✓; ∈ gid ranges and the group will exist after
   this import ✓; otherwise offer: `remap_to_uid` (ticked by default) or skip
   the user.
5. **shadow**: hashes imported as-is (`$y$`/`$6$`/`$5$` accepted, `$1$` with a
   warning); empty, `*`, `!`, `!!` or a missing shadow line → no password (not
   locked); `!` in front of a hash (locked with `passwd -l` on the old machine)
   → the hash is kept and `locked=true`, so unlocking restores the old
   password. Field 3 (lastchg) converted back to `password_changed_at`.
6. A member username that does not exist in the team → that member is dropped
   individually with a warning (the whole line is not voided).
7. **Import target**: `user_only` (default) or `account_and_user` — the latter
   creates an Account with username as login and binds it; the imported hash
   becomes the password of both. If the login already exists → that row
   **creates the User only**, with a note in the preview; bind it on the
   user's page if needed (the same name is not proof of the same person, so
   nobody's account is bound automatically). The target also applies when overwriting an existing user (§5.5).


### 5.3 Commit

Preview persists nothing, and the server **does not stash** the pasted text
either (shadow hashes never enter a staging table or cache). At commit the
frontend sends the same text again with the ticked choices, and the server
recomputes everything:

```
POST /api/v1/teams/{team}/import/commit
{
  "input": {"source": "posix", "passwd": "...", "shadow": "...", "group": "", "target": "user_only"},
  "plan_digest": "sha256:9f2c...",
  "decisions": [
    {"id": "passwd:3", "action": "create"},
    {"id": "passwd:4", "action": "update_password"}
  ]
}
```

- After Preview the textboxes turn read-only; changing the text requires
  pressing Edit, which discards the preview.
- The server re-parses and re-classifies; the resulting `plan_digest` must
  equal the one from preview, otherwise 409 and the UI asks for a fresh preview.
- `plan_digest = SHA-256(source ‖ normalized pasted text ‖ column map ‖ target ‖ team.serial)`. Including
  `team.serial` means that if anyone changes users / groups / ranges after the
  preview, the old choices are void instead of being applied to a stale
  classification.
- Item ids are "textbox:line", stable as long as the text is unchanged; items
  absent from `decisions` are left alone.

Commit runs each ticked item through exactly the same service functions as
manual creation (one validation path, no back door), all inside one
transaction; if any DB-level invariant blows up, the whole batch rolls back.

Audit: one `import.commit` entry in `audit_log` (each username with create /
update), **no hashes, no raw text**; request bodies of the import endpoints
never reach the access log.

### 5.4 Pasting from a spreadsheet

Select the range including the header row in Google Sheets, copy, and paste it into the textbox
on the "Spreadsheet" tab. What arrives is TSV (tab-separated cells); the first row must be the header:

```
Username	Your Name	Your Student ID	Phone number	Line ID	Line Display Name	Facebook ID	Telegram ID	Whatsapp ID	電子郵件地址	Note	時間戳記
alice	Alice Wang	R12922001	0912345678	alice_w	Alice		@alicew	無	alice@example.edu	MSc year 2	2023/7/13 下午 1:32:24
bob	Bob Chen	R12922002	0987654321	bobchen					bob@example.edu		2023/7/14 上午 9:00:00
```

Columns are matched by **header name**: order does not matter, case is ignored, surrounding whitespace is trimmed. Chinese headers (姓名, 學號, 電話, 電子郵件地址, 備註) are recognized too.

| Sheet header | Stored in | Notes |
|---|---|---|
| Username | `users.username` | Required; must satisfy the §2.6 charset. One that differs only in capitals (`Alyson`) is lowered, and the home keeps the original spelling (`/home/Alyson`); nothing else is rewritten |
| Your Name | `users.full_name` | Also the `display_name` when an Account is created |
| Your Student ID | `users.student_id` | |
| Phone number | `users.phone` | |
| Email, 電子郵件地址 | `users.email` | |
| Line ID, Line Display Name, Facebook ID, Telegram ID, Whatsapp ID | `line_id`, `line_display_name`, `facebook_id`, `telegram_id`, `whatsapp_id` in `users.extra` | Editable by the user later |
| Note, VPN | `note`, `vpn` in `users.admin_extra` | Visible and editable only by team admins and above |
| 時間戳記, Timestamp | `submitted_at` in `users.admin_extra` | The column Google Forms adds; the string is kept as is |
| Expire time, Expire ime, 到期日 | `expire_at` in `users.admin_extra` | Kept as written; the portal does not disable users by it |

- Cells reading 「無」, 「沒有」, none, N/A or `-` count as empty: people type them into a form to mean
  "nothing"; they are neither stored as an ID nor overwrite a value.
- A cell that is not an email address where one is expected, or too long, is flagged in the preview
  and skipped; the rest of the row is imported.
- Unrecognized headers are listed as "unmapped" in the preview and ignored by default; the admin may map each one to a key in `extra`. The mapping is sent with the request as `columns`.
- A sheet carries no password. The uid of a new user comes from one of two sources, chosen before the preview:
  - **Automatic** (default): lowest free in range, shown in the preview.
  - **From a column** (`uid_column`; the old roster always used Your Student ID as the uid): digits only; leading
    zeros do not count (as with `useradd -u`) and the preview says so. A row whose cell is empty or not a number is
    **not created**; a row whose uid is outside the team's uid ranges is `skipped_out_of_range`, one whose uid another user or group holds is `conflict`; neither is tickable.
    An existing user's uid is not changed by the column; the preview only notes the difference.

  gid = uid, team-default home / shell (except for the capitals above), no password (not locked) until the second paste (§5.6).
- With target `account_and_user`, the Account gets login = username and `display_name` = Your Name;
  its password is empty as well (cannot log in to the portal) and is set together with the user's later.
- Classifications: `new`; `conflict` (username already exists, §5.5); `invalid` (username blank or outside the charset,
  uid cell empty or not a number; untickable); `duplicate` (below).
- Rows with the same username (after lowering), or with the same uid when a uid column is used, **exclude each other**;
  each item lists the others in `exclusive_with`. The first row keeps its default action; later ones are `duplicate`,
  default to skip and may be ticked instead. Ticking one sets the others of its set to skip in the UI, and a commit that
  ticks two of a set gets 422.
- Parsing: Google Sheets wraps cells containing a tab or newline in double quotes, which are unwrapped by the usual TSV quoting rules;
  a row shorter than the header is padded with blanks, a longer one is a `parse_error`. Text with commas but no tabs is parsed as CSV.
- If the phone column is numeric in the sheet, the leading 0 is lost (`0912…` becomes `912…`). The preview warns about such values and does not fix them.

```
POST /api/v1/teams/{team}/import/preview
{
  "source":  "sheet",
  "sheet":   "Username\tYour Name\t...\nalice\tAlice Wang\t...\n",
  "columns": {"Lab": "extra.lab"},
  "uid_column": "Your Student ID",
  "target":  "account_and_user"
}
```

Item ids are `sheet:row` (the header is row 1). Limits are the same as in §5.1.

### 5.5 Existing users: ask, then overwrite

For both sources a username that already exists in the team is a `conflict`, and **the default action is skip**; nothing is overwritten silently.
The preview attaches a `diff` to every conflict (current → new; for passwords only "will change" and the scheme), and the admin chooses after reading it:

| Source | Action | What is overwritten |
|---|---|---|
| Spreadsheet | `update` | Profile fields whose cells are **non-empty**. Blank cells never clear a value; uid, gid, password and docker / sudo attributes are untouched |
| passwd + shadow | `update_password` | `crypt_hash`, `locked`, `password_changed_at` |
| passwd + shadow | `update_all` | The row above plus uid, gid, home, shell; GECOS fills `full_name` only when it is blank |

- The UI offers a batch setting ("all existing: skip / overwrite password only / overwrite everything") with per-row overrides; before submitting, a confirmation dialog lists how many users will be overwritten and their diffs.
- **The import target applies to overwrites too.** With `account_and_user`: user not bound → an Account is created and bound, taking the user's resulting hash;
  bound but the Account has no password yet → it gets the same hash; bound and the Account already has its own password → the Account is left alone.
- When `update_all` changes a uid, the user group follows via trigger (§7.3 c), but **files already on nodes and NAS keep their old owner**; the diff flags this.
  If the wanted uid is held by a user outside the batch, only `update_password` is offered for that item.
  Commit applies uid changes first (swaps within the batch go through a free uid in range), then creates new users.
- Audit: an overwrite records old and new values per field; for passwords only "changed".

### 5.6 Typical flow: spreadsheet first, then passwd + shadow

1. Paste the roster on the **Spreadsheet** tab with target `account_and_user` → Accounts and Users are created with their profile data, no password yet.
2. Paste the old machine's two files on the **passwd / shadow** tab → everyone on the roster is a `conflict`; set the batch to `update_password`
   (or `update_all`) → the password is written to the User and to the Account from step 1; people locked on the old machine stay locked.
   People in passwd but not on the roster show up as `new` and can be left unticked.

Mind the uids: by default step 1 allocates them and they will not match the old machine. If the old uids were a column of the roster (the student id, say), choose that column as the uid in step 1 and they match (§5.4).
If those people already own files on the old machine or the NAS, pick `update_all` in step 2 to move the uids back.
The order can also be reversed: paste passwd + shadow first to create the users (uids carried over), then paste the sheet with `update` to fill in profiles and create Accounts.
The result is the same (a test compares both orders field by field) and no uid has to change.

When a uid changes and the target uid belongs to another user, that user must move in the same
batch with `update_all` too; otherwise the commit returns 422 naming who is in the way.

---

## 6. Linux Client

### 6.1 Configuration

```toml
# /etc/account-agent/config.toml
server = "https://portal.example.edu"
token_file = "/etc/account-agent/token"     # 0600 root
# ca_file = "/etc/account-agent/ca.pem"    # only when the portal's certificate is not from a public CA
authorized_keys_mode = "central"            # central | home
min_users_guard = 1        # refuse to apply a snapshot with fewer users (protects against server-side wipes)

[host_groups]              # attribute → candidate local groups; the first that exists wins (§6.3)
docker = ["docker"]
sudo   = ["sudo", "wheel"] # sudo on Ubuntu, wheel on Fedora; set to [] to refuse the sudo attribute on this node

[storage]                  # volumes on the NAS (§10.4, §10.7)
provision = false          # true: create, correct and archive directories through this machine's NFS mounts (the jobs machine); compute nodes only use them and stay false
kmod = "auto"              # auto | required | off: hand the volume list to portal_nfs
```

systemd service + timer (e.g. every 2 minutes with jitter); manual runs via
`account-agent sync --dry-run`.

**Installing** (v0.12): the portal's machine token page gives one command, run as root on an Ubuntu 22.04 / 24.04 (x86_64) node.
Opened by address, the portal shows a certificate from its own CA (`deploy/make-ip-cert.sh`; the nginx configuration is `deploy/nginx-account-portal.conf`): the command fetches the CA, checks the sha256 shown on the page, and trusts only that CA from then on. Opened by name, the certificate is from a public CA and the command takes no CA (v0.30):

```
curl -fsSk https://portal/install/files/ca.pem -o /tmp/portal-ca.pem \
  && echo "<sha256>  /tmp/portal-ca.pem" | sha256sum -c \
  && curl -fsS --cacert /tmp/portal-ca.pem https://portal/install/node.sh \
     | sudo bash -s -- --server https://portal --ca /tmp/portal-ca.pem
```

The script (`deploy/install-node.sh`) asks for the token on the terminal (so it stays out of shell history), installs the static `portal-agent`, writes the config,
makes sshd read `/etc/ssh/authorized_keys.d/%u`, builds and loads `portal_nfs` with DKMS (using the compiler the kernel was built with),
shows a `--dry-run` for confirmation, then enables the timer. Every download is checked against `/install/SHA256SUMS`. Running it again upgrades and keeps the config and token.
Options: `--no-kmod`, `--provision`, `--token-file`, `--yes`.

`--jobs` (v0.14) is for the portal's own machine, or any machine that has the NAS mounted and keeps root: it syncs no accounts, does not configure sshd and installs no kernel module;
it only installs and starts `account-agent-jobs.service` (`portal-agent jobs`), which does the work on the NAS (§10.8), including mounting the mount points the portal lists by itself (the script installs `nfs-common` when `mount.nfs` is missing). Any distribution will do. On the portal's own host the token need not come from the web page: `portal-server token <team id> <name>` issues one locally (printed once; the audit log shows no account for it).

None of the portal's install paths need a session: `/install/node.sh`, the systemd units, `/install/SHA256SUMS`, `/install/files/{portal-agent,portal_nfs.tar.gz,ca.pem}`.
The last three are files in `PORTAL_DOWNLOADS` (default `/usr/local/share/account-portal`), produced by `deploy/build-downloads.sh`,
so upgrading the server needs no agent rebuild.

### 6.2 Sync algorithm (in-range merge, never whole-file overwrite)

```
1. GET snapshot (with If-None-Match); 304 → done.
   First the agent checks a fingerprint of its own lines in the local files; if they
   were changed, it sends no If-None-Match and applies the snapshot again.
2. Managed set M = uid_ranges ∪ gid_ranges ∪ state.last_ranges
   (state remembers the last applied ranges: after a range shrinks, entries
    that fell outside must still be removed, or they become unmanaged zombie
    accounts).
3. passwd/shadow: keep every local line with uid ∉ M → append all users from
   the snapshot (null home/shell expanded from team defaults; locked users get
   a "!" prefix on the shadow hash and expiry date 1, which stops ssh keys and cron too). group likewise: keep gid ∉ M → append
   snapshot groups (user groups + normal groups).
4. Safety: never touch lines with uid/gid < 1000 (the one exception is the member field of §6.3) (the server's range floor
   already guarantees this; the client enforces it again); run built-in
   consistency checks before applying (duplicate uids, illegal characters) and
   abort without writing on failure. A name in the snapshot that a local account
   or group outside the ranges already has aborts the run as well: that line is
   not the agent's, so a person has to sort it out.
5. Atomic writes: tempfile in the same directory → fsync → rename, holding
   /etc/.pwd.lock throughout (the lock passwd and useradd take); keep a .bak;
   every file keeps the owner and mode it had (shadow is root:shadow 0640 on
   Debian and Ubuntu).
6. authorized_keys:
   - central mode (recommended): write /etc/ssh/authorized_keys.d/<username>
     (root-owned), with sshd_config AuthorizedKeysFile
     /etc/ssh/authorized_keys.d/%u — users cannot break it and the agent never
     touches homes.
   - home mode: write ~user/.ssh/authorized_keys (handles chown/0600; skips
     when the home does not exist).
   - a locked user gets no keys in either mode.
7. Write back state (serial, the ranges just applied, the fingerprint of the agent's lines).
```

Deletion semantics fall out automatically: a user deleted on the server is
absent from the snapshot but has uid ∈ M → vanishes in the merge.

**Changes reach the nodes within a second (v0.21)**: the nodes no longer rely on the timer alone.

- The sync endpoints' ETag is a hash of the content (without the serial) instead of the team serial: when something else in the team changes (somebody's password), the volume list's ETag stays and the nodes do not fetch it for nothing. Accounts and the volume list each have their own.
- **Long poll**: `GET /sync/v1/snapshot?wait=N` and `/sync/v1/nodes?wait=N` with `If-None-Match` are answered only once the content changed, or with 304 after N seconds (30 at most). The server wakes the waiting requests after every write transaction that changed something; a request that finds nothing writes nothing and wakes nobody.
- `GET /sync/v1/watch?accounts=<tag>&nodes=<tag>&wait=25`: one connection for both; it answers with the two new tags as soon as either differs, 304 otherwise.
- `portal-agent follow` (`account-agent-follow.service`) keeps that watch and runs a sync as soon as something changed; `account-agent.timer` becomes a 15-minute safety net (it also puts the kernel module's list back after the module was reloaded). A file lock in the state directory keeps the two from running at once; the later one waits for the first.
- The jobs machine asks for work the same way (`POST /sync/v1/jobs/claim?wait=25`): a job starts as soon as it is queued.

### 6.3 Host groups: docker and sudo

Every user in the snapshot carries `host_groups` (§2.8). After writing passwd / group the agent handles them:

1. For each attribute in `[host_groups]`, take **the first candidate name that exists in the local `/etc/group`**.
   None exists (Docker is not installed here, say) → skip and log; **the group is never created**.
2. Wanted members = usernames carrying the attribute in the snapshot. New member field = (current members − those the agent added last time) ∪ wanted members.
3. Only the member field of that line changes; group name, gid and password field are untouched. A matching `/etc/gshadow` line gets the same member field.
   This is the one exception to "never touch lines with gid < 1000".
4. The agent records in its state whom it added. Local accounts an administrator put in the group by hand are not in that record and are never removed;
   once an attribute is cleared or the user deleted, the next sync takes that person out.
5. For an attribute whose candidate list is `[]`, the agent does nothing and removes whoever it had added earlier.

Group membership takes effect at login: an addition needs a fresh login, a removal does not affect sessions already open. Containers differ: a change of groups restarts the running ones (v0.38, §2.9, §11.3).
The agent does not write sudoers; the `sudo` attribute works through the distribution's default `%sudo` / `%wheel` rule, and sudo asks for the user's own password.

### 6.4 Homes of new users

When a user is made (by hand, by a registration or by an import) the machine that runs `portal-agent jobs` makes their home on the NAS. Where is the team's setting; the code knows no dataset by name.

- **Team settings**: `home_nfs` (e.g. `10.0.0.7:/pool/Home`) is the NAS directory that the home directory pattern names up to `{username}` (e.g. `/home/`); empty: homes are not made. `home_skel` is the template, a directory on that machine, `/etc/skel` by default, empty for an empty home. `home_mode` is the mode, 0750 by default. A team admin changes them.
- **Which directory**: what the user's own home (if set) or the team's pattern has after that leading part; a home of `/home/Jeff0102030433` makes `Jeff0102030433`. A user whose home is not in that directory gets none.
- **How**: when the user is made the database marks their home as to be made (only when the team has `home_nfs`). The jobs machine gets the list by long poll: a directory that is there is **not touched at all** and reported as there; only a missing one is made. It starts root's and 0700, the template's files and directories are copied in (links are not), then it is given to the user (uid:gid) with the team's mode.
- **NAS not mounted**: nothing is reported, it is tried again later; any other error is reported as failed with the reason, shown on the user's page.
- **Users from before get none by themselves**, so as not to get in the way of moving homes (an empty home made for somebody whose home has not moved yet). A team admin can ask for one on the user's page ("Make home"); again, only a missing one is made.

```
GET  /sync/v1/homes?wait=25                       # jobs machine: {nfs_host, nfs_path, skel, mode, homes: [{user_id, username, dir, uid, gid}]}
POST /sync/v1/homes/{user}                        # {ok, existed?, message?}
POST /teams/{t}/users/{u}/home                    # team admin: ask again (made only if missing)
PATCH /teams/{t}                                  # {home_nfs?, home_skel?, home_mode?}
```

---

## 7. Database: SQLite

### 7.1 Verdict

| Option | Assessment |
|---|---|
| **SQLite (native, recommended)** | One writer, admin-driven low write volume, machine polling absorbed by the ETag — the textbook SQLite scenario. Zero ops, single-file backup; triggers/FKs/STRICT carry all the linkage logic |
| Turso / libSQL | Its value is hosting and embedded replicas (multi-site reads); this system has one server, so it only adds a network dependency and auth complexity. Migrating later is cheap thanks to SQL compatibility |
| Limbo (Turso's Rust rewrite) | Still beta; triggers and other features incomplete. **Do not make an account system the guinea pig** |

Settings: `PRAGMA foreign_keys=ON` (per connection), `journal_mode=WAL`,
`synchronous=NORMAL`, `busy_timeout=5000`; all tables `STRICT`; writes inside
`BEGIN IMMEDIATE`. Backup: daily cron `VACUUM INTO`, optionally Litestream
continuous replication to S3/MinIO.

### 7.2 Schema (core excerpt)

```sql
CREATE TABLE orgs (
  id   INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE teams (
  id            INTEGER PRIMARY KEY,
  org_id        INTEGER NOT NULL REFERENCES orgs(id) ON DELETE RESTRICT,
  name          TEXT NOT NULL,
  serial        INTEGER NOT NULL DEFAULT 0,
  home_pattern  TEXT NOT NULL DEFAULT '/home/{username}',
  default_shell TEXT NOT NULL DEFAULT '/bin/bash',
  registration_mode TEXT NOT NULL DEFAULT 'closed'
                    CHECK (registration_mode IN ('closed','approval','open')),
  registration_code TEXT,                  -- invite code; required at signup when non-NULL
  UNIQUE (org_id, name)
) STRICT;

CREATE TABLE team_ranges (
  id      INTEGER PRIMARY KEY,
  team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  kind    TEXT NOT NULL CHECK (kind IN ('uid','gid')),
  lo      INTEGER NOT NULL CHECK (lo >= 1000),
  hi      INTEGER NOT NULL,
  CHECK (lo <= hi)
) STRICT;

CREATE TABLE accounts (
  id              INTEGER PRIMARY KEY,
  login           TEXT NOT NULL UNIQUE,
  password_hash   TEXT NOT NULL,            -- crypt(3) format; generated = yescrypt (§8)
  display_name    TEXT NOT NULL DEFAULT '',
  is_system_admin INTEGER NOT NULL DEFAULT 0 CHECK (is_system_admin IN (0,1))
) STRICT;

CREATE TABLE org_admins  (org_id  INTEGER NOT NULL REFERENCES orgs(id)  ON DELETE CASCADE,
                          account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                          PRIMARY KEY (org_id, account_id)) STRICT;
CREATE TABLE team_admins (team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
                          account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                          PRIMARY KEY (team_id, account_id)) STRICT;

CREATE TABLE registration_requests (
  id         INTEGER PRIMARY KEY,
  team_id    INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  username   TEXT NOT NULL,
  detail     TEXT NOT NULL DEFAULT '{}',    -- profile filled in at signup
  status     TEXT NOT NULL DEFAULT 'pending'
             CHECK (status IN ('pending','approved','rejected')),
  decided_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  decided_at INTEGER,
  created_at INTEGER NOT NULL
) STRICT;
-- at most one pending request per (account, team)
CREATE UNIQUE INDEX reg_one_pending
  ON registration_requests (team_id, account_id) WHERE status = 'pending';

CREATE TABLE users (
  id         INTEGER PRIMARY KEY,
  team_id    INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  account_id INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  username   TEXT NOT NULL,
  uid        INTEGER NOT NULL,
  gid        INTEGER NOT NULL,
  crypt_hash TEXT NOT NULL DEFAULT '!',     -- crypt(3) format, machine login
  locked     INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0,1)),
  home       TEXT,                          -- NULL → team.home_pattern
  shell      TEXT,                          -- NULL → team.default_shell
  password_changed_at INTEGER,
  full_name  TEXT NOT NULL DEFAULT '',
  student_id TEXT NOT NULL DEFAULT '',
  email      TEXT NOT NULL DEFAULT '',
  phone      TEXT NOT NULL DEFAULT '',
  extra      TEXT NOT NULL DEFAULT '{}',    -- JSON
  admin_extra TEXT NOT NULL DEFAULT '{}',   -- JSON: note, vpn …, admin only (§2.6)
  UNIQUE (team_id, username),
  UNIQUE (team_id, uid)
) STRICT;

CREATE TABLE groups (
  id            INTEGER PRIMARY KEY,
  team_id       INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  name          TEXT NOT NULL,
  gid           INTEGER NOT NULL,
  kind          TEXT NOT NULL CHECK (kind IN ('normal','user')),
  user_id       INTEGER REFERENCES users(id) ON DELETE CASCADE,   -- kind='user' only
  owner_user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,  -- normal group owner
  -- team-everyone is 'normal' too, marked by teams.everyone_group_id (invariant 10)
  UNIQUE (team_id, name),
  UNIQUE (team_id, gid),
  CHECK ((kind = 'user') = (user_id IS NOT NULL))
) STRICT;

CREATE TABLE group_members (
  group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
  user_id  INTEGER NOT NULL REFERENCES users(id)  ON DELETE CASCADE,
  PRIMARY KEY (group_id, user_id)
) STRICT;
-- group_admins is isomorphic
-- group_parents, group_below, group_members_all: subgroups (v0.42), see §2.12

CREATE TABLE ssh_keys (
  id      INTEGER PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  key     TEXT NOT NULL,
  comment TEXT NOT NULL DEFAULT ''
) STRICT;

CREATE TABLE user_host_groups (            -- docker / sudo attributes (§2.8)
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  key     TEXT NOT NULL CHECK (key IN ('docker','sudo')),
  PRIMARY KEY (user_id, key)
) STRICT;

CREATE TABLE resources (
  id       INTEGER PRIMARY KEY,
  name     TEXT NOT NULL,
  kind     TEXT NOT NULL DEFAULT 'generic' CHECK (kind IN ('generic','storage')),  -- 'gpu' later (§10)
  org_id   INTEGER REFERENCES orgs(id)   ON DELETE SET NULL,
  team_id  INTEGER REFERENCES teams(id)  ON DELETE SET NULL,
  group_id INTEGER REFERENCES groups(id) ON DELETE SET NULL,
  meta     TEXT NOT NULL DEFAULT '{}'
) STRICT;

CREATE TABLE machine_tokens (
  id           INTEGER PRIMARY KEY,
  team_id      INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  name         TEXT NOT NULL,
  token_hash   BLOB NOT NULL UNIQUE,       -- SHA-256(token)
  last_used_at INTEGER,
  revoked_at   INTEGER
) STRICT;

CREATE TABLE audit_log (
  id         INTEGER PRIMARY KEY,
  at         INTEGER NOT NULL,
  account_id INTEGER,
  action     TEXT NOT NULL,
  target     TEXT NOT NULL,
  detail     TEXT NOT NULL DEFAULT '{}'
) STRICT;
```

### 7.3 Triggers: linkage handled by the DB

CHECK constraints cannot contain subqueries; every cross-table invariant is a
trigger with `RAISE(ABORT, ...)`:

```sql
-- (a) uid must fall inside the team's uid ranges (gid check on groups is isomorphic)
CREATE TRIGGER users_uid_in_range
BEFORE INSERT ON users BEGIN
  SELECT RAISE(ABORT, 'uid out of managed_uid_range')
  WHERE NOT EXISTS (SELECT 1 FROM team_ranges
                    WHERE team_id = NEW.team_id AND kind = 'uid'
                      AND NEW.uid BETWEEN lo AND hi);
  -- gid: equal to the user's own uid, or a normal group's gid in the same team
  SELECT RAISE(ABORT, 'invalid primary gid')
  WHERE NEW.gid <> NEW.uid
    AND NOT EXISTS (SELECT 1 FROM groups
                    WHERE team_id = NEW.team_id AND gid = NEW.gid
                      AND kind = 'normal');
END;   -- BEFORE UPDATE OF uid, gid is isomorphic
      -- except that it lets the transitional "gid still equals the old uid" state through:
      -- when a uid changes, trigger (c) moves the gid right after

-- (b) creating a user auto-creates its user group (the linkage core)
CREATE TRIGGER users_create_user_group
AFTER INSERT ON users BEGIN
  INSERT INTO groups (team_id, name, gid, kind, user_id, owner_user_id)
  VALUES (NEW.team_id, NEW.username, NEW.uid, 'user', NEW.id, NEW.id);
END;

-- (c) username / uid changes propagate to the user group; a gid equal to the
--     old uid follows along
CREATE TRIGGER users_sync_user_group
AFTER UPDATE OF username, uid ON users BEGIN
  UPDATE groups SET name = NEW.username, gid = NEW.uid WHERE user_id = NEW.id;
  UPDATE users  SET gid = NEW.uid
   WHERE id = NEW.id AND gid = OLD.uid AND NEW.uid <> OLD.uid;
END;

-- (d) a user group is untouchable while its user lives; the CASCADE from user
--     deletion passes (the parent row is already gone when the cascade fires,
--     so EXISTS is false → allowed; pin this behavior with an integration test).
--     The CASCADE from deleting the team may reach the groups while the users are
--     still there, so it passes too once the team row is gone
CREATE TRIGGER user_group_no_delete
BEFORE DELETE ON groups
WHEN OLD.kind = 'user'
 AND EXISTS (SELECT 1 FROM users WHERE id = OLD.user_id)
 AND EXISTS (SELECT 1 FROM teams WHERE id = OLD.team_id) BEGIN
  SELECT RAISE(ABORT, 'user group lifecycle is bound to its user');
END;

--     Immutable while its user exists, except for the gid following the user's uid (trigger c).
--     Deleting the user first SET NULLs the owner, then CASCADE-deletes; the parent row is gone by then → allowed
CREATE TRIGGER user_group_immutable
BEFORE UPDATE OF gid, kind, user_id, owner_user_id ON groups
WHEN OLD.kind = 'user'
 AND EXISTS (SELECT 1 FROM users WHERE id = OLD.user_id)
 AND (NEW.kind <> 'user'
      OR NEW.user_id IS NOT OLD.user_id
      OR NEW.owner_user_id IS NOT OLD.owner_user_id
      OR NEW.gid <> (SELECT uid FROM users WHERE id = OLD.user_id)) BEGIN
  SELECT RAISE(ABORT, 'user group is immutable');
END;

-- (e) ranges pairwise disjoint (any kind); shrinking must not strand existing ids
CREATE TRIGGER ranges_no_overlap
BEFORE INSERT ON team_ranges BEGIN
  SELECT RAISE(ABORT, 'ranges overlap')
  WHERE EXISTS (SELECT 1 FROM team_ranges
                WHERE team_id = NEW.team_id
                  AND NOT (hi < NEW.lo OR lo > NEW.hi));
END;

-- (f) group members must be in the same team
CREATE TRIGGER members_same_team
BEFORE INSERT ON group_members BEGIN
  SELECT RAISE(ABORT, 'member must be in the same team')
  WHERE (SELECT team_id FROM groups WHERE id = NEW.group_id)
     <> (SELECT team_id FROM users  WHERE id = NEW.user_id);
END;

-- (g) resource scope chain (no crossing)
CREATE TRIGGER resources_scope_chain
BEFORE UPDATE OF org_id, team_id, group_id ON resources BEGIN
  SELECT RAISE(ABORT, 'group not in resource team')
  WHERE NEW.group_id IS NOT NULL
    AND (SELECT team_id FROM groups WHERE id = NEW.group_id)
        IS NOT NEW.team_id;
  SELECT RAISE(ABORT, 'team not in resource org')
  WHERE NEW.team_id IS NOT NULL
    AND (SELECT org_id FROM teams WHERE id = NEW.team_id)
        IS NOT NEW.org_id;
END;   -- BEFORE INSERT is isomorphic. The UPDATE version lets one more moment through:
      -- deleting a team sets team_id to NULL before the group rows go and take group_id
      -- with them; the group's team no longer exists then

-- (g2) team-everyone (v0.31, invariant 10): members join when it is named and when a user is made,
--      and nobody still in the team is taken out
CREATE TRIGGER teams_everyone_members AFTER UPDATE OF everyone_group_id ON teams
WHEN NEW.everyone_group_id IS NOT NULL BEGIN
  INSERT OR IGNORE INTO group_members (group_id, user_id)
  SELECT NEW.everyone_group_id, id FROM users WHERE team_id = NEW.id;
END;   -- users_join_everyone (AFTER INSERT ON users) likewise; teams_everyone_group checks it is a normal group of the team without an owner or admins
CREATE TRIGGER everyone_members_stay BEFORE DELETE ON group_members
WHEN EXISTS (SELECT 1 FROM groups WHERE id = OLD.group_id)          -- the CASCADE from deleting the group passes
 AND EXISTS (SELECT 1 FROM teams t JOIN users u ON u.team_id = t.id  -- so do those from deleting the user or team
              WHERE t.everyone_group_id = OLD.group_id AND u.id = OLD.user_id) BEGIN
  SELECT RAISE(ABORT, 'everybody of the team is in team-everyone');
END;
-- (g3) special groups (v0.32, invariants 4, 10):
--   teams_everyone_fixed       once named, never changed or taken away
--   everyone_group_no_delete   not deleted while its team is there (the team's CASCADE passes)
--   everyone_group_immutable   no rename, no other kind, no owner
--   special_groups_no_admins   no admins for user groups and team-everyone
--   user_group_no_members      nobody added to a user group

-- (h) serial bump (one per I/U/D on users/groups/group_members/ssh_keys/user_host_groups/team_ranges)
CREATE TRIGGER users_bump_serial
AFTER INSERT ON users BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id;
END;
```

Division of labor: **the app service layer is the only write path** (good
errors, testable, writes the audit log); triggers are the backstop — no bug or
stray SQL can break an invariant. Logic that needs a force branch ("deleting a
normal group that is someone's primary gid") lives in the app layer.

---

## 8. Security

- TLS everywhere (snapshots carry shadow hashes); HSTS.
- Passwords are always crypt(3) format; **everything the system generates
  (signup, password change, admin reset) = yescrypt `$y$`**, one scheme for
  both Account and User. Verification/import accept `$y$`/`$6$`/`$5$` (`$1$`
  imports with a warning, rejected at login); an Account logging in with a
  legacy hash is transparently rehashed to `$y$` on success (User hashes have
  no plaintext available; they upgrade on the next password change).
- `$y$` compatibility: requires libxcrypt (Debian 11+ / Ubuntu 20.04+ /
  RHEL 9 / Fedora / Arch are all fine); CentOS 7 and Alpine (musl) crypt do not
  recognize `$y$` — password login fails on such legacy machines (ssh keys are
  unaffected); see the fallback switch in §12 if needed.
- Rate limits on login and password change; changing a password requires the
  old one; admin resets go through a separate permission.
- Machine tokens stored hashed only, revocable, `last_used` audited; one token
  per machine.
- Every write lands in `audit_log` (who, when, on what, what happened).
- Character whitelists on exported fields (§2.6, passwd/group line-injection
  defense).
- Pasted shadow text lives only for the duration of the request: not stashed,
  not logged, no hashes in the audit log, and the preview response does not
  echo them; textboxes disable spellcheck / autocomplete (§5.1, §5.3).
- The `docker` / `sudo` attributes are root on a node: only team admins and above can set them, changes are audited, import and self-registration cannot, and a node can refuse them in its agent config (§2.8, §6.3). The cost should be stated plainly: if the portal is compromised, every node that accepts these attributes hands over root.
- The client runs as root: strict JSON parsing, never touches uid/gid < 1000 (except the member field of §6.3),
  min_users_guard against accidental wipes.
- **Trusted networks** (v0.30): the environment variable `PORTAL_TRUSTED_NETWORKS` (CIDRs separated by
  commas, e.g. `10.0.0.0/8,192.168.0.0/16`). Once set, only those networks and the host itself (loopback)
  may sign in, use the API and the Sync API; any other address gets the page itself (`/`,
  `/assets/app.js`, `/assets/app.css`) and the registration form (`GET`/`POST /api/v1/register/{team}`),
  everything else is 403 `{"outside": true}`, on which the page says "sign in from the internal network".
  A registration sent from outside logs nobody in and does not use a session brought along (§2.7).
  Unset, every address is trusted (the old behaviour).
  - An environment variable rather than a setting on the web page: a wrong value cannot lock the
    administrators out of the page. Changing it takes a restart; the server logs the networks in force.
  - The client address is the one rate limiting uses: with `PORTAL_TRUST_PROXY=1` the **right-most**
    `X-Forwarded-For` entry, the address our own proxy saw; whatever the client wrote in front does not
    count. So only the proxy may reach `PORTAL_LISTEN` (`127.0.0.1`); otherwise the server warns at
    start: whoever connects directly could pose as an inside address.
  - nginx sets `X-Forwarded-For` to the address it saw (`$remote_addr`), not what the client sent.
    With another proxy in front of nginx (e.g. a public reverse proxy), nginx sees that proxy's
    address and everyone outside would count as inside; then the realip module
    (`set_real_ip_from` that proxy, `real_ip_header X-Forwarded-For`) has to put the real client
    into `$remote_addr` first.
  - Machines (the Sync API) have to be inside the trusted networks too.
- **Passkey sign-in** (v0.35, WebAuthn): signing in to the portal with a phone's or computer's
  fingerprint, face, screen lock or a security key instead of the password. It signs in to the
  portal only; ssh to the nodes still takes the password or a key, so the password stays.
  - **Where**: `PORTAL_PASSKEY_ORIGINS` (comma-separated, every address of the portal, e.g.
    `https://portal.example.edu,https://portal-in.example.edu`); unset, there are no passkeys.
    Passkeys are bound to `PORTAL_PASSKEY_RP_ID` (by default the domain all those addresses are
    under, e.g. `example.edu`), so one made at either address works at the other. Checking takes
    only the listed addresses: other sites under the same domain cannot get a signature that
    signs in to the portal. It takes https and a name (`http://localhost` aside); a page opened
    by IP address cannot use them.
  - **Making one**: signed in, on My settings, **giving the password once more** (a session alone
    does not add a way in; wrong tries count as for changing the password); then the browser
    verifies the user and makes a discoverable passkey (resident key, user verification
    required). No attestation is asked for (`none`); the public key (COSE_Key), its algorithm
    (ES256, EdDSA, RS256), the counter, a name and whether it is synced to a cloud are kept; at
    most 20 per account. The account has a random user handle (`accounts.webauthn_id`) that
    says nothing about the person.
  - **Signing in**: the sign-in page has "Sign in with a passkey", and where the browser can, the
    account field's suggestions list passkeys too. As with the password, only from the trusted
    networks and rate-limited by address, and it gives the same kind of session. The server
    checks: a challenge it gave, not used, within 5 minutes (`webauthn_challenges`, deleted when
    used); a listed address; `rpIdHash`; the user present and verified; the signature; the
    counter (when not 0 it has to move on; going back means the key was copied, refused); the
    user handle. Anything wrong is the same 401.
  - **Looking after them**: one's own passkeys can be renamed and removed. A system admin
    resetting a password may "remove their passkeys too" (ticked by default): when somebody else
    may have got in, a passkey they added does not stay. Deleting the account deletes them.
  - The signature is checked with ring (`passkey` in `portal-server`, behind
    `SignatureVerifier`, as password hashing is); CBOR, COSE, authenticator data and the checks
    are in `webauthn` in `portal-core`.

---

## 9. Code Architecture (OOP) & Tech Stack

### 9.1 Workspace layout and dependency direction

```
portal/
├── portal-types/    # wire types: snapshot JSON, API DTOs (serde; shared by server/agent)
├── portal-core/     # domain layer: value objects, entities, services, ports — zero IO, zero SQL
├── portal-server/   # adapters: axum handlers, SQLite repos, sessions, static assets
├── portal-agent/    # Linux client (depends only on portal-types)
└── portal-nasd/     # NAS daemon, Linux / FreeBSD (depends only on portal-types, §10.4)
```

Dependencies point one way: `server → core → types`, `agent → types`.
core knows nothing of axum or rusqlite; all IO is inverted behind traits
(ports) — the entire domain logic (registration review, import, the permission
matrix) unit-tests against in-memory fake repos.

### 9.2 Domain layer

**Value objects (`core::vo`) — parse, don't validate; illegal values cannot be
constructed:**

```
Username / GroupName    character-set validation (the one home of §2.6's regex)
Uid / Gid               newtype(u32)
IdRange { lo, hi }      contains() / overlaps()
RangeSet                multi-segment range algebra (all of §2.3's rules live here)
CryptHash               parses $y$/$6$/$5$/$1$ and locked forms; scheme() / is_locked()
HashScheme              Yescrypt | Sha512 | Sha256 | Md5Legacy
```

**Entities (`core::entity`):**

```
Org / Team / Account / User / SshKey / Resource /
MachineToken / RegistrationRequest
enum HostGroup { Docker, Sudo }          // §2.8; User.host_groups: Set<HostGroup>

Group { id, team_id, name, gid, kind: GroupKind }
enum GroupKind {
    User   { user_id: UserId },          // gid==uid, undeletable, fixed owner
    Normal { owner: Option<UserId> },
}
```

The user group is a sum type, not inheritance: the difference between the two
kinds is *rules*, not polymorphic behavior. `match kind` gives every rule one
home, and "change a user group's owner" is unrepresentable at the type level.
`RegistrationRequest.status` likewise:
`Pending | Approved { user_id } | Rejected { reason }`.

**Passwords (`core::password`):**

```
trait PasswordHasher   { fn hash(&self, plain: &str) -> CryptHash }
trait PasswordVerifier { fn verify(&self, hash: &CryptHash, plain: &str) -> VerifyResult }

YescryptHasher      // the only generating implementation (shared by Account and User)
CryptVerifier       // multi-scheme verification: $y$ / $6$ / $5$ / $1$

PasswordPolicy {
    hasher:          YescryptHasher,
    login_accepts:   [$y$, $6$, $5$],       // $1$ rejected at login
    import_accepts:  [$y$, $6$, $5$, $1$],  // $1$ imports with a warning
    rehash_on_login: true,                  // legacy hash + successful login → upgrade to $y$
}
```

Implementation: FFI to libxcrypt's `crypt_r` is the pragmatic default (the
server runs on Linux anyway; every scheme in one step); a pure-Rust yescrypt
crate exists but vet its maturity first. The trait boundary makes the choice
replaceable later.

**Authorization (`core::authz`) — the single decision point:**

```
Actor { account_id, is_system_admin,
        org_admin_of: Set<OrgId>, team_admin_of: Set<TeamId>,
        posix_users: Vec<(TeamId, UserId)> }

enum Action { CreateTeam{org}, SetRanges{team}, CreateUser{team},
              DecideRegistration{team}, SetHostGroups{team}, EditMembers{group},
              EditGroupAdmins{group}, ChangeOwnPassword{user}, … }

fn authorize(actor: &Actor, action: Action) -> Result<(), Forbidden>
```

The §3 matrix *is* this function's match table — one cell per arm, directly
table-test-able. Handlers always build an Actor first and then call a service;
a service's first line is `authorize`.

**Ports (`core::ports`, traits; SQLite implementations in the server):**

```
OrgRepo / TeamRepo / UserRepo / GroupRepo / AccountRepo /
RegistrationRepo / TokenRepo / AuditSink
Tx      // unit of work: one use case = one transaction
```

**Services (`core::service`) — the only write path:**

```
AuthService          login (CryptVerifier multi-scheme + rehash_on_login), sessions
RegistrationService  apply / approve / reject (§2.7)
OrgService / TeamService (incl. ranges; changes go through RangeSet validation)
UserService          create (UidAllocator) / update / delete /
                     reset_password / bind_account / set_host_groups
GroupService         CRUD, members / admins / owner (rules match on GroupKind)
SelfService          password change / ssh keys / metadata whitelist
ImportService        preview(input) → ImportPlan / commit(input, digest, decisions):
                     commit re-plans and compares the digest (§5.3)
SyncService          snapshot assembly, serial / ETag
TokenService         issue (plaintext once) / revoke / verify
```

**Import (`core::import`, pure functions, no IO):**

```
enum ImportInput {                      // portal-types DTO: the two tabs of the import page
    Posix { passwd, shadow, group: String, target },
    Sheet { sheet: String, columns: ColumnMap, target },
}
PasswdFile / ShadowFile / GroupFile     // line parsers (tolerant, line numbers reported)
SheetFile                               // TSV / CSV parser, header row → ColumnMap (§5.4)
ImportPlan { digest, items: Vec<ImportItem>, parse_errors }   // literally the preview return value
ImportItem { id: ItemRef, source, classification, chosen_action: ItemAction,
             diff: Vec<FieldDiff>, problems }
enum ItemAction { Create, Skip, Update, UpdatePassword, UpdateAll }   // §5.5
ItemRef { file: SourceFile, line: u32 }          // serialized as "passwd:3" or "sheet:2"
enum ImportTarget { UserOnly, AccountAndUser }   // §5's import target

fn plan(input: &ImportInput, team: &TeamView) -> ImportPlan
    // preview and commit share this one function, so their classifications cannot diverge
```

### 9.3 Layering principles

- **Handlers stay thin**: parse DTO → build Actor → call service; the
  `DomainError` enum maps to HTTP statuses in exactly one place.
- **ImportService::commit calls the same UserService / GroupService methods,
  item by item** — §5's promise ("bulk and manual share one validation path")
  is guaranteed by the call graph.
- **RegistrationService never creates users itself**: approve = authorize +
  `UserService::create` (with account binding) + copy the Account hash as the
  User's initial hash + mark the request — there is no second path that creates
  accounts.
- **The DB triggers (§7.3) stay**: services are the first line, triggers the
  backstop; both derive from the §2.4 invariant table, and integration tests
  walk that table entry by entry.

### 9.4 Tech stack

- **Server**: Rust — `axum` + `rusqlite` (or `sqlx` sqlite) + `tower`
  middleware; migrations via `refinery` or sqlx migrate. The frontend is one
  page plus one plain JavaScript file compiled into the server binary: no build
  step, no third-party packages, it only calls the Management API and every
  permission is decided by the services. (Before v0.10 this said `askama` SSR +
  htmx; the API was finished first, so the page is simply its client and no
  form needs a second, server-side handler.)
- **Client**: Rust static binary (musl; the agent only writes hash strings
  into shadow and never verifies passwords, so musl's lack of yescrypt does
  not affect the agent itself), depending on `portal-types` — snapshot
  (de)serialization shares one set of types and cannot drift.
- Deployment: server = one binary + one `.db` file + systemd; client = one
  binary + a timer.

## 10. Resources: Storage and Volumes

Resources have two layers: **resource pools** registered by admins (storage today, GPU
later), and a tree of **volumes** on a pool, each belonging to a group.
Permissions are plain POSIX: a volume is a directory owned by exactly one group; no ACLs.

From v0.13 every level below a storage is the same kind of thing. There used to be three:
template directories the system created by itself, volumes, and sub-volumes, with a fixed number
of levels and the place decided by the template. Now partitions, categories, projects and
`preprocessed/` are all volumes, the number of levels is not limited, and a volume's place is
simply where in the tree it was created.

### 10.1 Concepts

| Concept | Definition |
|---|---|
| **Storage** | A `resources` row with `kind='storage'`, registered by its **location on the NAS**: address and path, for example `10.0.0.7` and `/mnt/MainPool/Storage`. Where a compute node mounts it is up to that node; a storage may also record a **path on the servers** (v0.29, e.g. `/data/nas07`), for show only: every volume then shows where it is on the servers (`/data/nas07/Dataset/Audio/AVSR`), so people know where to look. Bound to exactly one team: gid ranges of different teams may overlap, so sharing a NAS would collide. It is the root of the tree and has no group of its own |
| **Project** | Simply a group (the web UI calls it a "project group", to stress that one project = one group). Plain users may create one and become its owner and first member; the gid is auto-assigned. `teams.max_owned_groups` (default 10) caps how many groups a user may own so the gid range is not exhausted |
| **Volume** | A node of the tree, that is, a directory on the NAS. Each one belongs to one group and has its own read / write permissions and its own "who may create below it". Its path is the parent's path plus its own name, for example `Dataset/Audio/AVSR` |
| **Partition, category** | Not another kind of thing, only customary names: a volume an administrator creates at the first level of a storage (`Dataset`, `Models`, `Code`, `Other`) is called a partition, and one below a partition that is used for sorting (`Audio`, `Image`, `LLM`) a category. They belong to an administrative group (for example `lab-admin`); that group's owner and admins are the people who can change the structure |
| **Template** | A row of `volume_templates`: which volumes below are created along with a new volume. It does not decide where the volume goes. Optional |

Example of use:

```
10.0.0.7:/mnt/MainPool/Storage/        the storage: only team admins may create the first level
├── Dataset/         lab-admin         not open; volumes below default to the dataset template
│   ├── Audio/       lab-admin         others may create below
│   │   └── AVSR/    avsr              ← created by a plain user, with the dataset template
│   │       ├── raw/
│   │       └── preprocessed/          open for creating below; the creator's own by default
│   │           └── alice/   alice (user group)
│   └── Image/  Text/  Other/
├── Models/     lab-admin         not open; volumes below default to the models template
│   └── LLM/         lab-admin         others may create below
│       └── Llama-3.1/   llama-3-1
│           └── adapters/              open for creating below; the creator's own by default
│               └── bob/     bob
└── Code/            lab-admin         others may create below; no template
    └── AVSR/        avsr
```

### 10.2 Permission model

**Read and write**: every volume has a `group`, a `group_mode` (`ro` / `rw`) and an `other_mode`
(`none` / `ro` / `rw`). On the directory that is `root:<group>` plus mode bits:

| Bits | Value |
|---|---|
| Special | setgid always (new files inherit the group); sticky added on directories that have volumes below |
| owner (always root) | `rwx` |
| group | `ro` → `r-x`, `rw` → `rwx` |
| other | `none` → `---`, `ro` → `r-x`, `rw` → `rwx` |

- **Effective access**: `user ∈ group → group_mode, else other_mode`. POSIX checks only
  the group bits for group members, so `other_mode ≤ group_mode` is enforced. The portal
  uses the same function to show "my access to every volume".
- **Others are the other bits**: whoever is not in the group. To give everybody of the team the same
  access, a volume belongs to team-everyone (invariant 10): a group whose members are everybody,
  reached on the NAS by the team's gid rather than the other bits. The other bits are for two kinds of
  access on one directory, such as "the project writes, the others read". Sharing is always done
  through group membership.
- **Different access for different groups**: create another volume below, or another group. One
  directory cannot give two groups different access.
- **Defaults**: group members read and write; others get what the group's visibility says. A
  volume that belongs to a personal user group has no visibility, and others' access follows the
  level above.
- **Group visibility** (v0.12): `public`, `public_read` or `private` (the default for a new project
  since v0.42, before that `public_read`; team-everyone and imported groups stay `public_read`). It is both the
  **default and the ceiling** for `other_mode` on the group's volumes: `rw` (never above
  group_mode), `ro` and `none` respectively. Making it stricter brings every unarchived volume of
  the group down with it; if that would leave a volume another group has below them unreachable,
  the change is refused. User groups have no ceiling.
  (From v0.13 the ceiling looks only at the volume's own group, no longer at the group of the
  level above: when others cannot enter the level above, the volume below is limited by the next
  rule anyway.)
- **Must be reachable**: when the parent has `other_mode = none`, a volume below can only use the
  same group, one of its subgroups (v0.42, §2.12: their members are its members), or the user group
  of one of the parent group's members, through a subgroup or not (that member enters the parent as
  a member).
- **Sticky bit**: directories with volumes below get the sticky bit so members cannot rename
  or delete those directories. Side effect: at that one level members can delete
  only their own files; deeper levels are unaffected.

**Creating below**: a permission separate from read and write, set on each volume; the storage
itself has one too.

| Setting | Meaning |
|---|---|
| `child_policy` | Who may create below here: `managers` (the default: only those who manage it), `members` (plus the group's members), `everyone` (plus everyone in the team). In the web UI it is one box for members and one for others. A storage has only `managers` (team admins) and `everyone` |
| `child_owner` | Which group a volume created here belongs to by default: `project` (a group picked at creation, or created on the spot; the default) or `creator` (the creator's own user group). Only a default |
| `child_template` | The template applied by default when creating here; may be empty (§10.3) |

To create a volume, two conditions must both hold:

1. **The place allows it**: team admins and the owner or admins of the parent's group always may;
   for anyone else `child_policy` decides.
2. **The creator can act for the group it will belong to**: their own user group, a group they
   own or are an admin of, or a group created on the spot (created in the same request, with the
   creator as owner, counted against `max_owned_groups`; if the volume cannot be created the
   group is not left behind either). A team admin may name any group.
   A plain member cannot create on the group's behalf: they either start a project of their own
   on the spot or create under their own name.

Other rules:

- **Writable but not open for creating below**: members can only `mkdir` directly; the directory
  belongs to this volume's group (setgid and the kernel module see to it) and is not a volume of
  its own.
- **Read only, may create below**: `group_mode = ro` plus open. On the NAS the directory is
  `r-x`: files cannot be put in it directly, only in a volume below that one has created.
  The directory below is created by the agent as root (§10.4), so the parent does not have to be
  writable by these people.
- `everyone` can only be used on a volume others can enter (`other_mode ≠ none`). Once others can
  no longer enter (changed to `none`, or the group made private), it drops to `members`
  automatically.
- **Who manages a volume**: the owner and admins of its own group, and team admins. Those who
  manage the level above have no say over a volume another group created below it, except a
  subgroup's: the owner and admins of the group above manage those too (v0.42, §2.12).
  The difference between owner and admin: handing a volume to another group takes the owner of
  both groups (or a team admin); an admin cannot.
- **Handing a volume over repairs it** (v0.37): no directory moves, and its top directory gets the
  new group at the next round; but what is already in it keeps the old group, and reading or
  writing an existing file goes by the file's own group (§10.7), so the new group's members
  could not reach it. Handing a volume over therefore queues a "repair permissions" (§10.8), as
  if whoever handed it over asked, and they hear when it is done. When the volume has a job
  queued or running, the repair follows that job (`then_repair`, the mechanism an import uses to
  repair right after); a repair already queued reads the settings when it starts and needs
  nothing more; a volume being archived or removed gets none. Restoring a volume from the trash
  into another group (§10.4) is the same: it is repaired right after.

### 10.3 Templates

A template is a JSON document that describes only **the volumes below that are created along
with** a new volume. It is copied when applied at creation; later edits to the template do not
affect existing volumes:

```
{ "key": "dataset", "name": "Dataset", "group_mode": "rw",
  "subs": [
    {"name": "raw", "group_mode": "rw"},
    {"name": "preprocessed", "group_mode": "rw",
     "children": {"create": "everyone", "owner": "creator"}}
  ] }
```

- `subs` may carry `subs` of their own, up to 4 levels. The volumes created along belong to the
  same group as the new volume; others' access follows the visibility and is never wider than the
  level above.
- `children` is the "create below" setting of that level: `create` maps to `child_policy`,
  `owner` to `child_owner`. When applied for a private group, `everyone` becomes `members`.
- **Which template is the default**: at creation any template may be chosen, or none. When none
  is given: if the place is open for creating below (`child_policy ≠ managers`) its
  `child_template` is applied; if it is not open, none is. So an administrator creating the
  category `Audio` under `Dataset` gets no extra `preprocessed/`, and a user creating a project
  under `Audio` does.
- **Handed down**: a volume created without a template takes over the `child_template` of the
  level above (it can be changed). Set `dataset` once on `Dataset` and every category below uses
  it. One created from a template gets what the template says: by default no `child_template`.
  A deleted template is no longer the default anywhere.
- **The path is fixed at creation**: the parent's path plus the name; the group is not in it.
  Renaming the group later, or giving the volume to another group, moves no directory.
- **A name can be used only once under the same parent**, whichever group asks: the first one
  gets it and the portal refuses a duplicate. The web UI fills in the group's name by default.
  An archived volume's directory is still on the NAS, so its name stays taken (archiving and
  restoring: §10.4, §10.6).
- A name is one directory name. Capitals, non-ASCII characters and spaces inside are allowed.
  Not allowed: an empty name, a leading `.`, `/` or control characters, leading or trailing
  spaces, more than 255 bytes.
- Templates are maintained by system / org admins; a new one is one more row.
- Two default templates: `dataset` comes with `raw/` and `preprocessed/`, `models` with
  `adapters/`. **By default anyone in the team may create below `preprocessed/` and `adapters/`,
  and what they create belongs to the creator**: for example everybody can read the Llama
  weights, and each opens a volume of their own under `adapters/` to fine-tune.

### 10.4 Creating and maintaining directories

Somebody has to create the directories on the NAS as root and set their group and mode. There
are two ways; **the node-side one is in use**, and the NAS-side daemon is kept for sites that
cannot install a kernel module on their nodes.

**Node side: `portal-agent` with `portal_nfs`**

**Compute nodes leave the directories alone by default (v0.20)**: the machine that runs `portal-agent jobs` (usually the portal's own host, §10.8) creates, corrects and archives the volumes' directories, as soon as the list changes. A compute node's `portal-agent sync` only syncs accounts and ssh keys and hands the volume list to the kernel module, so the NAS has to keep root for the jobs machine only. Having every node create directories, as described below, still works (install with `--provision`, or set `storage.provision = true`), but is no longer the default.

Nothing is installed on the NAS. Its export keeps root for every compute node (§10.5), and the
agent on each node works through that node's own NFS mount:

1. **Create directories**: after a user adds a volume in the portal, the agent on
   every node sees it on its next sync and, as root, runs `mkdir`, `chown root:<gid>`, `chmod`,
   parents before children. Every level is a volume, so there is no intermediate directory that
   has to be created separately. Several nodes do the same thing at once: a directory that exists is not created again, but
   its owner, group and mode are still checked and corrected, so a run that failed half way
   leaves no wrong directory behind. Archiving is the agent's job too: `chown root:root` plus
   `chmod 000`; **data is never deleted**. After a restore, the next round sets the owner and
   mode back.
2. **Write the node list**: every volume that is not archived, as its full
   location on the NAS, handed to the kernel module (§10.7).
3. **The module keeps it that way**: when users create, `chmod`, `chgrp` or move things, the
   module applies the governing node's group and mode on the spot. No periodic scan is needed.

The agent finds the mount point by looking up the storage's address and path in the node's mount
table. A node that has not mounted the storage skips creating directories and still writes the
list. No accounts have to be synced to the NAS: it only sees the numeric uid and gid of each
request, and which groups a user is in is decided on the node.

The agent is root and works in directories users can write to, so every step is relative to
an open directory, and a symbolic link is refused and reported. The storage root itself is the
administrator's to create: without it the agent creates nothing. A node that only uses volumes
and should not create them turns `provision` off in its agent configuration (§6.1). The module's
list is compared on every run, because a reloaded module starts with an empty one.

The price: root on any node is root over the data on the NAS, so users with the `sudo` attribute
(§2.8) can read and write everybody's data. Where that is not acceptable, keep root for one
administrative node only and create directories from there.

**NAS side: the daemon (`portal-nasd`)**

A single binary running on the NAS (Synology = Linux, TrueNAS Core = FreeBSD), depending
only on `portal-types`. It polls `GET /sync/v1/storage` (storage token, ETag = team
serial) and does three things:

1. **Sync accounts and groups** so the NAS can resolve a user's groups server-side (§10.5).
   - Never edits `/etc/passwd` or `/etc/group`: both are appliances and regenerate those
     files. TrueNAS goes through the `midclt` API, Synology through `synouser` /
     `synogroup`, behind an `AccountBackend` trait.
   - Accounts are created locked, without login or home. The snapshot carries no hashes
     and no ssh keys.
   - Only ids inside the team ranges are touched; a name or id clash with an existing NAS
     account → that entry is skipped and reported.
   - The NAS group cache is flushed after a sync so membership changes apply at once.
2. **Provision directories**: `mkdir`, `chown root:<gid>`, `chmod`, parents before children.
   Archiving is
   `chown root:root` plus `chmod 000`; **data is never deleted**, purging is a manual
   admin task.
3. **Repair permissions**: a periodic scan (default 10 minutes). Wrong group → `chgrp`;
   group / other bits are raised to at least the volume's settings (bits are only added);
   directories get setgid. This is what covers `mv`, `cp -p` and `rsync -p`.

Repair is a collaboration aid, not a security boundary: a file's owner can change the
mode back, and the next scan repairs it again.

Snapshot and report:

```
GET /sync/v1/storage
Authorization: Bearer aps_xxxxxxxx
If-None-Match: "57"

{
  "serial": 57,
  "storage": {"name": "nas07"},
  "users":  [{"username": "alice", "uid": 5001, "gid": 5001}],
  "groups": [{"name": "alice",    "gid": 5001, "members": []},
             {"name": "llm-proj", "gid": 6501, "members": ["alice", "bob"]}],
  "volumes": [
    {"id": 10, "path": "Dataset",                                         "gid": 6500, "mode": "3775", "state": "active"},
    {"id": 11, "path": "Dataset/Audio",                                   "gid": 6500, "mode": "3775", "state": "active"},
    {"id": 12, "path": "Dataset/Audio/imagenet",                          "gid": 6501, "mode": "3775", "state": "active"},
    {"id": 13, "path": "Dataset/Audio/imagenet/raw",                      "gid": 6501, "mode": "2775", "state": "active"},
    {"id": 14, "path": "Dataset/Audio/imagenet/preprocessed",             "gid": 6501, "mode": "3775", "state": "active"},
    {"id": 15, "path": "Dataset/Audio/imagenet/preprocessed/alice-224px", "gid": 5001, "mode": "2775", "state": "active"}
  ]
}
```

After applying, the daemon reports the applied serial and any problems via
`POST /sync/v1/storage/status`; the portal shows them on the storage page.

**Rename, remove, trash (v0.21)**: volume directories are created, renamed, moved and removed only by the machine that runs `portal-agent jobs` (usually the portal's own host), as jobs (§10.8); the record follows once the NAS side is done.

- **Rename** (`POST /volumes/{v}/rename {name}`): the directory is renamed on the NAS, the volumes below move along and their paths in the records follow. The group's owner and admins may rename; a partition directly in the storage is renamed by a team admin only. The new name is reserved from the request on, and the old one stays taken until it is done.
- **Move** (v0.40; the same request with `parent`: `{parent, name?}`): to another level of the same storage (`parent` is the volume of that level, `null` the storage's top level), under another name if wanted. On the NAS it is one `rename` again, nothing is copied, so size does not matter; another storage is another dataset and cannot be moved to.
  - Who may: whoever may rename it (a partition: a team admin only), and who may create a volume at the new place (that level's "may create below", §10.2). Into another group's volume with others: none, it must be reachable (§10.2). Never into itself or below itself.
  - The job is still a `rename`, its target the new path. Once the machine is done, the record's parent becomes the volume at the new path's parent. If the place it was to go was renamed, moved or archived by the time a machine claims the job, the job is cancelled ("the place it was to go is not there any more") and nothing moves.
  - In the page: "Move" on the volume's "Rename, move & archive" tab, then walk the volume browser level by level to where it goes and press "Move here" (§10.9); its own level, below itself and other storages have no such button. The audit log says `volume.move`; the notice says "Move "name" to the new parent".
- **Remove** (`POST /volumes/{v}/remove`): only an empty volume, directory and record; the machine uses `rmdir`, which fails if anything is in it, so no data can be lost this way. Refused while there are volumes below it (in the trash included). The group's owner and admins may.
- **Archive** (`DELETE /volumes/{v}`): the directory is set to `root:root 0700` and moved to `.trash/<id>-<name>` below the storage root; `.trash` itself is `root:root 0700`. The record's path becomes the place in the trash and the old name is free at once. Volume names never start with a `.`, so `.trash` never clashes with a volume. A "measure" job follows by itself and records the bytes used in `trash_bytes`.
- **Restore** (`POST /volumes/{v}/restore {name?, group?}`): moved back from the trash below its parent, under another name if the old one is taken now; the jobs machine then sets owner and modes from the volume's settings. Into another group, permissions are repaired right after (§10.2).
- **Delete for good** (`POST /volumes/{v}/purge`): team admins only, for volumes in the trash. The jobs machine deletes the directory with everything in it (following no link), then the record goes. This is the one place where the system deletes data; it replaces "delete record". The storage page lists what is in the trash with its size, biggest first.
- Archived volumes are no longer on the nodes' list: their directories are in the trash, which no node has to look after.

### 10.5 NAS and compute-node settings

**Export settings for the node-side way**

- Keep root for the machine that runs `portal-agent jobs` (compute nodes do not create directories by default and need none; only nodes installed with `--provision` do): `no_root_squash` on Linux and Synology, Maproot User
  set to `root` on TrueNAS.
- Do not let the NAS resolve groups server-side (`--manage-gids` of the Linux NFS service,
  "Support >16 groups" on TrueNAS) unless it has the same accounts. With it on, the NAS drops
  the supplementary groups a request carries and uses the ones it looked up itself.
- NFSv4 with numeric ids: tick "NFSv3 ownership model for NFSv4" on TrueNAS; Linux clients do
  this by default.

The TrueNAS Core and Synology paragraphs below are the settings for the NAS-side daemon.

**TrueNAS Core (NFSv4)**

- Enable "Support >16 groups"; leave "NFSv3 ownership model for NFSv4" off (the UI makes
  them mutually exclusive).
- This is name-mapping mode: `Domain` in the nodes' `/etc/idmapd.conf` must equal the
  NFSv4 domain on TrueNAS.
- Rollout order: let the daemon finish syncing accounts → confirm the domains match →
  then switch the two options. In the wrong order every file shows as `nobody`.
- Optional: add `vfs.nfsd.enable_stringtouid=1` and `vfs.nfs.enable_uidtostring=1` under
  Tunables to keep numeric mode. The UI does not allow this combination, so re-verify
  after TrueNAS upgrades.

**Synology (NFSv3)**

- Needs server-side group lookup (`--manage-gids` of the Linux NFS service). Whether DSM
  exposes it and whether it survives updates is **to be verified on the device**.
- Fallback if it cannot be enabled: run `portal_nfs` on the nodes (§10.7), or set `teams.max_groups_per_user` (12 suggested) and the
  portal refuses memberships beyond it. NFS carries only 16 supplementary groups by
  default, and node-local groups use slots too.

**Compute nodes**

- Mount the NAS as usual (fstab / autofs, outside the portal's scope), at any path: the
  portal and the kernel module go by the location on the NAS (§10.1, §10.7).
- Set umask 002 (`pam_umask`). Every user has a private user group, so homes do not
  become writable by others.
- Containers default to umask 022 and need it set separately; otherwise the daemon
  repairs the files afterwards.

**Starting the daemon**: tmux is fine for a trial; for production start it at boot
(TrueNAS Init Script, Synology scheduled task), or syncing stops when the NAS reboots.

### 10.6 Permissions, API, schema

| Capability | Who |
|---|---|
| Register storages (name, address, path), maintain templates | system, org admin |
| Set `child_policy` and `child_template` for a storage's first level | team admin and above |
| Issue storage tokens | system, org admin, team admin |
| Create a project (capped by `max_owned_groups`) | any user of the team |
| Create a volume | the place allows it (§10.2), and the creator can act for the group it will belong to |
| Change access and the create-below settings, archive, **restore** | team admin and above, the group's owner and admins |
| Hand a volume to another group | team admin and above; the owners of both groups |
| Restore and give to another group, delete an archived volume's record | team admin and above |

```
GET/POST/PATCH/DELETE /teams/{team}/storages     # resources with kind='storage'; system / org admin
PATCH  /storages/{s}                             # {name?, nfs_host?, nfs_path?, server_path?}: org admin (server_path: an absolute path; null or empty = none); {child_policy?: managers|everyone, child_template?}: team admin
GET/POST/DELETE /storages/{s}/tokens             # storage tokens (for portal-nasd); plaintext shown once
GET/POST/PATCH/DELETE /volume-templates          # system / org admin
POST   /teams/{team}/groups                      # also open to plain users: self-created projects, capped by max_owned_groups
POST   /storages/{s}/volumes                     # create at the first level of the storage
POST   /volumes/{v}/children                     # create below v
                                                 #   same body for both: {name, group? | new_group?: {name, display_name?, visibility?},
                                                 #   template?, group_mode?, other_mode?}
                                                 #   neither group nor new_group: belongs to the creator when the place's child_owner is creator, otherwise 422
                                                 #   template omitted: the place's default; null: none
                                                 #   returns the new volume and the volumes below created along by the template, the new volume first; 409 when the name is taken
GET    /groups/{g}/volumes                       # this group's volumes, archived ones included
GET    /volumes/{v}                              # includes children, the volumes directly below
PATCH  /volumes/{v}                              # {group?, group_mode?, other_mode?, child_policy?, child_owner?, child_template?}
                                                 #   another group: a repair is queued, or follows the open job (§10.2)
DELETE /volumes/{v}                              # archive: into the trash (data is kept); what is below goes first. 202 with the job
POST   /volumes/{v}/restore                      # {group?, name?}: back from the trash. Without group: its original group, whose managers may do it
POST   /volumes/{v}/rename                       # {name?, parent?}: rename, or move to another level of the same storage (v0.40; parent null = top level); what is below moves along; partitions: team admin
POST   /volumes/{v}/remove                       # remove an empty volume (directory and record)
POST   /volumes/{v}/purge                        # delete a volume in the trash for good; team admin
GET    /me/volumes                               # my effective access to every volume

GET    /sync/v1/storage                          # portal-nasd pulls its snapshot (no hashes, no ssh keys)
POST   /sync/v1/storage/status                   # portal-nasd reports the applied serial and problems
GET    /sync/v1/nodes                            # portal-agent pulls the volume list: address:/path, gid, modes, state (team token)
```

**Archive and restore** (since v0.21 archiving moves into the trash, see "Rename, remove, trash" above; locking in place to 000 and "delete record" below describe v0.20 and earlier): archiving locks the directory to `root:root 000`; the record stays and
**keeps its original group**, so that group's owner and admins can restore it themselves, with
the access it had before archiving. If the level above is archived too, that one has to be
restored first. The name stays taken until the record is deleted. A team admin may **delete the
record** to free the name: the portal forgets it, and the directory and data on the NAS are left
untouched; before reusing the same name, remove or rename the old directory on the NAS, or the
new volume takes over the old data in it.
When a group is deleted, its archived volumes lose their group; after that only a team admin can
restore them, and has to name a new group.

```sql
-- resources gains kind (§7.2); kind='storage' requires team_id; meta holds the NAS address and path (nfs_host, nfs_path)
-- and the first level's child_policy and child_template
ALTER TABLE teams ADD COLUMN max_owned_groups    INTEGER NOT NULL DEFAULT 10;  -- groups a user may own
ALTER TABLE teams ADD COLUMN max_groups_per_user INTEGER;                      -- groups a user may join; NULL = unlimited (fallback in §10.5)
ALTER TABLE machine_tokens ADD COLUMN resource_id INTEGER
      REFERENCES resources(id) ON DELETE CASCADE;       -- non-NULL = storage token

CREATE TABLE volume_templates (
  key  TEXT PRIMARY KEY,                   -- 'dataset' | 'models' | …
  name TEXT NOT NULL,
  spec TEXT NOT NULL                       -- JSON (§10.3)
) STRICT;

CREATE TABLE volumes (                     -- every level is in this table
  id          INTEGER PRIMARY KEY,
  resource_id INTEGER NOT NULL REFERENCES resources(id) ON DELETE RESTRICT,  -- storage
  group_id    INTEGER REFERENCES groups(id) ON DELETE SET NULL,   -- kept after archiving; cleared only when the group is deleted
  parent_id   INTEGER REFERENCES volumes(id) ON DELETE RESTRICT,  -- NULL = first level of the storage
  template    TEXT NOT NULL DEFAULT '',    -- template key at creation or '', informational
  name        TEXT NOT NULL,
  path        TEXT NOT NULL,               -- relative to the storage root: the parent's path plus the name; fixed at creation
  group_mode  TEXT NOT NULL CHECK (group_mode IN ('ro','rw')),
  other_mode  TEXT NOT NULL CHECK (other_mode IN ('none','ro','rw')),
  child_policy TEXT NOT NULL DEFAULT 'managers'
               CHECK (child_policy IN ('managers','members','everyone')),
  child_owner TEXT NOT NULL DEFAULT 'project' CHECK (child_owner IN ('project','creator')),
  child_template TEXT,                     -- template applied by default when creating below here
  created_by  INTEGER REFERENCES users(id) ON DELETE SET NULL,
  archived_at INTEGER,
  UNIQUE (resource_id, path),              -- archived rows count: a name is unique under the same parent, whatever the group
  CHECK (other_mode <> 'rw' OR group_mode = 'rw'),            -- other ≤ group
  CHECK (group_id IS NOT NULL OR archived_at IS NOT NULL)     -- an unarchived volume always has a group
) STRICT;
```

Invariants (as in §2.4: checked in the app layer, backed by triggers):

1. A volume's group must be in the same team as its storage.
2. A group with unarchived volumes cannot be deleted (`ON DELETE SET NULL` runs into the last
   CHECK). User groups count: before deleting a user, hand the volumes under their name to
   another group or archive them.
3. A storage with unarchived volumes cannot be deleted; a team with a storage cannot be
   deleted.
4. An archived volume keeps its `group_id`, which does not stand in the way of deleting that
   group: it is set to NULL on deletion.
5. Any change to volumes bumps the team serial.
6. `path` is unique on a storage, archived volumes included: a name can be used only once under
   the same parent, whatever the group (§10.3).

Domain layer (extends §9.2):

```
enum ResourceKind { Generic, Storage { nfs_host, nfs_path, child_policy, child_template } }   // Gpu { … } later
Volume { id, storage, group: Option<GroupId>, parent, path, group_mode: Rw, other_mode: OtherMode,
         child_policy, child_owner, child_template, archived_at }
TemplateSpec { key, name, group_mode, subs: Vec<SubSpec> }
SubSpec { name, group_mode, children: Option<ChildSpec { create, owner }>, subs: Vec<SubSpec> }

// core::storage — pure functions shared by the portal UI and the nasd snapshot
fn effective_access(is_member, group_mode, other_mode) -> Access        // None | ReadOnly | ReadWrite
fn dir_mode(group_mode, other_mode, has_children: bool) -> u32          // 2750 … 3777
fn volume_path(parent, name) -> String                                  // the parent's path plus the name; at the first level just the name
fn nfs_target(host, root, path) -> String                               // "address:/path", where a volume is on the NAS
fn kmod_nodes(host, root, rules: &[NodeRule]) -> String                 // the node list written to portal_nfs (§10.7)

StorageService   register storages, first-level settings, tokens
VolumeService    create(Place::Storage | Place::Below, NewVolume) / update / archive / restore / forget
GroupService     create gains a self-service authorize branch + max_owned_groups check; VolumeService::create goes through it too when it creates a group on the spot

// portal-nasd
trait AccountBackend { fn apply(&self, users, groups) -> Vec<Problem>; fn flush_group_cache(&self) }
TrueNasBackend (midclt) / SynologyBackend (synouser, synogroup)
```

### 10.7 Compute-node kernel module `portal_nfs`

AUTH_SYS, the NFS credential, carries one primary gid and at most 16 supplementary groups per
request. A user in more groups than that is refused by the NAS on directories of the groups that
fall off the list. `portal_nfs` is a kernel module for the compute nodes that solves this from
the client side, and makes everything below a volume carry the group and permissions the volume
is set to. **Nothing has to be configured on the NAS and no daemon has to cooperate.** The source
is in `kmod/portal_nfs/`.

**The node list**

The module is configured with a list, one line for every level of volume, giving the directory's
**location on the NAS**, not a mount path on the node:

```
# gid  group  other  address:/path on the NAS
6501 rw none 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio
6502 rw ro   10.0.0.7:/mnt/MainPool/Storage/Dataset/Video
6501 rw ro   10.0.0.7:/mnt/MainPool/Storage/Dataset/Text
6501 ro ro   10.0.0.7:/mnt/MainPool/Storage/Dataset/Text/raw
6503 rw none 10.0.0.7:/mnt/MainPool/Storage/Models/llama
6504 ro none 10.0.0.7:/mnt/MainPool/Storage/Code/trainer
commit
```

- **The list is flat**: every level of volume in the tree is a line with its full path, in any order. Each
  line is called a node below.
- **Which node governs a file**: the first listed directory found going up from where the file
  is. `Dataset/Audio/a/b/x` belongs to `Dataset/Audio`; `Dataset/Text/raw/x` belongs to
  `Dataset/Text/raw`, and `Dataset/Text/notes.txt` to `Dataset/Text`. What has no
  listed directory above it is not managed, for example `/home` on the same NAS. Partitions and
  categories (`Dataset`, `Dataset/Audio`) are volumes too, each with a line of its own: files put
  directly in them belong to the administrative group.
- **Why the location on the NAS**: once mounted, the kernel knows every object by server address,
  export path and the path below the mount point. Wherever an export is mounted, whether the
  whole storage or one directory inside it was mounted, and wherever a container bind-mounts it
  again, that comes out as the same location. The server is matched by the address actually
  connected to, so mounting by host name or by IP makes no difference.
- **Lookup cost does not depend on the length of the list**: in the kernel the list is a tree of
  path components, with all of its entries in one hash table. A lookup walks down along the
  object's path, one probe per component, remembers the last node it passed and stops where the
  path leaves the tree. Measured with lists of 10 and of 100,010 lines, a lookup examines the
  same number of table entries.
- **Writing it**: to `/proc/fs/portal_nfs/nodes`; a final line `commit` replaces the whole list
  at once. If any line is refused, or `commit` is missing, the old list stays in force. The
  agent writes it from the snapshot (§10.4).

**Behaviour 1: primary gid override**

When a user operates on an object and both conditions below hold, that NFS request goes out with
the object's group as primary gid:

- the group is the group of some node in the list;
- the user is a member of it, judged by the node's complete local group list, which has no limit
  of 16.

The uid never changes, so ownership checks, the other bits and the refusal of non-members are
still enforced by the NAS. When the conditions do not hold the request goes out untouched, as
without the module.

This part looks at the group only, not at the path. A directory outside the list whose group is
the group of some node is reachable for members all the same; but outside the list the module
changes nothing, and new files get their group and mode by the ordinary NFS rules.

| Operation | Whose group |
|---|---|
| Entering or listing a directory, reading or writing an existing file, `stat` | That directory's or file's own group |
| Remove, link | The containing directory's group |
| Create below a node | The node's group as primary gid, the containing directory's group guaranteed a place among the supplementary groups |
| Create outside the list | The primary gid is kept, the containing directory's group guaranteed a place among the supplementary groups |
| Rename across directories | The new directory's group as primary gid, the old directory's group guaranteed a place among the supplementary groups |

**Behaviour 2: the node's group and permissions are imposed**

When an object is below a node (whether or not the caller is a member), these operations always
end with what the node says:

| Operation | Result |
|---|---|
| Create a file | Group is the node's; group and other read/write bits as the node says; execute only where the owner has it |
| Create a directory | Group is the node's; group and other bits as the node says; setgid always |
| `chmod` | Owner bits as given, group and other bits put back to what the node says |
| `chgrp` | Put back to the node's group |
| Moved in from another directory | The moved object itself gets corrected once; what a moved directory already contains is left alone |

A node's `group` and `other` settings map to bits as in §10.2: `ro` is `r-x` on directories and
`r--` on files, `rw` is `rwx` and `rw-`, `none` is nothing.

The result depends on the node only, not on the group and mode the directory above happens to
have, so a directory with wrong settings does not pass them on to new files. The umask has no
effect on the result, so the umask 002 that §10.5 asks of nodes and containers is no longer
needed on nodes with the module. root is exempt: it is as root that the agent creates node
directories and sets their permissions.

**Settings**

| Item | Meaning |
|---|---|
| `/proc/fs/portal_nfs/nodes` | The node list. Reading it shows the one in force |
| `enabled` | Master switch |
| `rewrite` | Switch for behaviour 2 |
| `stats`, `hooks` | Read-only counters for troubleshooting |

The last four live in `/sys/module/portal_nfs/parameters/` and can be changed at any time.

**Implementation**

- The hooks are on the functions of `nfs.ko` that the VFS calls into (permission check, lookup and
  revalidation, create, remove, rename, `setattr`, open, opendir, readdir, `getattr`); NFSv3 and
  NFSv4 share them. ftrace redirects each call to a wrapper in the module, which switches the
  credential, rewrites arguments, calls the original and switches back.
- An object's location on the NAS comes from the NFS client's own function, the one that produces
  the source column of `/proc/mounts`. It is only computed for operations that change something
  (create, `chmod`, `chgrp`, rename); frequent ones such as the permission check cost one lookup
  in the set of gids.
- The credential switched to is a copy of the current one with only fsgid changed. Copies are
  cached so that the permission check also works on its non-sleeping path; on a cache miss there
  the wrapper asks for a retry and the kernel repeats the walk on the path that may sleep.
- Recent kernels do file I/O and READDIR with the credential the VFS stored on the `file` at open
  time, so that one is replaced during open as well.
- On create the mode argument is rewritten before it is sent. If the client (NFSv3 with ACL
  support) or the server (NFSv4.2) applies a umask again, or a setgid directory hands down
  another group, the module follows up with a SETATTR inside the same call.
- If any function it needs cannot be found the module refuses to load rather than work by halves.
  When the module fails or is unloaded the result is stock NFS behaviour.

**Relation to the rest**

- Nodes with the module depend neither on the server-side group lookup of §10.5 nor on the
  `teams.max_groups_per_user` fallback.
- Node directories are created by the agent as root (§10.4); the module creates nothing and
  archives nothing. Every level of volume is a line of its own in the list and what is below it
  uses its own group, so "anyone may create below here, and it belongs to the creator" can be
  provided.
- The periodic permission repair (the NAS-side way of §10.4) stops being necessary once every
  node runs the module.
- Nodes without the module and non-Linux clients behave as before.

**Limits**

- Below a node a single file cannot be made private with `chmod`.
- Files hard-linked in, what a moved-in directory already contains, and data that was there
  before the directory was listed are not corrected.
- The address in the list must be the NAS address the node is actually connected to; host names
  are not accepted. If the NAS has several addresses and a node mounts through more than one,
  list each of them: from NFSv4.1 on, a second mount of the same server reuses the connection of
  the first.
- The path is the one given at mount time (the source column of `/proc/mounts`). Where an NFSv4
  server has a pseudo-root, so that the mounted path differs from the real path on the NAS, the
  list must use the mounted path.
- Objects opened by file handle rather than by path do not get behaviour 2.
- ACLs and xattrs are not handled.
- It depends on names and signatures of functions inside `nfs.ko`: rebuild and rerun the tests on
  every kernel upgrade; Secure Boot machines need the module signed (DKMS + MOK).
- Unloading waits for NFS calls in flight and hangs while the NAS does not answer.

**Verification status**: on kernels 6.8 and 7.0, against Linux `nfsd` over NFSv3, v4.1 and v4.2, the automated suite in `kmod/portal_nfs/test/` (378 checks) passes completely, including on Ubuntu 22.04, 24.04 and 26.04 images. With the subgroup case added in v0.42 it has 462 checks, which pass on kernels 6.8 and 7.0 in the minimal initramfs; the Ubuntu images have not been run again with it. The whole line, from creating a volume in the portal through the agent creating directories and writing the list to a user reading and writing on the node, has its own test in QEMU (`test/e2e-vm.sh`, 67 checks), which passes on kernels 6.8 and 7.0 as well. Synology and TrueNAS hardware, kernels before 6.3 and architectures other than x86_64 have not been tested.

**The listed directories themselves (v0.21)**

- On compute nodes, portal_nfs protects the listed directories (the portal's volumes) themselves. Removing a listed directory with `rmdir`, renaming or moving one, or renaming anything onto a listed directory's path (which would replace it, even if it does not exist at the moment) fails with `EPERM`, and the request never reaches the NAS.
- This applies to every caller, root included, and does not depend on the `rewrite` switch; only turning the master switch `enabled` off or unloading the module restores stock NFS behaviour. Refusals are counted as `refused` in the module's `stats`.
- A directory is matched the same way as the governing node is found: by its path on the NAS, which must be exactly one of the listed lines. Only the listed directory itself is protected: files and unlisted subdirectories inside it are created, renamed and removed as before, directories on the way to a volume that are not listed themselves (the storage root, template directories) are not protected, and `mkdir` is not affected.
- Volumes are created, renamed, archived and removed only from the portal's own machine, which does not load the module; the NAS itself and clients without the module are not restricted by this (there the directories being root's, and the sticky bit above them, do the work).

### 10.8 Work on the NAS: importing an old directory and repairing permissions

Moving a directory that already exists on the NAS into a volume, and changing the group and
permissions of what a volume already holds to the volume's settings, both take somebody acting as
root on the NAS. The portal only queues the jobs and shows their progress; the acting is done by a
machine that has the NAS mounted and keeps root, running `portal-agent jobs`, usually the portal's
own machine.

**`portal-agent jobs`**

- A long-running systemd service (`account-agent-jobs.service`) that asks the portal every 5
  seconds whether there is a job. To install it, add `--jobs` to the install command (§6.1).
- **It syncs no accounts**: it leaves the local `passwd` / `shadow` / `group` alone, puts no ssh
  keys in place and installs no kernel module, so it can run on a machine that is not for users to
  log in to.
- **Volume directories are created at once**: as soon as the volume list changes it creates,
  corrects and archives directories as in §10.4, without waiting for the compute nodes' next sync
  (this machine's config says `storage.provision = true`, written by an install with `--jobs`).
- Any distribution will do; all it needs is the static `portal-agent`.

**Mount points**

- A list kept per team; each entry is a NAS address and a path: the level the NAS actually shares and the machine doing the jobs mounts. Example: for a storage at `/mnt/MainPool/DS/ManagedData` the mount point is `/mnt/MainPool/DS`. Everybody of the team sees the list; **only a system admin adds or removes entries**: it says what the machine doing the jobs mounts, which reaches into the system on the portal's side and is not a team's or an org's to decide.
- A storage whose path lies below a mount point (on the same NAS) is covered by it; with several, the deepest one counts.
- The list is **not checked** against the storages: a mount point that covers no storage simply has no effect, and a storage registered later is covered from then on.
- Migration only works within one mount point (see the conditions below), so it also marks out where users may move things from.
- **Automount** (v0.14): machines get the mount points with the volume list (`mounts` in `GET /sync/v1/nodes`). `portal-agent jobs` mounts those not there yet at `/mnt/account-portal/{address}/{path}` (`mount -t nfs -o rw,hard,nosuid,nodev,retry=0`), and again on the first round after a boot, so no fstab entry is needed. One that another mount already shows (of the share itself or of a directory above it) is left alone.
- **Only when it may**: the process has to be root with `CAP_SYS_ADMIN`, and the machine has to have `mount.nfs`; otherwise the whole step is skipped with one line saying why, and mounting is left to the administrator. A share that cannot be mounted (refused by the NAS, unreachable) is reported and tried again every minute; other mount points and jobs go on. **Nothing is unmounted**: a mount point taken off the list stays on the machine. `storage.automount = false` in the config turns it off.

**Importing an old directory** (team admins; the volume's managers too once a mount point covers the storage)

- Give the old directory's absolute path on the NAS and what to move: `contents` (every entry
  inside it, each moved in under its own name, leaving the old directory behind as an empty shell)
  or `folder` (the whole directory, which becomes a subdirectory in the volume).
- Each entry is a single `rename` on the NAS, with no copying, so it is instant whatever the
  amount of data. Conditions:
  - the old directory and the storage are on **one file system** (one dataset) on the NAS;
  - the machine doing the work sees both through **one mount** (Linux cannot rename across mount
    points, not even between two mounts of the same export): mount a directory that is above both.
  - If these do not hold the job is refused with the reason given; it does not fall back to
    copying.
- The old directory may neither be inside the storage nor contain it: directories there are the
  portal's to manage.
- When the volume already has something of the same name, that entry stays where it was and is
  listed as a problem; nothing is overwritten.
- What is moved in keeps its original owner, group and permissions and can be used right away;
  group and permissions are left to "repair permissions".
- What this decides is whose data becomes whose. A team admin may move in any directory outside the storage.
- The volume's managers (owner and admins of its group) may do it only when a mount point covers the storage, and then only for a directory **in the same mount point that they own**: the portal hands the requester's uid to the machine doing the job, and the machine goes ahead only if the old directory belongs to that uid.

**Repairing permissions** (the volume's managers: owner and admins of its group, or a team admin)

- Walks every file and directory below the volume and applies the same rules the kernel module
  (§10.7) applies to new files: the group becomes the volume's group; the group and other
  permission bits follow the volume's settings; directories get setgid; files get execute bits
  only where the owner has execute. **The owner is left alone** (this presumes the old data's uids
  agree with the portal's).
- A volume below goes by its own settings; its directory itself is managed by §10.4 and is not
  changed here. Archived ones are skipped entirely.
- It can be rerun: what is already right is looked at and not changed. The time taken is
  proportional to the number of files and does not depend on the size of the data.
- Once the button is pressed the web page shows "Repairing" and the number processed until the
  run ends; it can be stopped, and what has already been changed stays.

**Security**: as in §10.4, this is root operating in places users can write to. Every step is
relative to an already open directory and does not follow symbolic links: a link itself only has
its group changed and what it points to is not touched; before permissions are changed a
descriptor on the entry is held, so even if the name is replaced afterwards nothing else can be
changed.

**Life cycle of a job**

```
queued ──claim──> running ──finish(ok)──> done
   │                 │─────finish(problems)─> failed       (problems keeps the first 20)
   └─cancel─> cancelled <──finish after a stop request─┘
```

- A volume has only one unfinished job at a time.
- The machine running a job reports progress every 3 seconds; the response says whether to stop.
- When the machine has not reported for more than 120 seconds, the job can be claimed again (by
  the same machine after a restart, or by another one). Rerunning is safe for both kinds of job:
  what has been moved is not moved again, and what has been changed is not changed again.
- If the volume is archived before the job starts, the job is simply cancelled.

```
GET/POST /teams/{team}/mounts                    # mount points: {nfs_host, nfs_path}; adding and removing is for system admins
DELETE /mounts/{m}
GET    /storages/{s}                             # also carries mount_path: the mount point covering it, or null
GET    /volumes/{v}/jobs                         # the latest 10, newest first; comes with now and stale_after for the page to judge by
POST   /volumes/{v}/jobs                         # {kind: "repair"} or {kind: "import", source, mode?: contents|folder}; 409 when there is already an unfinished job
DELETE /jobs/{j}                                 # queued: cancel; running: request a stop

POST   /sync/v1/jobs/claim                       # a machine claims the next job (team token); 204 when there is none
POST   /sync/v1/jobs/{j}/progress                # {scanned, changed} → {cancel}
POST   /sync/v1/jobs/{j}/finish                  # {ok, scanned, changed, problems, message}
```

```sql
CREATE TABLE volume_jobs (
  id          INTEGER PRIMARY KEY,
  team_id     INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  volume_id   INTEGER NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
  kind        TEXT NOT NULL CHECK (kind IN ('import','repair')),
  source      TEXT,                        -- import: the old directory's absolute path on the NAS
  mode        TEXT CHECK (mode IN ('contents','folder')),
  status      TEXT NOT NULL DEFAULT 'queued'
              CHECK (status IN ('queued','running','done','failed','cancelled')),
  cancel_requested INTEGER NOT NULL DEFAULT 0,
  scanned     INTEGER NOT NULL DEFAULT 0,  -- entries looked at
  changed     INTEGER NOT NULL DEFAULT 0,  -- entries moved or changed
  problems    TEXT NOT NULL DEFAULT '[]',  -- JSON: the first few problems
  message     TEXT NOT NULL DEFAULT '',
  created_by  INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  worker_token_id INTEGER REFERENCES machine_tokens(id) ON DELETE SET NULL,
  created_at  INTEGER NOT NULL,
  started_at  INTEGER,
  heartbeat_at INTEGER,                    -- the machine's last report
  finished_at INTEGER,
  owner_uid   INTEGER,                     -- import: the old directory has to belong to this uid; NULL when a team admin asked
  CHECK ((kind = 'import') = (source IS NOT NULL))
) STRICT;
CREATE UNIQUE INDEX volume_jobs_open ON volume_jobs(volume_id) WHERE status IN ('queued','running');

CREATE TABLE mount_points (                -- mount points; no foreign key to a storage
  id       INTEGER PRIMARY KEY,
  team_id  INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  nfs_host TEXT NOT NULL,
  nfs_path TEXT NOT NULL,
  UNIQUE (team_id, nfs_host, nfs_path)
) STRICT;
```

**Several jobs at a time (v0.19)**: a machine does several jobs at once, and an import does not wait behind a repair.

- Asking for work (`POST /sync/v1/jobs/claim`) the machine sends `{running: [ids it has in hand], imports_only}`: what it has in hand is not handed out again; a job that is running on that machine and is not listed was lost when the machine restarted, and is handed to it again.
- Among the queued jobs **imports go first** (a rename, done in seconds); at most `[jobs] parallel` repairs run at a time (4 by default), and with that many in hand the machine asks for imports only.
- **One repair walks with several threads** (`[jobs] repair_threads`, 8 by default): the time goes into waiting for the NAS, not into this machine's processors, so more threads than cores is right. The directories still to walk are one shared stack (deep first), kept as "parent + name" and not opened ahead, so a directory with a hundred thousand directories in it does not hold as many file descriptors. The rules are exactly those of the single thread, and symbolic links are still not followed.
- A volume still has one job at a time, so two jobs never change the same volume.

**Only what changed, several kinds of job (v0.21)**

- The jobs machine waits for the volume list on a thread of its own with a long poll. When it changes, only the volumes whose entry changed are looked at (new ones, ones with another group or modes, ones with another path): changes only come from the portal, so the others need no look. Everything is looked at when the program starts and once a day; what could not be done (a mount point not mounted, an error) is tried again a minute later.
- New kinds of job: `rename`, `remove`, `archive`, `restore` (done in a moment; like `import` they go first and take no place), `measure` and `purge` (they walk the whole directory and, like `repair`, count against `[jobs] parallel`).
- **Layout lock**: a job that moves or removes a volume's directory holds a lock from its start until the portal has the result; making directories takes the same lock, and fetches the newest list once it has it. Otherwise, still holding the old list, it would make the directory again that a job had just moved away.
- Interrupted halfway it is safe: run again, it finds the source gone and the target there, and counts that as done.

### 10.9 Browsing and scale

There may be thousands of projects, so no page and no API hands out the whole tree at once. Ordinary users start at Volumes in the sidebar and look at one level at a time, as in a file browser.

- **One level, one page**: what is directly in a storage, or directly below a volume, 50 rows a page (200 at most), sorted by name; each row carries the group's names, my effective access, how many volumes are below it, and whether I pinned it.
- **Search**: with `q` the search goes through every level below `parent` (the whole storage when `parent` is left out) and matches name, path, and the group's id and name, whatever the case. `mine=1` keeps only volumes of groups I am in (member, owner or admin).
- **The volume page**: a path bar (the storage and every level above) replaces the whole tree; contents, access and settings, import and repair, and archive are a tab each, the last three only for those who manage the volume.
- **No looking inside what does not let you in** (v0.39): as on the nodes and in the file browser (§10.10).
  - A volume with others: none shows only its name (`enters: false`, 0 volumes below) to anybody but its project group's members, owner and admins. It cannot be opened: its page, the level below it and its jobs answer 403, and it cannot be pinned.
  - No level below it shows in lists, searches or group pages, and opening one answers 404.
  - The exception: volumes of groups one is in stay there, even when a volume above was closed after they were made.
  - Team admins and reviewers (those who see every group) are not limited.
  - **No name for a project one may not see** (v0.42): to whoever may not see a private project group (§2.9), its volumes read "Other project" in the project group column; the API leaves out its group id and names (`group_hidden: true`), and searching by its names does not find them. The volume's own name shows as before.
- **The overview only holds what concerns me**: the volumes of the groups I am in, and the ones I **pinned** (somebody else's public dataset, say). Pins are kept on the server, per account. Its size follows one's own projects, not the size of the site.
- **Creating**: walk to the level it belongs in and press "Create here"; "Create volume" on a project group's page takes that group along while the place is chosen. There is no drop-down of every place any more. While a place is chosen for a project group or a draft, the button does not show inside another group's volume with others: none, which the project's members could not reach (§10.2, "must be reachable"); for a subgroup it does show inside the volumes of the groups above it (v0.42, §2.12). Moving a volume (v0.40, §10.4) walks the same way, with "Move here" as the button.
- **Indexes**: `volumes(parent_id)`, `volumes(group_id)`. Building the list for the nodes takes time proportional to the number of volumes (it was quadratic before v0.15). Measured with 10,000 projects (30,000 volumes, 10,000 groups): creating one takes 7 ms, the database is 8 MB.
- **Not done yet**: any change in a team makes every machine fetch the whole list again and go through every directory. With tens of thousands of volumes this has to become work on what changed only.

```
GET    /storages/{s}/volumes?parent=&q=&mine=1&archived=1&limit=&offset=
                                                 # {items, total, limit, offset}; an item is a volume plus group, group_label, access, enters, child_count, pinned
GET    /volumes/{v}                              # the same fields, plus storage and crumbs (id and name of every level above); no list of what is below
GET    /storages/{s}                             # plus volume_count, archived_count; no list of all volumes
PUT/DELETE /volumes/{v}/pin                      # keep it on my overview / take it off
GET    /me/volumes                               # the volumes of the groups I am in, and the ones I pinned
GET    /teams/{team}/groups?mine=1               # only the groups I am a member, owner or admin of
```

### 10.10 The file browser

Files in the sidebar starts at a mount point and shows, one directory at a time, the folders and files actually on the NAS: name, kind, owner, group, mode, size, time of last change. It only lists: no contents are read, nothing is downloaded, nothing is changed.

- **Managed and unmanaged**: a path inside a storage is managed; a folder that is a volume says so (with its group, and a link to its volume page), the rest are plain folders and files. Outside the storages everything is unmanaged: it can only be looked at, and a storage's root is marked as managed storage.
- **What one sees is what one would see on a node**: the portal hands the asker's uid and the gids of their groups to the machine doing the jobs; from the mount point down every level has to be searchable and the directory itself readable, decided on the mode bits the way the kernel does (the owner's bits for the owner, else the group's for a member, else the others'). A team admin is not held to this. Only the mode bits count: ACLs of the NAS beyond them are not taken into account.
- **Importing**: in the unmanaged part a folder one owns (for a team admin: any folder) has an Import action, provided the mount point covers a storage. The destination is a volume one manages, or one made on the spot (pick an open category, a group and a name, which defaults to the folder's). "Repair permissions right after" queues a repair once the import has succeeded. Rules and execution are those of §10.8.
- **Live**: the portal has neither the mount nor root, so the question goes to `portal-agent jobs`. That runs a thread of its own which waits for questions on a request held open (25 seconds a round) and answers as soon as one comes, whatever job is running. Measured at about 10 ms a listing (locally). When no machine has waited for 60 seconds the page is told so at once; a question unanswered after 12 seconds times out.
- **Limits**: at most 1000 entries are described at once (folders first, then by name), the rest is only counted. Symbolic links are shown, never followed.

```
GET    /mounts/{m}/files?path=                   # path is relative to the mount point. Returns {mount, path, nfs_path, zone: managed|unmanaged, storage, volume, covered,
                                                 #   entries: [{name, kind: dir|file|link|other, size, mtime, uid, gid, mode, owner, group, volume?, storage?}],
                                                 #   total, truncated, me: {uid, admin}, code?, message?}
                                                 #   code: denied | not_found | not_a_directory | not_mounted | failed; no machine answering is a 503 (offline / timeout)
GET    /storages/{s}/volumes?open=1              # only the places a project's volume can be created in (the categories), for "import into a new volume"
POST   /volumes/{v}/jobs                         # an import may carry then_repair: true
POST   /sync/v1/files/claim?wait=25              # a machine waits for a directory to list (team token); 204 when there is none
POST   /sync/v1/files/{id}                       # the machine's answer: {entries, total} or {code, message}
```

### 10.11 Quotas: space per user and per project

Behind every mount point is a ZFS dataset (e.g. `MainPool/DS`). The portal keeps what each person and each project may use on it; the machine doing the jobs sets that on the NAS and reads back what is used.

- **In ZFS terms**: a person is `userquota@<uid>` (counted by file owner), a project is `groupquota@<gid>` (counted by the files' group; inside a volume that is always the project's group, so a group's usage is the project's). A person's own user group gets none of its own.
- **It covers the whole dataset**, not just the storage: old data outside the storage, in the same dataset, counts too. A limit on one directory is not possible unless that directory is a dataset of its own.
- **Defaults are per mount point**: a default per user and a default per project group, `NULL` meaning no limit; a new mount point limits neither. Example: `/mnt/PoolA/DS` gives everybody 200 GB while `/mnt/PoolB/DS` limits nobody and only single projects or people are given limits. One person or project may have a limit of its own (including "none"); without one the default applies. New users and projects get the default.
- **Three modes**: `observe` (the default) only reads what is used and what quota the NAS has, changing nothing; `enforce` sets the limits on the NAS, touching only those that differ; `off` neither reads nor sets. Start with `observe` to see what everybody uses before deciding: whoever is over cannot write once it is enforced, and the page says how many are over before the switch.
- **Who sets what**: the dataset's name is the system admin's (like the mount point itself); mode, defaults and single limits are the team admin's. A team admin sees everybody's usage; others see their own and that of the groups they may see by §2.9 (v0.24, see "The usage page" below), and the overview shows them their own and their projects'.
- **Nothing is installed on the NAS**: quotas cannot be set through NFS. `portal-agent jobs` goes to the NAS over ssh as an account that was delegated only quotas, and runs `zfs get` and `zfs set`: `zfs allow -u <account> userquota,groupquota,userused,groupused <dataset>`. An API key of TrueNAS Core is as good as root, so none is used. The account can do nothing else; the delegation lives in the pool, survives upgrades, and works on SCALE too. The agent's config names `ssh_user` and `ssh_key` in a `[quota]` section; a machine without it does not touch quotas.
- **Syncing**: the portal is asked once a minute; a change is synced at once, otherwise usage is read every 5 minutes. Dataset names and ids are checked before they reach a command line (letters, digits and `_ . : -` only). A round that fails keeps the previous numbers and shows why on the page.
- **ZFS quotas are not immediate**: they are settled every few seconds, so a little more may be written before writes are refused; on a node the user sees "Disk quota exceeded".

```
GET    /mounts/{m}/quotas                        # {mount, all, rows: [{kind: user|group, id, name, label, xid, limit, own, used, on_nas}]}
                                                 #   a team admin: everybody; others: themselves, and the groups they may see by §2.9 (a private one: its members)
GET    /teams/{team}/usage                       # every mount point of the team: {mount, all, users, groups}; mount also has space: {used, available, snapshots} (v0.24)
                                                 #   users / groups are {count, others, used}: how many are seen, how many other people's user groups, bytes in all; no rows (since v0.26 they come a page at a time)
GET    /mounts/{m}/usage                         # the same for one mount point (v0.26)
GET    /mounts/{m}/usage/rows                    # ?kind=user|group&q=&others=1&above=&limit=&offset= → {rows, total, limit, offset}; largest first, at most 200 a page (v0.26)
GET    /groups/{g}/usage                         # the group on every mount point that counts it: [{mount, row}]; for whoever may see the group (v0.26)
PATCH  /mounts/{m}/quotas                        # {dataset?}: system admin; {mode?: off|observe|enforce, user_default?, group_default?}: team admin; bytes, null = no limit
PUT    /mounts/{m}/quotas                        # {kind, id, limit?}: limit in bytes, null = none for this one, left out = back to the default; team admin
GET    /me/quotas                                # what I use and may use on every mount point that has quotas
GET    /sync/v1/quotas                           # a machine fetches what should be: [{mount_id, nfs_host, dataset, enforce, users: [{id, bytes}], groups}], 0 = no limit
POST   /sync/v1/quotas/{m}                       # a machine reports: {rows: [{kind, id, used, quota}], changed, problem, space?}
```

**A project group's own limit (v0.19)**: a project's limit is, in this order: what was set for it on this mount point → the project group's own `quota` (§2.9, 1 TiB by default) → the mount point's default for all projects.

- The mount point's default for projects only applies where the project group's `quota` is 0 (no limit).
- A ZFS group quota is counted per dataset, so "1 TiB" means 1 TiB on each mount point.
- On upgrade the project groups there are get 1 TiB; a mount point in `observe` only shows it, so look at the Quota page for those already above it before switching to `enforce`.

**Each mount point says what it counts; user groups 100 GiB (v0.21)**

- A mount point's quota settings have three independent switches: **count each person** (ZFS userquota, the files each uid owns), **count project groups** (groupquota, limited by the project's own quota) and **count user groups** (groupquota, each person's own group). What is not counted the portal neither reads nor sets; what is on the NAS stays as it is. A team admin changes them on the Quota page.
- A ZFS group quota counts every file with that gid in the dataset; a user group's gid is the user's primary group, so home and old folders count too. A dataset of homes usually counts people only; one of managed storage counts project groups and user groups. The portal does not know which dataset holds what: that is configuration.
- **A user group gets 100 GiB by default**: when a user is made (by hand, by a registration or an import) the database gives their own group 100 GiB. **Only a team admin changes it** (on the group's page), not the user, so that nobody gives themselves room without limit.
- A project group's default stays **1 TiB** (1 TB prefilled when it is created or approved).

**The usage page, and the dataset as a whole (v0.24)**

- **Where**: in the sidebar, every team has two items below it, "Project groups" and "Usage & quotas"; they are tabs of the team's page too. With three teams or fewer all are open, otherwise only the one being looked at.
- **What it lists**: one part per mount point. On the mount point's own line, to the right, the dataset as a whole: used, size (used + available), available, and how much of it snapshots hold (on that line since v0.25). Below, each user (where users are counted) and each group, with usage and limit, largest first. Mount points without a dataset, or with quotas off, are listed too, saying that usage cannot be read there.
- **Who sees what**:
  - Groups follow the list of groups in §2.9: a private one only for its members and whoever manages or decides on groups.
  - Other people's user groups are folded away until asked for; one's own always shows.
  - Users: a team admin sees all of them, anybody else only themselves.
  - The figures for the dataset as a whole are for everybody.
- **The rest**: a team admin also sees what the listed rows add up to, and the rest of what the dataset uses after snapshots and that sum. The rest is files of uids / gids that are none of the listed ones, such as root or old gids the portal no longer has.
- **Cost**:
  - The page reads the numbers last reported from the database and never touches the NAS, however many people open it.
  - The report itself is `zfs get userused@… / groupused@…`: ZFS keeps the usage of every uid / gid at all times, so reading it scans no files, and a few hundred ids take one ssh.
  - The dataset as a whole is `zfs get used,available,usedbysnapshots`, plain properties that need nothing delegated; one more ssh per dataset every 5 minutes.
  - The report gains `space`; when an older agent leaves it out, the last numbers stay.

**Pages, folding, and the project's page (v0.26)**

- **Pages**: the usage page no longer loads every row at once. It first gets a summary of each mount point (how many rows are seen, and what they add up to); a list shows 50 rows a page, largest first, turned with "Previous / Next". With more than 10 there is a search box, for a name or a uid / gid as such. Other people's user groups are listed only when asked for, filtered on the server. However many projects there are, only one page goes out at a time.
- **Folding**: every mount point folds away under its title, leaving the address and the dataset as a whole. What is folded is remembered on this browser (localStorage), and a folded mount point loads no rows.
- **Sums**: "what the listed rows add up to" and "the rest" are worked out by the server in the summary.
- **The Quota settings page** pages the same way. Before switching to "enforce", how many are already above the default is counted by the server (`above`), so no list has to reach the browser whole.
- **The project's page**: a project group's page (and a user group's) gains "Usage & quota": one row per mount point that counts it, with usage, limit, where the limit comes from (set for it on this mount point, the project's quota, or the mount point's default) and when it was reported.
- **Cost**: each request still works out the whole list from the database on the server and then takes one page of it; a few thousand groups take milliseconds, and only one page travels to the browser and gets drawn.

---

## 11. Resources: Servers and GPUs of the Compute Nodes (v0.27; claims since v0.28; cards on the web since v0.29; team-everyone a group since v0.31; plans since v0.33)

A compute node has two kinds of resources: the **server** (logging in) and its **GPUs** (seen in a container). Both go by **plans**: a group (a project group, a person's own user group or team-everyone) has some plans, each some servers and some of their GPUs for a time, or with no end; what the group has now is all of its active plans together. Identities (§2.11) are checked on top. The portal does not touch containers: it hands the rules to `portal-agent` on the node, the agent works out what everybody may use right now and writes it into local files, and whatever starts containers (code-server-hub) reads them and decides when to restart a container. Who may log in where goes to the nodes with the account snapshot (§2.8).

### 11.1 Nodes, GPUs and who gets them

- **A node is a machine token** (§6.1): every node already has its own token, named after the host. The node (`nodes`) is made the first time its token reports, and belongs to the token's team. Which identity it belongs to is an org-level setting (§2.11).
- **A new node is team-everyone's first** (v0.28): when it first reports, the team's team-everyone (invariant 10) gets a plan with no end: its server and every GPU it reported, which is what the default `shared` used to be. To give it to some people only, edit team-everyone's plan to take those GPUs out, or end it (§11.2). A GPU that shows up later (a card swap, say) is nobody's until it is allocated. Since v0.32 every team has its team-everyone from the start; in one without (an older team nobody named one for) a new node is nobody's, and nobody logs in until it is allocated.
- **A machine installed again**: a new token that reports the hostname of a node of the team takes that node over, with its identities and plans.
- **Report first, sync later**: `portal-agent report` tells the portal the hostname and GPUs and syncs nothing. Once the node is in the portal its identity and plans can be set before accounts are synced, so nobody logs in before that.
- **The list of machines**: the team's Servers tab lists every node with its docker / sudo (§2.8).
- **The agent reports** (`POST /sync/v1/node`): `portal-agent follow` reports the hostname and the GPUs `nvidia-smi` sees (UUID, index, model, memory). It sends them when they change, and once an hour as a heartbeat. When `nvidia-smi` fails nothing is sent, rather than a node without GPUs.
- **GPUs are known by UUID**: the index can change after a reboot or a card swap; the UUID does not. The web shows the index. A GPU missing from the report is marked absent, and its past plans are kept.
- **Who gets what** (checked twice):
  - **Logging in to a node**: a member of the holder of an active plan with the node among its servers (a plan with one of its GPUs always has it), **and** fitting the node's identity.
  - **Seeing a GPU in a container**: a member of the holder of an active plan with that GPU, **and** fitting the GPU's identity (its own, or the node's).
  - Members of a holder: for a person's own group, that person; for any other group, its members, which for team-everyone is everybody of the team.
  - A locked user gets nothing. Whoever may not log in has their account synced all the same, locked on that node.
- **Identity** (§2.11): a node can belong to an identity, and its GPUs follow it unless a GPU is given its own.
- **What one sees**: nodes and GPUs go by identity; whoever does not fit does not see them, team admins included (the org admin sees all). A plan shows as soon as some of it can be seen, with just the servers and GPUs one sees; a server for logging in only, when the node's identity fits.
- **No more node modes** (v0.28): the per-node `shared` / `mixed` / `reserved` are gone. Migrating made `shared` and `mixed` a claim of team-everyone on the server and all GPUs with no end, and `reserved` one on the server only; everybody has what they had, and no container restarts for it.
- **Who may change identities** (the node's, a single GPU's): the org admin, and team admins of the node's team who hold that identity.
  - A single GPU: the team admin must hold the GPU's current identity; a GPU with no identity can be changed by any team admin of that team.
  - The node's identity: the team admin must be able to see every GPU on the node, since the change touches all of them.
  - When changing an identity, a team admin can only pick one they hold, or none. Picking one they do not hold would hand the resource to an identity they are not in, which they could then neither see nor undo; that is for the org admin.
  - Model, memory and UUID come from the agent and cannot be changed.
  - Every change is audited.

### 11.2 Plans: asking, editing and allocating (v0.33)

- **A plan** is "this holder, what it is for, a start (now by default), an end (two days on by default, or none), these servers, these of their GPUs". Ticking a GPU brings its server; a server with none of its GPUs ticked is for logging in only. A holder may have several plans, and **what it has now is all of its active plans together**.
- **A holder** is a group, all by the same rules: its managers (owner, admins, team admins) and members given "ask for plans" (§3) add, edit, withdraw and end plans, and so does whoever approves, in force at once. Three kinds are usual:
  - **A project group**.
  - **A person's own user group**: for one person alone. The person may ask; whoever approves allocates on the user's page or their group's page.
  - **team-everyone** (invariant 10): the special group made with the team, with everybody of the team in it. Its plans are what everybody shares; to give a GPU to some project alone, edit team-everyone's plan to take it out first. Its owner is root and it has no admins, so team admins and whoever approves look after it.
- **Adding**: the person asking must fit the identity of those GPUs (for a server for logging in only: the node's). It can start now or later; a start up to 10 minutes in the past counts as now. Sending it goes by the team's **request rules** (below). **Anybody may ask for no end**: the days item counts it on neither side, so it is never turned down for being too long and never goes through on its own.
  - A plan keeps its **requester** (`requested_by`, the account that sent it). Plans of one project may have different requesters; who may use it follows the holder, and the requester only matters to the rules' "GPUs in the requester's name".
- **Whoever approves is in force at once**: with `gpus.approve`, adding or editing any plan takes effect on the spot, whatever the request rules say.
  - That is how a service gets its GPUs: a service running on the node (an ASR or a TTS in docker, say) belongs to a project (lab-admin, say); its GPUs are taken out of team-everyone's plan, and the project gets a plan with them and no end.
  - No end is stored as 9999-12-31 23:59:59 UTC (`end_at` = 253402300799): overlap checks, reminders and agents of any version take it as an end that never comes; the API says `null`.
- **Editing**: a plan changes in place.
  - One that waits for approval just changes, and goes by the request rules again.
  - One that is approved: **taking away is in force at once** (an earlier end, fewer servers or GPUs, a later start, and its tags); **more goes by the request rules** (more servers or GPUs, a later end, an earlier start): turned down, nothing is kept and the plan stays; otherwise it is stored as a change (`change_of` points at the plan, and it holds the whole plan as asked for), which takes the plan's place at once when approved on its own, and **the plan goes on as it is** while it waits; approving puts the change in the plan's place, rejecting leaves the plan as it is. Editing again replaces a change that still waits.
  - Whoever edits it, a plan stays its requester's.
  - A plan that has started keeps its start. What the editor does not see of it (servers or GPUs of an identity they lack) stays as it is.
  - What it is for can change any time, at once.
- **Overlaps**: only on GPUs; everybody logs into a server together anyway. A GPU may have several holders at overlapping times: technically a GPU is not exclusive, but usually it needs to be, so whoever approves decides.
  - The plan dialog lists the plans it would overlap as it is filled in (which holder, which GPUs, when); the to-do list shows them for every plan and change too, with how many people each holder is.
  - Approving lets them share; it takes nothing from anybody.
  - **How the request rules count overlaps**: approved plans of other holders only (pending ones do not count), team-everyone's too. Otherwise, while a project has GPU 3, a short request for GPU 3 within the threshold would go through by itself and get in that project's way.
- **Request rules** (v0.34, `teams.gpu_rules`): team admins tick them on the Servers & GPUs tab. Each item is a number about what is asked for against a limit; some are only ticked or not (limit 0).
  - In this order:
    1. Over the limit of any ticked **reject item**: turned down on the spot, nothing is kept.
    2. Else within the limit of every ticked **accept item** (at least one ticked): approved on its own.
    3. Else it waits for approval.
  - Reject items: longer than N days; for somebody's own group (user group); overlaps a plan of others that does not share; more than N GPUs; more than N GPUs in the requester's name.
  - Accept items: at most N days; at most N GPUs; at most N GPUs in the requester's name; overlaps no approved plan of others; no GPU that requires review.
  - **Days** count from now (a later end of a plan that has started counts what is left). A plan with no end is on neither side: never turned down for it, never approved on its own.
  - **GPUs in the requester's name**: the GPUs asked for, and those of the requester's other approved plans at the same time (overlapping it), each GPU once. It stops "many small plans, each just within approving on its own": what one person gets without review has a ceiling. Different requesters of one project count separately.
  - New plans, edits of a waiting plan, and more for an approved one go by the rules; taking away and whatever whoever approves does do not.
  - **Known before sending**: as the plan dialog is filled in, the server runs the same judgement without keeping anything (`POST …/check`), and the bottom of the dialog says whether it would go through on its own, wait (missing which items) or be turned down (over which items); the send button is off while it would be turned down. Sending judges again; turned down, the answer is 409 with the items it is over.
  - Migration 0032 turns each team's settings into the items that do the same: "longest plan" into "longer than N days", a threshold for approving on its own into "at most N days, at most N GPUs, overlaps no approved plan of others". A new team turns down longer than 14 days and approves nothing on its own.
- **Tags** (v0.34): what the request rules count may carry tags. The tags are a list in the program (`tag::TAGS` in `portal-core`), each saying what it goes on, who puts it there and what it means; the data keeps a JSON array per thing (`gpus.tags`, `gpu_requests.tags`). The pages show the list the server gives, so a new tag is one more entry (and one more item for the rules to use it). There are two so far:
  - **Shareable** (`shareable`, on plans): the holder's managers tick it in the plan dialog; unticked by default. When others ask for the same GPU at the same time, "overlaps a plan of others that does not share" leaves it out, so the other items decide (usually: it waits) instead of turning them down. It only matters when others ask; plans whoever approves adds are not held to the rules. Changing it is in force at once.
  - **Review required** (`require-review`, on GPUs): whoever may change a GPU's settings ticks it in the server's "identities and tags" dialog. Asking for that GPU, "no GPU that requires review" does not hold, so somebody always looks.
- **States**: pending → approved (not started, "scheduled" on the pages) → active → ended; also rejected, withdrawn (while pending) and ended early (by the holder's managers or whoever approves). Starting and ending happen when the time comes; the database only stores "approved", active and ended follow from the time. A change has its own pending / rejected.
- **Logging in follows the time**: when a plan starts or ends, who may log in changes. Once a minute the server notes plans that just started or ended (`started_seen`, `ended_seen`), which moves the team's serial, and the nodes lock and unlock accounts at their next sync.
- **Approval**: the permission `gpus.approve` (§3.1). Team admins have it; it can be bound to reviewers or a role of its own. Deciding takes seeing the whole plan or change (fitting the identity of all its servers and GPUs).
- **The members of a holder share** its servers and GPUs and work out among themselves who uses which.
- **Deleting the project group**: refused while it has approved plans that have not ended (§2.5).
- **Before v0.33 these were "claims"**: one server each, not edited but extended (a pending request pointing at the original with the new end only), with GPUs taken back (by whoever approves; one that had started was split in two) and released. Migration 0030 makes each claim a plan with its one server, and a request to extend a change (the original's start, servers and GPUs, the end asked for); nobody's access changes.

### 11.3 On the node: portal-agent and code-server-hub

The portal does not give a node "what everybody has now" but **the rules and the data** (`AccessPlan`, `GET /sync/v1/access`):

- every user of the team who is not locked, and those who are;
- the identities used, with their members (usernames) and when each membership ends;
- the mode, always `reserved` (every GPU goes by plans; agents of any version read it so), and each GPU's UUID, index and identity;
- approved plans with GPUs on this node that have not ended: those GPUs (its GPUs on its other servers are theirs), start, end, the holder's members;
- the team's mount points with their identities (§2.11).

What everybody has at a given moment is worked out in `portal-types` (`AccessPlan::gpus_at`): the portal's pages and the agent on the node use the same code.

```
The GPUs person u has at time t:
  GPUs of active plans: t within the time, u a member of the holder, u fitting that GPU's identity
  a locked user: none
Whether u may log in to node n (machines[n].only in the account snapshot, worked out by the server):
  an active plan with n among its servers at t, u a member of its holder, u fitting the node's identity
  every user of the team may (held by team-everyone and the node has no identity, say): no only, which means the same
```

**portal-agent** (`follow`, the sync service already running on every node):

- After every long poll (at most 25 seconds): reports the node when due, fetches the plan with `If-None-Match` (304 when unchanged), works out "now" from the last plan, and rewrites the two files atomically when they changed. So a plan takes effect within half a minute of its start or end. `/sync/v1/watch` gained an `access` parameter: a changed plan wakes the long poll.
- The plan is kept in the agent's state directory, and **while the portal cannot be reached the agent keeps using the last one**: approved plans start and end on time; new approvals wait until it is back.
- `portal-agent sync` (the 15-minute safety net) does it too.
- The agent never touches containers.

**`/var/lib/account-agent/gpus.json`** (readable by root only):

```
{"version": 3,
 "users": {"alice": ["0", "1"], "bob": [], …},
 "gpus": [{"index": 0, "uuid": "GPU-…"}, …]}
```

- Every user of the team is listed; locked ones with none; a user not listed is not the portal's (a local account of the node, say).
- GPUs by their **index** on this node, with a table of index and UUID.
- Not written while the plan has no GPUs (no GPUs here, or the node could not report them yet): an empty list for everybody would take GPUs away.
- `version` goes up whenever the content changes.

**code-server-hub**: through the hooks it already has (`/etc/code-server-hub/conf_gpu.py`); the hub's code is not changed. The portal's `conf_gpu.py` (`deploy/code-server-hub-conf_gpu.py` in the repo, served as `/install/code-server-hub/conf_gpu.py`):

- `get_gpus(user)`: reads `gpus.json`. Listed people get what it says; those not listed keep what they had (`util/gpuuser.json`, or every GPU); before there is a file, the hub's mirror, then the old policy.
- **GPUs are named as the node's NVIDIA CDI spec names them**: newer `nvidia-ctk` by index, older ones (1.13, say) only by UUID. `conf_gpu.py` reads the hub's `nvidia-cdi.json` and uses the index when there is one, otherwise the UUID. So team-everyone's plans give exactly the GPUs `"all"` gave, and taking over restarts no container as "GPUs taken away".
- `watch_gpus(hub)`: looks at the file every 2 seconds and, when it changed, hands it to `cshub-policy-watch` (`hub.snapshot`), which works it out again and restarts as `restart_policy` says.
- `restart_policy` (since v0.33): **any change of GPUs** (more or fewer), and mounts taken away, restart the container after five minutes of grace (to save a checkpoint; the hub tells the user). A container only sees the GPUs it started with, so GPUs given while it runs stayed unseen until its next start (additions used to restart nothing, and people thought they had not got them). A user's very first allocation restarts nothing. A new rule only applies to changes after it: the hub decides at the moment the allocation changes.
- **Groups count as allocation too** (v0.38): a container maps the groups its user was in when it started: the hub's precreate hook (`podman_idmap_hook.py`) rebuilds the gid map from them at every start. So the hub counts the groups the container maps in the allocation: those inside `passthrough_ranges` (gid 1000 and up), not system groups like sudo. `cshub-policy-watch` looks at `/etc/group` and `/etc/passwd` every 2 seconds and works everybody out again when their content changed. `restart_policy` restarts **at once** on `gids_removed` (taken out) and after five minutes of grace, like GPUs, on `gids_added` (joined) (§2.9). An allocation from before has no groups and counts as unchanged, so updating the hub restarts nobody.
- **Installing**: the node install command (`install/node.sh`) puts it in place when the node has `/etc/code-server-hub` and no `conf_gpu.py` yet; it never overwrites one. The hub only accepts settings files and directories owned by root and not writable by group or others.

**GPUs on the host** (v0.33, `hostgpu` in `portal-agent`): outside containers too, by the plans, as inside them.

- **How**: systemd device rules (cgroup v2). Each portal user's `user-<uid>.slice` (where ssh and other logins run) gets a drop-in (`/etc/systemd/system/user-<uid>.slice.d/50-portal-gpu.conf`) that allows every device but the NVIDIA ones (listed one by one from `/proc/devices`), and of those only the GPUs the user has now (`/dev/nvidia<minor>`, the minor matched by UUID in `/proc/driver/nvidia/gpus/*/information`), with `/dev/nvidiactl` and `nvidia-uvm` once there is one. A change is followed by `systemctl daemon-reload`, which applies it to sessions already logged in too.
- **The host's JupyterHub**: all of its sessions run in the one cgroup of `jupyterhub.service`, which cannot be told apart by user, so they get no GPU (a drop-in as well).
- **Left alone**: root, local accounts the portal does not list, containers (they have rules of their own), cron jobs (not in a user's slice). The docker and sudo groups are root anyway.
- **Rules are checked when a device is opened**: more GPUs can be used at once; fewer stop new opens at once. What is open already is not touched by the rules, so every round the agent also looks at which GPUs the user's processes on the host (in their slice or the JupyterHub) **use**: one the user does not have now (taken away, or open since before there were rules) is stopped **five minutes** after the agent first sees it (the user's terminals are told first, to save a checkpoint): SIGTERM, then SIGKILL after 10 seconds. Getting it back, or stopping it, within the grace period cancels that. Their logins and other programs are not touched.
  - **"Use" means a CUDA context** (v0.36): a CUDA program opens every GPU it can see when it starts, whichever it computes on (and DataLoader workers inherit them), so the device files a process holds only point at suspects; where it computes is what `nvidia-smi --query-compute-apps` lists. `nvidia-smi` is asked only when there is a suspect; a round in which it fails starts and stops nothing. Before v0.36 only the moment a GPU was taken away counted, and processes open since before the rules were never looked at.
  - **Looking**: `portal-agent host-gpus` lists who uses a GPU the plans do not give them now, which processes, and when they are stopped; it changes nothing.
- **CUDA's numbers**: CUDA numbers the GPUs a process may open from 0, as in a container; `CUDA_VISIBLE_DEVICES` picks among those (by that number or by UUID) and cannot reach the others. `nvidia-smi` on the host lists only those too.
- **Off**: `host_gpus = false` in the node's settings; the agent removes the drop-ins it wrote.

**Mount points**: the agent writes `/var/lib/account-agent/mounts.json` the same way (where each mount point is mounted here, and which of them each person may use), see §2.11; the hub does not read it yet.

### 11.4 Web, notifications and limits

- **Servers & GPUs tab** (under each team in the sidebar, and a tab of the team page; cards since v0.29):
  - **A block per server one may see** (by identity): its own identity (the default one is not marked), **whether you may log in**, the GPU models and counts, the last report.
  - **GPU cards, two a row**: each shows the project that has it now (and until when), "shared: everybody's" (team-everyone) or that nobody holds it; those in your containers now are marked "yours now"; the next plan (pending ones too) is shown. A project the viewer may not see is "another project".
  - **Clicking a card** (v0.33): a dialog lists the plans that have it now and next (who, when, what for), and below, "Ask for it": pick yourself (your own user group), a project you own or are an admin of, or one you may ask for plans of, and a new plan opens with that server and GPU picked. Projects one is only a member of say to ask the owner or an admin. Whoever approves may pick any project or team-everyone, and allocates.
  - **A fold, "the next 14 days and every plan"**: the timeline (a row per GPU, overlapping plans stacked, solid approved, dashed pending, light team-everyone) and every plan with the server; whoever approves edits, ends, approves or rejects there.
  - The server's "identities and tags" dialog sets the identity of the server and of each GPU, and the GPUs' tags, at once (the org admin and team admins whose identities fit); a GPU's card shows its tags.
  - Team admins tick the request rules there (v0.34): two columns, reject items and accept items, with the limit beside those that have one.
- **team-everyone**: the group list and its group page mark it "team-everyone: everybody", with owner root; its members panel says everybody of the team, with nobody added or taken out by hand (the names show when unfolded); there is nothing for admins or the owner, and no delete. Team admins may change its display name, gid, visibility, quota and description (v0.32; in v0.31 the team's settings named it).
- **User groups**: the members panel says only that person, with nobody to add (v0.32).
- **The project page**, and **a person's own**, "Servers and GPUs" (v0.33): on top what it **has now** (all of its active plans together, each server with its GPUs), then every plan: what it is for, servers and GPUs, time, state, overlaps, and a change that waits (what it asks for and who asked; whoever approves approves or rejects it there, the managers may withdraw it). The owner and admins add, edit, withdraw and end plans; so does whoever approves, in force at once. Past plans fold away below. Each plan names its requester. The user's page (for team admins) has one too, for the user's own group.
  - The project page has a "may ask for plans" panel too (v0.34): whoever manages the members gives members "ask for plans" there (§3).
  - **The plan dialog** (the same for adding and editing): what it is for, the start (now by default; fixed once started), the end (two days on by default; empty for no end), then every server, ticked for logging in; a ticked server unfolds its GPUs (and folds again), of which none (logging in only) or some may be ticked, each marked with who has it now, and the server's line says what is picked. Unticking a server unticks its GPUs. The plans it would overlap show as it is filled in.
    - v0.34: each GPU is coloured for the chosen time: dark red (light red in dark mode) held by a plan of others that **does not share**, dark orange (light orange in dark mode) by one that **shares**, with who; one the project has already says so. "Shareable" may be ticked. The bottom of the dialog says what sending would do (§11.2 request rules), and the send button is off while it would be turned down.
- **To do** (§2.10): people with `gpus.approve` see pending plans and changes with their overlaps (only those they see whole), a change with the plan as it is now; identity admins see identity requests.
- **Notifications** (to whoever asked and the holder's owner, for a person's own group the person; never to whoever did it): a plan or a change approved or rejected; an allocation; a plan edited (`gpu.changed`) or ended early by somebody else; a day and an hour before the end (the server looks every minute); ended; the outcome of an identity request; an identity about to end (to the person and the identity's admins). They list each server with its GPUs.
- **Limits**: GPUs go by the plans inside containers, and on the host too, where the agent sets them (v0.33, §11.3); the docker group (§2.8) is root anyway and is not bound. Logging in itself is limited by plans (accounts are locked on nodes they may not log into).

```
GET    /teams/{team}/nodes                       # the nodes one may see: {nodes: [{id, hostname, seen_at, identity, may_edit,
                                                 #   gpus: [{id, uuid, index, model, memory_mb, present, identity, own_identity, may_edit, tags}]}],
                                                 #   rules: {reject: {item: limit}, accept: {…}}, rule_items: {reject: [item], accept: [item]},
                                                 #   tags: [{name, on: plan|gpu, set_by: holder|admin, label: {zh, en}, about: {zh, en}}]} (v0.34)
PATCH  /nodes/{n}                                # {identity}: org admin, or a team admin who sees the whole node (§11.1)
PATCH  /gpus/{g}                                 # {identity?, tags?}: org admin, or a team admin who holds the GPU's identity; identity null = follow the node
GET    /nodes/{n}/schedule?from=&to=             # {from, to, plans: [...], now: {username: [uuid]}, you: {username, login, gpus: [uuid]} | null}:
                                                 #   now and 14 days on by default; what one may see. you: whether the viewer's own user in the team
                                                 #   may log in now and which GPUs it has; null without a user there
PUT    /teams/{team}/gpu-settings                # the request rules (v0.34): {reject: {days: 28, personal: 0, unshared_conflicts: 0, gpus, requester_gpus},
                                                 #   accept: {days, gpus, requester_gpus, conflicts: 0, review_gpus: 0}}, the ticked ones only: team admin
GET    /groups/{g}/plans                         # a project's or a person's plans (v0.33): [{id, holder, servers: [{id, hostname}],
                                                 #   gpus: [{id, node, hostname, index}] (those one sees; a server without GPUs = log in only),
                                                 #   start_at, end_at (null: no end), purpose, tags, status, reason, requested_by,
                                                 #   state: pending|scheduled|active|ended|rejected|withdrawn|released,
                                                 #   change: the change that waits (the same shape) | null,
                                                 #   overlaps: [{id, holder, gpus: [{hostname, index}], people, start_at, end_at, state}]}]
                                                 #   holder: {kind: group, id, label, personal, everyone} | {kind: hidden} (everyone: the team's team-everyone, for display only)
                                                 #   a change has change_of (the plan's id); on the to-do list also plan (the plan as it is now)
POST   /groups/{g}/plans                         # {servers: [id], gpus: [id], start_at, end_at?, purpose, tags?}: a GPU's server comes along;
                                                 #   the project's owner, admins, members given "ask for plans", or the person for their own: by the
                                                 #   request rules turned down (409), through on its own, or waiting; whoever approves: in force at once.
                                                 #   Answers {id, status, start_at, end_at}
POST   /groups/{g}/plans/check                   # the same body, nothing kept: {outcome: in_force|accept|review|reject, items: [{measure, limit, value}]} (v0.34)
PATCH  /plans/{p}                                # {servers?, gpus?, start_at?, end_at? (null: no end), purpose?, tags?}:
                                                 #   answers {id, status, change: {id, status} | null}; change: more than it had, waiting for approval
POST   /plans/{p}/check                          # the same body, nothing kept: outcome may also be unchanged (v0.34)
PUT    /groups/{g}/planners                      # {users: [username]}: the members given "ask for plans" (v0.34); a group's JSON has planners, /me plans_of
POST   /plans/{p}/approve                        # gpus.approve; a plan or a change
POST   /plans/{p}/reject                         # {reason?}
POST   /plans/{p}/withdraw                       # a pending plan or change: whoever asked, the holder's managers
POST   /plans/{p}/end                            # approved and not ended: the holder's managers or whoever approves; one not started is called off
# a team's JSON has everyone_group (read only, §2.4 invariant 10); v0.31's PATCH /teams/{team} {everyone_group} is gone in v0.32.
# v0.33 drops /groups/{g}/gpu-requests and /gpu-requests/{r}/{extend,take-back,release,…} for the plans above
GET    /me/todo                                  # gains the kinds identity and gpu
GET    /sync/v1/access                           # the node's AccessPlan; ETag, ?wait= long poll
GET    /sync/v1/watch?accounts=&nodes=&access=   # gains access: the plan's tag
POST   /sync/v1/node                             # the agent reports: {hostname, gpus: [{uuid, index, model, memory_mb}]}
GET    /install/code-server-hub/conf_gpu.py      # the portal's conf_gpu.py

CREATE TABLE nodes (id INTEGER PRIMARY KEY,
                    team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
                    token_id INTEGER NOT NULL UNIQUE REFERENCES machine_tokens(id) ON DELETE CASCADE,
                    hostname TEXT NOT NULL, seen_at INTEGER,
                    identity_id INTEGER REFERENCES identities(id) ON DELETE RESTRICT) STRICT;   -- gpu_mode gone in v0.28
CREATE TABLE gpus (id INTEGER PRIMARY KEY, node_id INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                   uuid TEXT NOT NULL UNIQUE, idx INTEGER NOT NULL, model TEXT NOT NULL DEFAULT '',
                   memory_mb INTEGER NOT NULL DEFAULT 0, present INTEGER NOT NULL DEFAULT 1,
                   identity_id INTEGER REFERENCES identities(id) ON DELETE RESTRICT) STRICT;   -- NULL: follow the node
CREATE TABLE gpu_requests (id INTEGER PRIMARY KEY,     -- plans (v0.33; claims before), and changes that wait
                           team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
                           group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,  -- live ones block in the service; before v0.31 NULL was team-everyone
                           nodes TEXT NOT NULL,                -- JSON array of nodes.id: the servers, never empty (node_id before v0.33)
                           gpus TEXT NOT NULL,                 -- JSON array of gpus.id, each on one of the nodes
                           start_at INTEGER NOT NULL, end_at INTEGER NOT NULL,   -- 253402300799: no end
                           purpose TEXT NOT NULL DEFAULT '',
                           status TEXT NOT NULL DEFAULT 'pending'
                                  CHECK (status IN ('pending','approved','rejected','withdrawn','released')),
                           change_of INTEGER REFERENCES gpu_requests(id) ON DELETE CASCADE,  -- a change: the whole plan as asked for (extends, for extending, before v0.33)
                           requested_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
                           decided_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
                           reason TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL,
                           decided_at INTEGER, released_at INTEGER,
                           told INTEGER NOT NULL DEFAULT 0,    -- reminders sent: 1 a day before, 2 an hour before, 3 ended
                           started_seen INTEGER, ended_seen INTEGER,   -- when the server noted the start / end (moves the serial)
                           CHECK (end_at > start_at)) STRICT;
-- an approved plan added, changed (servers, GPUs, time) or deleted, or noted as started / ended, moves the team's serial (logging in is in the account snapshot)
ALTER TABLE teams ADD COLUMN gpu_rules TEXT NOT NULL DEFAULT '{"reject":{"days":14},"accept":{}}';   -- request rules (v0.34; for gpu_max_days, gpu_auto_*)
ALTER TABLE gpus ADD COLUMN tags TEXT NOT NULL DEFAULT '[]';            -- tags (v0.34)
ALTER TABLE gpu_requests ADD COLUMN tags TEXT NOT NULL DEFAULT '[]';
CREATE TABLE group_entitlements (group_id, user_id, entitlement CHECK (entitlement IN ('plans')),   -- v0.34
                                 PRIMARY KEY (group_id, user_id, entitlement),
                                 FOREIGN KEY (group_id, user_id) REFERENCES group_members ON DELETE CASCADE) STRICT;
ALTER TABLE teams ADD COLUMN everyone_group_id INTEGER REFERENCES groups(id) ON DELETE SET NULL;   -- team-everyone (v0.31, invariant 10)
```

### 11.5 In what order

1. **Identities** (§2.11): done.
2. **Nodes and GPUs**: done; code-server-hub reads them.
3. **Isolating mount points by identity** (§2.11): the portal's side is done (visibility on the web, the agent's `mounts.json`); permissions on the NAS and the hub's `conf_storage.py` are not.
4. **Claims instead of node modes** (v0.28, §11.1, §11.2): done.
5. **GPU cards on the web** (v0.29, §11.4): done.
6. **team-everyone a group** (v0.31, §2.4 invariant 10): done. The claims that had `group_id` NULL are pointed at a new team-everyone group by hand when deploying; there is no migration for it. v0.32 makes it a special group (as a user group: members, admins and owner locked, never deleted), made with the team; migration 0029 only adds triggers, and an existing team keeps the one named by hand in v0.31. Nobody is added to a user group any more either: prod has one such row (somebody added themselves to their own user group), deleted by hand when deploying.
7. **Plans instead of claims** (v0.33, §11.2, §11.4): done. A plan may have several servers and is edited; taking away is at once, more waits for approval; anybody may ask for no end, which always waits. Migration 0030 makes each claim a plan.
8. **Limiting direct GPU use on hosts** (v0.33, §11.3): done; the host goes by the plans too, and five minutes after a GPU is taken away what still uses it there is stopped. Since v0.36 the same goes for anything using a GPU its user does not have, open since before the rules too, judged by CUDA contexts rather than open device files.
9. **Request rules, tags and "ask for plans"** (v0.34, §3, §11.2, §11.4): done. The longest plan and the threshold for approving on its own become ticked reject and accept items, with "GPUs in the requester's name" added; plans may be tagged shareable and GPUs review required; the plan dialog shows what sending would do before it is sent; owners and admins may give members "ask for plans". Migration 0032 turns each team's settings into the items that do the same.

---

## 12. Future Work (recorded, not planned)

- Event push (long-poll / webhook) instead of polling; a live NSS/PAM backend
  (SSSD-style).
- Per-host group filtering, sudoers export, snapshot signing (server signs with
  a private key, client verifies).
- libSQL embedded replicas for multi-site reads.
- A per-team `posix_hash_scheme` fallback switch (generate `$6$` instead) for
  legacy machines without yescrypt (CentOS 7 / musl).
- Different access for several groups on one directory: needs ACLs, or node-side enforcement with an eBPF LSM (single identity on the NAS).
- Turning `portal_nfs` (§10.7) into a filesystem-agnostic stacking filesystem, so the same rules can apply to storage other than NFS.
