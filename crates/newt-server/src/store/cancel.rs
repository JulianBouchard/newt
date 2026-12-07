/// What a cancel request found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelRequest {
    SessionNotFound,
    /// No turn holds a live lease, or `turn` names another one.
    NotRunning,
    /// The turn the flag now names.
    Requested(String),
}
