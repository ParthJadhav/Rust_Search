//! Include globs prune the walk. Results must stay those of a full walk.
use globset::{GlobBuilder, GlobSetBuilder};
use rust_search::{Explanation, Search, SearchBuilder, SearchError};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::{tempdir, TempDir};

/// Every directory gets a malformed ignore file, so reading it yields an error.
fn tree(files: &[&str]) -> TempDir {
    let dir = tempdir().unwrap();
    for file in files {
        let path = dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        for parent in path.ancestors().skip(1) {
            fs::write(parent.join(".ignore"), "{\n").unwrap();
            if parent == dir.path() {
                break;
            }
        }
    }
    dir
}

fn results(query: &SearchBuilder, root: &Path, threads: usize) -> (Vec<String>, usize) {
    let (mut found, mut errors) = (vec![], 0);
    for entry in query.clone().threads(threads).walk().unwrap() {
        match entry {
            Ok(entry) => {
                let path = entry.path().strip_prefix(root).unwrap();
                found.push(path.to_string_lossy().replace('\\', "/"));
            }
            Err(_) => errors += 1,
        }
    }
    found.sort();
    (found, errors)
}

/// Matches and the number of directories read.
fn visits(query: &SearchBuilder, root: &Path) -> (Vec<String>, usize) {
    let serial = results(query, root, 1);
    assert_eq!(serial, results(query, root, 3));
    serial
}

/// Matches alone. Walkers differ in which errors they report at a depth limit.
fn found(query: &SearchBuilder, root: &Path) -> Vec<String> {
    let serial = results(query, root, 1).0;
    assert_eq!(serial, results(query, root, 3).0);
    serial
}

const PROJECT: &[&str] = &[
    "top.md",
    "src/lib.rs",
    "src/deep/er/mod.rs",
    "docs/guide.md",
    "docs/img/logo.png",
    "tests/a.rs",
    "tests/data/b.rs",
];

#[test]
fn unreachable_directories_are_not_read() {
    let dir = tree(PROJECT);
    let root = dir.path();
    // The root is always read. There are 8 directories in all.
    for (globs, expected, read) in [
        (&["*.md"][..], &["top.md"][..], 1),
        (&["*"], &["top.md"], 1),
        (&["src/*.rs"], &["src/lib.rs"], 2),
        (&["src/**/*.rs"], &["src/deep/er/mod.rs", "src/lib.rs"], 4),
        (&["{docs,tests}/*"], &["docs/guide.md", "tests/a.rs"], 3),
        (
            &["*.md", "tests/**"],
            &["tests/a.rs", "tests/data/b.rs", "top.md"],
            3,
        ),
        (&["*/data/b.rs"], &["tests/data/b.rs"], 5),
        (&["./src/lib.rs"], &[], 8),
        (&["/src/lib.rs"], &[], 1),
        (&["src//lib.rs"], &[], 2),
        (&["src/"], &[], 2),
        (&[""], &[], 1),
        (&["**/a.rs"], &["tests/a.rs"], 8),
        (&["[s]rc/lib.rs"], &["src/lib.rs"], 8),
        (
            &["{src/deep,docs}/**/*.{rs,png}"],
            &["docs/img/logo.png", "src/deep/er/mod.rs"],
            8,
        ),
    ] {
        let query = globs
            .iter()
            .fold(Search::in_dir(root), |query, glob| query.glob(*glob));
        let expected = expected.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(visits(&query, root), (expected, read), "{globs:?}");
    }
}

#[test]
fn matching_directories_are_returned() {
    let dir = tree(PROJECT);
    let root = dir.path();
    let directories = |glob: &str| {
        let query = Search::in_dir(root).directories().glob(glob);
        found(&query, root)
    };
    assert_eq!(directories("*"), ["docs", "src", "tests"]);
    assert_eq!(directories("src/*"), ["src/deep"]);
    assert_eq!(directories("src/**"), ["src/deep", "src/deep/er"]);
    let untyped = SearchBuilder::default().location(root);
    let query = untyped.clone().glob("s*").glob("docs/img/*");
    assert_eq!(found(&query, root), ["docs/img/logo.png", "src"]);

    // Untyped string searches also let custom predicates prune.
    let query = untyped
        .glob("{src,tests}/**/*.rs")
        .custom_filter(|entry| entry.file_name() != "deep");
    // Compare paths, since the strings contain backslashes on Windows.
    let mut found: Vec<_> = query.build().map(PathBuf::from).collect();
    found.sort();
    let expected = ["src/lib.rs", "tests/a.rs", "tests/data/b.rs"];
    assert_eq!(found, expected.map(|path| root.join(path)));
}

#[test]
fn pruning_combines_with_other_limits() {
    let dir = tree(PROJECT);
    let root = dir.path();
    let query = Search::in_dir(root).glob("src/**/*.rs");
    let both = ["src/deep/er/mod.rs", "src/lib.rs"];
    assert_eq!(found(&query.clone().depth(2), root), both[1..]);
    assert_eq!(found(&query.clone().min_depth(3), root), both[..1]);
    // Neither depth widens the other.
    let shallow = Search::in_dir(root).glob("*/*/*/*");
    assert_eq!(found(&shallow.clone().depth(9), root), both[..1]);
    assert!(found(&shallow.depth(3), root).is_empty());
    assert_eq!(visits(&query.clone().exclude_glob("src/deep"), root).1, 2);
    assert_eq!(visits(&query.clone().exclude_dir("deep"), root).1, 2);
    assert_eq!(found(&query.clone().ignore_case(), root), both);
    let upper = Search::in_dir(root).glob("SRC/*.RS");
    assert!(found(&upper, root).is_empty());
    assert_eq!(found(&upper.ignore_case(), root), both[1..]);

    // Globs are relative to the root that led to an entry, and a file root
    // matches by name even though no directory below it can.
    let roots = Search::in_dir(root)
        .also_in(root.join("tests"))
        .also_in(root.join("src/lib.rs"))
        .glob("data/*.rs")
        .glob("lib.rs");
    assert_eq!(found(&roots, root), ["src/lib.rs", "tests/data/b.rs"]);

    // Explanations do not depend on pruning.
    for (path, explanation) in [
        ("src/lib.rs", Explanation::Match),
        ("tests/a.rs", Explanation::Filtered),
    ] {
        // Unlike the walks above, a diagnosis fails on malformed ignore files.
        let query = query.clone().standard_filters(false);
        assert_eq!(query.explain(path).unwrap(), explanation);
    }

    let walk = query.threads(3).walk().unwrap();
    walk.cancellation_token().cancel();
    assert!(matches!(
        walk.collect::<Vec<_>>()[..],
        [Err(SearchError::Cancelled)]
    ));
}

