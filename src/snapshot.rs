use crate::{CancellationToken, SearchBuilder, SearchError};
use nucleo_matcher::{
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
    Config, Matcher, Utf32Str,
};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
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
/// feature. Filesystem changes become visible only after [`Self::refresh`].
///
/// For overlapping roots, the first containing root determines both the
/// searchable relative text and the spelling of the returned path.
pub struct Snapshot {
    query: SearchBuilder,
    rows: Vec<Candidate>,
    score_slots: Option<Box<[u8]>>,
}

const SCORE_LIMIT: usize = u8::MAX as usize + 1;

// Assign a shared slot to equal relative texts only when the whole snapshot
// fits. Give up at the first overflow, without hashing the remaining rows.
fn score_slots(rows: &[Candidate], token: &CancellationToken) -> Option<Box<[u8]>> {
    let mut slots = HashMap::new();
    rows.iter()
        .map(|row| {
            if token.is_cancelled() {
                return None;
            }
            let next = slots.len();
            u8::try_from(*slots.entry(row.text.as_str()).or_insert(next)).ok()
        })
        .collect()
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
        // Require at least two paths per slot on average.
        let score_slots = if self.extra.is_empty() || rows.len() < 2 * SCORE_LIMIT {
            None
        } else {
            score_slots(&rows, token)
        };
        if token.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        Ok(Snapshot {
            query: self.clone(),
            rows,
            score_slots,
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
        // Cache misses too, but always compute exact bonuses from the native
        // path. Distinct filenames can have identical lossy relative text.
        let mut scores = [None; SCORE_LIMIT];
        for pos in 0..count {
            if cancelled() {
                return Err(SearchError::Cancelled);
            }
            let i = if refine { self.matched[pos] } else { pos };
            let row = &rows[i];
            let mut score = || atom.score(Utf32Str::new(&row.text, &mut buf), &mut self.matcher);
            let result = match &self.snapshot.score_slots {
                Some(slots) => *scores[usize::from(slots[i])].get_or_insert_with(score),
                None => score(),
            };
            let Some(score) = result else {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn repeated_text_keeps_each_path_in_ranking_and_refinements() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir(root).unwrap();
            for i in 0..SCORE_LIMIT {
                fs::write(root.join(format!("請求書-{i:03}.pdf")), "").unwrap();
            }
        }
        // These score the same, but only the second path gets exact bonuses.
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
            let name = "請求書-255.pdf";
            fs::rename(a.join(name), a.join(OsStr::from_bytes(b"\xff.pdf"))).unwrap();
            fs::rename(b.join(name), b.join("�.pdf")).unwrap();
        }
        let search = crate::Search::in_dir(&a)
            .also_in(&b)
            .standard_filters(false);
        let mut snapshot = search.snapshot().unwrap();
        let slots = snapshot.score_slots.as_ref().unwrap();
        assert_eq!(&slots[..SCORE_LIMIT], &slots[SCORE_LIMIT..]);
        let mut plain = search.snapshot().unwrap();
        plain.score_slots = None;
        let mut session = snapshot.session();
        for query in [
            "請求書",
            "z",
            "0",
            "04",
            "045",
            "045.p",
            "045.pdf",
            "pdf",
            "�",
            "�.pdf",
        ] {
            let k = if query == "0" { 1 } else { usize::MAX };
            assert_eq!(session.top_k(query, k), plain.top_k(query, k));
        }

        fs::write(a.join("extra"), "").unwrap();
        snapshot.refresh().unwrap();
        assert!(snapshot.score_slots.is_none());
        assert_eq!(snapshot.top_k("extra", 1), [a.join("extra")]);
    }
}
