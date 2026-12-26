//! Records used for opt-in timestamp reuse. Observe stamps before scanning and
//! re-read new stamps across a settling interval to reduce missed changes.
use crate::{search::Visit, CancellationToken, RefreshOutcome, SearchBuilder, SearchError};
use ignore::gitignore::Gitignore;
use std::{
    fs,
    io::{self, BufRead, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Re-read each new stamp until it has held across typical filesystem ticks.
/// This reduces collisions, but cannot detect stale metadata.
const TICK: Duration = Duration::from_secs(2);

/// Maximum total rule bytes retained per index. Insufficient space means a
/// full walk, never a truncated comparison.
const RULE_BYTES: usize = 1024 * 1024;
/// Maximum encoded directory entries retained across all subtrees.
const LISTING_BYTES: usize = 8 * 1024 * 1024;
const RULE_NAMES: [&str; 4] = [".gitignore", ".ignore", ".jj", ".git"];

/// Compare other fields from the same metadata read as well. A filesystem
/// can report a new size, link count or mode while repeating both timestamps.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
struct Stamp {
    id: (u64, u64),
    ctime: (i64, i64),
    mtime: (i64, i64),
    size: u64,
    links: u64,
    mode: u32,
    owner: (u32, u32),
}

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    /// `None` for a missing or unreadable path.
    stamp: Option<Stamp>,
    contents: Option<Arc<[u8]>>,
    /// Previously absent rules have no file record to compare.
    missing_rules: [bool; RULE_NAMES.len()],
    /// When this stamp was first seen, until a later read finds it unchanged
    /// after [`TICK`]. Measured by the local monotonic clock.
    unsettled: Option<Instant>,
}

/// Everything a scan depended on. Both lists are sorted by path.
pub struct Index {
    /// Partial scans must never extend the lifetime of reused rows.
    full_scan_started: Instant,
    /// Working directory and global Git ignore rules.
    global: String,
    /// Ignore files and repository markers, in the tree and above it.
    rules: Vec<Entry>,
    dirs: Vec<Entry>,
}

/// Follows links for ignore files, as the walker does when it reads them.
fn stamp(path: &Path, rule: bool) -> io::Result<Option<Stamp>> {
    let meta = if rule {
        path.metadata()
    } else {
        path.symlink_metadata()
    };
    match meta {
        // Git updates its directory all the time. Only its existence matters.
        Ok(m) if rule && m.is_dir() => Ok(Some(Stamp {
            ctime: (1, 0),
            ..Stamp::default()
        })),
        Ok(m) if rule && !m.is_file() => Err(io::ErrorKind::InvalidData.into()),
        Ok(m) => Ok(Some(Stamp {
            id: (m.dev(), m.ino()),
            ctime: (m.ctime(), m.ctime_nsec()),
            mtime: (m.mtime(), m.mtime_nsec()),
            size: m.size(),
            links: m.nlink(),
            mode: m.mode(),
            owner: (m.uid(), m.gid()),
        })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn find<'a>(entries: &'a [Entry], path: &Path) -> Option<&'a Entry> {
    let i = entries.binary_search_by(|e| e.path.as_path().cmp(path));
    i.ok().map(|i| &entries[i])
}

// Unix names cannot contain NUL. Keep the original bytes and a type tag,
// including ignored entries. A different read order conservatively invalidates
// the listing. Special files and incomplete reads disable reuse.
fn listing(path: &Path, limit: usize, token: &CancellationToken) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = vec![];
    for item in fs::read_dir(path).ok()? {
        if token.is_cancelled() {
            return None;
        }
        let entry = item.ok()?;
        let name = entry.file_name();
        if bytes.len() + name.len() + 2 > limit {
            return None;
        }
        let kind = entry.file_type().ok()?;
        let tag = if kind.is_file() {
            b'f'
        } else if kind.is_dir() {
            b'd'
        } else if kind.is_symlink() {
            b'l'
        } else {
            return None;
        };
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(&[0, tag]);
    }
    Some(bytes)
}

// A partial scan can combine two individually bounded sets of listings.
fn fits(dirs: &[Entry], limit: usize) -> bool {
    dirs.iter()
        .try_fold(limit, |left, dir| {
            left.checked_sub(dir.contents.as_ref()?.len())
        })
        .is_some()
}

impl Entry {
    fn new(path: PathBuf, rule: bool, old: Option<&Index>) -> Self {
        let result = stamp(&path, rule);
        let now = Instant::now();
        // A rule can legitimately be absent. A visited directory cannot.
        // Never settle errors or a filesystem's missing (zero) ctime.
        let usable = matches!(&result, Ok(s) if s.map_or(rule, |s| s.ctime.0 != 0));
        let stamp = result.ok().flatten();
        // No comparison with wall time, even for apparently old stamps.
        let unsettled = old
            .filter(|_| usable)
            .and_then(|old| find(if rule { &old.rules } else { &old.dirs }, &path))
            .filter(|e| e.stamp == stamp)
            .map_or(Some(now), |e| {
                e.unsettled.filter(|t| now.duration_since(*t) < TICK)
            });
        Self {
            path,
            stamp,
            contents: None,
            missing_rules: [false; RULE_NAMES.len()],
            unsettled,
        }
    }
}

// Limit the read even if the file grows after the metadata check.
fn read_rule(path: &Path, size: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(size + 1);
    fs::File::open(path)
        .ok()?
        .take(size as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() == size).then_some(bytes)
}

fn first_line(bytes: Option<&[u8]>) -> Option<String> {
    bytes?.lines().next()?.ok()
}

/// Record existing rule files and return which names were absent.
fn rules(
    dir: &Path,
    old: Option<&Index>,
    out: &mut Vec<Entry>,
    budget: &Mutex<usize>,
) -> [bool; RULE_NAMES.len()] {
    let mut add = |path| {
        let mut entry = Entry::new(path, true, old);
        let contents = entry.stamp.filter(|s| s.mode != 0).and_then(|s| {
            let len = usize::try_from(s.size).ok()?;
            let mut remaining = budget.lock().unwrap();
            *remaining = remaining.checked_sub(len)?;
            drop(remaining);
            read_rule(&entry.path, len).map(Arc::from)
        });
        entry.contents.clone_from(&contents);
        out.push(entry);
        contents
    };
    let mut missing = [false; RULE_NAMES.len()];
    for (i, name) in RULE_NAMES.into_iter().enumerate() {
        let path = dir.join(name);
        // Keep dangling links and unreadable files, whose target may appear.
        let bytes = match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing[i] = true;
                continue;
            }
            _ => add(path.clone()),
        };
        if name != ".git" {
            continue;
        }
        // In a linked worktree or submodule, `.git` is a file with the location.
        let link = first_line(bytes.as_deref())
            .and_then(|line| line.strip_prefix("gitdir: ").map(|s| s.to_owned().into()));
        let Some(git): Option<PathBuf> = link else {
            add(path.join("info/exclude"));
            continue;
        };
        // Git resolves relative gitdir paths from the .git file's directory.
        // The ignore walker resolves them from cwd. Invalidate on either
        // dependency and let the full walker decide which rules apply.
        if git.is_relative() {
            let local = dir.join(&git);
            let common = local.join("commondir");
            let shared = first_line(add(common).as_deref())
                .map_or_else(|| local.clone(), |line| local.join(line));
            add(shared.join("info/exclude"));
        }
        let common = git.join("commondir");
        // Match ignore's resolution of the first line of commondir.
        let shared = first_line(add(common).as_deref()).map_or_else(
            || git.clone(),
            |line| {
                if line.starts_with('.') {
                    git.join(line)
                } else {
                    PathBuf::from(line)
                }
            },
        );
        add(shared.join("info/exclude"));
    }
    missing
}

