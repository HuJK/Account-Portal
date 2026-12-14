use thiserror::Error;

/// The one error type of the domain layer. The server maps it to HTTP status codes in a
/// single place (DESIGN §9.3).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DomainError {
    #[error("invalid value: {0}")]
    Invalid(String),
    /// No session, or a wrong login. Never says which of the two.
    #[error("not authenticated")]
    Unauthenticated,
    #[error("forbidden")]
    Forbidden,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("too many attempts, retry in {retry_after} s")]
    TooManyRequests { retry_after: u64 },
    /// Skeleton placeholder; every occurrence maps to a work item in docs/ENGINEERING.md.
    #[error("not implemented: {0}")]
    Unimplemented(&'static str),
    /// Storage or environment failure. The message goes to the server log, not to the client.
    #[error("internal error")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, DomainError>;

pub(crate) fn invalid<T>(msg: impl Into<String>) -> Result<T> {
    Err(DomainError::Invalid(msg.into()))
}

pub(crate) fn conflict<T>(msg: impl Into<String>) -> Result<T> {
    Err(DomainError::Conflict(msg.into()))
}
