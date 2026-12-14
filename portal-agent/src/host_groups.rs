//! docker / sudo attributes → membership of local system groups (DESIGN §6.3).
//!
//! The one exception to "never touch lines with gid < 1000": only the member field of an
//! existing group line changes. The agent never creates the group and never removes a
//! member it did not add itself.

use std::collections::BTreeSet;

/// First candidate that exists in the local `/etc/group`; `None` → skip and log.
pub fn pick_local_group<'a>(candidates: &'a [String], local_groups: &BTreeSet<String>) -> Option<&'a str> {
    candidates
        .iter()
        .map(String::as_str)
        .find(|c| local_groups.contains(*c))
}

/// New member field = (current − what the agent added last time) ∪ wanted.
/// Members an administrator added by hand are not in `previously_added` and stay.
pub fn merge_members(
    current: &[String],
    previously_added: &BTreeSet<String>,
    wanted: &BTreeSet<String>,
) -> Vec<String> {
    let mut members: Vec<String> = current
        .iter()
        .filter(|m| !previously_added.contains(*m) || wanted.contains(*m))
        .cloned()
        .collect();
    for w in wanted {
        if !members.contains(w) {
            members.push(w.clone());
        }
    }
    members
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }
    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn picks_the_first_existing_group() {
        let candidates = list(&["sudo", "wheel"]);
        assert_eq!(pick_local_group(&candidates, &set(&["root", "wheel"])), Some("wheel"));
        assert_eq!(pick_local_group(&candidates, &set(&["sudo", "wheel"])), Some("sudo"));
        assert_eq!(pick_local_group(&candidates, &set(&["root"])), None);
        assert_eq!(pick_local_group(&[], &set(&["sudo"])), None);
    }

    #[test]
    fn adds_wanted_and_removes_only_its_own() {
        // localadmin was added by hand; bob was added by the agent and lost the attribute.
        let current = list(&["localadmin", "alice", "bob"]);
        let previously = set(&["alice", "bob"]);
        let wanted = set(&["alice", "carol"]);
        assert_eq!(
            merge_members(&current, &previously, &wanted),
            list(&["localadmin", "alice", "carol"])
        );
        // Attribute refused on this node (`[]`): wanted is empty, earlier additions go.
        assert_eq!(merge_members(&current, &previously, &set(&[])), list(&["localadmin"]));
        // Idempotent.
        let once = merge_members(&current, &previously, &wanted);
        assert_eq!(merge_members(&once, &wanted, &wanted), once);
    }
}
