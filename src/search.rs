use crate::{
    filter::{matches_all, FilterType},
    matcher::{relative, Matcher},
    SearchBuilder, SearchError,
};
use flume::{Receiver, RecvTimeoutError, SendTimeoutError, TrySendError};
use ignore::{DirEntry, WalkBuilder, WalkState};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

/// A cloneable, one-way cancellation handle. Create a fresh handle for each query.
#[derive(Clone, Default, Debug)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    /// Request cooperative cancellation. Active filesystem calls and callbacks
    /// may finish before cancellation is observed.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Tells one walk's workers to stop. Internal shutdown sets only `shutdown`, so
/// the caller's token reports nothing but requested cancellation.
#[derive(Clone)]
struct Stop {
    caller: CancellationToken,
    shutdown: CancellationToken,
}

impl Stop {
    fn requested(&self) -> bool {
        self.shutdown.is_cancelled() || self.caller.is_cancelled()
    }
}

/// 2.x convenience iterator over lossy display strings. See [`SearchBuilder::walk`].
pub struct Search(pub(crate) SearchPaths);
impl Search {
    /// Search regular files below a root, respecting standard ignore rules.
    ///
    /// ```
    /// use rust_search::Search;
    /// let files = Search::in_dir("src").extensions(["rs"]).sorted_paths()?;
    /// assert!(files.iter().any(|p| p.ends_with("lib.rs")));
    /// # Ok::<(), rust_search::SearchError>(())
    /// ```
    pub fn in_dir(root: impl AsRef<Path>) -> SearchBuilder {
        SearchBuilder::default().location(root).files()
    }
}
impl Iterator for Search {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        self.0.next().map(|p| {
            p.into_os_string()
                .into_string()
                .unwrap_or_else(|s| s.to_string_lossy().into_owned())
        })
    }
}
impl Default for Search {
    fn default() -> Self {
        SearchBuilder::default().build()
    }
}

/// Native paths with errors skipped. See [`SearchBuilder::build_paths`].
pub struct SearchPaths(pub(crate) SearchResults);
impl Iterator for SearchPaths {
    type Item = PathBuf;
    fn next(&mut self) -> Option<PathBuf> {
        self.0.by_ref().find_map(Result::ok)
    }
}
impl Default for SearchPaths {
    fn default() -> Self {
        SearchBuilder::default().build_paths()
    }
}

/// Native paths and errors. See [`SearchBuilder::build_results`].
pub struct SearchResults(Result<Walk, Option<SearchError>>);
impl SearchResults {
    pub(crate) fn new(query: &SearchBuilder, legacy: bool) -> Self {
        // In the same-runner benchmark, both ignore and this crate slowed
        // down substantially with concurrent allocation on musl.
        let default_threads = usize::from(cfg!(all(target_os = "linux", target_env = "musl")));
        Self(Walk::new(query, query.threads.unwrap_or(default_threads), legacy).map_err(Some))
    }
}
impl Iterator for SearchResults {
    type Item = Result<PathBuf, SearchError>;
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            Ok(walk) => walk.next().map(|entry| entry.map(DirEntry::into_path)),
            Err(error) => error.take().map(Err),
        }
    }
}
impl Default for SearchResults {
    fn default() -> Self {
        SearchBuilder::default().build_results()
    }
}

type Item = Result<DirEntry, SearchError>;
const CHECK: Duration = Duration::from_millis(20);
const QUEUE: usize = 256;

pub fn walker(q: &SearchBuilder) -> WalkBuilder {
    walker_for(q, &q.root, &q.extra)
}

fn walker_for(q: &SearchBuilder, first: &Path, extra: &[PathBuf]) -> WalkBuilder {
    let mut walker = WalkBuilder::new(first);
    for root in extra {
        walker.add(root);
    }
    walker
        .standard_filters(q.standard)
        .hidden(!q.hidden)
        .git_ignore(q.git_ignore)
        .follow_links(q.follow)
        .same_file_system(q.same_fs)
        .max_depth(q.depth);
    walker
}

// With link following off, ignore probes every root at build time to
// recognize explicit links to files. Defer that work only for independent
// roots. Keep a single walker for shared ignore caches, relative paths,
// predicates that can mutate later roots, and directory pruning.
fn initial_walker(q: &SearchBuilder, threads: usize) -> (WalkBuilder, usize) {
    if threads == 1
        && q.limit.is_some()
        && !q.extra.is_empty()
        && !q.follow
        && !q.standard
        && !q.git_ignore
        && q.excludes.is_empty()
        && q.excluded_dirs.is_empty()
        && !q.filters.iter().any(|f| matches!(f, FilterType::Custom(_)))
        && q.root.is_absolute()
        && q.extra.iter().all(|p| p.is_absolute())
    {
        (walker_for(q, &q.root, &[]), 0)
    } else {
        (walker(q), q.extra.len())
    }
}

