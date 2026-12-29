use crate::{CancellationToken, SearchBuilder, SearchError};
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
            previous: String::new(),
            matched: Vec::new(),
        }
    }
}

/// Stateful fuzzy matching. Inserting ASCII text anywhere in an ASCII query
/// only scores paths that survived the previous query.
pub struct Session<'a> {
    snapshot: &'a Snapshot,
    matcher: Matcher,
    previous: String,
    matched: Vec<usize>,
}

fn can_refine_ascii(previous: &str, query: &str) -> bool {
    if previous.is_empty() || previous.len() > query.len() || !query.is_ascii() {
        return false;
    }
    if query.starts_with(previous) {
        return true;
    }

    // Our single fuzzy atom folds ASCII case, keeps spaces and backslashes
    // literal, and leaves Smart normalization on. Any path matching the new
    // query also matches every subsequence of it. A non-ASCII byte in the
    // previous query cannot match here, so Unicode edits start fresh.
    let mut remaining = query.bytes();
    previous
        .bytes()
        .all(|old| remaining.any(|new| old.eq_ignore_ascii_case(&new)))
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
        let refine = self.matched.len() < rows.len() && can_refine_ascii(&self.previous, query);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(texts: &[&str]) -> Snapshot {
        let mut rows: Vec<_> = texts
            .iter()
            .map(|&text| Candidate {
                path: PathBuf::from(text),
                text: text.to_owned(),
            })
            .collect();
        rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Snapshot {
            query: SearchBuilder::default(),
            rows,
        }
    }

    #[test]
    fn ascii_refinement_requires_order_and_multiplicity() {
        assert!(can_refine_ascii("invoice.pdf", "invoice-paid.pdf"));
        assert!(can_refine_ascii("IV.pdf", "dir/invoice-paid.PDF"));
        assert!(can_refine_ascii(r"\ $", r"!\ ^$"));
        assert!(!can_refine_ascii("aa", "abc"));
        assert!(!can_refine_ascii("ba", "abc"));
        assert!(!can_refine_ascii("ab", "aéb"));
        assert!(!can_refine_ascii("é", "eclair"));
        assert!(!can_refine_ascii("", "abc"));
    }

    #[test]
    fn edits_rerank_all_survivors_like_a_fresh_search() {
        let index = snapshot(&[
            "ab",
            "abc",
            "ba",
            "aab",
            "a-b",
            "café",
            "CAFE",
            "cafe\u{301}",
            r"!\ ^$",
            "! ^$",
            "\r日",
            "Ⱥé",
            "éςxς",
        ]);
        let mut session = index.session();
        for (previous, query) in [
            ("ab", "a-b"),
            ("b", "AaB"),
            ("aab", "abc"),
            ("ba", "abc"),
            ("abc", "ab"),
            ("zz", "zaz"),
            ("fe", "CAfE"),
            ("ce", "cafe"),
            (r"\ $", r"!\ ^$"),
            ("!$", "! ^$"),
            // Grapheme boundaries and Smart normalization can change.
            // These Unicode edits must let previously rejected rows back in.
            ("a\u{301}", "ab"),
            ("\r\n", "\r\n日"),
            ("ⱥ", "ⱥé"),
            ("éσ", "éσx"),
        ] {
            assert_eq!(session.top_k(previous, 1), index.top_k(previous, 1));
            assert_eq!(
                session.top_k(query, index.len()),
                index.top_k(query, index.len()),
                "{previous:?} -> {query:?}"
            );
        }

        session.top_k("ab", 1);
        let token = CancellationToken::default();
        token.cancel();
        assert!(matches!(
            session.top_k_cancellable("a-b", 1, &token),
            Err(SearchError::Cancelled)
        ));
        assert_eq!(session.previous, "ab");
        assert_eq!(session.top_k("aab", 5), index.top_k("aab", 5));
        assert_eq!(session.top_k("abc", 0), index.top_k("abc", 0));
        assert_eq!(session.top_k("abc", 5), index.top_k("abc", 5));
    }

    #[test]
    fn insertion_across_nucleo_greedy_fallback() {
        // With a 321-unit span, 319 units fit the 102,400-cell matrix
        // in Nucleo 0.3.1 and 320 switch to greedy scoring.
        let previous = format!("{}b", "a".repeat(318));
        let query = format!("{}xb", "a".repeat(318));
        let path = format!("{}-xb", "á".repeat(318));
        let index = snapshot(&[&previous, &query, &path, "other"]);
        let mut session = index.session();
        session.top_k(&previous, 1);
        let expected = index.top_k(&query, 4);
        assert_eq!(expected.len(), 2);
        assert_eq!(session.top_k(&query, 4), expected);
    }
}
