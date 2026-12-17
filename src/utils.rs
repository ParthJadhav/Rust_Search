use std::borrow::Cow;
use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use strsim::jaro_winkler;

/// Replace the tilde with the home directory, if it exists
/// ### Arguments
/// * `path` - The path to replace the tilde with the home directory
pub fn replace_tilde_with_home_dir(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if let Ok(relative) = path.strip_prefix("~") {
        if let Some(home) = std::env::home_dir() {
            return home.join(relative);
        }
    }
    path.to_path_buf()
}

fn file_name_from_path(path: &Path) -> Cow<'_, str> {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
}

/// Sort display paths by decreasing case-insensitive Jaro-Winkler filename
/// similarity, preserving input order on ties. This does not filter results.
///
/// ```
/// use rust_search::similarity_sort;
/// let mut paths = vec![String::from("zzz"), String::from("foo"), String::from("food")];
/// similarity_sort(&mut paths, "foo");
/// assert_eq!(paths, ["foo", "food", "zzz"]);
/// ```
pub fn similarity_sort<T: AsMut<[String]> + ?Sized>(vector: &mut T, input: &str) {
    similarity_sort_impl(vector.as_mut(), input);
}

/// Sort paths by their filename similarity to `input`.
///
/// This is the lossless [`PathBuf`] counterpart to [`similarity_sort`].
pub fn similarity_sort_paths(vector: &mut [PathBuf], input: &str) {
    similarity_sort_impl(vector, input);
}

fn similarity_sort_impl<T: AsRef<Path>>(vector: &mut [T], input: &str) {
    let input = input.to_lowercase();
    // Jaro-Winkler is a nonnegative finite score. The bit ordering agrees
    // with numeric ordering, so the stable cached-key sort computes it once.
    vector.sort_by_cached_key(|path| {
        let name = file_name_from_path(path.as_ref()).to_lowercase();
        Reverse(jaro_winkler(&name, &input).to_bits())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_from_path_normal() {
        assert_eq!(
            file_name_from_path(Path::new("/some/path/file.txt")),
            "file.txt"
        );
    }

    #[test]
    fn file_name_from_path_no_extension() {
        assert_eq!(file_name_from_path(Path::new("/some/path/file")), "file");
    }

    #[test]
    fn replace_tilde_expands() {
        let result = replace_tilde_with_home_dir("~/Documents");
        assert!(!result.starts_with("~"), "Tilde should be expanded");
        assert!(
            result.to_string_lossy().contains("Documents"),
            "Path should still contain Documents"
        );
    }

    #[test]
    fn replace_tilde_leaves_non_tilde() {
        let result = replace_tilde_with_home_dir("/absolute/path");
        assert_eq!(result, PathBuf::from("/absolute/path"));
    }
}
