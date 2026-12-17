use std::{io, path::PathBuf};
use thiserror::Error;

/// Search setup and runtime failures. A failed walk can yield earlier matches.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SearchError {
    /// Directory traversal or ignore-file failure.
    #[error("filesystem traversal failed: {0}")]
    Walk(#[from] ignore::Error),
    /// Invalid or oversized regular expression.
    #[error("invalid search expression: {0}")]
    Regex(#[from] regex::Error),
    /// Invalid glob or glob set.
    #[error("invalid search glob: {0}")]
    Glob(#[from] globset::Error),
    /// Invalid combination of options.
    #[error("{0}")]
    InvalidOptions(&'static str),
    /// A snapshot root or result could not be made absolute.
    #[error("cannot resolve {path}: {source}")]
    Resolve {
        /// Path being resolved.
        path: PathBuf,
        /// Underlying system error.
        source: io::Error,
    },
    /// Filesystem timestamp unavailable.
    #[error("cannot read metadata for {path}: {source}")]
    Metadata {
        /// Path being inspected.
        path: PathBuf,
        /// Underlying system error.
        source: io::Error,
    },
    /// Worker creation failed.
    #[error("could not start search worker: {0}")]
    Start(#[source] io::Error),
    /// A custom predicate panicked in an unwinding build.
    #[error("a custom search filter panicked")]
    FilterPanicked,
    /// Unexpected background walker panic.
    #[error("the search worker panicked")]
    WorkerPanicked,
    /// The caller stopped a query before completion.
    #[error("search cancelled")]
    Cancelled,
}