/// Directory dates can't answer size, date and custom filters. Links lead to
/// directories that this doesn't record.
pub fn supports(q: &SearchBuilder) -> bool {
    q.extra.is_empty()
        && !q.follow
        && q.filters.is_empty()
        && q.max_bytes.is_none()
        && q.recent.is_none()
        && q.root.is_dir()
}

impl Default for Index {
    fn default() -> Self {
        Self {
            full_scan_started: Instant::now(),
            global: String::new(),
            rules: vec![],
            dirs: vec![],
        }
    }
}

impl Index {
    /// Start with what lies outside the root.
    fn outside(q: &SearchBuilder, old: Option<&Self>, budget: &Mutex<usize>) -> Self {
        let mut index = Self::default();
        if q.standard || q.git_ignore {
            // The walker doesn't say which files it read. Its rules do.
            let cwd = std::env::current_dir();
            index.global = format!("{cwd:?} {:?}", Gitignore::global());
            if let Ok(root) = q.root.canonicalize() {
                for dir in root.ancestors().skip(1) {
                    rules(dir, old, &mut index.rules, budget);
                }
            }
        }
        index
    }

    /// True if `found` has a rule that wasn't there before.
    fn lacks(&self, found: &Self) -> bool {
        let new = |e: &Entry| find(&self.rules, &e.path).is_none();
        found.global != self.global || found.rules.iter().any(new)
    }

