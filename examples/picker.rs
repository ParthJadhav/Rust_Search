//! Run with cargo run --example picker --features fuzzy -- path/to/project
use rust_search::Search;
use std::{
    env,
    io::{self, BufRead},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = env::args_os().nth(1).unwrap_or_else(|| ".".into());
    let snapshot = Search::in_dir(root)
        .exclude_dirs(["target", "node_modules"])
        .snapshot()?;
    let mut session = snapshot.session();
    eprintln!("{} files. Enter queries, one per line.", snapshot.len());
    for query in io::stdin().lock().lines() {
        for path in session.top_k(&query?, 5) {
            println!("{}", path.display());
        }
    }
    Ok(())
}
