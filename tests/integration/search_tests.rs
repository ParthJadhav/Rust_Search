use rust_search::{SearchBuilder, SearchError};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use super::fixtures_dir;
use tempfile::tempdir;

#[test]
fn search_supports_multiple_extensions() {
    let results: Vec<String> = SearchBuilder::default()
        .location(fixtures_dir())
        .extensions(["rs", ".txt"])
        .build()
        .collect();

    assert!(results.iter().any(|result| result.ends_with("hello.rs")));
    assert!(results.iter().any(|result| result.ends_with("world.txt")));
    assert!(results.iter().all(|result| {
        Path::new(result)
            .extension()
            .map_or(false, |extension| extension == "rs" || extension == "txt")
    }));
}

#[test]
fn search_input_matches_filename() {
    let root = fixtures_dir();
    let results: Vec<_> = SearchBuilder::default()
        .location(&root)
        .search_input("ell")
        .build()
        .collect();
    assert_eq!(results, [root.join("hello.rs").display().to_string()]);
}

#[test]
fn search_depth_limits_traversal() {
    let root = fixtures_dir();
    let query = SearchBuilder::default().location(&root).ext("rs");
    let mut deep: Vec<_> = query.build_paths().collect();
    deep.sort();
    assert_eq!(
        deep,
        [
            "hello.rs",
            "subdir/deep/deep_file.rs",
            "subdir/nested.rs",
            "vendor_pkg/ignored.rs"
        ]
        .map(|p| root.join(p))
    );
    let shallow: Vec<_> = query.depth(1).build().collect();
    assert_eq!(shallow, [root.join("hello.rs").display().to_string()]);
}

#[test]
fn search_min_depth_skips_shallow_results() {
    let root = fixtures_dir();
    let results: Vec<PathBuf> = SearchBuilder::default()
        .location(&root)
        .min_depth(2)
        .build_paths()
        .collect();

    assert!(!results.is_empty());
    assert!(results.iter().all(|result| {
        result
            .strip_prefix(&root)
            .expect("result should remain under root")
            .components()
            .count()
            >= 2
    }));
}

#[test]
fn search_limit_caps_results() {
    let results: Vec<String> = SearchBuilder::default()
        .location(fixtures_dir())
        .limit(2)
        .build()
        .collect();
    assert_eq!(results.len(), 2, "Expected exactly 2 results");
}

#[test]
fn files_search_returns_files_not_directories() {
    let results: Vec<String> = SearchBuilder::default()
        .files()
        .location(fixtures_dir())
        .build()
        .collect();

    assert!(!results.is_empty());
    assert!(results.iter().all(|result| Path::new(result).is_file()));
}

#[test]
fn directory_target_returns_only_child_directories() {
    let root = fixtures_dir();
    let results: Vec<String> = SearchBuilder::default()
        .location(&root)
        .directories()
        .build()
        .collect();

    assert!(!results.is_empty());
    assert!(results.iter().all(|result| Path::new(result).is_dir()));
    assert!(!results.iter().any(|result| Path::new(result) == root));
}

#[test]
fn combined_target_returns_files_and_directories() {
    let results: Vec<String> = SearchBuilder::default()
        .location(fixtures_dir())
        .files_and_directories()
        .build()
        .collect();

    assert!(results.iter().any(|result| Path::new(result).is_file()));
    assert!(results.iter().any(|result| Path::new(result).is_dir()));
}

#[test]
fn search_strict_matches_exact_stem_with_or_without_extension() {
    let root = fixtures_dir();
    let query = SearchBuilder::default().location(&root).strict();
    for q in [query.clone(), query.ext("rs")] {
        assert!(q.clone().search_input("hell").build().next().is_none());
        let results: Vec<_> = q.search_input("hello").build().collect();
        assert_eq!(results, [root.join("hello.rs").display().to_string()]);
    }
}

#[test]
fn invalid_legacy_regex_falls_back_to_literal() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("[draft].txt"), "draft").expect("failed to write fixture");
    fs::write(dir.path().join("ordinary.txt"), "ordinary").expect("failed to write fixture");

    let results: Vec<String> = SearchBuilder::default()
        .location(&dir)
        .search_input("[")
        .build()
        .collect();

    assert_eq!(results.len(), 1, "literal query results: {results:?}");
    assert!(results[0].ends_with("[draft].txt"));
}

#[test]
fn invalid_legacy_extension_falls_back_to_literal() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("unusual.["), "fixture").expect("failed to write fixture");

    let results: Vec<String> = SearchBuilder::default()
        .location(&dir)
        .ext("[")
        .build()
        .collect();

    assert_eq!(results.len(), 1, "literal extension results: {results:?}");
    assert!(results[0].ends_with("unusual.["));
}

#[test]
fn ignore_case_applies_to_extensions() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("UPPER.RS"), "fixture").expect("failed to write fixture");

    let sensitive: Vec<String> = SearchBuilder::default()
        .location(&dir)
        .ext("rs")
        .build()
        .collect();
    let insensitive: Vec<String> = SearchBuilder::default()
        .location(&dir)
        .ext("rs")
        .ignore_case()
        .build()
        .collect();

    assert!(sensitive.is_empty());
    assert_eq!(insensitive.len(), 1);
}

#[test]
fn search_ignore_case() {
    let root = fixtures_dir();
    let query = SearchBuilder::default()
        .location(&root)
        .search_input("NESTED")
        .ext("rs")
        .strict();
    assert!(query.clone().build().next().is_none());
    let results: Vec<_> = query.ignore_case().build().collect();
    assert_eq!(
        results,
        [root.join("subdir").join("nested.rs").display().to_string()]
    );
}