    /// The topmost directories with nothing changed in or below them, or `None`
    /// if the whole tree has to be read.
    fn unchanged(&self, q: &SearchBuilder, token: &CancellationToken) -> Option<Vec<PathBuf>> {
        let root = self.dirs.first()?;
        let id = |s: Option<Stamp>| s.map(|s| s.id);
        if id(stamp(&root.path, false).ok()?) != id(root.stamp)
            || compare(&self.rules, true, q, token)?.contains(&false)
        {
            return None;
        }
        let same = compare(&self.dirs, false, q, token)?;
        let mut keep: Vec<PathBuf> = vec![];
        let mut changed = (0..same.len()).filter(|&i| !same[i]).peekable();
        for (i, dir) in self.dirs.iter().enumerate() {
            while changed.next_if(|&c| c < i).is_some() {}
            // A directory sorts right before everything below it, so looking at
            // the next change is enough.
            let next = changed.peek().map(|&c| &self.dirs[c].path);
            if !next.map_or(false, |path| path.starts_with(&dir.path))
                && !keep.last().map_or(false, |k| dir.path.starts_with(k))
            {
                keep.push(dir.path.clone());
            }
        }
        Some(keep)
    }
}

/// Which entries still have the recorded stamp. Return `None` on cancellation,
/// unreadable metadata or evidence of unreliable timestamps.
fn compare(
    entries: &[Entry],
    rule: bool,
    q: &SearchBuilder,
    token: &CancellationToken,
) -> Option<Vec<bool>> {
    let same = |e: &Entry| {
        (!token.is_cancelled()).then_some(())?;
        if e.unsettled.is_some() {
            return Some(false);
        }
        let current = stamp(&e.path, rule).ok()?;
        if current == e.stamp {
            if !rule {
                let saved = e.contents.as_deref()?;
                // A rename or type change can leave every stamp field intact.
                // A new ignore rule may also affect otherwise unchanged siblings.
                if listing(&e.path, saved.len(), token)? != saved {
                    return None;
                }
            }
            // A new rule or repository marker can affect all descendants
            // even when the directory timestamps repeat. Only trust absence.
            for (name, missing) in RULE_NAMES.into_iter().zip(e.missing_rules) {
                if missing {
                    match e.path.join(name).symlink_metadata() {
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        _ => return None,
                    }
                }
            }
            if rule && current.map_or(false, |s| s.mode != 0) {
                let saved = e.contents.as_deref()?;
                return Some(read_rule(&e.path, saved.len())? == saved);
            }
            return Some(true);
        }
        if let (Some(old), Some(new)) = (e.stamp, current) {
            // Settled timestamps missed a change. They might have hidden
            // changes in other directories too, so don't reuse any of them.
            if old.ctime == new.ctime && old.mtime == new.mtime {
                return None;
            }
        }
        Some(false)
    };
    let run = |part: &[Entry]| part.iter().map(same).collect::<Option<Vec<_>>>();
    // Match the walker, which uses at most 12 threads unless told otherwise.
    let threads = match q.threads.unwrap_or(1) {
        0 => thread::available_parallelism().map_or(1, |n| n.get().min(12)),
        n => n,
    };
    let mut parts = entries.chunks(entries.len() / threads + 1);
    let first = parts.next().unwrap_or_default();
    thread::scope(|scope| {
        let workers = parts
            .map(|part| thread::Builder::new().spawn_scoped(scope, || run(part)))
            .collect::<Result<Vec<_>, _>>();
        let mut all = run(first)?;
        for worker in workers.ok()? {
            all.extend(worker.join().ok()??);
        }
        Some(all)
    })
}

/// Records what one scan reads, and skips the directories in `keep`.
struct Recorder {
    token: CancellationToken,
    listing_budget: Mutex<usize>,
    budget: Mutex<usize>,
    rules: bool,
    old: Option<Arc<Index>>,
    keep: Vec<PathBuf>,
    found: Mutex<(Index, Vec<PathBuf>)>,
}

