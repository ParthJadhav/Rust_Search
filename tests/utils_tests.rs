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

#[test]
fn repeated_filenames_preserve_unicode_scores_and_ties() {
    let names = [
        "İstanbul",
        "i\u{307}STANBUL",
        "ΣΟΣ",
        "年度報告",
        "foo",
        "FOO",
    ];
    let mut paths: Vec<_> = (0..5000)
        .map(|i| format!("dir-{i}/{}", names[i % names.len()]))
        .collect();
    // Exercise both cache hits and the fallback to individual scoring.
    paths.extend((0..200).map(|i| format!("other/unique-{i}")));
    for query in ["İSTANBUL", "foo"] {
        let mut expected = paths.clone();
        expected.sort_by_cached_key(|path| {
            let name = path.rsplit('/').next().unwrap().to_lowercase();
            std::cmp::Reverse(strsim::jaro_winkler(&name, &query.to_lowercase()).to_bits())
        });
        similarity_sort(&mut paths, query);
        assert_eq!(paths, expected);
    }
}

#[cfg(unix)]
#[test]
fn repeated_non_utf8_filenames_keep_their_original_bytes() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let mut paths: Vec<_> = (0..5000)
        .map(|i| {
            let name = OsString::from_vec(vec![
                if i % 2 == 0 { b'a' } else { b'b' },
                0xf0 + (i % 3) as u8,
            ]);
            PathBuf::from(format!("dir-{i}")).join(name)
        })
        .collect();
    let mut expected = paths.clone();
    expected.sort_by_key(|path| !path.file_name().unwrap().to_string_lossy().starts_with('b'));
    similarity_sort_paths(&mut paths, "b�");
    assert_eq!(paths, expected);
}
