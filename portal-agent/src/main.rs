//! Linux agent: pulls the team snapshot and merges it into the local passwd / shadow /
//! group / authorized_keys, then sets up the team's volumes on the NAS (DESIGN §6, §10.4).
//! Runs as root: `follow` as a service that hears of changes at once, `sync` from a timer
//! as a safety net.

mod access;
mod client;
mod config;
mod etc;
mod files;
mod fsx;
mod homes;
mod host_groups;
mod hostgpu;
mod jobs;
mod keys;
mod listing;
mod mounts;
mod quota;
mod state;
mod storage;
mod sync;

use anyhow::{bail, Result};

const DEFAULT_CONFIG: &str = "/etc/account-agent/config.toml";

const USAGE: &str = "usage: portal-agent sync [--dry-run]
       portal-agent follow
       portal-agent report
       portal-agent host-gpus
       portal-agent jobs [--once]

  sync        one run: accounts, then the volumes' directories
  --dry-run   show what a run would change; writes nothing
  follow      stay connected and run `sync` as soon as something changed in the portal
  report      tell the portal this machine's hostname and GPUs, and nothing else
  host-gpus   show who uses a GPU outside containers that the plans do not give them
              now, and when that is stopped; changes nothing
  jobs        stay and do the portal's work on the NAS: moving old directories into
              volumes and repairing group and modes (one machine that mounts the NAS)
  --once      do the jobs that are waiting, then exit

The configuration is read from /etc/account-agent/config.toml, or from the file named in
ACCOUNT_AGENT_CONFIG.";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = || {
        let path = std::env::var("ACCOUNT_AGENT_CONFIG").unwrap_or_else(|_| DEFAULT_CONFIG.into());
        config::Config::load(&path)
    };
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["sync"] => {
            let config = config()?;
            let done = sync::sync(&config, false);
            // The GPU and mount files too, in case `follow` is not running.
            if let Ok(client) = client::Client::new(&config) {
                access::tick(&client, &config);
            }
            done
        }
        ["sync", "--dry-run"] => sync::sync(&config()?, true),
        ["follow"] => sync::follow(&config()?),
        ["report"] => access::report_now(&config()?),
        ["host-gpus"] => hostgpu::show(&config()?),
        ["jobs"] | ["jobs", "--once"] => jobs::run(&config()?, args.len() == 2),
        _ => bail!("{USAGE}"),
    }
}
