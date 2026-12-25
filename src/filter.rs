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

// Read metadata on first use and keep it for the filters that follow.
fn cached<'a>(
    slot: &'a mut Option<Metadata>,
    entry: &DirEntry,
) -> Result<&'a Metadata, crate::SearchError> {
    match slot {
        Some(found) => Ok(found),
        empty => Ok(empty.insert(metadata(entry)?)),
    }
}

// Filters run in the order added. The size cap and age limit come first because
// callers rely on them to guard expensive predicates. Metadata is read at most
// once, so a custom filter that rejects an entry saves the reads after it.
// Set `skip_custom` when pruning already ran the custom predicates on this entry.
pub fn matches_all(
    entry: &DirEntry,
    query: &SearchBuilder,
    now: SystemTime,
    skip_custom: bool,
) -> Result<bool, crate::SearchError> {
    let mut meta = None;
    let size = query
        .max_bytes
        .filter(|_| entry.file_type().map_or(false, |t| t.is_file()));
    if let Some(n) = size {
        if cached(&mut meta, entry)?.len() > n {
            return Ok(false);
        }
    }
    if let Some(age) = query.recent {
        if !is_recent(entry, cached(&mut meta, entry)?, age, now)? {
            return Ok(false);
        }
    }
    for filter in &query.filters {
        let keep = match filter {
            FilterType::Custom(f) => skip_custom || f.apply(entry)?,
            FilterType::Created(order, t) => {
                timestamp(entry, cached(&mut meta, entry)?.created())?.cmp(t) == *order
            }
            FilterType::Modified(order, t) => {
                timestamp(entry, cached(&mut meta, entry)?.modified())?.cmp(t) == *order
            }
            FilterType::FileSize(order, n) => cached(&mut meta, entry)?.len().cmp(n) == *order,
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

/// import this trait to filter files
///
/// Filters run in the order you add them and stop at the first rejection. Size
/// and date filters read the entry's metadata, once per entry and only when the
/// first of them runs. Put a cheap [`Self::custom_filter`] before them to skip
/// that read for the entries it rejects, which matters most on network drives.
/// Put size and date filters first when the custom filter is the expensive one.
/// ```rust
/// use rust_search::{FileSize, FilterExt, Search};
///
/// // Reads metadata only for names that start with "report".
/// let large_reports = Search::in_dir(".")
///     .custom_filter(|entry| entry.file_name().to_string_lossy().starts_with("report"))
///     .file_size_greater(FileSize::Megabyte(1.0));
/// # drop(large_reports);
/// ```
///
/// A failed read is an error only for entries that reach a size or date filter.
/// A custom filter added before them also runs on entries with unreadable metadata.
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
    /// Custom filter that exposes the [`DirEntry`] directly. Its position among
    /// the other filters matters. See [`FilterExt`].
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
