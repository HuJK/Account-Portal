//! Tolerant `/etc/passwd`, `/etc/shadow` and `/etc/group` parsers (DESIGN §5.1, work item
//! IMP-01). A bad line never fails the batch; it becomes a `ParseError` carrying its line
//! number.

use portal_types::import::ParseError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswdLine {
    /// 1-based line in the textbox.
    pub line: u32,
    pub username: String,
    /// Field 2 when it is a hash instead of `x` (systems without shadow).
    pub inline_hash: Option<String>,
    pub uid: u32,
    pub gid: u32,
    pub gecos: String,
    pub home: String,
    pub shell: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowLine {
    pub line: u32,
    pub username: String,
    pub hash: String,
    /// Field 3: days since 1970-01-01 of the last change; `None` when empty or 0.
    pub lastchg_days: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupLine {
    pub line: u32,
    pub name: String,
    pub gid: u32,
    pub members: Vec<String>,
}

/// The lines worth parsing, with their 1-based numbers. Blank lines, comments and NIS
/// compat entries (`+` / `-`) are left out; the latter are reported.
fn lines<'a>(text: &'a str, file: &str, errors: &mut Vec<ParseError>) -> Vec<(u32, &'a str)> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i as u32 + 1;
        let raw = raw.trim_end_matches('\r');
        if raw.trim().is_empty() || raw.starts_with('#') {
            continue;
        }
        if raw.starts_with('+') || raw.starts_with('-') {
            errors.push(ParseError {
                file: file.into(),
                line,
                reason: "NIS compat entry skipped".into(),
            });
            continue;
        }
        out.push((line, raw));
    }
    out
}

pub fn parse_shadow(text: &str) -> (Vec<ShadowLine>, Vec<ParseError>) {
    let mut errors = Vec::new();
    let mut out = Vec::new();
    for (line, raw) in lines(text, "shadow", &mut errors) {
        let f: Vec<&str> = raw.split(':').collect();
        // 9 fields; some tools drop the last, empty one.
        if !(8..=9).contains(&f.len()) {
            errors.push(ParseError {
                file: "shadow".into(),
                line,
                reason: format!("expected 9 fields, got {}", f.len()),
            });
            continue;
        }
        let lastchg_days = f[2].parse::<i64>().ok().filter(|d| *d > 0);
        out.push(ShadowLine {
            line,
            username: f[0].to_string(),
            hash: f[1].to_string(),
            lastchg_days,
        });
    }
    errors.sort_by_key(|e| e.line);
    (out, errors)
}

pub fn parse_group(text: &str) -> (Vec<GroupLine>, Vec<ParseError>) {
    let mut errors = Vec::new();
    let mut out = Vec::new();
    for (line, raw) in lines(text, "group", &mut errors) {
        let f: Vec<&str> = raw.split(':').collect();
        if f.len() != 4 {
            errors.push(ParseError {
                file: "group".into(),
                line,
                reason: format!("expected 4 fields, got {}", f.len()),
            });
            continue;
        }
        let Ok(gid) = f[2].parse::<u32>() else {
            errors.push(ParseError {
                file: "group".into(),
                line,
                reason: "gid is not a number".into(),
            });
            continue;
        };
        out.push(GroupLine {
            line,
            name: f[0].to_string(),
            gid,
            members: f[3]
                .split(',')
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(String::from)
                .collect(),
        });
    }
    errors.sort_by_key(|e| e.line);
    (out, errors)
}

pub fn parse(text: &str) -> (Vec<PasswdLine>, Vec<ParseError>) {
    let mut errors = Vec::new();
    let mut out = Vec::new();
    for (line, raw) in lines(text, "passwd", &mut errors) {
        let mut err = |reason: String| {
            errors.push(ParseError {
                file: "passwd".into(),
                line,
                reason,
            })
        };
        let f: Vec<&str> = raw.split(':').collect();
        if f.len() != 7 {
            err(format!("expected 7 fields, got {}", f.len()));
            continue;
        }
        let (Ok(uid), Ok(gid)) = (f[2].parse::<u32>(), f[3].parse::<u32>()) else {
            err("uid / gid is not a number".into());
            continue;
        };
        out.push(PasswdLine {
            line,
            username: f[0].to_string(),
            inline_hash: (!matches!(f[1], "x" | "*" | "!" | "")).then(|| f[1].to_string()),
            uid,
            gid,
            gecos: f[4].to_string(),
            home: f[5].to_string(),
            shell: f[6].to_string(),
        });
    }
    errors.sort_by_key(|e| e.line);
    (out, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_reports_line_numbers() {
        let text = "# comment\n\
                    root:x:0:0:root:/root:/bin/bash\n\
                    \n\
                    alice:x:5001:5001:Alice Wang:/home/alice:/bin/bash\n\
                    broken:x:5002\n\
                    +::::::\n\
                    old:$1$abc$def:5003:5003::/home/old:/bin/sh\n";
        let (lines, errors) = parse(text);
        assert_eq!(
            lines.iter().map(|l| (l.line, l.username.as_str())).collect::<Vec<_>>(),
            vec![(2, "root"), (4, "alice"), (7, "old")]
        );
        assert_eq!(lines[1].gecos, "Alice Wang");
        assert_eq!(lines[2].inline_hash.as_deref(), Some("$1$abc$def"));
        assert_eq!(errors.iter().map(|e| e.line).collect::<Vec<_>>(), vec![5, 6]);
    }

    #[test]
    fn shadow_and_group() {
        let (shadow, errors) = parse_shadow(
            "root:*:20000:0:99999:7:::\r\nalice:$y$j9T$salt$hash:20659:0:99999:7:::\ncarol:$6$Xy9\nbob:!::0:99999:7:::\n",
        );
        assert_eq!(shadow.len(), 3);
        assert_eq!(shadow[1].hash, "$y$j9T$salt$hash");
        assert_eq!(shadow[1].lastchg_days, Some(20659));
        assert_eq!(shadow[2].lastchg_days, None);
        assert_eq!((errors[0].file.as_str(), errors[0].line), ("shadow", 3));

        let (groups, errors) = parse_group("speech:x:6500:alice, bob\nempty:x:6501:\nbad:x:z:\n");
        assert_eq!(groups[0].members, ["alice", "bob"]);
        assert!(groups[1].members.is_empty());
        assert_eq!(errors.len(), 1);
    }
}
