use rust_search::{similarity_sort, similarity_sort_paths};
use std::path::PathBuf;

#[test]
fn similarity_sort_basic() {
    let mut v = vec![
        "afly.txt".to_string(),
        "bfly.txt".to_string(),
        "fly.txt".to_string(),
        "flyer.txt".to_string(),
    ];
    similarity_sort(&mut v, "fly");
    // "fly.txt" should be first (highest similarity)
    assert_eq!(v[0], "fly.txt", "fly.txt should be most similar: {:?}", v);
}

#[test]
fn similarity_sort_empty_vector() {
    let mut v: Vec<String> = vec![];
    similarity_sort(&mut v, "anything");
    assert!(v.is_empty());
}

#[test]
fn similarity_sort_root_like_paths() {
    // Paths like "/" or "" that have no file_name component should not panic
    let mut v = vec!["/".to_string(), "foo.txt".to_string()];
    similarity_sort(&mut v, "foo");
    // Should not panic — just ensure it completes
    assert_eq!(v.len(), 2);
}

#[test]
fn similarity_sort_empty_query_only_promotes_empty_paths() {
    let mut paths = ["z", "/", "文件", "a"].map(String::from).to_vec();
    similarity_sort(&mut paths, "");
    assert_eq!(paths, ["z", "/", "文件", "a"]);

    paths.push(String::new());
    similarity_sort(&mut paths, "");
    assert_eq!(paths, ["", "z", "/", "文件", "a"]);
}

#[test]
fn similarity_sort_checks_for_shared_characters_after_lowercasing() {
    let mut paths = ["z", "/", "dir/k"].map(String::from).to_vec();
    similarity_sort(&mut paths, "文件");
    assert_eq!(paths, ["z", "/", "dir/k"]);
    similarity_sort(&mut paths, "K");
    assert_eq!(paths, ["dir/k", "z", "/"]);

    paths.push("dir/文件".into());
    similarity_sort(&mut paths, "文件");
    assert_eq!(paths, ["dir/文件", "dir/k", "z", "/"]);
}

#[cfg(unix)]
#[test]
fn similarity_sort_matches_lossy_names_without_changing_path_bytes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let invalid = PathBuf::from(OsStr::from_bytes(b"dir/\xff"));
    let mut paths = [PathBuf::from("z"), invalid.clone()];
    similarity_sort_paths(&mut paths, "\u{fffd}");
    assert_eq!(paths, [invalid, PathBuf::from("z")]);
}

#[test]
fn similarity_sort_single_element() {
    let mut v = vec!["only.txt".to_string()];
    similarity_sort(&mut v, "only");
    assert_eq!(v[0], "only.txt");
}

#[test]
fn similarity_sort_paths_supports_pathbufs() {
    let mut values = vec![PathBuf::from("afly.txt"), PathBuf::from("fly.txt")];
    similarity_sort_paths(&mut values, "fly");
    assert_eq!(values[0], PathBuf::from("fly.txt"));
}