struct Serial {
    iter: ignore::Walk,
    // Index of the first extra root not yet given to ignore.
    next_extra: usize,
    matcher: Matcher,
    pending: Option<DirEntry>,
}

impl Serial {
    fn next_batch(&mut self) -> Option<()> {
        let q = &self.matcher.query;
        let remaining = &q.extra[self.next_extra..];
        let (first, rest) = remaining.split_first()?;
        // Double the number of roots covered each time. Even a complete
        // miss needs only logarithmically many walker constructions.
        let extra = &rest[..self.next_extra.min(rest.len())];
        self.iter = walker_for(q, first, extra).build();
        self.next_extra += 1 + extra.len();
        Some(())
    }

    fn read(&mut self, stop: &CancellationToken) -> Option<Item> {
        while !stop.is_cancelled() {
            let entry = if let Some(entry) = self.pending.take() {
                entry
            } else {
                let entry = match self.iter.next() {
                    Some(Ok(e)) => e,
                    Some(Err(e)) => return Some(Err(e.into())),
                    None => {
                        if stop.is_cancelled() {
                            return None;
                        }
                        self.next_batch()?;
                        continue;
                    }
                };
                if let Some(error) = entry.error().cloned() {
                    self.pending = Some(entry);
                    return Some(Err(error.into()));
                }
                entry
            };
            match self.matcher.matches(&entry) {
                Ok(true) => return Some(Ok(entry)),
                Ok(false) => {}
                Err(error) => return Some(Err(error)),
            }
        }
        None
    }
}

fn parallel(
    walker: WalkBuilder,
    matcher: Matcher,
    stop: Stop,
) -> Result<Receiver<Item>, SearchError> {
    let (tx, rx) = flume::bounded(QUEUE);
    std::thread::Builder::new()
        .name("rust-search".into())
        .spawn(move || {
            let send = |mut item: Item| loop {
                if stop.requested() {
                    return WalkState::Quit;
                }
                match tx.try_send(item) {
                    Ok(()) => return WalkState::Continue,
                    Err(TrySendError::Disconnected(_)) => return WalkState::Quit,
                    Err(TrySendError::Full(value)) => item = value,
                }
                match tx.send_timeout(item, CHECK) {
                    Ok(()) => return WalkState::Continue,
                    Err(SendTimeoutError::Disconnected(_)) => return WalkState::Quit,
                    Err(SendTimeoutError::Timeout(value)) => item = value,
                }
            };
            let run = || {
                walker.build_parallel().run(|| {
                    Box::new(|result| {
                        // Check before matching, including on walks with zero hits.
                        if stop.requested() {
                            return WalkState::Quit;
                        }
                        let entry = match result {
                            Ok(entry) => entry,
                            Err(error) => return send(Err(error.into())),
                        };
                        if let Some(error) = entry.error() {
                            if matches!(send(Err(error.clone().into())), WalkState::Quit) {
                                return WalkState::Quit;
                            }
                        }
                        match matcher.matches(&entry) {
                            Ok(true) => send(Ok(entry)),
                            Ok(false) => WalkState::Continue,
                            Err(error) => send(Err(error)),
                        }
                    })
                });
            };
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).is_err() {
                send(Err(SearchError::WorkerPanicked));
            }
        })
        .map_err(SearchError::Start)?;
    Ok(rx)
}

enum Source {
    Serial(Box<Serial>),
    Parallel(Receiver<Item>),
}

/// Fallible stream of directory entries. Drop it to stop traversal, or use
/// [`Self::cancellation_token`] to signal a running search from another thread.
pub struct Walk {
    source: Option<Source>,
    stop: Stop,
    seen: Option<HashSet<PathBuf>>,
    remaining: Option<usize>,
}

pub fn validate_options(q: &SearchBuilder, threads: usize) -> Result<(), SearchError> {
    if q.depth.map_or(false, |depth| depth < q.min_depth) {
        return Err(SearchError::InvalidOptions("min_depth exceeds depth"));
    }
    if threads > 256 {
        return Err(SearchError::InvalidOptions(
            "at most 256 walker threads are supported",
        ));
    }
    if std::iter::once(&q.root)
        .chain(&q.extra)
        .any(|p| p == Path::new("-"))
    {
        return Err(SearchError::InvalidOptions(
            "use ./- to search a path named '-'",
        ));
    }
    Ok(())
}

impl Walk {
    pub(crate) fn new(
        q: &SearchBuilder,
        threads: usize,
        legacy: bool,
    ) -> Result<Self, SearchError> {
        Self::with_token(q, threads, legacy, CancellationToken::default())
    }

