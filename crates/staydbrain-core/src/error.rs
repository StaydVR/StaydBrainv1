use std::{fmt, io};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct Error {
    pub kind: &'static str,
    pub message: String,
    pub reasons: Vec<String>,
}

impl Error {
    pub fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            reasons: Vec::new(),
        }
    }
    pub fn validation(message: impl Into<String>) -> Self {
        Self::new("ValidationError", message)
    }
    pub fn security(reason: &str) -> Self {
        Self::rejected(vec![reason.to_owned()])
    }
    pub(crate) fn rejected(mut reasons: Vec<String>) -> Self {
        reasons.sort();
        reasons.dedup();
        Self {
            kind: "SecurityError",
            message: format!("input rejected: {}", reasons.join(", ")),
            reasons,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::NotFound => "FileNotFoundError",
            io::ErrorKind::PermissionDenied => "PermissionError",
            io::ErrorKind::AlreadyExists => "FileExistsError",
            _ => "OSError",
        };
        Self::new(kind, error.to_string())
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::{Error::SqliteFailure, ErrorCode};
        let kind = match &error {
            SqliteFailure(code, _) => match code.code {
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => "DatabaseError",
                ErrorCode::ConstraintViolation => "IntegrityError",
                _ => "OperationalError",
            },
            _ => "OperationalError",
        };
        let message = match &error {
            SqliteFailure(_, Some(message)) => message.clone(),
            _ => error.to_string(),
        };
        Self::new(kind, message)
    }
}
