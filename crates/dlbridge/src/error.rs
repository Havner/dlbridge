//! The client's errors.

use std::io;
use std::path::PathBuf;

/// What can go wrong talking to the shim.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("connect to {}: {source}", path.display())]
    Connect { path: PathBuf, source: io::Error },
    #[error("the shim refused the connection: another client is attached")]
    Busy,
    #[error("the shim speaks protocol {shim}, this client {client}")]
    Version { shim: u32, client: u32 },
    #[error("the shim closed the connection")]
    Closed,
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
