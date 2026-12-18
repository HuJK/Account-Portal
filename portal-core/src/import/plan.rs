//! Classification of pasted text into a plan (DESIGN §5.2, §5.4, §5.5; work items IMP-03,
//! IMP-04, IMP-05). Pure: the team's current state comes in as a [`TeamView`], the plan
//! goes out in two halves. [`ImportPlan`] is what the client sees and never holds a hash;
//! [`Op`] is what `commit` executes. Preview and commit both call [`plan`], so a decision
//! sent back always refers to the same classification.

use std::collections::{BTreeMap, BTreeSet};

use portal_types::import::*;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::passwd::{self, GroupLine, PasswdLine, ShadowLine};
use super::sheet::{blank_like, default_field, phone_lost_leading_zero, split_rows, SheetField};
use super::{check_limits, normalize};
use crate::error::{DomainError, Result};
use crate::vo::{check_passwd_path, check_text, CryptHash, HashScheme, RangeSet, Uid, Username};

/// A user of the team as the planner needs to see it.
#[derive(Debug, Clone, Default)]
pub struct ExistingUser {
    pub username: String,
    pub uid: u32,
    pub gid: u32,
    pub full_name: String,
    pub student_id: String,
    pub email: String,
    pub phone: String,
    pub extra: Value,
    pub admin_extra: Value,
    pub home: Option<String>,
    pub shell: Option<String>,
    pub has_password: bool,
    pub locked: bool,
    /// Login of the linked account, if any.
    pub account: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ExistingGroup {
    pub name: String,
    pub gid: u32,
    pub user_group: bool,
}

/// What the planner needs to know about the team's current state.
#[derive(Debug, Clone, Default)]
pub struct TeamView {
    pub serial: u64,
    pub ranges: RangeSet,
    pub home_pattern: String,
    pub default_shell: String,
    pub users: Vec<ExistingUser>,
    pub groups: Vec<ExistingGroup>,
    /// Every account login of the portal, lower case.
    pub logins: BTreeSet<String>,
}

/// Profile values a sheet row brings. Empty cells are absent, so they never overwrite.
#[derive(Debug, Clone, Default)]
pub struct SheetValues {
    pub full_name: Option<String>,
    pub student_id: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub extra: Map<String, Value>,
    pub admin_extra: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct UserOp {
    pub username: String,
    pub existing: bool,
    /// Posix: the uid on the old machine. Sheet: `None` (assigned at commit).
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// Posix only. `CryptHash::none()` when the old machine had no usable password.
    pub hash: Option<CryptHash>,
    /// The old machine had the password locked (`!` in front of a hash).
    pub locked: bool,
    pub changed_at: Option<i64>,
    /// `None` = the team default.
    pub home: Option<String>,
    pub shell: Option<String>,
    /// Posix: the name in GECOS.
    pub gecos_name: Option<String>,
    pub values: SheetValues,
    /// (login, display name) of an account to create and link.
    pub account: Option<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct GroupOp {
    pub name: String,
    pub gid: u32,
    pub members: Vec<String>,
    pub existing: bool,
}

#[derive(Debug, Clone)]
pub enum Op {
    User(Box<UserOp>),
    Group(GroupOp),
}

pub struct Plan {
    pub public: ImportPlan,
    pub ops: BTreeMap<String, Op>,
}

impl Plan {
    pub fn item(&self, id: &str) -> Option<&ImportItem> {
        self.public.items.iter().find(|i| i.id == id)
    }
}

fn blank_item(id: String, kind: ItemKind) -> ImportItem {
    ImportItem {
        id,
        kind,
        username: None,
        uid: None,
        gid: None,
        full_name: None,
        members: Vec::new(),
        creates_account: false,
        classification: Classification::New,
        selectable: false,
        action: ItemAction::Skip,
        options: Vec::new(),
        hash: None,
        diff: Vec::new(),
        problems: Vec::new(),
        exclusive_with: Vec::new(),
    }
}

fn classify(item: &mut ImportItem, class: Classification, action: ItemAction, options: Vec<ItemAction>) {
    item.classification = class;
    item.action = action;
    item.selectable = options.iter().any(|o| *o != ItemAction::Skip);
    item.options = options;
}

fn diff(field: &str, old: impl Into<Option<String>>, new: impl Into<Option<String>>) -> FieldDiff {
    FieldDiff {
        field: field.into(),
        old: old.into(),
        new: new.into(),
    }
}

/// `sha256:` over everything the classification depends on (DESIGN §5.3): the source, the
/// normalized text, the column map, the target and the team's serial.
pub fn digest(input: &ImportInput, serial: u64) -> String {
    let mut h = Sha256::new();
    let mut feed = |part: &str| {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    };
    match input {
        ImportInput::Posix {
            passwd,
            shadow,
            group,
            target,
        } => {
            feed("posix");
            feed(&normalize(passwd));
            feed(&normalize(shadow));
            feed(&normalize(group));
            feed(&format!("{target:?}"));
        }
        ImportInput::Sheet {
            sheet,
            columns,
            uid_column,
            target,
        } => {
            feed("sheet");
            feed(&normalize(sheet));
            for (k, v) in columns {
                feed(k);
                feed(v);
            }
            feed(&format!("{uid_column:?}"));
            feed(&format!("{target:?}"));
        }
    }
    feed(&serial.to_string());
    let sum = h.finalize();
    let mut out = String::from("sha256:");
    for b in sum {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn plan(input: &ImportInput, team: &TeamView) -> Result<Plan> {
    let mut plan = match input {
        ImportInput::Posix {
            passwd,
            shadow,
            group,
            target,
        } => {
            check_limits(&[passwd, shadow, group])?;
            posix(&normalize(passwd), &normalize(shadow), &normalize(group), *target, team)
        }
        ImportInput::Sheet {
            sheet,
            columns,
            uid_column,
            target,
        } => {
            check_limits(&[sheet])?;
            sheet_plan(&normalize(sheet), columns, uid_column.as_deref(), *target, team)?
        }
    };
    plan.public.plan_digest = digest(input, team.serial);
    Ok(plan)
}

/// Ids taken by users and groups of the team; uids and gids share one space (§2.3).
fn ids_in_use(team: &TeamView) -> BTreeSet<u32> {
    let mut ids: BTreeSet<u32> = team.users.iter().map(|u| u.uid).collect();
    ids.extend(team.groups.iter().map(|g| g.gid));
    ids
}

/// The account part of a row whose target is `account_and_user` (§5.2 point 7). A login
/// that exists already is not taken over: binding somebody's account because the names
/// match would hand that person the user.
fn account_for(
    target: ImportTarget,
    team: &TeamView,
    username: &str,
    existing: Option<&ExistingUser>,
    display: &str,
    item: &mut ImportItem,
) -> Option<(String, String)> {
    if target != ImportTarget::AccountAndUser || existing.is_some_and(|u| u.account.is_some()) {
        return None;
    }
    let login = username.to_lowercase();
    if team.logins.contains(&login) {
        item.problems.push(format!(
            "portal 帳號 {login} 已存在：這一列不建立也不綁定帳號，需要時到 user 頁手動綁定"
        ));
        return None;
    }
    item.creates_account = true;
    let display = if display.is_empty() { username } else { display };
    Some((login, display.to_string()))
}

// ---- passwd / shadow / group -------------------------------------------------------------

/// Hash, locked, and a note for the preview, from what the old machine had (§5.2 point 5).
/// No password is not the same as locked: such a user can still log in with a key.
fn read_hash(raw: Option<&str>) -> std::result::Result<(CryptHash, bool, Option<String>), String> {
    let none = || {
        Ok((
            CryptHash::none(),
            false,
            Some("沒有密碼：只能用 ssh key 登入，或之後重設密碼".into()),
        ))
    };
    let Some(raw) = raw else { return none() };
    if raw.is_empty() || raw.starts_with('*') || raw.trim_start_matches('!').is_empty() {
        return none();
    }
    let (body, locked) = match raw.strip_prefix('!') {
        Some(rest) => (rest.trim_start_matches('!'), true),
        None => (raw, false),
    };
    let hash = CryptHash::parse(body).map_err(|_| "hash 含不合法的字元".to_string())?;
    let note = match hash.scheme() {
        Some(HashScheme::Md5Legacy) => Some("MD5 hash 很弱，portal 不接受用它登入；建議匯入後重設密碼".into()),
        None => Some("認不得的 hash 格式，節點可能無法用它驗證".into()),
        _ if locked => Some("舊機器上這個帳號是鎖定的：匯入後維持鎖定".into()),
        _ => None,
    };
    Ok((hash, locked, note))
}

fn hash_info(hash: &CryptHash, locked: bool) -> HashInfo {
    HashInfo {
        scheme: hash.scheme().map(|s| format!("{s:?}").to_lowercase()),
        locked: locked || hash.is_locked(),
    }
}

fn posix(passwd_text: &str, shadow_text: &str, group_text: &str, target: ImportTarget, team: &TeamView) -> Plan {
    let (mut pw, mut errors) = passwd::parse(passwd_text);
    let (mut sh, e2) = passwd::parse_shadow(shadow_text);
    let (mut gr, e3) = passwd::parse_group(group_text);
    errors.extend(e2);
    errors.extend(e3);

    // Names that differ only in capitals are lowered in all three files alike, so that the
    // shadow line and the group memberships still find their user (§5.2). passwd's own home
    // field keeps the original spelling.
    let lower = |name: &mut String| {
        if let Some(l) = lowered(name) {
            *name = l;
        }
    };
    let mut renamed_users = BTreeMap::new();
    for p in &mut pw {
        let before = p.username.clone();
        lower(&mut p.username);
        if before != p.username {
            renamed_users.insert(p.line, before);
        }
    }
    for s in &mut sh {
        lower(&mut s.username);
    }
    let mut renamed_groups = BTreeMap::new();
    for g in &mut gr {
        let before = g.name.clone();
        lower(&mut g.name);
        if before != g.name {
            renamed_groups.insert(g.line, before);
        }
        g.members.iter_mut().for_each(lower);
    }

    let mut items = Vec::new();
    let mut ops = BTreeMap::new();
    let in_use = ids_in_use(team);
    let users: BTreeMap<&str, &ExistingUser> = team.users.iter().map(|u| (u.username.as_str(), u)).collect();
    let mut shadow: BTreeMap<&str, &ShadowLine> = BTreeMap::new();
    for s in &sh {
        shadow.entry(s.username.as_str()).or_insert(s);
    }
    let batch_names: BTreeSet<&str> = pw.iter().map(|p| p.username.as_str()).collect();

    // Groups first: a user's primary gid may point at one of them.
    let mut new_gids = BTreeSet::new();
    let mut user_group_members: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen_groups = BTreeSet::new();
    for g in &gr {
        if let Some(mut item) = group_item(
            g,
            team,
            &pw,
            &users,
            &in_use,
            &mut seen_groups,
            &mut new_gids,
            &mut user_group_members,
            &mut ops,
        ) {
            if let Some(before) = renamed_groups.get(&g.line) {
                item.problems
                    .insert(0, format!("群組名稱「{before}」改成小寫「{}」", g.name));
            }
            items.push(item);
        }
    }
    let normal_gids: BTreeSet<u32> = team
        .groups
        .iter()
        .filter(|g| !g.user_group)
        .map(|g| g.gid)
        .chain(new_gids.iter().copied())
        .collect();

    let mut seen_names = BTreeSet::new();
    let mut seen_uids = BTreeSet::new();
    for p in &pw {
        let mut item = passwd_item(
            p,
            target,
            team,
            &users,
            &in_use,
            &batch_names,
            &normal_gids,
            &shadow,
            &mut user_group_members,
            &mut seen_names,
            &mut seen_uids,
            &mut ops,
        );
        if let Some(before) = renamed_users.get(&p.line) {
            item.problems.insert(
                0,
                format!(
                    "Username「{before}」改成小寫「{}」；home 照 passwd 的 {}",
                    p.username, p.home
                ),
            );
        }
        items.push(item);
    }

    for s in &sh {
        if !batch_names.contains(s.username.as_str()) {
            let mut item = blank_item(format!("shadow:{}", s.line), ItemKind::User);
            item.username = Some(s.username.clone());
            classify(&mut item, Classification::OrphanShadow, ItemAction::Skip, Vec::new());
            item.problems
                .push("passwd 裡沒有這個 user：要更新它的密碼，請連同 passwd 那一行一起貼上".into());
            items.push(item);
        }
    }

    Plan {
        public: ImportPlan {
            plan_digest: String::new(),
            items,
            parse_errors: errors,
            columns: Vec::new(),
        },
        ops,
    }
}

#[allow(clippy::too_many_arguments)]
fn group_item(
    g: &GroupLine,
    team: &TeamView,
    pw: &[PasswdLine],
    users: &BTreeMap<&str, &ExistingUser>,
    in_use: &BTreeSet<u32>,
    seen: &mut BTreeSet<String>,
    new_gids: &mut BTreeSet<u32>,
    user_group_members: &mut BTreeMap<String, Vec<String>>,
    ops: &mut BTreeMap<String, Op>,
) -> Option<ImportItem> {
    let id = format!("group:{}", g.line);
    let mut item = blank_item(id.clone(), ItemKind::Group);
    item.username = Some(g.name.clone());
    item.gid = Some(g.gid);
    item.members = g.members.clone();

    if team.ranges.contains_uid(Uid(g.gid)) {
        // gid in the uid ranges: the user group of one of the users (§5.2 point 3).
        if pw.iter().any(|p| p.username == g.name && p.uid == g.gid) {
            user_group_members.insert(g.name.clone(), g.members.clone());
            return None;
        }
        classify(
            &mut item,
            Classification::SkippedOutOfRange,
            ItemAction::Skip,
            Vec::new(),
        );
        if users.get(g.name.as_str()).is_some_and(|u| u.uid == g.gid) {
            item.problems
                .push("這是既有 user 的 user group：只有 user 自己，不能有其他成員".into());
        }
        return Some(item);
    }
    if !team.ranges.contains_gid(crate::vo::Gid(g.gid)) {
        classify(
            &mut item,
            Classification::SkippedOutOfRange,
            ItemAction::Skip,
            Vec::new(),
        );
        return Some(item);
    }
    if Username::new(g.name.clone()).is_err() {
        classify(&mut item, Classification::Invalid, ItemAction::Skip, Vec::new());
        item.problems.push("群組名稱不合規則".into());
        return Some(item);
    }
    if !seen.insert(g.name.clone()) || new_gids.contains(&g.gid) {
        classify(&mut item, Classification::Duplicate, ItemAction::Skip, Vec::new());
        item.problems.push("同一份 group 裡重複".into());
        return Some(item);
    }
    if let Some(existing) = team.groups.iter().find(|x| x.name == g.name) {
        if existing.gid == g.gid && !existing.user_group {
            classify(
                &mut item,
                Classification::Conflict,
                ItemAction::Skip,
                vec![ItemAction::Skip, ItemAction::Update],
            );
            item.problems
                .push("群組已存在：選 update 會把這一行的成員加進去，不移除現有成員".into());
            ops.insert(
                id,
                Op::Group(GroupOp {
                    name: g.name.clone(),
                    gid: g.gid,
                    members: g.members.clone(),
                    existing: true,
                }),
            );
        } else {
            classify(
                &mut item,
                Classification::Conflict,
                ItemAction::Skip,
                vec![ItemAction::Skip],
            );
            item.problems.push(format!("名稱已被 gid {} 使用", existing.gid));
        }
        return Some(item);
    }
    if in_use.contains(&g.gid) {
        classify(
            &mut item,
            Classification::Conflict,
            ItemAction::Skip,
            vec![ItemAction::Skip],
        );
        item.problems.push(format!("gid {} 已被使用", g.gid));
        return Some(item);
    }
    new_gids.insert(g.gid);
    classify(
        &mut item,
        Classification::New,
        ItemAction::Create,
        vec![ItemAction::Create, ItemAction::Skip],
    );
    ops.insert(
        id,
        Op::Group(GroupOp {
            name: g.name.clone(),
            gid: g.gid,
            members: g.members.clone(),
            existing: false,
        }),
    );
    Some(item)
}

#[allow(clippy::too_many_arguments)]
fn passwd_item(
    p: &PasswdLine,
    target: ImportTarget,
    team: &TeamView,
    users: &BTreeMap<&str, &ExistingUser>,
    in_use: &BTreeSet<u32>,
    batch_names: &BTreeSet<&str>,
    normal_gids: &BTreeSet<u32>,
    shadow: &BTreeMap<&str, &ShadowLine>,
    user_group_members: &mut BTreeMap<String, Vec<String>>,
    seen_names: &mut BTreeSet<String>,
    seen_uids: &mut BTreeSet<u32>,
    ops: &mut BTreeMap<String, Op>,
) -> ImportItem {
    let id = format!("passwd:{}", p.line);
    let mut item = blank_item(id.clone(), ItemKind::User);
    item.username = Some(p.username.clone());
    item.uid = Some(p.uid);
    item.gid = Some(p.gid);
    let gecos_name = p.gecos.split(',').next().unwrap_or("").trim().to_string();
    if !gecos_name.is_empty() {
        item.full_name = Some(gecos_name.clone());
    }

    if !team.ranges.contains_uid(Uid(p.uid)) {
        classify(
            &mut item,
            Classification::SkippedOutOfRange,
            ItemAction::Skip,
            Vec::new(),
        );
        return item;
    }
    if Username::new(p.username.clone()).is_err() {
        classify(&mut item, Classification::Invalid, ItemAction::Skip, Vec::new());
        item.problems
            .push("username 不合規則：小寫英數、- 與 _，以字母或 _ 開頭，最多 32 字元".into());
        return item;
    }
    if !seen_names.insert(p.username.clone()) {
        classify(&mut item, Classification::Duplicate, ItemAction::Skip, Vec::new());
        item.problems.push("同一份 passwd 裡重複".into());
        return item;
    }

    // Shadow wins over a hash in passwd field 2 (§5.1).
    let sh = shadow.get(p.username.as_str());
    let raw = sh.map(|s| s.hash.as_str()).or(p.inline_hash.as_deref());
    let (hash, locked, note) = match read_hash(raw) {
        Ok(h) => h,
        Err(reason) => {
            classify(&mut item, Classification::Invalid, ItemAction::Skip, Vec::new());
            item.problems.push(reason);
            return item;
        }
    };
    item.hash = Some(hash_info(&hash, locked));
    item.problems.extend(note);
    let changed_at = sh.and_then(|s| s.lastchg_days).map(|d| d * 86_400);

    let default_home = team.home_pattern.replace("{username}", &p.username);
    let mut keep = |what: &str, value: &str, default: &str| -> Option<String> {
        if value == default || value.is_empty() {
            None
        } else if check_passwd_path(what, value).is_err() {
            item.problems.push(format!("{what} {value} 不合規則，改用 team 預設"));
            None
        } else {
            Some(value.to_string())
        }
    };
    let home = keep("home", &p.home, &default_home);
    let shell = keep("shell", &p.shell, &team.default_shell);
    let gid_ok = p.gid == p.uid || (team.ranges.contains_gid(crate::vo::Gid(p.gid)) && normal_gids.contains(&p.gid));
    let existing = users.get(p.username.as_str()).copied();
    // A user group has nobody but its user (§2.4): others listed for it in the group textbox
    // are shown, not brought over.
    let members = user_group_members.remove(&p.username).unwrap_or_default();
    if !members.is_empty() {
        item.problems.push(format!(
            "user group 只有 user 自己，{} 不會加入；要一起用的請建專案群組",
            members.join(", ")
        ));
    }
    item.members = members;

    match existing {
        Some(u) => {
            // The target uid must be free, or held by somebody in this batch who may move.
            let holder = team.users.iter().find(|x| x.uid == p.uid && x.username != u.username);
            let uid_ok = p.uid == u.uid
                || match holder {
                    Some(h) => batch_names.contains(h.username.as_str()),
                    None => !team.groups.iter().any(|g| g.gid == p.uid && g.name != u.username),
                };
            let mut options = vec![ItemAction::Skip, ItemAction::UpdatePassword];
            if uid_ok {
                options.push(ItemAction::UpdateAll);
            } else {
                item.problems.push(format!("uid {} 被別人使用：只能更新密碼", p.uid));
            }
            classify(&mut item, Classification::Conflict, ItemAction::Skip, options);
            item.diff.push(diff(
                "password",
                (if u.has_password { "已設定" } else { "無" }).to_string(),
                match &item.hash {
                    Some(h) if h.scheme.is_some() => format!("會變更（{}）", h.scheme.clone().unwrap_or_default()),
                    _ => "無密碼".into(),
                },
            ));
            if locked != u.locked {
                item.diff.push(diff("locked", u.locked.to_string(), locked.to_string()));
            }
            if p.uid != u.uid {
                item.diff.push(diff("uid", u.uid.to_string(), p.uid.to_string()));
                item.problems.push("改 uid 不會改節點與 NAS 上既有檔案的擁有者".into());
            }
            let new_gid = if gid_ok { p.gid } else { p.uid };
            if new_gid != u.gid {
                item.diff.push(diff("gid", u.gid.to_string(), new_gid.to_string()));
            }
            if home != u.home {
                item.diff.push(diff("home", u.home.clone(), home.clone()));
            }
            if shell != u.shell {
                item.diff.push(diff("shell", u.shell.clone(), shell.clone()));
            }
            if u.full_name.is_empty() && !gecos_name.is_empty() {
                item.diff.push(diff("full_name", None, Some(gecos_name.clone())));
            }
        }
        None => {
            let holder = team.users.iter().find(|x| x.uid == p.uid);
            if in_use.contains(&p.uid) || !seen_uids.insert(p.uid) {
                classify(
                    &mut item,
                    Classification::Conflict,
                    ItemAction::Skip,
                    vec![ItemAction::Skip],
                );
                item.problems.push(match holder {
                    Some(h) => format!("uid {} 已被 {} 使用", p.uid, h.username),
                    None => format!("uid {} 已被使用", p.uid),
                });
                return item;
            }
            if gid_ok {
                classify(
                    &mut item,
                    Classification::New,
                    ItemAction::Create,
                    vec![ItemAction::Create, ItemAction::Skip],
                );
            } else {
                classify(
                    &mut item,
                    Classification::New,
                    ItemAction::RemapToUid,
                    vec![ItemAction::RemapToUid, ItemAction::Skip],
                );
                item.problems.push(format!(
                    "主要群組 gid {} 在這個 team 不會存在：改成自己的 user group（gid {}）",
                    p.gid, p.uid
                ));
            }
        }
    }
    seen_uids.insert(p.uid);
    let account = account_for(target, team, &p.username, existing, &gecos_name, &mut item);
    ops.insert(
        id,
        Op::User(Box::new(UserOp {
            username: p.username.clone(),
            existing: existing.is_some(),
            uid: Some(p.uid),
            gid: Some(if gid_ok { p.gid } else { p.uid }),
            hash: Some(hash),
            locked,
            changed_at,
            home,
            shell,
            gecos_name: (!gecos_name.is_empty()).then_some(gecos_name),
            values: SheetValues::default(),
            account,
        })),
    );
    item
}

// ---- spreadsheet ---------------------------------------------------------------------------

fn mapping(header: &[String], columns: &BTreeMap<String, String>) -> Result<Vec<ColumnMapping>> {
    let mut out = Vec::with_capacity(header.len());
    for h in header {
        let name = h.trim();
        let wanted = columns.iter().find(|(k, _)| k.trim() == name).map(|(_, v)| v.trim());
        let (field, overridden) = match wanted {
            Some("") | Some("ignore") => (None, true),
            Some(v) => match SheetField::parse(v) {
                Some(f) => (Some(f.key()), true),
                None => {
                    return Err(DomainError::Invalid(format!(
                        "column {name}: cannot map to {v}; use username, full_name, student_id, phone, email, extra.<key> or admin_extra.<key>"
                    )))
                }
            },
            None => (default_field(name).map(|f| f.key()), false),
        };
        out.push(ColumnMapping {
            header: name.to_string(),
            field,
            overridden,
        });
    }
    Ok(out)
}

fn email_ok(v: &str) -> bool {
    v.contains('@') && !v.contains(char::is_whitespace)
}

/// Reads one row into values; a cell that would be refused later is dropped here with a note.
fn row_values(cells: &[String], columns: &[ColumnMapping], item: &mut ImportItem) -> (Option<String>, SheetValues) {
    let mut username = None;
    let mut v = SheetValues::default();
    for (cell, col) in cells.iter().zip(columns) {
        let Some(field) = col.field.as_deref().and_then(SheetField::parse) else {
            continue;
        };
        let value = cell.trim();
        if blank_like(value) {
            continue;
        }
        let mut text = |what: &str, max: usize| -> Option<String> {
            match check_text(what, value, max) {
                Ok(()) => Some(value.to_string()),
                Err(_) => {
                    item.problems
                        .push(format!("{} 太長或含控制字元，略過這一欄", col.header));
                    None
                }
            }
        };
        match field {
            SheetField::Username => username = Some(value.to_string()),
            SheetField::FullName => v.full_name = v.full_name.take().or(text("full name", 100)),
            SheetField::StudentId => v.student_id = v.student_id.take().or(text("student id", 64)),
            SheetField::Phone => {
                if let Some(p) = text("phone", 40) {
                    if phone_lost_leading_zero(&p) {
                        item.problems
                            .push(format!("電話 {p} 可能在試算表裡少了開頭的 0；照原樣匯入"));
                    }
                    v.phone = v.phone.take().or(Some(p));
                }
            }
            SheetField::Email => {
                if let Some(e) = text("email", 254) {
                    if email_ok(&e) {
                        v.email = v.email.take().or(Some(e));
                    } else {
                        item.problems.push(format!("Email「{e}」不是信箱格式，略過這一欄"));
                    }
                }
            }
            SheetField::Extra(k) => {
                if let Some(t) = text(&k, 200) {
                    v.extra.entry(k).or_insert(Value::String(t));
                }
            }
            SheetField::AdminExtra(k) => {
                if let Some(t) = text(&k, 2000) {
                    v.admin_extra.entry(k).or_insert(Value::String(t));
                }
            }
        }
    }
    (username, v)
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(String::from)
        .filter(|s| !s.is_empty())
}

fn sheet_diff(u: &ExistingUser, v: &SheetValues) -> Vec<FieldDiff> {
    let mut out = Vec::new();
    let mut field = |name: &str, old: &str, new: &Option<String>| {
        if let Some(n) = new {
            if n != old {
                out.push(diff(name, (!old.is_empty()).then(|| old.to_string()), Some(n.clone())));
            }
        }
    };
    field("full_name", &u.full_name, &v.full_name);
    field("student_id", &u.student_id, &v.student_id);
    field("email", &u.email, &v.email);
    field("phone", &u.phone, &v.phone);
    for (prefix, map, old) in [
        ("extra", &v.extra, &u.extra),
        ("admin_extra", &v.admin_extra, &u.admin_extra),
    ] {
        for (k, new) in map {
            let new = new.as_str().unwrap_or_default().to_string();
            let before = str_of(old, k);
            if before.as_deref() != Some(new.as_str()) {
                out.push(diff(&format!("{prefix}.{k}"), before, Some(new)));
            }
        }
    }
    out
}

/// The lower-case form of a name that breaks the rule only by its capitals (`Alyson`), or
/// `None` when the name is fine as it is or still breaks the rule lowered.
fn lowered(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    (lower != name && Username::new(name.to_string()).is_err() && Username::new(lower.clone()).is_ok()).then_some(lower)
}

/// A sheet username, lowered when only its capitals are wrong (the old roster had
/// `Alyson`); the caller keeps the original spelling for the home directory. Returns the
/// username and, when it was lowered, the original.
fn sheet_username(raw: &str) -> std::result::Result<(String, Option<String>), String> {
    if let Some(lower) = lowered(raw) {
        return Ok((lower, Some(raw.to_string())));
    }
    if Username::new(raw.to_string()).is_ok() {
        return Ok((raw.to_string(), None));
    }
    Err(format!(
        "Username「{raw}」不合規則：小寫英數、- 與 _，以字母或 _ 開頭，最多 32 字元"
    ))
}

/// A cell of the uid column: digits only. A text cell may keep leading zeros; they do not
/// count, and the preview says so. Returns the uid and that note.
fn uid_cell(header: &str, cell: &str) -> std::result::Result<(u32, Option<String>), String> {
    if !cell.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("{header}「{cell}」不是數字，不能當 uid：不建立"));
    }
    // u32::MAX is (uid_t)-1, which setuid and chown read as "no change".
    let n = cell
        .parse::<u32>()
        .ok()
        .filter(|n| *n != u32::MAX)
        .ok_or_else(|| format!("{header}「{cell}」超出 uid 的上限：不建立"))?;
    let note =
        (cell.len() > 1 && cell.starts_with('0')).then(|| format!("{header}「{cell}」開頭的 0 不算，uid 是 {n}"));
    Ok((n, note))
}

/// Rows that name the same user, or the same uid from the uid column, exclude each other.
/// The first of them that would be created or updated keeps its default; the later ones
/// default to `skip` and stay selectable, so the admin can pick another row (§5.4).
fn settle_duplicates(items: &mut [ImportItem], rows: &[(usize, u32, String, Option<u32>)]) {
    let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut by_uid: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (k, (_, _, name, uid)) in rows.iter().enumerate() {
        by_name.entry(name.as_str()).or_default().push(k);
        if let Some(uid) = uid {
            by_uid.entry(*uid).or_default().push(k);
        }
    }
    let mut kept = BTreeSet::new();
    for (k, (at, _, name, uid)) in rows.iter().enumerate() {
        let mut others: BTreeSet<usize> = by_name[name.as_str()].iter().copied().collect();
        if let Some(uid) = uid {
            others.extend(by_uid[uid].iter().copied());
        }
        others.remove(&k);
        let defaults_to_something = items[*at].action != ItemAction::Skip;
        if others.is_empty() {
            if defaults_to_something {
                kept.insert(k);
            }
            continue;
        }
        let why: Vec<String> = others
            .iter()
            .map(|o| {
                let (_, line, other_name, _) = &rows[*o];
                if other_name == name {
                    format!("第 {line} 列是同一個 username")
                } else {
                    format!("第 {line} 列的 uid 相同")
                }
            })
            .collect();
        let item = &mut items[*at];
        item.exclusive_with = others.iter().map(|o| format!("sheet:{}", rows[*o].1)).collect();
        if defaults_to_something && others.iter().any(|o| *o < k && kept.contains(o)) {
            item.action = ItemAction::Skip;
            item.classification = Classification::Duplicate;
            item.problems
                .push(format!("與{}：只能匯入其中一列，預設用上面那列", why.join("、")));
        } else {
            if defaults_to_something {
                kept.insert(k);
            }
            item.problems.push(format!(
                "與{}：只能匯入其中一列，改選別列時這列會改成略過",
                why.join("、")
            ));
        }
    }
}

/// Without a uid column, the preview shows the lowest free uid each new row would get. An
/// alternative to a row (same username) shows the uid that row got.
fn number_new_rows(
    items: &mut [ImportItem],
    rows: &[(usize, u32, String, Option<u32>)],
    ops: &BTreeMap<String, Op>,
    team: &TeamView,
    mut taken: BTreeSet<u32>,
) {
    let mut given: BTreeMap<&str, u32> = BTreeMap::new();
    let mut order: Vec<&(usize, u32, String, Option<u32>)> = rows.iter().collect();
    // Rows that default to create are numbered first, so that alternatives do not push them up.
    order.sort_by_key(|(at, line, _, _)| (items[*at].action == ItemAction::Skip, *line));
    for (at, _, name, _) in order {
        let item = &mut items[*at];
        if !matches!(ops.get(&item.id), Some(Op::User(u)) if !u.existing) {
            continue;
        }
        let uid = match given.get(name.as_str()) {
            Some(uid) => Some(*uid),
            None => team.ranges.lowest_free_uid(|id| taken.contains(&id)).map(|u| u.0),
        };
        let Some(uid) = uid else {
            classify(item, Classification::Conflict, ItemAction::Skip, vec![ItemAction::Skip]);
            item.problems.push("team 的 uid 範圍已經用完".into());
            continue;
        };
        taken.insert(uid);
        given.entry(name.as_str()).or_insert(uid);
        item.uid = Some(uid);
        item.gid = Some(uid);
    }
}

fn sheet_plan(
    text: &str,
    columns: &BTreeMap<String, String>,
    uid_column: Option<&str>,
    target: ImportTarget,
    team: &TeamView,
) -> Result<Plan> {
    let rows = split_rows(text);
    let mut errors = Vec::new();
    let Some((_, header)) = rows.first() else {
        return Err(DomainError::Invalid(
            "the sheet is empty: paste the header row too".into(),
        ));
    };
    let mapped = mapping(header, columns)?;
    if !mapped.iter().any(|c| c.field.as_deref() == Some("username")) {
        return Err(DomainError::Invalid(
            "no Username column: the first row must be the header, and one column must be Username".into(),
        ));
    }

    let uid_at = match uid_column.map(str::trim).filter(|c| !c.is_empty()) {
        None => None,
        Some(name) => Some(
            header
                .iter()
                .position(|h| h.trim() == name)
                .ok_or_else(|| DomainError::Invalid(format!("uid column {name}: the header has no such column")))?,
        ),
    };
    let uid_header = uid_at.map(|i| header[i].trim()).unwrap_or("");

    let users: BTreeMap<&str, &ExistingUser> = team.users.iter().map(|u| (u.username.as_str(), u)).collect();
    let in_use = ids_in_use(team);
    let mut items = Vec::new();
    let mut ops = BTreeMap::new();
    // Rows that may be chosen: (index in items, row number, username, uid from the column).
    let mut choosable: Vec<(usize, u32, String, Option<u32>)> = Vec::new();

    for (number, cells) in rows.iter().skip(1) {
        if cells.len() > header.len() && cells[header.len()..].iter().any(|c| !c.trim().is_empty()) {
            errors.push(ParseError {
                file: "sheet".into(),
                line: *number,
                reason: format!("{} cells, but the header has {}", cells.len(), header.len()),
            });
            continue;
        }
        let id = format!("sheet:{number}");
        let mut item = blank_item(id.clone(), ItemKind::User);
        let (username, values) = row_values(cells, &mapped, &mut item);
        item.full_name = values.full_name.clone();
        let Some(raw) = username else {
            classify(&mut item, Classification::Invalid, ItemAction::Skip, Vec::new());
            item.problems.push("Username 空白".into());
            items.push(item);
            continue;
        };
        let (username, spelled) = match sheet_username(&raw) {
            Ok(u) => u,
            Err(reason) => {
                item.username = Some(raw);
                classify(&mut item, Classification::Invalid, ItemAction::Skip, Vec::new());
                item.problems.push(reason);
                items.push(item);
                continue;
            }
        };
        item.username = Some(username.clone());
        // None: no uid column. Some(None): the cell is empty.
        let column_uid = uid_at.map(|i| {
            let cell = cells.get(i).map(|c| c.trim()).unwrap_or("");
            (!blank_like(cell)).then(|| uid_cell(uid_header, cell))
        });

        let existing = users.get(username.as_str()).copied();
        let mut home = None;
        let mut new_uid = None;
        match existing {
            Some(u) => {
                if let Some(s) = &spelled {
                    item.problems
                        .push(format!("Username「{s}」改成小寫，就是既有的 {username}"));
                }
                item.uid = Some(u.uid);
                item.gid = Some(u.gid);
                item.diff = sheet_diff(u, &values);
                classify(
                    &mut item,
                    Classification::Conflict,
                    ItemAction::Skip,
                    vec![ItemAction::Skip, ItemAction::Update],
                );
                if let Some(Some(Ok((n, _)))) = &column_uid {
                    if *n != u.uid {
                        item.problems.push(format!(
                            "{uid_header} 是 {n}，但 {username} 現在的 uid 是 {}；匯入不改 uid",
                            u.uid
                        ));
                    }
                }
                if item.diff.is_empty() {
                    item.problems.push("表裡的資料與現值相同".into());
                }
            }
            None => {
                if let Some(s) = &spelled {
                    let kept = team.home_pattern.replace("{username}", s);
                    if kept != team.home_pattern.replace("{username}", &username)
                        && check_passwd_path("home", &kept).is_ok()
                    {
                        item.problems.push(format!(
                            "Username「{s}」改成小寫「{username}」；home 保留原本的大小寫：{kept}"
                        ));
                        home = Some(kept);
                    } else {
                        item.problems.push(format!("Username「{s}」改成小寫「{username}」"));
                    }
                }
                match column_uid {
                    // The lowest free uid, numbered after the duplicates are settled.
                    None => {}
                    Some(None) => {
                        classify(&mut item, Classification::Invalid, ItemAction::Skip, Vec::new());
                        item.problems.push(format!("{uid_header} 空白：不建立"));
                        items.push(item);
                        continue;
                    }
                    Some(Some(Err(reason))) => {
                        classify(&mut item, Classification::Invalid, ItemAction::Skip, Vec::new());
                        item.problems.push(reason);
                        items.push(item);
                        continue;
                    }
                    Some(Some(Ok((n, note)))) => {
                        item.uid = Some(n);
                        item.gid = Some(n);
                        item.problems.extend(note);
                        let refused = if !team.ranges.contains_uid(Uid(n)) {
                            Some((
                                Classification::SkippedOutOfRange,
                                format!("uid {n} 不在 team 的 uid 範圍內：不建立"),
                            ))
                        } else if in_use.contains(&n) {
                            Some((
                                Classification::Conflict,
                                match team.users.iter().find(|x| x.uid == n) {
                                    Some(h) => format!("uid {n} 已被 {} 使用", h.username),
                                    None => format!("uid {n} 已被群組使用"),
                                },
                            ))
                        } else {
                            None
                        };
                        if let Some((class, reason)) = refused {
                            classify(&mut item, class, ItemAction::Skip, vec![ItemAction::Skip]);
                            item.problems.push(reason);
                            items.push(item);
                            continue;
                        }
                        new_uid = Some(n);
                    }
                }
                classify(
                    &mut item,
                    Classification::New,
                    ItemAction::Create,
                    vec![ItemAction::Create, ItemAction::Skip],
                );
            }
        }
        let display = values.full_name.clone().unwrap_or_default();
        let account = account_for(target, team, &username, existing, &display, &mut item);
        ops.insert(
            id,
            Op::User(Box::new(UserOp {
                username: username.clone(),
                existing: existing.is_some(),
                uid: new_uid,
                gid: None,
                hash: None,
                locked: false,
                changed_at: None,
                home,
                shell: None,
                gecos_name: None,
                values,
                account,
            })),
        );
        choosable.push((items.len(), *number, username, new_uid));
        items.push(item);
    }

    settle_duplicates(&mut items, &choosable);
    if uid_at.is_none() {
        number_new_rows(&mut items, &choosable, &ops, team, in_use);
    }

    Ok(Plan {
        public: ImportPlan {
            plan_digest: String::new(),
            items,
            parse_errors: errors,
            columns: mapped,
        },
        ops,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vo::IdRange;
    use serde_json::json;

    fn team() -> TeamView {
        TeamView {
            serial: 7,
            ranges: RangeSet::new(
                vec![IdRange::new(5000, 5999).unwrap()],
                vec![IdRange::new(6500, 6599).unwrap()],
            )
            .unwrap(),
            home_pattern: "/home/{username}".into(),
            default_shell: "/bin/bash".into(),
            users: vec![ExistingUser {
                username: "bob".into(),
                uid: 5002,
                gid: 5002,
                full_name: "Bob".into(),
                email: "bob@old.example".into(),
                extra: json!({ "line_id": "bob_l" }),
                admin_extra: json!({}),
                has_password: false,
                ..Default::default()
            }],
            groups: vec![
                ExistingGroup {
                    name: "bob".into(),
                    gid: 5002,
                    user_group: true,
                },
                ExistingGroup {
                    name: "speech".into(),
                    gid: 6500,
                    user_group: false,
                },
            ],
            logins: ["bob".to_string(), "carol".to_string()].into(),
        }
    }

    fn by_id<'a>(p: &'a Plan, id: &str) -> &'a ImportItem {
        p.item(id).unwrap_or_else(|| panic!("no item {id}"))
    }

    fn posix_input(passwd: &str, shadow: &str, group: &str, target: ImportTarget) -> ImportInput {
        ImportInput::Posix {
            passwd: passwd.into(),
            shadow: shadow.into(),
            group: group.into(),
            target,
        }
    }

    #[test]
    fn posix_classification() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\n\
                      alice:x:5001:5001:Alice Wang,,,:/home/alice:/bin/bash\n\
                      bob:x:5002:5002::/home/bob:/bin/zsh\n\
                      carol:x:5003:6501::/home/carol:/bin/bash\n\
                      dave:x:5002:5002::/home/dave:/bin/bash\n\
                      Eve.Old:x:5005:5005::/home/eve:/bin/bash\n\
                      frank:x:5006:6599::/srv/frank:/bin/bash\n";
        let shadow = "root:*:20000:0:99999:7:::\n\
                      alice:$y$j9T$salt$hash:20659:0:99999:7:::\n\
                      bob:!$6$salt$hash:20400:0:99999:7:::\n\
                      ghost:$6$x$y:1:0:99999:7:::\n";
        let group = "speech:x:6500:alice\nnlp:x:6501:alice,carol,nobody\nalice:x:5001:carol\n";
        let p = plan(
            &posix_input(passwd, shadow, group, ImportTarget::AccountAndUser),
            &team(),
        )
        .unwrap();

        assert_eq!(by_id(&p, "passwd:1").classification, Classification::SkippedOutOfRange);
        let alice = by_id(&p, "passwd:2");
        assert_eq!(
            (alice.classification, alice.action),
            (Classification::New, ItemAction::Create)
        );
        assert_eq!(alice.full_name.as_deref(), Some("Alice Wang"));
        assert_eq!(
            alice.hash,
            Some(HashInfo {
                scheme: Some("yescrypt".into()),
                locked: false
            })
        );
        assert_eq!(
            alice.members,
            ["carol"],
            "members of alice's own group from the group textbox"
        );
        assert!(alice.creates_account);

        let bob = by_id(&p, "passwd:3");
        assert_eq!(bob.classification, Classification::Conflict);
        assert_eq!(bob.action, ItemAction::Skip);
        assert_eq!(
            bob.options,
            [ItemAction::Skip, ItemAction::UpdatePassword, ItemAction::UpdateAll]
        );
        assert!(bob
            .diff
            .iter()
            .any(|d| d.field == "shell" && d.new.as_deref() == Some("/bin/zsh")));
        assert!(bob.diff.iter().any(|d| d.field == "locked"));
        assert!(!bob.creates_account, "bob's login exists already");

        // carol's gid 6501 comes from the group textbox in the same batch.
        assert_eq!(by_id(&p, "passwd:4").action, ItemAction::Create);
        assert!(by_id(&p, "passwd:4")
            .problems
            .iter()
            .any(|x| x.contains("portal 帳號 carol 已存在")));
        let dave = by_id(&p, "passwd:5");
        assert_eq!(
            (dave.classification, dave.selectable),
            (Classification::Conflict, false)
        );
        assert_eq!(by_id(&p, "passwd:6").classification, Classification::Invalid);
        let frank = by_id(&p, "passwd:7");
        assert_eq!(frank.action, ItemAction::RemapToUid);
        match &p.ops["passwd:7"] {
            Op::User(u) => {
                assert_eq!(u.gid, Some(5006));
                assert_eq!(u.home.as_deref(), Some("/srv/frank"));
                assert_eq!(u.shell, None, "the team default is stored as NULL");
            }
            _ => panic!(),
        }
        match &p.ops["passwd:3"] {
            Op::User(u) => {
                assert!(u.locked, "! in front of a hash keeps the user locked");
                assert_eq!(u.hash.as_ref().unwrap().as_str(), "$6$salt$hash");
                assert_eq!(u.changed_at, Some(20400 * 86_400));
            }
            _ => panic!(),
        }

        let speech = by_id(&p, "group:1");
        assert_eq!(speech.options, [ItemAction::Skip, ItemAction::Update]);
        assert_eq!(by_id(&p, "group:2").action, ItemAction::Create);
        assert!(p.item("group:3").is_none(), "a user group is folded into its user");
        assert_eq!(by_id(&p, "shadow:4").classification, Classification::OrphanShadow);

        // Nothing in the public half carries a hash.
        let json = serde_json::to_string(&p.public).unwrap();
        assert!(!json.contains("$y$j9T") && !json.contains("$6$salt"));
    }

    #[test]
    fn posix_capitals_are_lowered_in_every_file() {
        let passwd = "Alyson:x:5007:5007:Alyson Lee:/home/Alyson:/bin/bash\n";
        let shadow = "Alyson:$6$salt$hash:20000:0:99999:7:::\n";
        let group = "Alyson:x:5007:Bob\nSpeech2:x:6502:Alyson,bob\n";
        let p = plan(
            &posix_input(passwd, shadow, group, ImportTarget::AccountAndUser),
            &team(),
        )
        .unwrap();
        let alyson = by_id(&p, "passwd:1");
        assert_eq!(
            (alyson.username.as_deref(), alyson.classification),
            (Some("alyson"), Classification::New)
        );
        assert!(alyson.problems[0].contains("改成小寫"));
        assert_eq!(
            alyson.hash.as_ref().and_then(|h| h.scheme.clone()).as_deref(),
            Some("sha512"),
            "the shadow line still finds its user"
        );
        assert_eq!(alyson.members, ["bob"], "her own group folds in, members lowered");
        let op = user_op(&p, "passwd:1");
        assert_eq!(op.home.as_deref(), Some("/home/Alyson"), "passwd's home as written");
        assert_eq!(op.account.as_ref().unwrap().0, "alyson");
        let speech = by_id(&p, "group:2");
        assert_eq!(speech.username.as_deref(), Some("speech2"));
        assert_eq!(speech.members, ["alyson", "bob"]);
        assert!(
            p.public
                .items
                .iter()
                .all(|i| i.classification != Classification::OrphanShadow),
            "{:?}",
            p.public.items
        );
    }

    #[test]
    fn digest_follows_text_target_and_serial() {
        let t = team();
        let a = posix_input(
            "alice:x:5001:5001::/home/alice:/bin/bash\r\n",
            "",
            "",
            ImportTarget::UserOnly,
        );
        let same = posix_input(
            "alice:x:5001:5001::/home/alice:/bin/bash\n",
            "",
            "",
            ImportTarget::UserOnly,
        );
        let other_target = posix_input(
            "alice:x:5001:5001::/home/alice:/bin/bash\n",
            "",
            "",
            ImportTarget::AccountAndUser,
        );
        let d = plan(&a, &t).unwrap().public.plan_digest;
        assert!(d.starts_with("sha256:"));
        assert_eq!(d, plan(&same, &t).unwrap().public.plan_digest, "CRLF is normalized");
        assert_ne!(d, plan(&other_target, &t).unwrap().public.plan_digest);
        let mut later = t.clone();
        later.serial += 1;
        assert_ne!(d, plan(&a, &later).unwrap().public.plan_digest);
    }

    fn sheet(text: &str, columns: &[(&str, &str)]) -> ImportInput {
        ImportInput::Sheet {
            sheet: text.into(),
            columns: columns.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
            uid_column: None,
            target: ImportTarget::AccountAndUser,
        }
    }

    fn sheet_with_uids(text: &str, column: &str) -> ImportInput {
        ImportInput::Sheet {
            sheet: text.into(),
            columns: BTreeMap::new(),
            uid_column: Some(column.into()),
            target: ImportTarget::UserOnly,
        }
    }

    fn user_op<'a>(p: &'a Plan, id: &str) -> &'a UserOp {
        match &p.ops[id] {
            Op::User(u) => u,
            _ => panic!("{id} is not a user"),
        }
    }

