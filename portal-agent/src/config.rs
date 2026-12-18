//! `/etc/account-agent/config.toml` (DESIGN §6.1).

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use portal_types::HostGroup;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// `https://portal.example.edu`. Plain `http://` is accepted for a server on this
    /// machine or a lab network you trust: the snapshot carries shadow hashes (§8).
    pub server: String,
    /// 0600 root; contains the machine token.
    pub token_file: String,
    /// PEM file with the CA that signed the portal's certificate, when it is not a public one.
    #[serde(default)]
    pub ca_file: Option<String>,
    #[serde(default)]
    pub authorized_keys_mode: AuthorizedKeysMode,
    /// Refuse a snapshot with fewer users than this (protects against a wiped server).
    #[serde(default = "default_min_users")]
    pub min_users_guard: usize,
    /// Attribute → candidate local groups; the first that exists wins. `[]` refuses the
    /// attribute on this node (DESIGN §6.3).
    #[serde(default = "default_host_groups")]
    pub host_groups: BTreeMap<HostGroup, Vec<String>>,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub jobs: JobsConfig,
    /// `jobs` only: how to reach the NAS to set quotas (DESIGN §10.11). Left out: this
    /// machine does not touch quotas.
    #[serde(default)]
    pub quota: Option<QuotaConfig>,
    #[serde(default)]
    pub paths: Paths,
    /// Outside containers each portal user may open only the GPUs the plans give them now
    /// (DESIGN §11.3); `false` leaves the host's GPUs open to everybody.
    #[serde(default = "yes")]
    pub host_gpus: bool,
}

/// Quotas are set on the NAS over ssh, as an account delegated only that.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaConfig {
    /// The account on the NAS, e.g. `portalquota`.
    #[serde(default)]
    pub ssh_user: Option<String>,
    /// Its private key; left out: ssh's own defaults for root.
    #[serde(default)]
    pub ssh_key: Option<PathBuf>,
    /// Where the NAS's host key is remembered after the first connection.
    #[serde(default = "known_hosts")]
    pub known_hosts: PathBuf,
    /// A program run as `{command} {address} "zfs …"` in place of ssh. Tests use this.
    #[serde(default)]
    pub command: Option<PathBuf>,
}

fn known_hosts() -> PathBuf {
    "/etc/account-agent/known_hosts".into()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthorizedKeysMode {
    /// `/etc/ssh/authorized_keys.d/<username>`, root owned (recommended).
    #[default]
    Central,
    /// `~user/.ssh/authorized_keys`.
    Home,
}

/// Volumes on the NAS (DESIGN §10.4, §10.7).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// Create, correct and archive volume directories through this machine's NFS mounts.
    /// Needs the export to keep root for it. For the machine that runs `portal-agent jobs`;
    /// a compute node only uses the volumes and leaves this off.
    #[serde(default)]
    pub provision: bool,
    /// Hand the volume list to the `portal_nfs` kernel module.
    #[serde(default)]
    pub kmod: KmodMode,
    /// Refuse to create anything in a directory that is not on NFS. Only tests, which
    /// stand a plain directory in for the NAS, turn this off.
    #[serde(default = "yes")]
    pub require_nfs: bool,
    /// `jobs` only: mount the NFS shares the portal lists as mount points, when this
    /// process may (root with CAP_SYS_ADMIN, and `mount.nfs` installed). Nothing is ever
    /// unmounted.
    #[serde(default = "yes")]
    pub automount: bool,
    /// Where they are mounted: `{mount_dir}/{address}/{path on the NAS}`.
    #[serde(default = "mount_dir")]
    pub mount_dir: PathBuf,
    /// `mount -o`. `retry=0` gives up at once instead of trying for minutes.
    #[serde(default = "mount_options")]
    pub mount_options: String,
    /// The program run as `{mount_command} -t nfs -o {options} {address}:{path} {directory}`.
    /// Tests put a stand-in here.
    #[serde(default = "mount_command")]
    pub mount_command: PathBuf,
}

fn mount_dir() -> PathBuf {
    "/mnt/account-portal".into()
}
fn mount_options() -> String {
    "rw,hard,nosuid,nodev,retry=0".into()
}
fn mount_command() -> PathBuf {
    "mount".into()
}

/// `portal-agent jobs`: how much it does at once (DESIGN §10.8).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobsConfig {
    /// Repairs running at the same time. Imports take a moment and never wait for one.
    #[serde(default = "jobs_parallel")]
    pub parallel: usize,
    /// Threads walking the directories of one repair. The time goes into waiting for the
    /// NAS, not into this machine's processors, so more than it has cores is right.
    #[serde(default = "repair_threads")]
    pub repair_threads: usize,
}

