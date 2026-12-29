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
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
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
    let mut walker = WalkBuilder::new(&q.root);
    for root in &q.extra {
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

struct Serial {
    iter: ignore::Walk,
    matcher: Matcher,
    pending: Option<DirEntry>,
}

impl Serial {
    fn read(&mut self, stop: &CancellationToken) -> Option<Item> {
        while !stop.is_cancelled() {
            let entry = if let Some(entry) = self.pending.take() {
                entry
            } else {
                let entry = match self.iter.next()? {
                    Ok(e) => e,
                    Err(e) => return Some(Err(e.into())),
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

// This is only a scheduling hint. Keep walking the live tree and consume the
// hint once, so growth, errors and abandoned walks revert to automatic sizing.
struct LeafProbe {
    started: Instant,
    next: Arc<AtomicBool>,
    entries: AtomicUsize,
}

impl LeafProbe {
    fn start(q: &SearchBuilder, walker: &mut WalkBuilder) -> Option<Arc<Self>> {
        if q.threads.is_some()
            || q.depth.is_some()
            || q.limit.is_some()
            || !q.extra.is_empty()
            || q.follow
            || q.hidden
            || !q.git_ignore
            || !q.standard
            || q.same_fs
            || !q.excludes.is_empty()
            || !q.excluded_dirs.is_empty()
            || !q.filters.is_empty()
            || q.max_bytes.is_some()
            || q.recent.is_some()
        {
            return None;
        }
        let next = q.small_leaf.as_ref()?;
        if next.swap(false, Ordering::Relaxed) {
            walker.threads(1);
        }
        Some(Arc::new(Self {
            started: Instant::now(),
            next: Arc::clone(next),
            entries: AtomicUsize::new(0),
        }))
    }
}

// Count before matching, since even a large tree can have zero hits. Workers
// may split a single directory, so merge their bounded counts once on exit.
const LEAF_LIMIT: usize = 64;
// Only trade parallelism for startup savings when reaching the root costs
// less than one idle sleep in ignore 0.4.35. Slow I/O or a busy scheduler
// conservatively keeps the pool, even if the previous directory was empty.
const FAST_ROOT: Duration = Duration::from_millis(1);
struct LeafCount<'a> {
    probe: &'a LeafProbe,
    entries: usize,
}

impl LeafCount<'_> {
    fn observe(&mut self, entry: &DirEntry) {
        if self.entries <= LEAF_LIMIT {
            let directory = entry.file_type().map_or(false, |t| t.is_dir());
            if entry.depth() == 0 {
                if !directory || self.probe.started.elapsed() >= FAST_ROOT {
                    self.entries = LEAF_LIMIT + 1;
                }
            } else if directory {
                self.entries = LEAF_LIMIT + 1;
            } else {
                self.entries += 1;
            }
        }
    }
}

impl Drop for LeafCount<'_> {
    fn drop(&mut self) {
        self.probe
            .entries
            .fetch_add(self.entries, Ordering::Relaxed);
    }
}

fn parallel(
    probe: Option<Arc<LeafProbe>>,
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
                    let mut count = probe
                        .as_deref()
                        .map(|probe| LeafCount { probe, entries: 0 });
                    let (stop, send, matcher) = (&stop, &send, &matcher);
                    Box::new(move |result| {
                        // Check before matching, including on walks with zero hits.
                        if stop.requested() {
                            return WalkState::Quit;
                        }
                        let entry = match result {
                            Ok(entry) => entry,
                            Err(error) => return send(Err(error.into())),
                        };
                        if let Some(count) = &mut count {
                            count.observe(&entry);
                        }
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
    probe: Option<Arc<LeafProbe>>,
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
        let mut probe = None;
        let source = if q.limit == Some(0) {
            None
        } else {
            let mut builder = walker(q);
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
                    matcher,
                    pending: None,
                })))
            } else {
                builder.threads(threads);
                probe = LeafProbe::start(q, &mut builder);
                Some(Source::Parallel(parallel(
                    probe.clone(),
                    builder,
                    matcher,
                    stop.clone(),
                )?))
            }
        };
        Ok(Self {
            source,
            stop,
            seen: (!q.extra.is_empty()).then(HashSet::new),
            remaining: q.limit,
            probe,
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
                    // Only the consumer knows that even buffered results were drained.
                    if let Some(probe) = self.probe.take() {
                        if probe.entries.load(Ordering::Relaxed) <= LEAF_LIMIT {
                            probe.next.store(true, Ordering::Relaxed);
                        }
                    }
                    self.source = None;
                    return None;
                }
                Some(Err(e)) => {
                    self.probe = None;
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

#[cfg(all(test, not(all(target_os = "linux", target_env = "musl"))))]
mod tests {
    use super::*;
    use std::fs;

    fn hinted(q: &SearchBuilder) -> bool {
        q.small_leaf.as_ref().unwrap().load(Ordering::Relaxed)
    }

    // A real walk can miss the time budget on a busy CI runner.
    fn seed_hint(q: &SearchBuilder) {
        q.small_leaf
            .as_ref()
            .unwrap()
            .store(true, Ordering::Relaxed);
    }

    #[test]
    fn slow_root_disables_the_hint_even_for_an_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let q = Search::in_dir(dir.path());
        let mut probe = LeafProbe::start(&q, &mut walker(&q)).unwrap();
        Arc::get_mut(&mut probe).unwrap().started = Instant::now().checked_sub(FAST_ROOT).unwrap();
        let root = walker(&q).build().next().unwrap().unwrap();
        LeafCount {
            probe: &probe,
            entries: 0,
        }
        .observe(&root);
        assert!(probe.entries.load(Ordering::Relaxed) > LEAF_LIMIT);
    }

    #[test]
    fn dropped_failed_and_growing_walks_consume_the_hint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        fs::write(&path, "").unwrap();
        let q = Search::in_dir(dir.path());
        assert_eq!(q.build_paths().collect::<Vec<_>>(), [path]);
        seed_hint(&q);
        fs::write(dir.path().join(".ignore"), "a\n").unwrap();
        assert_eq!(q.build_paths().count(), 0);
        seed_hint(&q);
        fs::remove_file(dir.path().join(".ignore")).unwrap();
        let mut stream = q.build_results();
        assert!(stream.next().unwrap().is_ok());
        drop(stream);
        assert!(!hinted(&q));

        assert_eq!(q.build_paths().count(), 1);
        seed_hint(&q);
        let child = dir.path().join("child");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("b"), "").unwrap();
        assert_eq!(q.build_paths().count(), 2);
        assert!(!hinted(&q));
        fs::remove_dir_all(child).unwrap();
        assert_eq!(q.build_paths().count(), 1);
        seed_hint(&q);
        let missing = q.clone().location(dir.path().join("missing"));
        assert!(!hinted(&missing));
        dir.close().unwrap();
        assert_eq!(q.build_results().filter(Result::is_err).count(), 1);
        assert!(!hinted(&q));
    }

    #[test]
    fn count_visits_even_when_nothing_matches() {
        let dir = tempfile::tempdir().unwrap();
        let q = Search::in_dir(dir.path()).extensions(["rs"]);
        for i in 0..LEAF_LIMIT {
            fs::write(dir.path().join(i.to_string()), "").unwrap();
        }
        assert_eq!(q.build_paths().count(), 0);
        seed_hint(&q);
        fs::write(dir.path().join("more"), "").unwrap();
        for _ in 0..2 {
            assert_eq!(q.build_paths().count(), 0);
            assert!(!hinted(&q));
        }
    }

    #[test]
    fn explicit_options_leave_automatic_sizing_alone() {
        let dir = tempfile::tempdir().unwrap();
        let q = Search::in_dir(dir.path());
        seed_hint(&q);
        for other in [
            q.clone().threads(0),
            q.clone().threads(1),
            q.clone().threads(2),
            q.clone().depth(1),
            q.clone().limit(1),
            q.clone().custom_filter(|_| true),
            q.clone().also_in(dir.path()),
        ] {
            let stream = other.build_results();
            assert!(hinted(&q));
            assert_eq!(stream.count(), 0);
        }
    }
}
