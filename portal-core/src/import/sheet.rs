//! Spreadsheet source (DESIGN §5.4): the TSV / CSV cell parser (IMP-02) and the header →
//! field mapping. The rows are classified in [`super::plan`] (IMP-04).

/// Where a sheet column ends up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SheetField {
    Username,
    FullName,
    StudentId,
    Phone,
    Email,
    /// Key in `users.extra` (user editable).
    Extra(String),
    /// Key in `users.admin_extra` (team admin and above only).
    AdminExtra(String),
}

/// Default mapping for the roster sheet. Matching ignores case and surrounding / repeated
/// whitespace; `None` means "unmapped" (ignored unless the admin maps it via `columns`).
pub fn default_field(header: &str) -> Option<SheetField> {
    let key = header.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let extra = |k: &str| Some(SheetField::Extra(k.to_string()));
    let admin = |k: &str| Some(SheetField::AdminExtra(k.to_string()));
    match key.as_str() {
        "username" | "帳號" | "使用者名稱" => Some(SheetField::Username),
        "your name" | "name" | "姓名" => Some(SheetField::FullName),
        "your student id" | "student id" | "學號" => Some(SheetField::StudentId),
        "phone number" | "phone" | "電話" | "手機" => Some(SheetField::Phone),
        "email" | "e-mail" | "email address" | "電子郵件地址" | "電子郵件" => Some(SheetField::Email),
        "line id" => extra("line_id"),
        "line display name" | "line 顯示名稱" => extra("line_display_name"),
        "facebook id" => extra("facebook_id"),
        "telegram id" => extra("telegram_id"),
        "whatsapp id" => extra("whatsapp_id"),
        "note" | "備註" => admin("note"),
        "vpn" => admin("vpn"),
        // Google Forms' own column: when the form was submitted.
        "時間戳記" | "timestamp" => admin("submitted_at"),
        // Kept as written; the portal does not expire users by it. "expire ime" is how the
        // lab's own roster spells the header.
        "expire time" | "expire ime" | "expiry" | "expires" | "到期日" | "到期時間" => admin("expire_at"),
        _ => None,
    }
}

impl SheetField {
    /// The name used in plans and in the request's `columns`.
    pub fn key(&self) -> String {
        match self {
            Self::Username => "username".into(),
            Self::FullName => "full_name".into(),
            Self::StudentId => "student_id".into(),
            Self::Phone => "phone".into(),
            Self::Email => "email".into(),
            Self::Extra(k) => format!("extra.{k}"),
            Self::AdminExtra(k) => format!("admin_extra.{k}"),
        }
    }

    /// The inverse of [`Self::key`], for the request's `columns`. Keys of `extra` follow
    /// the same rule as JSON keys anywhere else here: lower case, digits, `_`.
    pub fn parse(key: &str) -> Option<Self> {
        let ok = |k: &str| {
            !k.is_empty()
                && k.len() <= 40
                && k.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        };
        Some(match key {
            "username" => Self::Username,
            "full_name" => Self::FullName,
            "student_id" => Self::StudentId,
            "phone" => Self::Phone,
            "email" => Self::Email,
            _ => {
                if let Some(k) = key.strip_prefix("extra.").filter(|k| ok(k)) {
                    Self::Extra(k.into())
                } else if let Some(k) = key.strip_prefix("admin_extra.").filter(|k| ok(k)) {
                    Self::AdminExtra(k.into())
                } else {
                    return None;
                }
            }
        })
    }
}

/// Cells that people type into a form to say "nothing". Treated as empty, so they neither
/// fill a field nor overwrite one.
pub fn blank_like(cell: &str) -> bool {
    let c = cell.trim();
    c.is_empty()
        || matches!(
            c.to_lowercase().as_str(),
            "無" | "沒有" | "none" | "n/a" | "na" | "-" | "--"
        )
}

