//! Volume permission model (DESIGN §10.2, §10.3). Pure functions shared by the portal UI
//! ("my access to each volume") and by the snapshot built for portal-nasd.

use serde::{Deserialize, Serialize};

use crate::entity::{ChildOwner, ChildPolicy};
use crate::error::{DomainError, Result};

pub use portal_types::storage::{OtherMode, Rw};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    None,
    ReadOnly,
    ReadWrite,
}

/// POSIX only looks at the group bits for group members, hence `other ≤ group`.
pub fn check_modes(group_mode: Rw, other_mode: OtherMode) -> Result<()> {
    if other_mode == OtherMode::Rw && group_mode == Rw::Ro {
        return Err(DomainError::Invalid("other_mode must not exceed group_mode".into()));
    }
    Ok(())
}

/// Member of the volume's group → group_mode, otherwise other_mode.
pub fn effective_access(is_member: bool, group_mode: Rw, other_mode: OtherMode) -> Access {
    if is_member {
        match group_mode {
            Rw::Ro => Access::ReadOnly,
            Rw::Rw => Access::ReadWrite,
        }
    } else {
        match other_mode {
            OtherMode::None => Access::None,
            OtherMode::Ro => Access::ReadOnly,
            OtherMode::Rw => Access::ReadWrite,
        }
    }
}

/// Directory mode for `root:<group>`: setgid always, sticky when it has sub-volumes.
pub fn dir_mode(group_mode: Rw, other_mode: OtherMode, has_children: bool) -> u32 {
    let special = if has_children { 0o3000 } else { 0o2000 };
    let group = match group_mode {
        Rw::Ro => 0o050,
        Rw::Rw => 0o070,
    };
    let other = match other_mode {
        OtherMode::None => 0o000,
        OtherMode::Ro => 0o005,
        OtherMode::Rw => 0o007,
    };
    special | 0o700 | group | other
}

/// A volume's `name`: one directory name on the NAS. Capitals, spaces inside and non-ASCII
/// are fine; what is refused is anything that would not stay one path component, or one
/// field of the line based node list of `portal_nfs`.
fn check_dir_name(s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= 255
        && !s.starts_with('.')
        && s == s.trim()
        && !s.chars().any(|c| c == '/' || c.is_control());
    if ok {
        Ok(())
    } else {
        Err(DomainError::Invalid(format!(
            "volume name is not a usable directory name: {s:?}"
        )))
    }
}

/// Where a volume lives below the storage root: its parent's path and its own name, e.g.
/// `Dataset/Audio/AVSR`; directly in the storage (`parent` empty) it is just the name
/// (DESIGN §10.3). The owning group is not part of it, so renaming the group or giving the
/// volume to another group moves nothing.
pub fn volume_path(parent: &str, name: &str) -> Result<String> {
    check_dir_name(name)?;
    Ok(if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    })
}

/// A managed directory the way NFS clients name it: `address:/path`, e.g.
/// `10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio`. A compute node's kernel knows the
/// directory by this name wherever the export is mounted, so this, not a mount point, is
/// what the `portal_nfs` module is given (DESIGN §10.7). `host` must be an address.
pub fn nfs_target(host: &str, root: &str, path: &str) -> Result<String> {
    portal_types::nodes::nfs_target(host, root, path).map_err(DomainError::Invalid)
}

/// One volume of a storage, as far as the kernel module is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeRule<'a> {
    /// Relative to the storage root.
    pub path: &'a str,
    pub gid: u32,
    pub group_mode: Rw,
    pub other_mode: OtherMode,
}

/// What a compute node writes to `/proc/fs/portal_nfs/nodes`: every volume and sub-volume
/// as one flat line with its full path on the NAS, then `commit`. The order does not
/// matter; the module finds the governing line for a file by going up from it.
pub fn kmod_nodes(host: &str, root: &str, rules: &[NodeRule<'_>]) -> Result<String> {
    let mut out = String::new();
    for r in rules {
        let target = nfs_target(host, root, r.path)?;
        let line = portal_types::nodes::kmod_line(r.gid, r.group_mode, r.other_mode, &target);
        out.push_str(&line.map_err(DomainError::Invalid)?);
    }
    out.push_str("commit\n");
    Ok(out)
}

/// A row of `volume_templates.spec` (DESIGN §10.3): what a volume created with it brings
/// along. It says nothing about where the volume goes; that is wherever it is created.
/// Copied at creation; later edits to the template do not touch existing volumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateSpec {
    pub key: String,
    pub name: String,
    pub group_mode: Rw,
    #[serde(default)]
    pub subs: Vec<SubSpec>,
}

/// A volume the template makes below the new one. What others may do follows the group's
/// visibility, as for any new volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubSpec {
    pub name: String,
    pub group_mode: Rw,
    /// Who else may create volumes below it; absent: its managers only.
    #[serde(default)]
    pub children: Option<ChildSpec>,
    #[serde(default)]
    pub subs: Vec<SubSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildSpec {
    pub create: ChildPolicy,
    /// Whose a volume created there is by default.
    #[serde(default)]
    pub owner: ChildOwner,
}

/// Levels of `subs` a template may nest.
pub const MAX_TEMPLATE_DEPTH: usize = 4;

#[cfg(test)]
mod tests {
    use super::*;