impl Recorder {
    fn visit(&self, path: &Path) -> bool {
        let kept = self.keep.binary_search_by(|k| k.as_path().cmp(path));
        if kept.is_ok() {
            self.found.lock().unwrap().1.push(path.to_owned());
            return false;
        }
        let old = self.old.as_deref();
        let mut dir = Entry::new(path.to_owned(), false, old);
        let limit = *self.listing_budget.lock().unwrap();
        dir.contents = listing(path, limit, &self.token).and_then(|bytes| {
            let mut remaining = self.listing_budget.lock().unwrap();
            *remaining = remaining.checked_sub(bytes.len())?;
            drop(remaining);
            Some(Arc::from(bytes))
        });
        let mut files = vec![];
        if self.rules {
            dir.missing_rules = rules(path, old, &mut files, &self.budget);
        }
        let mut found = self.found.lock().unwrap();
        found.0.dirs.push(dir);
        found.0.rules.append(&mut files);
        drop(found);
        true
    }
}

/// Run a scan. Returns its rows and records, and the kept directories it reached.
fn record<T>(
    q: &SearchBuilder,
    token: &CancellationToken,
    old: Option<&Arc<Index>>,
    keep: Vec<PathBuf>,
    outside: Index,
    budget: Mutex<usize>,
    scan: impl Fn(Visit) -> Result<Vec<T>, SearchError>,
) -> Result<(Vec<T>, Index, Vec<PathBuf>), SearchError> {
    let recorder = Arc::new(Recorder {
        token: token.clone(),
        listing_budget: Mutex::new(LISTING_BYTES),
        budget,
        rules: q.standard || q.git_ignore,
        old: old.cloned(),
        keep,
        found: Mutex::new((outside, vec![])),
    });
    // The dot makes a linked root stand for its directory. It compares equal.
    recorder.visit(&q.root.join("."));
    let visitor = Arc::clone(&recorder);
    let rows = scan(Arc::new(move |path| visitor.visit(path)))?;
    let (mut index, mut kept) = std::mem::take(&mut *recorder.found.lock().unwrap());
    index.rules.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    index.dirs.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    kept.sort_unstable();
    Ok((rows, index, kept))
}

/// Put the old items below `kept` among the new ones. All are sorted by path.
fn merge<T>(old: Vec<T>, new: Vec<T>, kept: &[PathBuf], path: fn(&T) -> &Path) -> Vec<T> {
    let mut all = vec![];
    let (mut old, mut new) = (old.into_iter(), new.into_iter());
    for dir in kept {
        let before = new.as_slice().partition_point(|item| path(item) < dir);
        all.extend(new.by_ref().take(before));
        let stale = old.as_slice().partition_point(|item| path(item) < dir);
        old.by_ref().take(stale).for_each(drop);
        let below = |item: &T| path(item).starts_with(dir);
        let below = old.as_slice().partition_point(below);
        all.extend(old.by_ref().take(below));
    }
    all.extend(new);
    all
}