/// Splits pasted spreadsheet text into rows of cells. Google Sheets copies TSV and quotes a
/// cell that holds a tab, a line break or a quote, doubling the quotes inside; CSV is
/// accepted when the first line has commas but no tab. Returns (row number, cells), the
/// header being row 1; empty rows keep their number but are left out.
pub fn split_rows(text: &str) -> Vec<(u32, Vec<String>)> {
    let first = text.lines().next().unwrap_or("");
    let sep = if !first.contains('\t') && first.contains(',') {
        ','
    } else {
        '\t'
    };
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut at_start = true;
    let mut number = 1u32;
    let mut chars = text.chars().peekable();
    let end_row = |row: &mut Vec<String>, number: &mut u32, rows: &mut Vec<(u32, Vec<String>)>| {
        if row.iter().any(|c| !c.trim().is_empty()) {
            rows.push((*number, std::mem::take(row)));
        } else {
            row.clear();
        }
        *number += 1;
    };
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cell.push('"');
                } else {
                    quoted = false;
                }
            } else {
                cell.push(c);
            }
            continue;
        }
        match c {
            '"' if at_start => {
                quoted = true;
                at_start = false;
            }
            c if c == sep => {
                row.push(std::mem::take(&mut cell));
                at_start = true;
            }
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut cell));
                end_row(&mut row, &mut number, &mut rows);
                at_start = true;
            }
            c => {
                cell.push(c);
                at_start = false;
            }
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        end_row(&mut row, &mut number, &mut rows);
    }
    rows
}

/// A numeric phone cell loses its leading zero in a spreadsheet (`0912…` → `912…`).
/// Preview warns; it never rewrites the value.
pub fn phone_lost_leading_zero(phone: &str) -> bool {
    phone.len() == 9 && phone.starts_with('9') && phone.chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roster_header_maps_completely() {
        let header = "Username\tYour Name\tYour Student ID\tPhone number\tLine ID\tFacebook ID\tTelegram ID\tWhatsapp ID\tEmail\tNote\tVPN";
        let fields: Vec<_> = header.split('\t').map(default_field).collect();
        assert!(fields.iter().all(Option::is_some));
        assert_eq!(fields[0], Some(SheetField::Username));
        assert_eq!(fields[4], Some(SheetField::Extra("line_id".into())));
        assert_eq!(fields[10], Some(SheetField::AdminExtra("vpn".into())));
        assert_eq!(default_field("  your   NAME "), Some(SheetField::FullName));
        assert_eq!(default_field("Lab"), None);
    }

    #[test]
    fn google_form_header_maps_completely() {
        let header = "Username\tYour Name\tYour Student ID\tPhone number\tLine ID\tLine Display Name\tFacebook ID\tTelegram ID\tWhatsapp ID\t電子郵件地址\tNote\t時間戳記";
        let fields: Vec<_> = header.split('\t').map(default_field).collect();
        assert!(fields.iter().all(Option::is_some), "{fields:?}");
        assert_eq!(fields[5], Some(SheetField::Extra("line_display_name".into())));
        assert_eq!(fields[9], Some(SheetField::Email));
        assert_eq!(fields[11], Some(SheetField::AdminExtra("submitted_at".into())));
        for f in fields.into_iter().flatten() {
            assert_eq!(SheetField::parse(&f.key()), Some(f));
        }
        assert_eq!(SheetField::parse("extra.Bad Key"), None);
    }

    #[test]
    fn cells_rows_and_quotes() {
        let rows = split_rows("Username\tNote\r\nalice\t\"two\nlines\"\n\t\n\nbob\t\"say \"\"hi\"\"\"\ncarol");
        assert_eq!(
            rows,
            vec![
                (1, vec!["Username".to_string(), "Note".into()]),
                (2, vec!["alice".to_string(), "two\nlines".into()]),
                (5, vec!["bob".to_string(), "say \"hi\"".into()]),
                (6, vec!["carol".to_string()]),
            ]
        );
        let csv = split_rows("Username,Your Name\nalice,\"Wang, Alice\"\n");
        assert_eq!(csv[1].1, ["alice", "Wang, Alice"]);
        assert!(blank_like(" 無 ") && blank_like("N/A") && !blank_like("0"));
    }

    #[test]
    fn phone_warning() {
        assert!(phone_lost_leading_zero("912345678"));
        assert!(!phone_lost_leading_zero("0912345678"));
    }
}
