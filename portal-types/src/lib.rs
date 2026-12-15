//! Wire types shared by the server, the Linux agent and the NAS daemon.
//! Anything that crosses a process boundary as JSON lives here (DESIGN §9.1).

pub mod access;
pub mod files;
pub mod homes;
pub mod import;
pub mod jobs;
pub mod nodes;
pub mod profile;
pub mod quota;
pub mod snapshot;
pub mod storage;

pub use snapshot::HostGroup;
