//! Reading and replacing the account files (DESIGN §6.2 step 5).

use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result};

use crate::files::Local;
use crate::fsx::{Dir, Meta};

fn read(etc: &Path, name: &str) -> Result<Vec<u8>> {
    std::fs::read(etc.join(name)).with_context(|| format!("read {}", etc.join(name).display()))
}

pub fn read_local(etc: &Path) -> Result<Local> {
    Ok(Local {
        passwd: read(etc, "passwd")?,
        shadow: read(etc, "shadow")?,
        group: read(etc, "group")?,
        gshadow: match std::fs::read(etc.join("gshadow")) {
            Ok(data) => Some(data),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("read {}", etc.join("gshadow").display())),
        },
    })
}

/// Replaces the files that differ, each one atomically and with a `.bak` of what was there.
/// Owner and mode of a file stay what they were: Debian keeps shadow at `root:shadow 0640`,
/// and narrowing it would break what reads it through that group.
///
/// Groups go first and shadow last: an interrupted run then leaves accounts that cannot log
/// in yet, never accounts whose group is missing. The caller has not saved its state at
/// that point, so the next run does everything again.
pub fn apply(etc: &Path, old: &Local, new: &Local) -> Result<Vec<&'static str>> {
    let dir = Dir::open(etc).with_context(|| format!("open {}", etc.display()))?;
    let empty = Vec::new();
    let plan: [(&'static str, &Vec<u8>, &Vec<u8>, u32); 4] = [
        ("group", &old.group, &new.group, 0o644),
        (
            "gshadow",
            old.gshadow.as_ref().unwrap_or(&empty),
            new.gshadow.as_ref().unwrap_or(&empty),
            0o600,
        ),
        ("passwd", &old.passwd, &new.passwd, 0o644),
        ("shadow", &old.shadow, &new.shadow, 0o600),
    ];
    let mut replaced = Vec::new();
    for (name, before, after, default_mode) in plan {
        if before == after {
            continue;
        }
        let meta = match std::fs::metadata(etc.join(name)) {
            Ok(m) => Meta {
                uid: m.uid(),
                gid: m.gid(),
                mode: m.mode() & 0o7777,
            },
            Err(_) => Meta {
                uid: 0,
                gid: 0,
                mode: default_mode,
            },
        };
        let backup = format!("{name}.bak");
        dir.replace(OsStr::new(&backup), before, meta)
            .with_context(|| format!("write {}", etc.join(&backup).display()))?;
        dir.replace(OsStr::new(name), after, meta)
            .with_context(|| format!("write {}", etc.join(name).display()))?;
        replaced.push(name);
    }
    Ok(replaced)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::files::tests as fixture;
    use crate::fsx::tests::Tmp;

    #[test]
    fn replaces_only_what_changed_and_keeps_modes() {
        let tmp = Tmp::new("etc");
        let etc = &tmp.0;
        let old = fixture::local();
        for (name, data, mode) in [
            ("passwd", &old.passwd, 0o644),
            ("shadow", &old.shadow, 0o640),
            ("group", &old.group, 0o644),
        ] {
            std::fs::write(etc.join(name), data).unwrap();
            std::fs::set_permissions(etc.join(name), std::fs::Permissions::from_mode(mode)).unwrap();
        }
        // this system has no gshadow
        let on_disk = read_local(etc).unwrap();
        assert_eq!(on_disk.gshadow, None);
        assert_eq!(on_disk.passwd, old.passwd);

        let mut new = on_disk.clone();
        new.passwd
            .extend_from_slice(b"alice:x:5001:5001::/home/alice:/bin/bash\n");
        new.shadow.extend_from_slice(b"alice:!:20000:0:99999:7:::\n");
        assert_eq!(apply(etc, &on_disk, &new).unwrap(), ["passwd", "shadow"]);
        assert_eq!(read_local(etc).unwrap(), new);
        let mode = |n: &str| std::fs::metadata(etc.join(n)).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            (mode("passwd"), mode("shadow"), mode("shadow.bak")),
            (0o644, 0o640, 0o640)
        );
        assert_eq!(std::fs::read(etc.join("passwd.bak")).unwrap(), old.passwd);
        assert!(!etc.join("group.bak").exists(), "group did not change");
        assert!(
            !etc.join("gshadow").exists(),
            "a file that was not there is not invented"
        );
        // nothing to do the second time
        assert!(apply(etc, &new, &new).unwrap().is_empty());
        // a missing passwd is an error, not an empty system
        std::fs::remove_file(etc.join("passwd")).unwrap();
        assert!(read_local(etc).is_err());
    }
}