    #[test]
    fn capitals_are_lowered_and_the_home_keeps_them() {
        let p = plan(&sheet("Username\nAlyson\nBob\n3DLab\n", &[]), &team()).unwrap();
        let alyson = by_id(&p, "sheet:2");
        assert_eq!(
            (alyson.classification, alyson.username.as_deref()),
            (Classification::New, Some("alyson"))
        );
        let op = user_op(&p, "sheet:2");
        assert_eq!(op.username, "alyson");
        assert_eq!(op.home.as_deref(), Some("/home/Alyson"));
        assert_eq!(op.account.as_ref().unwrap().0, "alyson");
        // Bob is the existing bob: updated, its home left alone.
        let bob = by_id(&p, "sheet:3");
        assert_eq!(bob.classification, Classification::Conflict);
        assert_eq!(user_op(&p, "sheet:3").home, None);
        assert_eq!(by_id(&p, "sheet:4").classification, Classification::Invalid);
    }

    #[test]
    fn uids_from_a_column() {
        let text = "Username\tYour Student ID\n\
                    alice\t5100\n\
                    carol\t\n\
                    dave\t05101\n\
                    erin\t5100\n\
                    frank\tR129\n\
                    gina\t90000\n\
                    hank\t5002\n\
                    alice\t5102\n\
                    bob\t5900\n";
        let p = plan(&sheet_with_uids(text, "Your Student ID"), &team()).unwrap();
        let alice = by_id(&p, "sheet:2");
        assert_eq!((alice.action, alice.uid), (ItemAction::Create, Some(5100)));
        assert_eq!(user_op(&p, "sheet:2").uid, Some(5100));
        assert_eq!(alice.exclusive_with, ["sheet:5", "sheet:9"]);
        assert_eq!(
            by_id(&p, "sheet:3").classification,
            Classification::Invalid,
            "an empty uid cell is not created"
        );
        let dave = by_id(&p, "sheet:4");
        assert_eq!((dave.action, dave.uid), (ItemAction::Create, Some(5101)));
        assert!(dave.problems.iter().any(|x| x.contains("開頭的 0")));
        // Same uid as alice: selectable, but skipped by default.
        let erin = by_id(&p, "sheet:5");
        assert_eq!(
            (erin.classification, erin.action, erin.selectable),
            (Classification::Duplicate, ItemAction::Skip, true)
        );
        assert_eq!(erin.exclusive_with, ["sheet:2"]);
        assert_eq!(by_id(&p, "sheet:6").classification, Classification::Invalid);
        let gina = by_id(&p, "sheet:7");
        assert_eq!(
            (gina.classification, gina.selectable),
            (Classification::SkippedOutOfRange, false),
            "outside the team's uid ranges"
        );
        let hank = by_id(&p, "sheet:8");
        assert!(!hank.selectable && hank.problems.iter().any(|x| x.contains("bob")));
        // Same username as alice, another uid.
        let alice2 = by_id(&p, "sheet:9");
        assert_eq!(
            (alice2.action, alice2.uid, alice2.selectable),
            (ItemAction::Skip, Some(5102), true)
        );
        // An existing user is updated; the column does not move it.
        let bob = by_id(&p, "sheet:10");
        assert_eq!((bob.classification, bob.uid), (Classification::Conflict, Some(5002)));
        assert!(bob.problems.iter().any(|x| x.contains("不改 uid")));

        assert!(
            plan(&sheet_with_uids(text, "No Such"), &team()).is_err(),
            "the uid column must exist"
        );
        let other = sheet_with_uids(text, "Username");
        assert_ne!(
            plan(&other, &team()).unwrap().public.plan_digest,
            p.public.plan_digest,
            "the uid column is part of the digest"
        );
    }

