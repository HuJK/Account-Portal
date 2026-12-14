//! Bulk import DTOs: `POST /teams/{team}/import/preview` and `/commit` (DESIGN §5).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The two tabs of the import page. Always pasted text, never a file upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "lowercase")]
pub enum ImportInput {
    Posix {
        #[serde(default)]
        passwd: String,
        #[serde(default)]
        shadow: String,
        #[serde(default)]
        group: String,
        target: ImportTarget,
    },
    Sheet {
        /// TSV (or CSV) copied from a spreadsheet; first row is the header.
        sheet: String,
        /// Overrides for headers the default mapping does not know: header → `"extra.<key>"`.
        #[serde(default)]
        columns: BTreeMap<String, String>,
        /// Header of the column that holds each row's uid (the old roster used the student
        /// id). `None`: new users get the lowest free uid. With a column, a new row whose cell
        /// is empty is not created.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid_column: Option<String>,
        target: ImportTarget,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportTarget {
    UserOnly,
    AccountAndUser,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPlan {
    /// `sha256:<hex>` over source ‖ normalized text ‖ column map ‖ target ‖ team.serial (§5.3).
    pub plan_digest: String,
    pub items: Vec<ImportItem>,
    pub parse_errors: Vec<ParseError>,
    /// Sheet source: where every header ended up.
    #[serde(default)]
    pub columns: Vec<ColumnMapping>,
}

/// One header of a pasted sheet and the field it fills.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnMapping {
    pub header: String,
    /// `username`, `full_name`, `student_id`, `phone`, `email`, `extra.<key>`,
    /// `admin_extra.<key>`; `None` = ignored.
    pub field: Option<String>,
    /// Mapped by the request's `columns` instead of the default table.
    #[serde(default)]
    pub overridden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    User,
    Group,
}

/// What `commit` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CommitResult {
    pub created_users: Vec<String>,
    pub updated_users: Vec<String>,
    pub created_groups: Vec<String>,
    pub updated_groups: Vec<String>,
    pub created_accounts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportItem {
    /// `"passwd:3"`, `"group:7"`, `"sheet:2"`: textbox + line, stable while the text is unchanged.
    pub id: String,
    pub kind: ItemKind,
    /// The user's or the group's name.
    pub username: Option<String>,
    /// For a sheet row the uid a new user would get if every new row is created.
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    #[serde(default)]
    pub full_name: Option<String>,
    /// Group members; for a user, the members its own group gets from the group textbox.
    #[serde(default)]
    pub members: Vec<String>,
    /// A portal account will be created along with the user (target `account_and_user`).
    #[serde(default)]
    pub creates_account: bool,
    pub classification: Classification,
    pub selectable: bool,
    /// Default action; `conflict` items default to `skip` (§5.5).
    pub action: ItemAction,
    pub options: Vec<ItemAction>,
    /// Never contains a hash, only scheme / locked.
    pub hash: Option<HashInfo>,
    #[serde(default)]
    pub diff: Vec<FieldDiff>,
    #[serde(default)]
    pub problems: Vec<String>,
    /// Rows that name the same user or the same uid: at most one of them may be chosen.
    /// The first one defaults to its action, the others to `skip`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusive_with: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    New,
    Conflict,
    SkippedOutOfRange,
    OrphanShadow,
    Invalid,
    Duplicate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemAction {
    Create,
    Skip,
    /// Sheet source: overwrite profile fields whose cells are non-empty.
    Update,
    /// Posix source: crypt_hash, locked, password_changed_at.
    UpdatePassword,
    /// Posix source: `UpdatePassword` plus uid, gid, home, shell.
    UpdateAll,
    RemapToUid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HashInfo {
    pub scheme: Option<String>,
    pub locked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDiff {
    pub field: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseError {
    /// Which textbox: `passwd` / `shadow` / `group` / `sheet`.
    pub file: String,
    pub line: u32,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRequest {
    /// The same text as in preview; the server stashes nothing.
    pub input: ImportInput,
    pub plan_digest: String,
    pub decisions: Vec<Decision>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub id: String,
    pub action: ItemAction,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_is_tagged_by_source() {
        let posix: ImportInput = serde_json::from_str(
            r#"{"source":"posix","passwd":"a:x:5001:5001::/home/a:/bin/bash\n","shadow":"","group":"","target":"user_only"}"#,
        )
        .unwrap();
        assert!(matches!(
            posix,
            ImportInput::Posix {
                target: ImportTarget::UserOnly,
                ..
            }
        ));

        let sheet: ImportInput = serde_json::from_str(
            r#"{"source":"sheet","sheet":"Username\tYour Name\nalice\tAlice\n","target":"account_and_user"}"#,
        )
        .unwrap();
        assert!(matches!(
            sheet,
            ImportInput::Sheet {
                target: ImportTarget::AccountAndUser,
                ..
            }
        ));
    }
}
