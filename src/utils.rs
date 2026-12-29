use std::borrow::Cow;
use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use strsim::jaro_winkler;

#[rustversion::since(1.79)]
#[clippy::msrv = "1.79"]
pub fn absolute(path: &Path) -> std::io::Result<PathBuf> {
    std::path::absolute(path)
}

#[rustversion::before(1.79)]
pub fn absolute(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_owned())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Replace the tilde with the home directory, if it exists
/// ### Arguments
/// * `path` - The path to replace the tilde with the home directory
pub fn replace_tilde_with_home_dir(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if let Ok(relative) = path.strip_prefix("~") {
        #[allow(deprecated)] // std::env::home_dir was re-enabled in Rust 1.87.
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
/// For slices, arrays and other string collections, see [`similarity_sort_slice`].
///
/// ```
/// use rust_search::similarity_sort;
/// let mut paths = vec![String::from("zzz"), String::from("foo"), String::from("food")];
/// similarity_sort(&mut paths, "foo");
/// assert_eq!(paths, ["foo", "food", "zzz"]);
/// ```
// The concrete type lets callers infer Vec<String> from an earlier collect().
#[allow(clippy::ptr_arg)]
pub fn similarity_sort(vector: &mut Vec<String>, input: &str) {
    similarity_sort_slice(vector, input);
}

/// Sort a string slice or array with the same ranking as [`similarity_sort`].
///
/// This accepts the generic arguments supported by `similarity_sort` in 2.2.0.
///
/// ```
/// let mut names = ["lib.rs", "main.rs"].map(str::to_owned);
/// rust_search::similarity_sort_slice(&mut names[..], "main.rs");
/// assert_eq!(names[0], "main.rs");
/// ```
pub fn similarity_sort_slice<T: AsMut<[String]> + ?Sized>(vector: &mut T, input: &str) {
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
    // A stable sort is a no-op when every score is zero. An empty path
    // matches an empty query exactly, so keep scoring in that case.
    if input.is_empty() {
        if vector.iter().all(|p| !p.as_ref().as_os_str().is_empty()) {
            return;
        }
    } else if !input.bytes().any(|b| b.is_ascii())
        && vector.iter().all(|p| p.as_ref().as_os_str().is_ascii())
    {
        // ASCII names stay ASCII after lowercasing and share no characters
        // with this query. Check the query after lowercasing (K becomes k).
        return;
    }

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
