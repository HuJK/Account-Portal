//! Domain layer: value objects, entities, services and ports.
//! No IO and no SQL here; everything external is behind a trait in [`ports`] (DESIGN §9).

pub mod authz;
pub mod entity;
pub mod error;
pub mod gpu_rules;
pub mod import;
pub mod password;
pub mod ports;
pub mod service;
pub mod storage;
pub mod tag;
pub mod vo;
pub mod webauthn;

pub use error::DomainError;
