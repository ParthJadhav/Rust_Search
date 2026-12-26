use crate::{search::Visit, CancellationToken, SearchBuilder, SearchError};
use nucleo_matcher::{
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
    Config, Matcher, Utf32Str,
};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    path::{Component, Path, PathBuf},
    time::Duration,
};

struct Candidate {
    path: PathBuf,
    text: String,
}

// Use the walker's lexical definition of identity. Canonicalization would
// also collapse symlink aliases and would fail for paths removed mid-scan.
fn absolute(path: &Path) -> Result<PathBuf, SearchError> {
    crate::utils::absolute(path).map_err(|source| SearchError::Resolve {
        path: path.to_owned(),
        source,
    })
}

impl Candidate {
    fn new(mut path: PathBuf, roots: &[(&Path, PathBuf)]) -> Result<Self, SearchError> {
        // For a single root, entries already have the configured spelling.
        let normalized = (roots.len() > 1).then(|| absolute(&path)).transpose()?;
        let key = normalized.as_deref().unwrap_or(&path);
        let mut text = None;
        for (root, prefix) in roots {
            let Ok(suffix) = key.strip_prefix(prefix) else {
                continue;
            };
            // `/a/../b` starts with `/a` lexically but is not inside it.
            if suffix.components().any(|part| part == Component::ParentDir) {
                continue;
            }
            if suffix.as_os_str().is_empty() {
                // Explicit file root, possibly also found under a parent.
                path = root.to_path_buf();
            } else {
                text = Some(suffix.to_string_lossy().into_owned());
                if normalized.is_some() {
                    path = root.join(suffix);
                }
            }
            break;
        }
        let text = text.unwrap_or_else(|| {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned()
        });
        #[cfg(windows)]
        let text = text.replace('\\', "/");
        Ok(Self { path, text })
    }
}

/// How a timestamp-based refresh obtained its results.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "reused paths may be stale if the filesystem reports cached data"]
pub enum RefreshOutcome {
    /// The walker scanned the entire query.
    FullScan,
    /// At least one subtree reused rows after checking listings and metadata.
    Reused,
}

/// An in-memory set of paths for repeated fuzzy queries. Requires the `fuzzy`
/// feature. Filesystem changes become visible only after [`Self::refresh`] or
/// [`Self::refresh_trusting_timestamps`].
///
/// For overlapping roots, the first containing root determines both the
/// searchable relative text and the spelling of the returned path.
pub struct Snapshot {
    query: SearchBuilder,
    rows: Vec<Candidate>,
    /// Built by the first [`Self::refresh_trusting_timestamps`].
    #[cfg(unix)]
    index: Option<std::sync::Arc<crate::index::Index>>,
}

impl SearchBuilder {
    /// Scan once to prepare a reusable fuzzy search. Requires the `fuzzy` feature.
    ///
    /// # Errors
    /// Fails on the first search error or if `limit` is set. Truncating the
    /// walk first would let a good match disappear before ranking.
    pub fn snapshot(&self) -> Result<Snapshot, SearchError> {
        self.snapshot_cancellable(&CancellationToken::default())
    }

    /// As [`Self::snapshot`], with cooperative cancellation during scanning.
    /// Use a fresh token for each scan.
    ///
    /// # Errors
    /// Returns a search error or [`SearchError::Cancelled`] instead of a partial index.
    pub fn snapshot_cancellable(&self, token: &CancellationToken) -> Result<Snapshot, SearchError> {
        if self.limit.is_some() {
            return Err(SearchError::InvalidOptions(
                "remove limit before building a snapshot and pass k to top_k",
            ));
        }
        Ok(Snapshot {
            query: self.clone(),
            rows: self.scan(token, None)?,
            #[cfg(unix)]
            index: None,
        })
    }