    /// The four directories of the example in DESIGN §10.4.
    #[test]
    fn dir_modes_match_the_design_example() {
        assert_eq!(dir_mode(Rw::Rw, OtherMode::Ro, true), 0o3775); // imagenet
        assert_eq!(dir_mode(Rw::Ro, OtherMode::Ro, false), 0o2755); // raw
        assert_eq!(dir_mode(Rw::Ro, OtherMode::Ro, true), 0o3755); // preprocessed
        assert_eq!(dir_mode(Rw::Rw, OtherMode::Ro, false), 0o2775); // alice-224px
        assert_eq!(dir_mode(Rw::Ro, OtherMode::None, false), 0o2750);
    }

    /// The parent's path and the name, without the group.
    #[test]
    fn volume_paths() {
        assert_eq!(volume_path("", "Dataset").unwrap(), "Dataset");
        assert_eq!(volume_path("Dataset", "Audio").unwrap(), "Dataset/Audio");
        assert_eq!(
            volume_path("ModelWeight/LLM", "llama 3.1").unwrap(),
            "ModelWeight/LLM/llama 3.1"
        );
        assert_eq!(volume_path("Dataset", "語音").unwrap(), "Dataset/語音");
        for bad in ["", ".", "..", ".hidden", "a/b", "/a", " a", "a ", "a\nb", "a\tb"] {
            assert!(volume_path("Dataset", bad).is_err(), "{bad:?}");
            assert!(volume_path("", bad).is_err(), "{bad:?}");
        }
        assert!(volume_path("Dataset", &"x".repeat(255)).is_ok());
        assert!(volume_path("Dataset", &"x".repeat(256)).is_err());
    }

    /// The list of DESIGN §10.7: every volume is one line with its full path, whatever its
    /// depth.
    #[test]
    fn kmod_list_is_flat() {
        let rule = |path, gid, group_mode, other_mode| NodeRule {
            path,
            gid,
            group_mode,
            other_mode,
        };
        let text = volume_path("Dataset", "Text").unwrap();
        let raw = volume_path(&text, "raw").unwrap();
        let list = kmod_nodes(
            "10.0.0.7",
            "/mnt/MainPool/Storage",
            &[
                rule("Dataset/Audio", 6501, Rw::Rw, OtherMode::None),
                rule("Dataset/Video", 6502, Rw::Rw, OtherMode::Ro),
                rule(&text, 6501, Rw::Rw, OtherMode::Ro),
                rule(&raw, 6501, Rw::Ro, OtherMode::Ro),
                rule("ModelWeight/llama", 6503, Rw::Rw, OtherMode::None),
                rule("Code/trainer", 6504, Rw::Ro, OtherMode::None),
            ],
        )
        .unwrap();
        assert_eq!(
            list,
            "6501 rw none 10.0.0.7:/mnt/MainPool/Storage/Dataset/Audio\n\
             6502 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Video\n\
             6501 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Text\n\
             6501 ro ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/Text/raw\n\
             6503 rw none 10.0.0.7:/mnt/MainPool/Storage/ModelWeight/llama\n\
             6504 ro none 10.0.0.7:/mnt/MainPool/Storage/Code/trainer\n\
             commit\n"
        );
        assert_eq!(
            kmod_nodes("10.0.0.7", "/mnt/MainPool/Storage", &[]).unwrap(),
            "commit\n"
        );
    }

    #[test]
    fn nfs_targets() {
        assert_eq!(
            nfs_target("10.0.0.7", "/pool/", "/a//b/").unwrap(),
            "10.0.0.7:/pool/a/b"
        );
        assert_eq!(
            nfs_target("2001:db8::7", "/pool", "a").unwrap(),
            "[2001:db8::7]:/pool/a"
        );
        assert!(nfs_target("nas07", "/pool", "a").is_err()); // the kernel cannot resolve names
        assert!(nfs_target("10.0.0.7", "pool", "a").is_err());
        assert!(nfs_target("10.0.0.7", "/pool", "a/../b").is_err());
        assert!(nfs_target("10.0.0.7", "/", "").is_err());
        let wide = NodeRule {
            path: "a",
            gid: 1,
            group_mode: Rw::Ro,
            other_mode: OtherMode::Rw,
        };
        assert!(kmod_nodes("10.0.0.7", "/pool", &[wide]).is_err());
    }

    #[test]
    fn access() {
        assert_eq!(effective_access(true, Rw::Rw, OtherMode::None), Access::ReadWrite);
        assert_eq!(effective_access(true, Rw::Ro, OtherMode::Ro), Access::ReadOnly);
        assert_eq!(effective_access(false, Rw::Rw, OtherMode::None), Access::None);
        assert_eq!(effective_access(false, Rw::Rw, OtherMode::Ro), Access::ReadOnly);
        assert!(check_modes(Rw::Ro, OtherMode::Rw).is_err());
        assert!(check_modes(Rw::Rw, OtherMode::Rw).is_ok());
    }

    #[test]
    fn template_json_from_the_design() {
        let spec: TemplateSpec = serde_json::from_str(
            r#"{ "key": "dataset", "name": "Dataset", "group_mode": "rw",
                 "subs": [
                   {"name": "raw", "group_mode": "rw"},
                   {"name": "preprocessed", "group_mode": "rw",
                    "children": {"create": "everyone", "owner": "creator"}}
                 ] }"#,
        )
        .unwrap();
        assert_eq!(spec.subs.len(), 2);
        assert_eq!(spec.subs[0].children, None);
        let open = spec.subs[1].children.unwrap();
        assert_eq!((open.create, open.owner), (ChildPolicy::Everyone, ChildOwner::Creator));
        let plain: ChildSpec = serde_json::from_str(r#"{"create": "members"}"#).unwrap();
        assert_eq!(plain.owner, ChildOwner::Project);
    }
}
