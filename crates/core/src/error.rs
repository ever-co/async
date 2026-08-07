//! Unified error type shared across the core and every plugin.

/// Errors surfaced by the pipeline, plugins, and storage.
#[derive(Debug, thiserror::Error)]
pub enum AsyncError {
    #[error("config error: {0}")]
    Config(String),
    #[error("channel error: {0}")]
    Channel(String),
    #[error("connector error: {0}")]
    Connector(String),
    #[error("llm error: {0}")]
    Llm(String),
    #[error("notify error: {0}")]
    Notify(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("http error: {0}")]
    Http(String),
    #[error("verification failed: {0}")]
    Verification(String),
    /// No usable credential was presented, or it did not verify.
    ///
    /// Every credential failure — unknown user, wrong password, expired
    /// session, bad API key — collapses to this one variant on purpose, so a
    /// caller cannot probe which of those it was.
    #[error("unauthorized")]
    Unauthorized(String),
    /// Authenticated, but not allowed to do this.
    #[error("forbidden: {action} requires {resource}")]
    Forbidden { action: String, resource: String },
    #[error("not found: {0}")]
    NotFound(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type Result<T> = std::result::Result<T, AsyncError>;
