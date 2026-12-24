use thiserror::Error;


#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AiError {
    #[error("canceled")]
    Canceled,
    /// The runtime, the model or the connection to it failed, so another request would fail too.
    #[error("{0}")]
    Unavailable(String),
    /// The model answered this request, but the answer can't be used.
    #[error("{0}")]
    BadAnswer(String),
}


impl From<String> for AiError {
    fn from(message: String) -> Self {
        AiError::Unavailable(message)
    }
}
