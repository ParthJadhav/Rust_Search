use crate::{search::Visit, CancellationToken, SearchBuilder, SearchError};
use nucleo_matcher::{
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
    Config, Matcher, Utf32Str,
};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    path::{Component, Path, PathBuf},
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

/// An in-memory set of paths for repeated fuzzy queries. Requires the `fuzzy`
/// feature. Filesystem changes become visible only after [`Self::refresh`] or
/// [`Self::refresh_changed`].
///
/// For overlapping roots, the first containing root determines both the
/// searchable relative text and the spelling of the returned path.
pub struct Snapshot {
    query: SearchBuilder,
    rows: Vec<Candidate>,
    /// Built by the first [`Self::refresh_changed`].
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

    /// Refresh by reading only the directories whose dates changed. Gives the
    /// same paths in the same order as [`Self::refresh`], on the terms below.
    ///
    /// The first call reads the whole tree and records the identity and dates of
    /// each directory and ignore file, so it costs more than [`Self::refresh`].
    /// Later calls check those records and read the directories that differ,
    /// along with their parents. Calling [`Self::refresh`] discards the records.
    ///
    /// **This trusts the filesystem to change a directory's `ctime` or `mtime`
    /// whenever a name in it changes.** Local Linux and macOS filesystems do. It
    /// misses changes, without an error, in these cases:
    ///
    /// - The filesystem doesn't keep those dates. Some FUSE, network and virtual
    ///   filesystems don't.
    /// - A network client answers from cached dates. The change shows up once the
    ///   cache expires, often within a minute.
    /// - Two changes get the same date, one before and one after a read. To avoid
    ///   this, a changed directory is read again until its dates have held for two
    ///   seconds. The first call has no earlier dates to compare. It accepts those
    ///   over an hour old, so it relies on a file server's clock being less than an
    ///   hour behind. Setting a clock back can also repeat a date.
    /// - Access rules outside the tree change, such as the user's groups.
    ///
    /// Call [`Self::refresh`] where that matters, or now and then as a safeguard.
    ///
    /// The whole tree is read again when:
    ///
    /// - an ignore file or repository appears, changes or goes away, in the tree or
    ///   above it, or the global Git ignore rules or the working directory change
    /// - the root is replaced by another directory
    /// - any check or read fails
    /// - the query has several roots, a file root, followed links, or a size, date
    ///   or custom filter
    /// - the platform is not Unix
    ///
    /// # Errors
    /// As for [`Self::refresh`]. The old snapshot survives a failure.
    pub fn refresh_changed(&mut self) -> Result<(), SearchError> {
        self.refresh_changed_cancellable(&CancellationToken::default())
    }

    /// As [`Self::refresh_changed`], using a fresh cancellation token.
    ///
    /// # Errors
    /// As for [`Self::refresh_cancellable`]. The old snapshot survives a failure.
    pub fn refresh_changed_cancellable(
        &mut self,
        token: &CancellationToken,
    ) -> Result<(), SearchError> {
        if token.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        #[cfg(unix)]
        if crate::index::supports(&self.query) {
            return crate::index::refresh(
                &self.query,
                token,
                &mut self.index,
                &mut self.rows,
                |row| &row.path,
                |visit| self.query.scan(token, Some(visit)),
            );
        }
        self.refresh_cancellable(token)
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
