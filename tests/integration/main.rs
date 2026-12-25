// Link the filesystem and public API tests once per feature configuration.
mod contracts;
mod downstream;
mod filter_tests;
mod search_tests;
mod utils_tests;

fn fixtures_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}