    fn scan(
        &self,
        token: &CancellationToken,
        visit: Option<Visit>,
    ) -> Result<Vec<Candidate>, SearchError> {
        let threads = self.threads.unwrap_or(1);
        let walk = crate::Walk::with_token(self, threads, false, token.clone(), visit)?;
        let roots = std::iter::once(&self.root)
            .chain(&self.extra)
            .map(|root| {
                let normalized = if self.extra.is_empty() {
                    root.clone()
                } else {
                    absolute(root)?
                };
                Ok((root.as_path(), normalized))
            })
            .collect::<Result<Vec<_>, SearchError>>()?;
        let mut rows = walk
            .map(|entry| Candidate::new(entry?.into_path(), &roots))
            .collect::<Result<Vec<_>, _>>()?;
        // Resolve the result spelling before sorting, since the row index
        // breaks score ties and also determines empty-query order.
        rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        if token.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        Ok(rows)
    }
}

impl Snapshot {
    /// Number of searchable paths.
    #[rustversion::attr(since(1.87), const)]
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    /// True when the scan yielded no paths.
    #[rustversion::attr(since(1.87), const)]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Repeat the original query. The old snapshot survives a failed refresh.
    ///
    /// # Errors
    /// Returns the first failure from [`SearchBuilder::snapshot`].
    pub fn refresh(&mut self) -> Result<(), SearchError> {
        self.refresh_cancellable(&CancellationToken::default())
    }

    /// Refresh using a fresh cancellation token. Failure keeps the old snapshot.
    ///
    /// # Errors
    /// Returns the first failure from [`SearchBuilder::snapshot_cancellable`].
    pub fn refresh_cancellable(&mut self, token: &CancellationToken) -> Result<(), SearchError> {
        *self = self.query.snapshot_cancellable(token)?;
        Ok(())
    }

    /// Allow reuse of paths based on Unix timestamps for up to `max_age`.
    ///
    /// **Reused results may be stale.** This trusts directory listings, file
    /// types, metadata and ignore file reads. Cached filesystem data, changes
    /// to access rules or edits during a scan can hide changes or errors,
    /// especially on network, virtual or FUSE filesystems. Use [`Self::refresh`]
    /// whenever freshness matters.
    ///
    /// The first call scans the whole tree and starts recording timestamps.
    /// New stamps require another scan at least two seconds later before reuse.
    /// This uses elapsed time, independent of the file server's clock. Later
    /// calls still read directory entries, but can skip matching and rebuilding
    /// rows for unchanged subtrees and return [`RefreshOutcome::Reused`].
    ///
    /// At the start of each call, `max_age` is measured from the start of the
    /// last full scan. Reusing even one directory never resets that clock.
    /// Expiry forces a full scan, even when all timestamps match. This limits
    /// reuse within the snapshot, not caching by the filesystem itself.
    /// [`Duration::ZERO`] or [`Self::refresh`] scans in full and drops the records.
    ///
    /// Before reuse, each directory listing is compared by raw filename and
    /// type in filesystem order. A mismatch despite equal metadata forces a
    /// full scan, as do unreadable listings, special files and directories
    /// containing more than 8 MiB of listing data in total (name length plus
    /// two bytes per entry, including ignored entries). Larger listings are
    /// discarded. A change in enumeration order can also cause a full scan.
    ///
    /// Tracked ignore files are compared byte for byte. New rules, unreadable
    /// files or more than 1 MiB of tracked rule data force a full scan.
    /// If settled timestamps match but identity, size, link count, permissions
    /// or ownership changed, the entire query is rescanned. Changes to tracked
    /// ignore rules, root replacement and metadata errors also trigger a full scan.
    /// Non-Unix platforms, multiple roots, file roots,
    /// followed links, size, date and custom filters always use a full scan.
    ///
    /// # Errors
    /// As for [`Self::refresh`]. The old snapshot survives a failure.
    pub fn refresh_trusting_timestamps(
        &mut self,
        max_age: Duration,
    ) -> Result<RefreshOutcome, SearchError> {
        self.refresh_trusting_timestamps_cancellable(max_age, &CancellationToken::default())
    }