/// Bring `rows` up to date. `scan` runs the query with a directory visitor.
pub fn refresh<T>(
    q: &SearchBuilder,
    token: &CancellationToken,
    max_age: Duration,
    index: &mut Option<Arc<Index>>,
    rows: &mut Vec<T>,
    path: fn(&T) -> &Path,
    scan: impl Fn(Visit) -> Result<Vec<T>, SearchError>,
) -> Result<RefreshOutcome, SearchError> {
    let old = index.clone();
    let budget = Mutex::new(RULE_BYTES);
    let outside = Index::outside(q, old.as_deref(), &budget);
    let known = old.as_ref().filter(|old| {
        outside
            .full_scan_started
            .checked_duration_since(old.full_scan_started)
            .map_or(false, |age| age < max_age)
            && !old.lacks(&outside)
    });
    if let Some((old, keep)) = known.and_then(|old| {
        let keep = old.unchanged(q, token)?;
        (!keep.is_empty()).then_some((old, keep))
    }) {
        if token.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        if keep.first() == Some(&q.root) {
            return Ok(RefreshOutcome::Reused);
        }
        // After an error, read everything to report what a full scan would.
        let outside = Index {
            global: old.global.clone(),
            ..Index::default()
        };
        match record(
            q,
            token,
            Some(old),
            keep,
            outside,
            Mutex::new(RULE_BYTES),
            &scan,
        ) {
            // A new ignore file can also affect the directories that were kept.
            Ok((new, found, kept)) if !kept.is_empty() && !old.lacks(&found) => {
                let dirs = merge(old.dirs.clone(), found.dirs, &kept, |e| &e.path);
                if fits(&dirs, LISTING_BYTES) {
                    *rows = merge(std::mem::take(rows), new, &kept, path);
                    *index = Some(Arc::new(Index {
                        full_scan_started: old.full_scan_started,
                        global: found.global,
                        rules: old.rules.clone(),
                        dirs,
                    }));
                    return Ok(RefreshOutcome::Reused);
                }
            }
            _ => {}
        }
    }
    let (new, found, _) = record(q, token, old.as_ref(), vec![], outside, budget, scan)?;
    *rows = new;
    *index = fits(&found.dirs, LISTING_BYTES).then(|| Arc::new(found));
    Ok(RefreshOutcome::FullScan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Search, Walk};

    #[test]
    fn new_rules_force_rescan_even_with_unchanged_directory_metadata() {
        for name in RULE_NAMES {
            let dir = tempfile::tempdir().unwrap();
            let query = Search::in_dir(dir.path());
            let token = CancellationToken::default();
            let mut index = Index::default();
            let mut entry = Entry::new(dir.path().to_owned(), false, None);
            entry.missing_rules =
                rules(dir.path(), None, &mut index.rules, &Mutex::new(RULE_BYTES));
            entry.contents =
                listing(&entry.path, LISTING_BYTES, &CancellationToken::default()).map(Arc::from);
            entry.unsettled = None;
            index.dirs.push(entry);
            assert_eq!(index.unchanged(&query, &token).unwrap(), [dir.path()]);

            fs::write(dir.path().join(name), "hidden\n").unwrap();
            // Simulate identical metadata before and after creation.
            index.dirs[0].stamp = stamp(dir.path(), false).unwrap();
            assert!(index.unchanged(&query, &token).is_none(), "{name}");
        }
    }

    #[test]
    fn listings_reject_renames_type_changes_and_overflow() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let token = CancellationToken::default();
        let q = Search::in_dir(path).standard_filters(false);
        fs::write(path.join("old"), "").unwrap();
        let mut dir = Entry::new(path.to_owned(), false, None);
        dir.unsettled = None;
        assert!(listing(path, 4, &token).is_none());
        assert!(!fits(std::slice::from_ref(&dir), 5));
        dir.contents = listing(path, 5, &token).map(Arc::from);
        assert!(fits(std::slice::from_ref(&dir), 5));
        assert!(!fits(&[dir.clone(), dir.clone()], 9));

        fs::rename(path.join("old"), path.join("new")).unwrap();
        dir.stamp = stamp(path, false).unwrap();
        assert!(compare(std::slice::from_ref(&dir), false, &q, &token).is_none());
        fs::remove_file(path.join("new")).unwrap();
        symlink("missing", path.join("old")).unwrap();
        dir.stamp = stamp(path, false).unwrap();
        assert!(compare(&[dir], false, &q, &token).is_none());
    }

    #[test]
    fn settled_rule_checks_bytes_and_never_trusts_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".ignore");
        let q = Search::in_dir(dir.path());
        let token = CancellationToken::default();
        let mut files = vec![];
        fs::write(&path, "old\n").unwrap();
        rules(dir.path(), None, &mut files, &Mutex::new(4));
        files[0].unsettled = None;
        let check = |entries: &[Entry]| compare(entries, true, &q, &token);
        assert_eq!(check(&files), Some(vec![true]));

        fs::write(&path, "new\n").unwrap();
        // Simulate a filesystem reporting identical metadata for both versions.
        files[0].stamp = stamp(&path, true).unwrap();
        assert_eq!(check(&files), Some(vec![false]));

        files.clear();
        rules(dir.path(), None, &mut files, &Mutex::new(3));
        files[0].unsettled = None;
        assert_eq!(check(&files), None);
    }

    #[test]
    fn conflicting_metadata_invalidates_even_unchanged_siblings() {
        let root = tempfile::tempdir().unwrap();
        let query = Search::in_dir(root.path()).standard_filters(false);
        let mut index = Index::default();
        let a = root.path().join("a");
        let b = root.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        for dir in [root.path().to_owned(), a, b] {
            let mut entry = Entry::new(dir, false, None);
            entry.contents =
                listing(&entry.path, LISTING_BYTES, &CancellationToken::default()).map(Arc::from);
            entry.unsettled = None;
            index.dirs.push(entry);
        }
        let token = CancellationToken::default();
        assert_eq!(index.unchanged(&query, &token).unwrap(), [root.path()]);
        // Simulate a changed link count with both timestamps frozen.
        index.dirs[1].stamp.as_mut().unwrap().links += 1;
        assert!(index.unchanged(&query, &token).is_none());
    }

    #[test]
    fn relative_gitdir_tracks_both_bases_after_settling() {
        // Use distinct directories without changing the process-wide cwd.
        let cwd_git = tempfile::tempdir_in(".").unwrap();
        let name = cwd_git.path().file_name().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let root = worktree.path();
        let local_git = root.join(name);
        fs::write(
            root.join(".git"),
            format!("gitdir: {}/tree\n", name.to_str().unwrap()),
        )
        .unwrap();
        fs::write(root.join("visible"), "").unwrap();
        for git in [local_git.as_path(), cwd_git.path()] {
            fs::create_dir_all(git.join("tree")).unwrap();
            fs::write(git.join("tree/commondir"), "..\n").unwrap();
            fs::create_dir(git.join("info")).unwrap();
            fs::write(git.join("info/exclude"), "").unwrap();
        }

        let query = Search::in_dir(root);
        let token = CancellationToken::default();
        let mut index = None;
        let mut rows = vec![];
        let run = |index: &mut Option<Arc<Index>>, rows: &mut Vec<PathBuf>| {
            refresh(
                &query,
                &token,
                Duration::from_secs(60),
                index,
                rows,
                PathBuf::as_path,
                |visit| {
                    Walk::with_token(&query, 1, false, token.clone(), Some(visit))?
                        .map(|entry| entry.map(ignore::DirEntry::into_path))
                        .collect()
                },
            )
            .unwrap()
        };
        assert_eq!(run(&mut index, &mut rows), RefreshOutcome::FullScan);
        for git in [local_git.as_path(), cwd_git.path()] {
            // Simulate settled stamps without sleeping. Replace the rules file
            // so even a coarse filesystem clock cannot hide the edit.
            let cached = Arc::get_mut(index.as_mut().unwrap()).unwrap();
            for entry in cached.rules.iter_mut().chain(&mut cached.dirs) {
                entry.unsettled = None;
            }
            assert_eq!(run(&mut index, &mut rows), RefreshOutcome::Reused);
            fs::write(git.join("info/new"), "visible\n").unwrap();
            fs::rename(git.join("info/new"), git.join("info/exclude")).unwrap();
            assert_eq!(run(&mut index, &mut rows), RefreshOutcome::FullScan);
            assert_eq!(rows, query.sorted_paths().unwrap());
        }
    }

    #[test]
    fn partial_refresh_cannot_extend_reuse_of_stale_rows() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let actual = sub.join("actual");
        fs::write(&actual, "").unwrap();
        let query = Search::in_dir(root.path()).standard_filters(false);
        let token = CancellationToken::default();
        let scan = |visit| {
            Walk::with_token(&query, 1, false, token.clone(), Some(visit))?
                .map(|entry| entry.map(ignore::DirEntry::into_path))
                .collect()
        };

        // Model a filesystem reporting identical metadata for a renamed file.
        // The root needs a re-read but the child's stamp appears settled.
        let mut cached = Index {
            full_scan_started: Instant::now().checked_sub(Duration::from_secs(3)).unwrap(),
            ..Index::default()
        };
        cached
            .dirs
            .push(Entry::new(root.path().join("."), false, None));
        let mut child = Entry::new(sub.clone(), false, None);
        assert!(child.unsettled.is_some());
        child.contents = listing(&sub, LISTING_BYTES, &token).map(Arc::from);
        child.unsettled = None;
        cached.dirs.push(child);

        let mut index = Some(Arc::new(cached));
        let mut rows = vec![sub.join("stale")];
        let mut run = |seconds| {
            refresh(
                &query,
                &token,
                Duration::from_secs(seconds),
                &mut index,
                &mut rows,
                PathBuf::as_path,
                scan,
            )
            .unwrap()
        };
        assert_eq!(run(60), RefreshOutcome::Reused);
        assert_eq!(run(2), RefreshOutcome::FullScan);
        assert_eq!(rows, [actual]);
    }
}