    pub(crate) fn with_token(
        q: &SearchBuilder,
        threads: usize,
        legacy: bool,
        caller: CancellationToken,
    ) -> Result<Self, SearchError> {
        if caller.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let stop = Stop {
            caller,
            shutdown: CancellationToken::default(),
        };
        validate_options(q, threads)?;
        let mut matcher = Matcher::new(q)?;
        // Preserve directory-deny predicates in existing 2.x string searches.
        // A rejected directory must not expose descendants to legacy callers.
        let is_custom = |filter: &FilterType| matches!(filter, FilterType::Custom(_));
        let prune = if legacy && q.filters.iter().any(is_custom) {
            matcher.pruned_directories = true;
            let mut query = q.clone();
            // A directory's own size and dates say nothing about the files
            // inside it. Matcher applies those filters to the results.
            query.filters.retain(is_custom);
            query.recent = None;
            Some(query)
        } else {
            None
        };
        let source = if q.limit == Some(0) {
            None
        } else {
            let (mut builder, next_extra) = initial_walker(q, threads);
            if prune.is_some() || !q.excludes.is_empty() || !q.excluded_dirs.is_empty() {
                let exclusions = Arc::clone(&matcher.exclusions);
                let stop = stop.clone();
                let now = matcher.now;
                builder.filter_entry(move |entry| {
                    if stop.requested() {
                        return false;
                    }
                    // Only prune child directories. Matcher handles file globs.
                    if entry.depth() == 0 || !entry.file_type().map_or(false, |t| t.is_dir()) {
                        return true;
                    }
                    if exclusions.excludes(entry.path(), relative(entry), true) {
                        return false;
                    }
                    prune.as_ref().map_or(true, |query| {
                        matches_all(entry, query, now, false).unwrap_or(false)
                    })
                });
            }
            if threads == 1 {
                Some(Source::Serial(Box::new(Serial {
                    iter: builder.build(),
                    next_extra,
                    matcher,
                    pending: None,
                })))
            } else {
                builder.threads(threads);
                Some(Source::Parallel(parallel(builder, matcher, stop.clone())?))
            }
        };
        Ok(Self {
            source,
            stop,
            seen: (!q.extra.is_empty()).then(HashSet::new),
            remaining: q.limit,
        })
    }

    /// Get a handle to interrupt this walk. Explicit cancellation yields one
    /// [`SearchError::Cancelled`] before the iterator ends. Reaching a limit,
    /// a failed search or dropping the walk does not set the token.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.stop.caller.clone()
    }

    fn finish(&mut self) {
        if matches!(self.source, Some(Source::Parallel(_))) {
            self.stop.shutdown.cancel();
        }
        self.source = None;
    }
}
impl Drop for Walk {
    fn drop(&mut self) {
        self.finish();
    }
}
impl Iterator for Walk {
    type Item = Result<DirEntry, SearchError>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let source = self.source.as_mut()?;
            let item = if self.stop.caller.is_cancelled() {
                None
            } else {
                match source {
                    Source::Serial(w) => w.read(&self.stop.caller),
                    Source::Parallel(rx) => match rx.try_recv().or_else(|_| rx.recv_timeout(CHECK))
                    {
                        Ok(value) => Some(value),
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => None,
                    },
                }
            };
            if self.stop.caller.is_cancelled() {
                self.source = None;
                return Some(Err(SearchError::Cancelled));
            }
            match item {
                None => {
                    self.source = None;
                    return None;
                }
                Some(Err(e)) => {
                    if matches!(e, SearchError::FilterPanicked | SearchError::WorkerPanicked) {
                        self.finish();
                    }
                    return Some(Err(e));
                }
                Some(Ok(entry)) => {
                    if let Some(seen) = &mut self.seen {
                        let key = crate::utils::absolute(entry.path())
                            .unwrap_or_else(|_| entry.path().to_owned());
                        if !seen.insert(key) {
                            continue;
                        }
                    }
                    if let Some(left) = &mut self.remaining {
                        *left -= 1;
                        if *left == 0 {
                            self.finish();
                        }
                    }
                    return Some(Ok(entry));
                }
            }
        }
    }
}
impl std::iter::FusedIterator for Walk {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_independent_limited_serial_roots_are_deferred() {
        let dir = tempfile::tempdir().unwrap();
        let q = Search::in_dir(dir.path())
            .also_in(dir.path().join("later"))
            .standard_filters(false);
        assert_eq!(initial_walker(&q, 1).1, 1);
        let q = q.limit(1);
        assert_eq!(initial_walker(&q, 1).1, 0);
        assert_eq!(initial_walker(&q, 2).1, 1);
        for eager in [
            q.clone().standard_filters(true),
            q.clone().git_ignore(true),
            q.clone().location("."),
            q.clone().more_locations(vec!["relative"]),
            q.clone().follow_links(true),
            q.clone().custom_filter(|_| true),
            q.clone().exclude_dir("vendor"),
            q.exclude_glob("build"),
        ] {
            assert_eq!(initial_walker(&eager, 1).1, 1);
        }
    }
}