    /// As [`Self::refresh_trusting_timestamps`], using a fresh cancellation token.
    ///
    /// # Errors
    /// As for [`Self::refresh_cancellable`]. The old snapshot survives a failure.
    pub fn refresh_trusting_timestamps_cancellable(
        &mut self,
        max_age: Duration,
        token: &CancellationToken,
    ) -> Result<RefreshOutcome, SearchError> {
        if token.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        #[cfg(unix)]
        if !max_age.is_zero() && crate::index::supports(&self.query) {
            return crate::index::refresh(
                &self.query,
                token,
                max_age,
                &mut self.index,
                &mut self.rows,
                |row| &row.path,
                |visit| self.query.scan(token, Some(visit)),
            );
        }
        #[cfg(not(unix))]
        let _ = max_age;
        self.refresh_cancellable(token)?;
        Ok(RefreshOutcome::FullScan)
    }

    /// Rank relative paths by fuzzy subsequence match. Matching ignores case.
    /// Exact ASCII-case-insensitive filenames and stems get priority. Ties
    /// use shorter relative text, then ascending native path. Empty input
    /// returns the first `k` paths in native order.
    pub fn top_k(&self, query: &str, k: usize) -> Vec<&Path> {
        self.session().top_k(query, k)
    }

    /// Start a sequence of related edits. Each session has independent state.
    pub fn session(&self) -> Session<'_> {
        Session {
            snapshot: self,
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            previous: String::new(),
            matched: Vec::new(),
        }
    }
}

/// Stateful fuzzy matching. Extending an ASCII query only scores paths that
/// survived the previous query. Deleting or replacing text starts a fresh pass.
pub struct Session<'a> {
    snapshot: &'a Snapshot,
    matcher: Matcher,
    previous: String,
    matched: Vec<usize>,
}

impl<'a> Session<'a> {
    /// Return up to `k` best paths across the whole snapshot.
    pub fn top_k(&mut self, query: &str, k: usize) -> Vec<&'a Path> {
        self.rank(query, k, None).unwrap_or_default()
    }

    /// Rank while checking a token that can be signalled from another thread.
    ///
    /// # Errors
    /// Returns [`SearchError::Cancelled`] without committing partial results.
    pub fn top_k_cancellable(
        &mut self,
        query: &str,
        k: usize,
        token: &CancellationToken,
    ) -> Result<Vec<&'a Path>, SearchError> {
        self.rank(query, k, Some(token))
    }

    fn rank(
        &mut self,
        query: &str,
        k: usize,
        token: Option<&CancellationToken>,
    ) -> Result<Vec<&'a Path>, SearchError> {
        let cancelled = || token.map_or(false, CancellationToken::is_cancelled);
        if cancelled() {
            return Err(SearchError::Cancelled);
        }
        let rows = &self.snapshot.rows;
        if query.is_empty() || k == 0 {
            self.previous.clear();
            self.matched.clear();
            return Ok(rows.iter().take(k).map(|row| row.path.as_path()).collect());
        }
        let refine =
            !self.previous.is_empty() && query.is_ascii() && query.starts_with(&self.previous);
        let count = if refine {
            self.matched.len()
        } else {
            rows.len()
        };
        let mut matched = Vec::new();
        let mut best = BinaryHeap::new();
        let atom = Atom::new(
            query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
            false,
        );
        let mut buf = Vec::new();
        for pos in 0..count {
            if cancelled() {
                return Err(SearchError::Cancelled);
            }
            let i = if refine { self.matched[pos] } else { pos };
            let row = &rows[i];
            let Some(score) = atom.score(Utf32Str::new(&row.text, &mut buf), &mut self.matcher)
            else {
                continue;
            };
            matched.push(i);
            let exact =
                |s: &std::ffi::OsStr| s.to_str().map_or(false, |s| s.eq_ignore_ascii_case(query));
            let key = (
                !row.path.file_name().map_or(false, exact),
                !row.path.file_stem().map_or(false, exact),
                Reverse(score),
                row.text.len(),
                i,
            );
            if best.len() < k {
                best.push(key);
            } else if let Some(mut worst) = best.peek_mut() {
                if key < *worst {
                    *worst = key;
                }
            }
        }
        if cancelled() {
            return Err(SearchError::Cancelled);
        }
        query.clone_into(&mut self.previous);
        self.matched = matched;
        Ok(best
            .into_sorted_vec()
            .into_iter()
            .map(|key| rows[key.4].path.as_path())
            .collect())
    }
}