#[cfg(unix)]
#[test]
fn pruning_applies_to_links() {
    use std::os::unix::fs::symlink;
    let dir = tree(PROJECT);
    let root = dir.path();
    symlink("src", root.join("alias")).unwrap();
    symlink("..", root.join("docs/loop")).unwrap();
    let query = Search::in_dir(root.join("alias")).glob("deep/**");
    assert_eq!(found(&query, root), ["alias/deep/er/mod.rs"]);
    let query = Search::in_dir(root).glob("alias/*.rs");
    assert!(found(&query, root).is_empty());
    let query = query.follow_links(true);
    assert_eq!(visits(&query, root), (vec!["alias/lib.rs".into()], 2));
    // The link is reported only by walks that read its directory.
    let query = Search::in_dir(root).follow_links(true).glob("docs/*.md");
    assert_eq!(visits(&query, root).1, 3);
}

/// Names that hit the special cases of glob syntax and of globset versions.
const NAMES: &[&str] = &[
    "a", "b", "ab", "A", "a.b", "b.", "é", "x,y", "[a]", "{a}", "n\nl",
];
const PARTS: &[&str] = &[
    "a",
    "b",
    "ab",
    "A",
    "é",
    ".",
    "..",
    "*",
    "**",
    "?",
    "a*",
    "*b",
    "*.b",
    "*b.",
    "a**",
    "**b",
    "[ab]",
    "[!a]",
    "[^b]*",
    "[+-9]",
    "[!/]",
    "[/]",
    "{a,b}",
    "{a,*.b}",
    "{a/b,b}",
    "{a,**}",
    "{**/a,b}",
    "{a/**,b/a}",
    "{}",
    "{,a}",
    "a{,.b}",
    "{{a,b},ab}",
    "x,y",
    "{a,b}/**",
    "a\\/b",
    "\\a",
    "\\[a\\]",
    "\\{a\\}",
    "[a]b",
    "",
];

#[test]
fn results_equal_a_filtered_full_walk() {
    fn fill(dir: &Path, level: usize) {
        for (i, name) in NAMES.iter().enumerate() {
            let path = dir.join(name);
            // Case-insensitive filesystems and Windows cannot hold every name.
            if path.exists() {
                continue;
            }
            if level < 3 && (i + level) % 3 == 0 {
                if fs::create_dir(&path).is_ok() {
                    fill(&path, level + 1);
                }
            } else {
                let _ = fs::write(path, "");
            }
        }
        #[cfg(target_os = "linux")]
        if level < 3 {
            use std::os::unix::ffi::OsStrExt;
            let path = dir.join(std::ffi::OsStr::from_bytes(b"a\xff"));
            fs::create_dir(&path).unwrap();
            fs::write(path.join("b"), "").unwrap();
        }
    }
    let dir = tempdir().unwrap();
    let root = dir.path();
    fill(root, 0);
    let all: Vec<_> = walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .map(Result::unwrap)
        .collect();

    let mut seed = 1_u32;
    let mut next = |n: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) as usize % n
    };
    let (mut checked, mut matched) = (0, 0);
    while checked < 500 {
        let insensitive = next(4) == 0;
        let patterns: Vec<_> = (0..=next(2))
            .map(|_| {
                let parts: Vec<_> = (0..=next(4)).map(|_| PARTS[next(PARTS.len())]).collect();
                parts.join("/")
            })
            .collect();
        let mut set = GlobSetBuilder::new();
        let compiled = patterns.iter().try_for_each(|pattern| {
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .case_insensitive(insensitive)
                .build()
                .map(|glob| {
                    set.add(glob);
                })
        });
        // Some globset versions reject nested alternates.
        if compiled.is_err() {
            continue;
        }
        let globs = set.build().unwrap();
        let files = next(2) == 0;
        let mut expected: Vec<_> = all
            .iter()
            .filter(|entry| !files || entry.file_type().is_file())
            .map(|entry| entry.path().to_owned())
            .filter(|path| globs.is_match(path.strip_prefix(root).unwrap()))
            .collect();
        expected.sort_unstable();

        let mut query = Search::in_dir(root).standard_filters(false);
        if !files {
            query = query.files_and_directories();
        }
        if insensitive {
            query = query.ignore_case();
        }
        query = patterns.iter().fold(query, |query, glob| query.glob(glob));
        let threads = if next(8) == 0 { 2 } else { 1 };
        assert_eq!(
            query.threads(threads).sorted_paths().unwrap(),
            expected,
            "{patterns:?} insensitive: {insensitive} files: {files}"
        );
        checked += 1;
        matched += usize::from(!expected.is_empty());
    }
    assert!(matched > 100, "only {matched} pattern sets matched");
}
