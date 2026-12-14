//! Bulk import planning (DESIGN §5). Pure functions: text in, plan out. Preview and commit
//! call the same [`plan`], so their classifications cannot diverge.

pub mod passwd;
mod plan;
pub mod sheet;

pub use plan::{digest, plan, ExistingGroup, ExistingUser, GroupOp, Op, Plan, SheetValues, TeamView, UserOp};

use crate::error::{DomainError, Result};

/// Limits across all textboxes of one request (DESIGN §5.1).
pub const MAX_BYTES: usize = 1 << 20;
pub const MAX_LINES: usize = 20_000;

/// BOM off, CRLF → LF. Applied before parsing and before hashing the digest.
pub fn normalize(text: &str) -> String {
    text.trim_start_matches('\u{feff}').replace("\r\n", "\n")
}

pub fn check_limits(texts: &[&str]) -> Result<()> {
    let bytes: usize = texts.iter().map(|t| t.len()).sum();
    let lines: usize = texts.iter().map(|t| t.lines().count()).sum();
    if bytes > MAX_BYTES || lines > MAX_LINES {
        return Err(DomainError::Invalid("import text exceeds 1 MiB or 20,000 lines".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_and_limits() {
        assert_eq!(normalize("\u{feff}a:x\r\nb:x\r\n"), "a:x\nb:x\n");
        assert!(check_limits(&["a\nb\n", ""]).is_ok());
        assert!(check_limits(&[&"x\n".repeat(MAX_LINES + 1)]).is_err());
    }
}
