use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error, Serialize, Clone)]
#[serde(tag = "code", content = "message")]
pub enum ScanError {
    #[error("Scan was cancelled")]
    Cancelled,

    #[error("Arena capacity exceeded: {0}")]
    CapacityExceeded(String),

    #[error("Invalid scan root path: {0}")]
    InvalidRoot(String),

    #[error("I/O error: {0}")]
    Io(String),

    #[error("Stale snapshot ID (requested {requested}, current {current})")]
    StaleSnapshot { requested: u64, current: u64 },

    #[error("No active scan snapshot available")]
    NoSnapshot,

    #[error("Invalid node ID: {0}")]
    InvalidNodeId(u32),

    #[error("Administrator privileges required for raw NTFS MFT scan")]
    PrivilegeRequired,

    #[error("This item cannot be deleted here: {0}")]
    BlockedSystemPath(String),

    #[error("Internal error: {0}")]
    Internal(String),
}

impl From<std::io::Error> for ScanError {
    fn from(err: std::io::Error) -> Self {
        ScanError::Io(err.to_string())
    }
}
