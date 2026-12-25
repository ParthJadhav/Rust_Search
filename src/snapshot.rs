use crate::{CancellationToken, SearchBuilder, SearchError};
use nucleo_matcher::{
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
    Config, Matcher, Utf32Str,
};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    mem::size_of,
    path::{Component, Path, PathBuf},
};

/// Limits for a [`Session`]: remembered queries, and row numbers beyond one per
/// path. The spare ones hold best results next to a list of nearly every path.
const MAX_QUERIES: usize = 64;
const SPARE_ROWS: usize = 4096;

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
/// feature. Filesystem changes become visible only after [`Self::refresh`].
///
/// For overlapping roots, the first containing root determines both the
/// searchable relative text and the spelling of the returned path.
pub struct Snapshot {
    query: SearchBuilder,
    rows: Vec<Candidate>,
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
        let walk = crate::Walk::with_token(self, self.threads.unwrap_or(1), false, token.clone())?;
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
        Ok(Snapshot {
            query: self.clone(),
            rows,
        })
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
            history: Vec::new(),
        }
    }
}

/// An earlier query with its matches, as positions in `Snapshot::rows`.
#[cfg_attr(test, derive(Clone, Debug, PartialEq))]
struct Ranked {
    /// In lowercase, since ASCII case never changes a result.
    query: String,
    k: usize,
    /// The best `k` matches in result order.
    best: Vec<usize>,
    /// Every match in row order. `None` if that is all rows, or was dropped.
    matched: Option<Vec<usize>>,
}

impl Ranked {
    fn bytes(&self) -> usize {
        let rows = self.best.len() + self.matched.as_ref().map_or(0, Vec::len);
        self.query.len() + rows * size_of::<usize>()
    }
}

/// Stateful fuzzy matching that remembers recent queries.
///
/// Deleting text or retyping a query usually returns the earlier answer.
/// Extending an ASCII query only scores paths that matched its longest
/// remembered prefix.
///
/// Memory is limited to 64 queries and about one machine word per path in the
/// snapshot, plus 32 KiB. Only the latest query may exceed that, if its text or
/// `k` is huge.
pub struct Session<'a> {
    snapshot: &'a Snapshot,
    matcher: Matcher,
    /// Most recent first.
    history: Vec<Ranked>,
}