    #[test]
    fn google_form_sheet() {
        let text = "Username\tYour Name\tYour Student ID\tPhone number\tLine ID\tLine Display Name\tFacebook ID\tTelegram ID\tWhatsapp ID\t電子郵件地址\tNote\t時間戳記\tLab\n\
                    \thttps://forms.gle/example\t\t\t\t\t\t\t\t\t\t\t\n\
                    alice\t王小明\tR12922001\t912345678\talice_l\t小明\t1000123\talice_t\t無\talice@example.edu\t無\t2023/7/13 下午 1:32:24\tNLP\n\
                    bob\t陳柏宇\t\t\t\t\t\t\t\tbob@example.edu\t\t\t\n\
                    alice\tAgain\n\
                    Carol\tC\n\
                    erin\tErin\t\t\t\t\t\t\t\tnot-an-email\n";
        let p = plan(&sheet(text, &[("Lab", "extra.lab")]), &team()).unwrap();
        assert!(
            p.public.columns.iter().all(|c| c.field.is_some()),
            "{:?}",
            p.public.columns
        );
        assert!(p.public.columns.last().unwrap().overridden);

        assert_eq!(
            by_id(&p, "sheet:2").classification,
            Classification::Invalid,
            "the form-link row"
        );
        let alice = by_id(&p, "sheet:3");
        assert_eq!((alice.classification, alice.uid), (Classification::New, Some(5000)));
        assert!(alice.problems.iter().any(|x| x.contains("少了開頭的 0")));
        match &p.ops["sheet:3"] {
            Op::User(u) => {
                assert_eq!(u.values.full_name.as_deref(), Some("王小明"));
                assert_eq!(u.values.extra.get("line_display_name"), Some(&json!("小明")));
                assert_eq!(u.values.extra.get("lab"), Some(&json!("NLP")));
                assert!(!u.values.extra.contains_key("whatsapp_id"), "無 is empty");
                assert!(!u.values.admin_extra.contains_key("note"));
                assert_eq!(
                    u.values.admin_extra.get("submitted_at"),
                    Some(&json!("2023/7/13 下午 1:32:24"))
                );
                assert_eq!(u.account.as_ref().unwrap().0, "alice");
            }
            _ => panic!(),
        }
        let bob = by_id(&p, "sheet:4");
        assert_eq!(bob.classification, Classification::Conflict);
        assert_eq!(
            bob.diff.iter().map(|d| d.field.as_str()).collect::<Vec<_>>(),
            ["full_name", "email"],
            "empty cells do not overwrite"
        );
        let again = by_id(&p, "sheet:5");
        assert_eq!(
            (again.classification, again.action, again.selectable),
            (Classification::Duplicate, ItemAction::Skip, true)
        );
        assert_eq!(again.uid, Some(5000), "would take alice's place");
        assert_eq!(by_id(&p, "sheet:6").username.as_deref(), Some("carol"));
        assert_eq!(by_id(&p, "sheet:6").uid, Some(5001));
        let erin = by_id(&p, "sheet:7");
        assert_eq!(erin.uid, Some(5003), "in order, past bob's 5002");
        assert!(erin.problems.iter().any(|x| x.contains("不是信箱格式")));

        assert!(plan(&sheet("Name\nx\n", &[]), &team()).is_err(), "no Username column");
        assert!(plan(&sheet("Username\tX\n", &[("X", "extra.Bad Key")]), &team()).is_err());
    }
}