fn jobs_parallel() -> usize {
    4
}

fn repair_threads() -> usize {
    8
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            parallel: jobs_parallel(),
            repair_threads: repair_threads(),
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            provision: false,
            kmod: KmodMode::Auto,
            require_nfs: true,
            automount: true,
            mount_dir: mount_dir(),
            mount_options: mount_options(),
            mount_command: mount_command(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KmodMode {
    /// Write the list when the module is loaded, say so when it is not.
    #[default]
    Auto,
    /// A run fails when the module is not loaded.
    Required,
    Off,
}

/// Where things are. The defaults are the real places; tests point them elsewhere.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Paths {
    #[serde(default = "etc")]
    pub etc: PathBuf,
    #[serde(default = "state_dir")]
    pub state: PathBuf,
    #[serde(default = "keys_dir")]
    pub authorized_keys: PathBuf,
    #[serde(default = "mountinfo")]
    pub mountinfo: PathBuf,
    #[serde(default = "kmod_nodes")]
    pub kmod_nodes: PathBuf,
    #[serde(default = "proc_dir")]
    pub proc: PathBuf,
    #[serde(default = "systemd_dir")]
    pub systemd: PathBuf,
    #[serde(default = "dev_dir")]
    pub dev: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            etc: etc(),
            state: state_dir(),
            authorized_keys: keys_dir(),
            mountinfo: mountinfo(),
            kmod_nodes: kmod_nodes(),
            proc: proc_dir(),
            systemd: systemd_dir(),
            dev: dev_dir(),
        }
    }
}

fn yes() -> bool {
    true
}
fn etc() -> PathBuf {
    "/etc".into()
}
fn state_dir() -> PathBuf {
    "/var/lib/account-agent".into()
}
fn keys_dir() -> PathBuf {
    "/etc/ssh/authorized_keys.d".into()
}
fn mountinfo() -> PathBuf {
    "/proc/self/mountinfo".into()
}
fn kmod_nodes() -> PathBuf {
    "/proc/fs/portal_nfs/nodes".into()
}
fn proc_dir() -> PathBuf {
    "/proc".into()
}
fn systemd_dir() -> PathBuf {
    "/etc/systemd/system".into()
}
fn dev_dir() -> PathBuf {
    "/dev".into()
}

fn default_min_users() -> usize {
    1
}

fn default_host_groups() -> BTreeMap<HostGroup, Vec<String>> {
    BTreeMap::from([
        (HostGroup::Docker, vec!["docker".into()]),
        // sudo on Ubuntu, wheel on Fedora.
        (HostGroup::Sudo, vec!["sudo".into(), "wheel".into()]),
    ])
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {path}"))?;
        toml::from_str(&text).with_context(|| format!("parse {path}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn design_example_parses() {
        let config: Config = toml::from_str(
            r#"
            server = "https://portal.example.edu"
            token_file = "/etc/account-agent/token"
            authorized_keys_mode = "central"
            min_users_guard = 1

            [host_groups]
            docker = ["docker"]
            sudo   = []
            "#,
        )
        .unwrap();
        assert_eq!(config.authorized_keys_mode, AuthorizedKeysMode::Central);
        assert!(config.host_groups[&HostGroup::Sudo].is_empty());
    }

    #[test]
    fn defaults() {
        let config: Config = toml::from_str("server = \"https://p\"\ntoken_file = \"/t\"\n").unwrap();
        assert_eq!(config.min_users_guard, 1);
        assert_eq!(config.host_groups[&HostGroup::Sudo], vec!["sudo", "wheel"]);
        assert!(!config.storage.provision);
        assert_eq!(config.storage.kmod, KmodMode::Auto);
        assert_eq!(config.paths.etc, PathBuf::from("/etc"));
        assert_eq!(config.paths.kmod_nodes, PathBuf::from("/proc/fs/portal_nfs/nodes"));
    }

    #[test]
    fn storage_section_and_typos() {
        let config: Config = toml::from_str(
            "server = \"https://p\"\ntoken_file = \"/t\"\n[storage]\nprovision = true\nkmod = \"required\"\n",
        )
        .unwrap();
        assert!(config.storage.provision);
        assert_eq!(config.storage.kmod, KmodMode::Required);
        // a misspelt key is an error, not a silently ignored setting
        assert!(toml::from_str::<Config>("server = \"https://p\"\ntoken_file = \"/t\"\nmin_user_guard = 5\n").is_err());
    }
}