impl<'a> Session<'a> {
    /// Return up to `k` best paths across the whole snapshot.
    pub fn top_k(&mut self, query: &str, k: usize) -> Vec<&'a Path> {
        self.rank(query, k, || false).unwrap_or_default()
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
        self.rank(query, k, || token.is_cancelled())
    }

    fn rank(
        &mut self,
        query: &str,
        k: usize,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<&'a Path>, SearchError> {
        if cancelled() {
            return Err(SearchError::Cancelled);
        }
        let rows = &self.snapshot.rows;
        if query.is_empty() || k == 0 {
            return Ok(rows.iter().take(k).map(|row| row.path.as_path()).collect());
        }
        let query = query.to_ascii_lowercase();
        let paths = |best: &[usize]| {
            best.iter()
                .take(k)
                .map(|&i| rows[i].path.as_path())
                .collect()
        };
        if let Some(pos) = self.history.iter().position(|old| old.query == query) {
            let old = &self.history[pos];
            // Fewer than `k` results means that there were no others.
            if k <= old.k || old.best.len() < old.k {
                let found = paths(&old.best);
                self.history[..=pos].rotate_right(1);
                return Ok(found);
            }
        }
        let refine = self
            .history
            .iter()
            .filter(|old| old.matched.is_some())
            .filter(|old| query.is_ascii() && query.starts_with(&old.query))
            .max_by_key(|old| old.query.len())
            .and_then(|old| old.matched.as_ref());
        let count = refine.map_or(rows.len(), Vec::len);
        let mut matched = Vec::new();
        let mut best = BinaryHeap::new();
        let atom = Atom::new(
            &query,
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
            let i = refine.map_or(pos, |matched| matched[pos]);
            let row = &rows[i];
            let Some(score) = atom.score(Utf32Str::new(&row.text, &mut buf), &mut self.matcher)
            else {
                continue;
            };
            matched.push(i);
            let exact =
                |s: &std::ffi::OsStr| s.to_str().map_or(false, |s| s.eq_ignore_ascii_case(&query));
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
        let best: Vec<_> = best.into_sorted_vec().iter().map(|key| key.4).collect();
        let found = paths(&best);
        matched.shrink_to_fit();
        self.remember(Ranked {
            query,
            k,
            best,
            matched: (matched.len() < rows.len()).then_some(matched),
        });
        Ok(found)
    }

    /// Keep the latest query whole. Older ones share the memory it leaves:
    /// without room for its matches, a query still keeps its best results.
    fn remember(&mut self, latest: Ranked) {
        let budget = (self.snapshot.rows.len() + SPARE_ROWS) * size_of::<usize>();
        let mut free = budget.saturating_sub(latest.bytes());
        self.history.retain_mut(|old| {
            if old.bytes() > free {
                old.matched = None;
            }
            let keep = old.query != latest.query && old.bytes() <= free;
            if keep {
                free -= old.bytes();
            }
            keep
        });
        self.history.truncate(MAX_QUERIES - 1);
        self.history.insert(0, latest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(texts: impl IntoIterator<Item = String>) -> Snapshot {
        let mut rows: Vec<_> = texts
            .into_iter()
            .map(|text| Candidate {
                path: PathBuf::from(&text),
                text,
            })
            .collect();
        rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Snapshot {
            query: SearchBuilder::default(),
            rows,
        }
    }

    #[test]
    fn earlier_queries_are_answered_without_ranking() {
        let snapshot = snapshot(["user.rs", "use.md", "bus.rs", "us", "x"].map(String::from));
        let mut session = snapshot.session();
        for query in ["u", "us", "use", "user"] {
            session.top_k(query, 2);
        }
        // One check happens before the lookup, so a second one means ranking.
        let calls = std::cell::Cell::new(0);
        let mut ranks = |query: &str, k| {
            calls.set(0);
            let found = session.rank(query, k, || {
                calls.set(calls.get() + 1);
                false
            });
            assert_eq!(found.unwrap(), snapshot.top_k(query, k), "{query:?} {k}");
            calls.get() > 1
        };
        for (query, k) in [("use", 2), ("us", 1), ("", 3), ("U", 2), ("user", 99)] {
            assert!(!ranks(query, k), "{query:?} {k}");
        }
        assert!(ranks("us", 3));
        assert!(!ranks("us", 2));
        assert!(!ranks("us", 3));
    }

    #[test]
    fn cancelling_at_any_point_commits_nothing() {
        let snapshot = snapshot((0..20).map(|i| format!("src/user_{i}.rs")));
        let mut session = snapshot.session();
        session.top_k("us", 3);
        session.top_k("user_1", 3);
        let before = session.history.clone();
        for (query, k) in [("use", 3), ("us", 9), ("x", 3), ("user_12", 3)] {
            let mut stop = 0;
            loop {
                let calls = std::cell::Cell::new(0);
                let result = session.rank(query, k, || {
                    calls.set(calls.get() + 1);
                    calls.get() > stop
                });
                if let Ok(found) = result {
                    assert_eq!(found, snapshot.top_k(query, k));
                    break;
                }
                assert!(matches!(result, Err(SearchError::Cancelled)));
                assert_eq!(session.history, before);
                stop += 1;
            }
            // Before, after and once per candidate.
            assert!(stop >= 3, "{query:?} {stop}");
            session = snapshot.session();
            session.top_k("us", 3);
            session.top_k("user_1", 3);
        }
    }

    #[test]
    fn history_stays_within_its_limits() {
        let mut texts: Vec<_> = (0..9000).map(|i| format!("abcdefgh{i}")).collect();
        texts.push("z".into());
        let snapshot = snapshot(texts);
        let budget = (snapshot.len() + SPARE_ROWS) * size_of::<usize>();
        let mut session = snapshot.session();
        for query in ["a", "ab", "abc", "abcd", "abc", "ab", "a", "b"] {
            assert_eq!(session.top_k(query, 5), snapshot.top_k(query, 5));
            assert!(session.history.iter().map(Ranked::bytes).sum::<usize>() <= budget);
        }
        // Only one list of 9000 matches fits, but every answer is kept.
        assert_eq!(session.history.len(), 5);
        assert!(session.history[0].matched.is_some());
        assert!(session.history[1..].iter().all(|old| old.matched.is_none()));
        for i in 0..100 {
            session.top_k(&format!("q{i}"), 5);
        }
        assert_eq!(session.history.len(), MAX_QUERIES);
        // The latest query may exceed the budget on its own, but nothing else stays.
        session.top_k("a", usize::MAX);
        assert_eq!(session.history.len(), 1);
        assert_eq!(session.top_k("ab", 5), snapshot.top_k("ab", 5));
    }
}
