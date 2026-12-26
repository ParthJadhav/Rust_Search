use rust_search::{FileSize, FilterExt, SearchBuilder};
use std::time::{Duration, SystemTime};

use super::fixtures_dir;

#[test]
fn file_size_uses_binary_units() {
    for (size, bytes) in [
        (FileSize::Byte(42), 42),
        (FileSize::Kilobyte(1.5), 1536),
        (FileSize::Megabyte(1.0), 1_048_576),
        (FileSize::Gigabyte(1.0), 1_073_741_824),
        (FileSize::Terabyte(1.0), 1_099_511_627_776),
    ] {
        assert_eq!(u64::from(size), bytes);
    }
}

#[test]
fn file_size_filters_respect_strict_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("two_bytes");
    std::fs::write(&file, b"ab").unwrap();
    let query = SearchBuilder::default().location(dir.path()).files();
    let size = FileSize::Byte;
    for (filter, expected) in [
        (query.clone().file_size_greater(size(1)), true),
        (query.clone().file_size_greater(size(2)), false),
        (query.clone().file_size_smaller(size(2)), false),
        (query.clone().file_size_smaller(size(3)), true),
        (query.file_size_equal(size(2)), true),
    ] {
        assert_eq!(filter.build_paths().next(), expected.then(|| file.clone()));
    }
}

#[test]
fn max_file_size_skips_oversized_files_during_walk() {
    let results: Vec<String> = SearchBuilder::default()
        .location(fixtures_dir())
        .files()
        .max_file_size(FileSize::Byte(0))
        .build()
        .collect();

    assert!(
        results.is_empty(),
        "non-empty fixtures should be skipped: {results:?}"
    );
}

#[test]
fn custom_filter_can_capture_environment() {
    let expected_file = String::from("nested.rs");
    let results: Vec<String> = SearchBuilder::default()
        .location(fixtures_dir())
        .files()
        .custom_filter(move |dir| {
            dir.path().file_name().map_or(false, |name| {
                name == std::ffi::OsStr::new(expected_file.as_str())
            })
        })
        .build()
        .collect();

    assert_eq!(
        results.len(),
        1,
        "Capturing custom filter should find exactly nested.rs: {:?}",
        results
    );
    assert!(results[0].ends_with("nested.rs"));
}

#[test]
fn custom_filter_does_not_prune_directories() {
    let results: Vec<String> = SearchBuilder::default()
        .location(fixtures_dir())
        .search_input("deep_file")
        .files()
        .custom_filter(|dir| dir.metadata().map(|m| m.is_file()).unwrap_or(false))
        .build()
        .collect();

    assert!(
        results.iter().any(|r| r.ends_with("deep_file.rs")),
        "Custom result filters should not prevent walking into directories: {:?}",
        results
    );
}

#[test]
fn created_after_epoch_respects_filesystem_support() {
    let path = fixtures_dir().join("hello.rs");
    let result = rust_search::Search::in_dir(&path)
        .created_after(SystemTime::UNIX_EPOCH)
        .sorted_paths();
    match path.metadata().unwrap().created() {
        Ok(_) => assert_eq!(result.unwrap(), [path]),
        Err(_) => assert!(matches!(
            result,
            Err(rust_search::SearchError::Metadata { .. })
        )),
    }
}

#[test]
fn modified_before_checks_the_file_timestamp() {
    let path = fixtures_dir().join("hello.rs");
    let modified = path.metadata().unwrap().modified().unwrap();
    let query = SearchBuilder::default().location(&path);
    assert_eq!(
        query
            .clone()
            .modified_before(modified + Duration::from_secs(1))
            .sorted_paths()
            .unwrap(),
        [path]
    );
    assert!(query
        .modified_before(modified)
        .sorted_paths()
        .unwrap()
        .is_empty());
}
