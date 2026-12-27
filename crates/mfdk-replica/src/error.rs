use std::fmt;
use std::io;

use crate::wire::Wire;

/// Why a replica cannot go on. Each error names the exit code the process
/// ends with; the library never exits by itself.
#[derive(Debug)]
pub enum Error {
    /// The store directory holds a storage format this build cannot read.
    /// The store is left as it is.
    StoreFormat { found: String },
    /// A complete record of the store does not decode. The store is left as
    /// it is.
    StoreUnreadable { file: &'static str, offset: u64 },
    /// Another process runs on the store. The store is left as it is.
    StoreInUse,
    /// A write would take the store past its bound. Nothing of it was
    /// written.
    StoreFull { bound: u64, needed: u64 },
    /// A replica joining the set met a peer that speaks no wire version
    /// this build speaks.
    NoCommonWire { ours: Wire, theirs: Wire },
    /// A state handed to the log does not decode.
    StateUndecodable(String),
    /// A log entry's body does not decode: another build wrote it.
    EntryUndecodable(String),
    /// The admission layer met an entry the leader never appends: a
    /// command under a digest that is not enabled, or an enable that
    /// changes an enabled digest.
    Admission(String),
    /// The build lacks a command digest the log enables or uses.
    UnknownDigest { command: String },
    /// The store or a snapshot belongs to an instance of another config
    /// hash: another `breaking` value or family member. Nothing is
    /// written, and the store is left as it is.
    ConfigHash { of: &'static str },
    /// The witness leads, an engine voter in contact needs entries below
    /// its log start, and no other engine voter is left to send it a
    /// snapshot: no engine holds the state at that log start.
    LogStranded,
    /// openraft stopped on a write or apply the store refused, which
    /// recorded the code to exit with ([`crate::store::Store::exit_code`])
    /// and why.
    Stopped { code: u8, why: String },
    /// The restart rules stopped the replica on its emptied store, to
    /// start again and join fresh: a designed rejoin, named by its rule.
    Restarted(&'static str),
    /// A file or socket operation failed.
    Io(io::Error),
}

impl Error {
    /// The process exit code: 78 for what this build refuses to read, 70 for
    /// a full store and an internal error, 75 for a designed rejoin, 1 for
    /// anything unexpected.
    ///
    /// ```
    /// use mfdk_replica::Error;
    /// let full = Error::StoreFull { bound: 12 << 20, needed: 13 << 20 };
    /// assert_eq!(full.exit_code(), 70);
    /// assert_eq!(Error::Restarted("rule 6").exit_code(), 75);
    /// ```
    pub fn exit_code(&self) -> u8 {
        match self {
            Error::StoreFormat { .. }
            | Error::StoreUnreadable { .. }
            | Error::StoreInUse
            | Error::NoCommonWire { .. }
            | Error::StateUndecodable(_)
            | Error::EntryUndecodable(_)
            | Error::UnknownDigest { .. }
            | Error::ConfigHash { .. } => 78,
            Error::Admission(_) => 70,
            Error::StoreFull { .. } | Error::LogStranded => 70,
            Error::Restarted(_) => 75,
            Error::Stopped { code, .. } => *code,
            Error::Io(_) => 1,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::StoreFormat { found } => write!(f, "store format {found:?} is not readable"),
            Error::StoreUnreadable { file, offset } => {
                write!(f, "store file {file} does not decode at byte {offset}")
            }
            Error::StoreInUse => write!(f, "another process runs on the store"),
            Error::StoreFull { bound, needed } => {
                write!(f, "store_full: {needed} bytes needed, bound {bound}")
            }
            Error::LogStranded => write!(f, "log_stranded: no engine holds the log start"),
            Error::Stopped { why, .. } => write!(f, "the log stopped on a refused write: {why}"),
            Error::Restarted(why) => write!(f, "rejoin: {why}"),
            Error::NoCommonWire { ours, theirs } => write!(
                f,
                "no common wire version: ours {}..={}, theirs {}..={}",
                ours.min, ours.max, theirs.min, theirs.max
            ),
            Error::StateUndecodable(why) => write!(f, "state does not decode: {why}"),
            Error::EntryUndecodable(why) => write!(f, "log entry does not decode: {why}"),
            Error::Admission(why) => write!(f, "admission: {why}"),
            Error::UnknownDigest { command } => {
                write!(
                    f,
                    "the log enables or uses {command} under a digest this build lacks"
                )
            }
            Error::ConfigHash { of } => {
                write!(f, "the {of} belongs to an instance of another config hash")
            }
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
