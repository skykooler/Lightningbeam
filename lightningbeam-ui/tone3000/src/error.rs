use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// Transport-level failure (DNS, TLS, connection, timeout...).
    Http(String),
    /// Non-success HTTP status with no more specific variant.
    Status { code: u16, body: String },
    /// Not signed in, or the refresh token is no longer valid. Run the sign-in flow.
    Unauthenticated,
    /// 403: e.g. a private tone, or an endpoint reserved for commercial partners.
    Forbidden,
    /// 404: e.g. a deleted tone.
    NotFound,
    /// 429. `retry_after` is in seconds when the server said so.
    RateLimited { retry_after: Option<u64> },
    /// OAuth-level failure (error redirect, bad state, token endpoint error).
    OAuth(String),
    /// A response or callback could not be understood.
    Parse(String),
    Io(std::io::Error),
    /// The user closed the TONE3000 window without choosing, or the caller cancelled.
    Canceled,
    /// Gave up waiting for the browser to come back.
    Timeout,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Http(e) => write!(f, "network error: {e}"),
            Error::Status { code, body } => write!(f, "TONE3000 returned HTTP {code}: {body}"),
            Error::Unauthenticated => write!(f, "not signed in to TONE3000"),
            Error::Forbidden => write!(f, "access to this TONE3000 item is not allowed"),
            Error::NotFound => write!(f, "not found on TONE3000 (it may have been deleted)"),
            Error::RateLimited { retry_after: Some(s) } => {
                write!(f, "TONE3000 rate limit reached; retry in {s}s")
            }
            Error::RateLimited { retry_after: None } => write!(f, "TONE3000 rate limit reached"),
            Error::OAuth(e) => write!(f, "TONE3000 sign-in failed: {e}"),
            Error::Parse(e) => write!(f, "unexpected TONE3000 response: {e}"),
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Canceled => write!(f, "canceled"),
            Error::Timeout => write!(f, "timed out waiting for TONE3000 sign-in"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<ureq::Error> for Error {
    fn from(e: ureq::Error) -> Self {
        Error::Http(e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Parse(e.to_string())
    }
}