#[test]
fn search_hidden_includes_hidden_files() {
    let root = fixtures_dir();
    let query = SearchBuilder::default().location(&root);
    let visible: Vec<_> = query.build().map(PathBuf::from).collect();
    assert!(visible.contains(&root.join("hello.rs")));
    assert!(visible.contains(&root.join("subdir/deep/deep_file.rs")));
    let hidden = root.join(".hidden_file");
    assert!(!visible.contains(&hidden));
    assert!(query.hidden().build().any(|r| Path::new(&r) == hidden));
}

#[test]
fn search_can_include_gitignored_files() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join(".git")).expect("failed to create temp .git dir");
    fs::write(dir.path().join(".gitignore"), "ignored.log\n").expect("failed to write .gitignore");
    fs::write(dir.path().join("visible.log"), "visible").expect("failed to write visible fixture");
    fs::write(dir.path().join("ignored.log"), "ignored").expect("failed to write ignored fixture");
    let path = dir.path().display().to_string();

    let default_results: Vec<String> = SearchBuilder::default().location(&path).build().collect();
    assert!(
        !default_results.iter().any(|r| r.ends_with("ignored.log")),
        "Default search should respect .gitignore: {:?}",
        default_results
    );

    let ignored_results: Vec<String> = SearchBuilder::default()
        .location(&path)
        .git_ignore(false)
        .build()
        .collect();
    assert!(
        ignored_results.iter().any(|r| r.ends_with("ignored.log")),
        "git_ignore(false) should include ignored files: {:?}",
        ignored_results
    );
}

#[test]
fn search_can_exclude_directory_names() {
    let with_vendor: Vec<String> = SearchBuilder::default()
        .location(fixtures_dir())
        .ext("rs")
        .build()
        .collect();
    assert!(
        with_vendor.iter().any(|r| r.contains("vendor_pkg")),
        "Fixture sanity check should include vendor_pkg before exclusion: {:?}",
        with_vendor
    );

    let without_vendor: Vec<String> = SearchBuilder::default()
        .location(fixtures_dir())
        .exclude_dir("vendor_pkg")
        .ext("rs")
        .build()
        .collect();
    assert!(
        !without_vendor.iter().any(|r| r.contains("vendor_pkg")),
        "exclude_dir should prune matching directories: {:?}",
        without_vendor
    );
}

#[test]
fn search_more_locations() {
    let root = fixtures_dir();
    let mut results: Vec<_> = SearchBuilder::default()
        .location(&root)
        .more_locations(vec![root.join("subdir")])
        .ext("rs")
        .depth(1)
        .build()
        .map(PathBuf::from)
        .collect();
    results.sort();
    assert_eq!(
        results,
        [root.join("hello.rs"), root.join("subdir/nested.rs")]
    );
}

#[cfg(unix)]
#[test]
fn search_can_follow_directory_symlinks() {
    use std::os::unix::fs::symlink;

    let root = tempdir().unwrap();
    let target = tempdir().unwrap();
    fs::write(target.path().join("linked.txt"), "fixture").expect("failed to write linked fixture");
    symlink(&target, root.path().join("linked-directory"))
        .expect("failed to create directory symlink");

    let without_following: Vec<String> = SearchBuilder::default()
        .location(&root)
        .ext("txt")
        .build()
        .collect();
    let with_following: Vec<String> = SearchBuilder::default()
        .location(&root)
        .ext("txt")
        .follow_links(true)
        .build()
        .collect();

    assert!(without_following.is_empty());
    assert_eq!(
        with_following.len(),
        1,
        "followed results: {with_following:?}"
    );
    assert!(with_following[0].ends_with("linked-directory/linked.txt"));
}

#[test]
fn build_results_exposes_traversal_errors() {
    let parent = tempdir().unwrap();
    let missing = parent.path().join("does-not-exist");
    let results: Vec<_> = SearchBuilder::default()
        .location(missing)
        .build_results()
        .collect();

    assert_eq!(results.len(), 1);
    assert!(results[0].is_err());
}

#[test]
fn build_results_exposes_custom_filter_panics() {
    let results: Vec<_> = SearchBuilder::default()
        .location(fixtures_dir())
        .custom_filter(|_| panic!("intentional test panic"))
        .build_results()
        .collect();

    assert!(results
        .iter()
        .any(|result| matches!(result, Err(SearchError::FilterPanicked))));
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn build_paths_preserves_non_utf8_paths() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let dir = tempdir().unwrap();
    let filename = OsString::from_vec(b"invalid-\xff.txt".to_vec());
    let expected = dir.path().join(&filename);
    fs::write(&expected, "fixture").expect("failed to write fixture");

    let results: Vec<PathBuf> = SearchBuilder::default()
        .location(&dir)
        .files()
        .build_paths()
        .collect();

    assert_eq!(results, vec![expected]);
}

#[test]
fn building_a_search_does_not_wait_for_traversal() {
    let released = Arc::new(AtomicBool::new(false));
    let filter_released = Arc::clone(&released);
    let (built_sender, built_receiver) = std::sync::mpsc::channel();
    let location = fixtures_dir();

    let builder = std::thread::spawn(move || {
        let search = SearchBuilder::default()
            .location(location)
            .custom_filter(move |_| {
                while !filter_released.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                true
            })
            .build();
        built_sender.send(search).expect("test receiver dropped");
    });

    let search = match built_receiver.recv_timeout(Duration::from_secs(2)) {
        Ok(search) => search,
        Err(error) => {
            released.store(true, Ordering::Release);
            builder.join().expect("builder thread panicked");
            panic!("build blocked on filesystem traversal: {error}");
        }
    };

    released.store(true, Ordering::Release);
    assert!(!search.collect::<Vec<_>>().is_empty());
    builder.join().expect("builder thread panicked");
}
