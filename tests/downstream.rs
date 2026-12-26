use rust_search::{similarity_sort, SearchBuilder};
use std::{fs, panic};

#[test]
fn collect_infers_a_vector_before_sorting() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("RocketLeague.exe"), "").unwrap();
    let mut search = SearchBuilder::default()
        .location(dir.path())
        .search_input("RocketLeague")
        .ext("exe")
        .strict()
        .hidden()
        .build()
        .collect();
    similarity_sort(&mut search, "RocketLeague");
    assert_eq!(search.len(), 1);
}

#[test]
fn builder_can_cross_an_unwind_boundary() {
    fn check<T: panic::UnwindSafe + panic::RefUnwindSafe>() {}
    check::<SearchBuilder>();
    let dir = tempfile::tempdir().unwrap();
    let q = SearchBuilder::default().location(dir.path());
    assert_eq!(panic::catch_unwind(|| q.build().count()).unwrap(), 1);
}

#[test]
fn dotted_alternatives_filter_every_extension_by_name() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["Note.EXE", "Note.lnk", "Other.exe", "Note.xexe", "Note.txt"] {
        fs::write(dir.path().join(name), "").unwrap();
    }
    for pattern in [".lnk|.exe", "(lnk|exe)", "lnk|exe"] {
        let mut hits: Vec<String> = SearchBuilder::default()
            .location(dir.path())
            .search_input("note")
            .ext(pattern)
            .ignore_case()
            .build()
            .collect();
        hits.sort();
        assert_eq!(
            hits,
            ["Note.EXE", "Note.lnk"].map(|name| dir.path().join(name).display().to_string()),
            "{pattern}"
        );
    }
}

#[test]
fn iterators_remain_shareable() {
    fn check<T: Send + Sync + Unpin>() {}
    check::<rust_search::Walk>();
    check::<rust_search::Search>();
    check::<rust_search::SearchPaths>();
    check::<rust_search::SearchResults>();
}

#[test]
fn slice_sorting_keeps_array_and_subslice_support() {
    let mut files = ["z", "aa", "bb"].map(str::to_owned);
    rust_search::similarity_sort_slice(&mut files, "bb");
    assert_eq!(files[0], "bb");
    rust_search::similarity_sort_slice::<[String]>(&mut files[1..], "aa");
    assert_eq!(files[1], "aa");
}

#[test]
fn dotted_list_does_not_rewrite_regex_syntax() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.xrs"), "").unwrap();
    fs::write(dir.path().join("b.rs"), "").unwrap();
    let hits = SearchBuilder::default()
        .location(dir.path())
        .ext("txt|.rs")
        .sorted_paths()
        .unwrap();
    assert_eq!(hits, [dir.path().join("a.xrs")]);
}

#[test]
fn explain_uses_the_first_ignored_ancestor_across_walker_versions() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src/build")).unwrap();
    fs::write(dir.path().join("src/.ignore"), "build/\n").unwrap();
    fs::write(dir.path().join("src/build/main.rs"), "").unwrap();
    let query = rust_search::Search::in_dir(dir.path()).same_file_system(true);
    assert_eq!(
        query.explain("src/build/main.rs").unwrap(),
        rust_search::Explanation::Ignored("src/build".into())
    );
    assert_eq!(
        query
            .standard_filters(false)
            .explain("src/build/main.rs")
            .unwrap(),
        rust_search::Explanation::Match
    );
}
