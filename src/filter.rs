use super::SearchBuilder;
use ignore::DirEntry;
use std::{
    cmp::Ordering,
    fs::{self, Metadata},
    panic::AssertUnwindSafe,
    sync::Arc,
    time::{Duration, SystemTime},
};

/// Custom filter fn to expose the dir entry directly.
///
/// Prefer passing closures directly to [`FilterExt::custom_filter`]. This alias
/// remains available for callers that want to name a non-capturing filter
/// function explicitly.
pub type FilterFn = fn(&DirEntry) -> bool;

#[derive(Clone)]
pub struct CustomFilter(Arc<dyn Fn(&DirEntry) -> bool + Send + Sync + 'static>);

// Keep the assertion local to the opaque callback. It is only invoked through
// `apply`, which catches unwinding before control returns to the caller.
impl std::panic::RefUnwindSafe for CustomFilter {}
impl std::panic::UnwindSafe for CustomFilter {}

impl CustomFilter {
    fn apply(&self, entry: &DirEntry) -> Result<bool, crate::SearchError> {
        std::panic::catch_unwind(AssertUnwindSafe(|| (self.0)(entry)))
            .map_err(|_| crate::SearchError::FilterPanicked)
    }
}

#[derive(Clone)]
pub enum FilterType {
    Created(Ordering, SystemTime),
    Modified(Ordering, SystemTime),
    FileSize(Ordering, u64),
    Custom(CustomFilter),
}

impl FilterType {
    pub(crate) fn custom<F>(f: F) -> Self
    where
        F: Fn(&DirEntry) -> bool + Send + Sync + 'static,
    {
        Self::Custom(CustomFilter(Arc::new(f)))
    }
}

fn timestamp(
    entry: &DirEntry,
    result: std::io::Result<SystemTime>,
) -> Result<SystemTime, crate::SearchError> {
    result.map_err(|source| crate::SearchError::Metadata {
        path: entry.path().to_owned(),
        source,
    })
}

fn is_recent(
    entry: &DirEntry,
    metadata: &Metadata,
    age: Duration,
    now: SystemTime,
) -> Result<bool, crate::SearchError> {
    Ok(now
        .duration_since(timestamp(entry, metadata.modified())?)
        .map_or(false, |elapsed| elapsed <= age))
}

// The parallel walker gives a root that links to a file its target's type, but
// `DirEntry::metadata` still describes the link on Unix. Read the target, as the
// serial walker does. `path_is_symlink` is false for this entry.
fn metadata(entry: &DirEntry) -> Result<Metadata, crate::SearchError> {
    if entry.depth() == 0 && entry.file_type().map_or(false, |t| t.is_file()) {
        return fs::metadata(entry.path()).map_err(|source| crate::SearchError::Metadata {
            path: entry.path().to_owned(),
            source,
        });
    }
    Ok(entry.metadata()?)
}

// Metadata is fetched at most once, and only after cheap name/type checks.
// Set `skip_custom` when pruning already ran the custom predicates on this entry.
pub fn matches_all(
    entry: &DirEntry,
    query: &SearchBuilder,
    now: SystemTime,
    skip_custom: bool,
) -> Result<bool, crate::SearchError> {
    let mut filters = query.filters.as_slice();
    let size = query
        .max_bytes
        .filter(|_| entry.file_type().map_or(false, |t| t.is_file()));

    // By default, a failed metadata read must still stop custom callbacks.
    // With deferral, consume only leading predicates. The size cap and age
    // limit always take precedence, regardless of builder call order.
    if query.defer_metadata && !skip_custom && size.is_none() && query.recent.is_none() {
        while let Some((FilterType::Custom(f), rest)) = filters.split_first() {
            if !f.apply(entry)? {
                return Ok(false);
            }
            filters = rest;
        }
    }

    let needs_meta = size.is_some()
        || query.recent.is_some()
        || filters.iter().any(|f| !matches!(f, FilterType::Custom(_)));
    let metadata = needs_meta.then(|| metadata(entry)).transpose()?;
    if let Some(m) = &metadata {
        if size.map_or(false, |n| m.len() > n) {
            return Ok(false);
        }
        if let Some(age) = query.recent {
            if !is_recent(entry, m, age, now)? {
                return Ok(false);
            }
        }
    }
    for filter in filters {
        let keep = match (filter, metadata.as_ref()) {
            (FilterType::Custom(f), _) => skip_custom || f.apply(entry)?,
            (FilterType::Created(order, t), Some(m)) => {
                timestamp(entry, m.created())?.cmp(t) == *order
            }
            (FilterType::Modified(order, t), Some(m)) => {
                timestamp(entry, m.modified())?.cmp(t) == *order
            }
            (FilterType::FileSize(order, n), Some(m)) => m.len().cmp(n) == *order,
            _ => unreachable!("metadata filters require metadata"),
        };
        if !keep {
            return Ok(false);
        }
    }
    Ok(true)
}

/// File sizes in binary units. One kilobyte is 1024 bytes.
#[derive(Debug, Clone)]
pub enum FileSize {
    /// size in bytes
    Byte(u64),
    /// size in kilobytes
    Kilobyte(f64),
    /// size in megabytes
    Megabyte(f64),
    /// size in gigabytes
    Gigabyte(f64),
    /// size in terabytes
    Terabyte(f64),
}

// helper function for FileSize conversion
fn convert(b: f64, pow: u32) -> u64 {
    (b * 1024_u64.pow(pow) as f64) as u64
}

impl From<FileSize> for u64 {
    fn from(size: FileSize) -> Self {
        use self::FileSize::{Byte, Gigabyte, Kilobyte, Megabyte, Terabyte};

        match size {
            Byte(b) => b,
            Kilobyte(b) => convert(b, 1),
            Megabyte(b) => convert(b, 2),
            Gigabyte(b) => convert(b, 3),
            Terabyte(b) => convert(b, 4),
        }
    }
}

/// Add size, date and custom filters in evaluation order.
///
/// Filters stop at the first rejection. By default, any required metadata is
/// read before evaluating them. See [`SearchBuilder::defer_metadata`] to let
/// leading custom predicates reject entries before that read.
pub trait FilterExt {
    /// files created before `t`: [`SystemTime`]
    fn created_before(self, t: SystemTime) -> Self;
    /// files created at `t`: [`SystemTime`]
    fn created_at(self, t: SystemTime) -> Self;
    /// files created after `t`: [`SystemTime`]
    fn created_after(self, t: SystemTime) -> Self;
    /// files created before `t`: [`SystemTime`]
    fn modified_before(self, t: SystemTime) -> Self;
    /// files modified at `t`: [`SystemTime`]
    fn modified_at(self, t: SystemTime) -> Self;
    /// files modified after `t`: [`SystemTime`]
    fn modified_after(self, t: SystemTime) -> Self;
    /// Files smaller than the supplied [`FileSize`].
    fn file_size_smaller(self, size: FileSize) -> Self;
    /// Files equal to the supplied [`FileSize`].
    fn file_size_equal(self, size: FileSize) -> Self;
    /// Files greater than the supplied [`FileSize`].
    fn file_size_greater(self, size: FileSize) -> Self;
    /// Custom filter that exposes the [`DirEntry`] directly.
    /// ```rust
    /// use rust_search::SearchBuilder;
    ///
    /// let search: Vec<String> = SearchBuilder::default()
    ///     .custom_filter(|dir| dir.metadata().map_or(false, |metadata| metadata.is_file()))
    ///     .build()
    ///     .collect();
    /// ```
    fn custom_filter(self, f: FilterFn) -> Self;
}

use FilterType::{Created, FileSize as FilterFileSize, Modified};
use Ordering::{Equal, Greater, Less};
impl FilterExt for SearchBuilder {
    fn created_before(self, t: SystemTime) -> Self {
        self.filter(Created(Less, t))
    }

    fn created_at(self, t: SystemTime) -> Self {
        self.filter(Created(Equal, t))
    }

    fn created_after(self, t: SystemTime) -> Self {
        self.filter(Created(Greater, t))
    }

    fn modified_before(self, t: SystemTime) -> Self {
        self.filter(Modified(Less, t))
    }

    fn modified_at(self, t: SystemTime) -> Self {
        self.filter(Modified(Equal, t))
    }

    fn modified_after(self, t: SystemTime) -> Self {
        self.filter(Modified(Greater, t))
    }

    fn file_size_smaller(self, size: FileSize) -> Self {
        self.filter(FilterFileSize(Less, size.into()))
    }

    fn file_size_equal(self, size: FileSize) -> Self {
        self.filter(FilterFileSize(Equal, size.into()))
    }

    fn file_size_greater(self, size: FileSize) -> Self {
        self.filter(FilterFileSize(Greater, size.into()))
    }
    fn custom_filter(self, f: FilterFn) -> Self {
        self.filter(FilterType::custom(f))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Search, SearchError};
    use std::sync::Mutex;

    #[test]
    fn only_deferred_predicates_can_reject_an_unreadable_entry() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gone");
        fs::write(&file, "hello").unwrap();
        let entry = Search::in_dir(&file)
            .walk()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        fs::remove_file(&file).unwrap();

        let calls = Arc::new(Mutex::new(Vec::new()));
        let first = calls.clone();
        let second = calls.clone();
        let query = Search::in_dir(&file)
            .custom_filter(move |_| {
                first.lock().unwrap().push("accept");
                true
            })
            .custom_filter(move |_| {
                second.lock().unwrap().push("reject");
                false
            })
            .file_size_equal(FileSize::Byte(5));
        let check = |q: &SearchBuilder| matches_all(&entry, q, SystemTime::now(), false);
        assert!(matches!(check(&query), Err(SearchError::Metadata { path, .. }) if path == file));
        let deferred = query.defer_metadata(true);
        assert!(matches!(
            check(&deferred.clone().max_file_size(10_u64)),
            Err(SearchError::Metadata { .. })
        ));
        assert!(matches!(
            check(&deferred.clone().modified_within(Duration::ZERO)),
            Err(SearchError::Metadata { .. })
        ));
        assert!(calls.lock().unwrap().is_empty());
        assert!(!check(&deferred).unwrap());
        assert_eq!(*calls.lock().unwrap(), ["accept", "reject"]);
    }
}
