use rust_search::{similarity_sort, Search, SearchBuilder};

fn main() -> Result<(), rust_search::SearchError> {
    let q = SearchBuilder::default().location("src").ext(".rs|.txt");
    let mut paths = q.build().collect();
    similarity_sort(&mut paths, "main");
    assert_eq!(paths.len(), 1);
    let files = Search::in_dir("src");
    assert_eq!(files.sorted_paths()?.len(), 1);
    assert_eq!(files.explain("main.rs")?, rust_search::Explanation::Match);
    #[cfg(feature = "fuzzy")]
    assert_eq!(files.snapshot()?.top_k("mn", 1).len(), 1);
    Ok(())
}
