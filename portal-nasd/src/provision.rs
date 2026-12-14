//! Directory provisioning and permission repair (DESIGN §10.4).
//!
//! Repair is a collaboration convenience, not a security boundary: it only ever adds bits,
//! and a file's owner can take them away again until the next scan.

/// Bits repair may add: group and other permissions plus setgid.
const REPAIRABLE: u32 = 0o2077;

/// Mode a directory inside a volume should have, given the volume's own mode: group and
/// other bits raised to at least the volume's, setgid added. Never removes a bit and never
/// touches the owner bits or sticky.
pub fn repair_dir_mode(current: u32, volume_mode: u32) -> u32 {
    current | (volume_mode & REPAIRABLE)
}

/// Same for a regular file: no setgid, and execute is only granted where the owner already
/// has it (a data file does not become executable).
pub fn repair_file_mode(current: u32, volume_mode: u32) -> u32 {
    let mut add = volume_mode & 0o066;
    if current & 0o100 != 0 {
        add |= volume_mode & 0o011;
    }
    current | add
}

/// Parses the snapshot's octal mode string, e.g. `"3775"`.
pub fn parse_mode(s: &str) -> Option<u32> {
    u32::from_str_radix(s, 8).ok().filter(|m| *m <= 0o7777)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_repair_only_adds() {
        // `mkdir` under umask 022 inside a rw/ro volume.
        assert_eq!(repair_dir_mode(0o755, 0o2775), 0o2775);
        // Already wider than the volume asks for: left alone.
        assert_eq!(repair_dir_mode(0o2777, 0o2775), 0o2777);
        // Sticky of the volume root is not propagated to subdirectories.
        assert_eq!(repair_dir_mode(0o700, 0o3775), 0o2775);
    }

    #[test]
    fn file_repair_keeps_data_files_non_executable() {
        assert_eq!(repair_file_mode(0o600, 0o2775), 0o664);
        assert_eq!(repair_file_mode(0o700, 0o2775), 0o775);
        assert_eq!(repair_file_mode(0o644, 0o2750), 0o644);
    }

    #[test]
    fn mode_strings() {
        assert_eq!(parse_mode("3775"), Some(0o3775));
        assert_eq!(parse_mode("0"), Some(0));
        assert_eq!(parse_mode("9"), None);
        assert_eq!(parse_mode("17777"), None);
    }
}
