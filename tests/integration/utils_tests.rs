use rust_search::{similarity_sort, similarity_sort_paths};
use std::path::PathBuf;

#[test]
fn similarity_sort_uses_the_filename_even_without_an_extension() {
    let mut paths = ["fly/other.txt", "dir/FLY", "flyer.txt"]
        .map(str::to_owned)
        .to_vec();
    similarity_sort(&mut paths, "fly");
    assert_eq!(paths, ["dir/FLY", "flyer.txt", "fly/other.txt"]);
}

#[test]
fn similarity_sort_root_like_paths() {
    let mut paths = vec!["/".to_owned(), "foo.txt".to_owned()];
    similarity_sort(&mut paths, "foo");
    assert_eq!(paths, ["foo.txt", "/"]);
}

#[test]
fn similarity_sort_paths_supports_pathbufs() {
    let mut values = vec![PathBuf::from("afly.txt"), PathBuf::from("fly.txt")];
    similarity_sort_paths(&mut values, "fly");
    assert_eq!(values[0], PathBuf::from("fly.txt"));
}
