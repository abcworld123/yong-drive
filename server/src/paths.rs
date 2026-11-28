use std::path::{Component, Path, PathBuf};

use crate::error::{ApiError, ApiResult};

pub fn storage_root(root: &Path) -> PathBuf {
    let absolute = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    normalize(&absolute)
}

pub fn bucket_root(root: &Path, bucket: &str) -> ApiResult<PathBuf> {
    let invalid = bucket.trim().is_empty()
        || bucket.contains('/')
        || bucket.contains('\\')
        || bucket.contains('\0')
        || bucket == "."
        || bucket == "..";
    if invalid {
        return Err(ApiError::bad_request(format!("잘못된 버킷 이름입니다: {bucket}")));
    }
    Ok(storage_root(root).join(bucket))
}

/// The only way user input becomes a filesystem path: decodes the key, normalizes it lexically,
/// and rejects anything that ends up outside the bucket.
pub fn resolve_safe(root: &Path, bucket: &str, key: &str) -> ApiResult<PathBuf> {
    let bucket_root = bucket_root(root, bucket)?;
    let decoded = decode(key);
    if decoded.contains('\0') {
        return Err(ApiError::bad_request(format!("invalid path: {key}")));
    }
    let resolved = normalize(&bucket_root.join(decoded.trim_start_matches('/')));
    if !resolved.starts_with(&bucket_root) {
        return Err(ApiError::bad_request(format!("invalid path: {key}")));
    }
    Ok(resolved)
}

/// Lexical normalization like Java's `Path.normalize()`: drops `.` and folds `..` without
/// touching the filesystem, so symlinks are not resolved.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Form decoding as Java's `URLDecoder` does it, kept for compatibility with names already on disk:
/// `+` becomes a space, and input with a malformed `%` escape is returned unchanged.
pub fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => out.push(byte),
                    None => return value.to_owned(),
                }
                i += 3;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn is_folder_key(key: &str) -> bool {
    key.ends_with('/')
}

pub fn strip_trailing_slash(value: &str) -> &str {
    value.strip_suffix('/').unwrap_or(value)
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket_root_of(root: &Path) -> PathBuf {
        storage_root(root).join("b")
    }

    #[test]
    fn resolves_a_key_inside_the_bucket() {
        let root = tempfile::tempdir().unwrap();
        let resolved = resolve_safe(root.path(), "b", "a/b.txt").unwrap();
        assert_eq!(resolved, bucket_root_of(root.path()).join("a/b.txt"));
    }

    #[test]
    fn leading_slashes_stay_inside_the_bucket_instead_of_becoming_absolute() {
        let root = tempfile::tempdir().unwrap();
        let bucket = bucket_root_of(root.path());
        assert_eq!(resolve_safe(root.path(), "b", "/etc/passwd").unwrap(), bucket.join("etc/passwd"));
        assert_eq!(resolve_safe(root.path(), "b", "///x").unwrap(), bucket.join("x"));
    }

    #[test]
    fn an_empty_key_is_the_bucket_root() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(resolve_safe(root.path(), "b", "").unwrap(), bucket_root_of(root.path()));
    }

    #[test]
    fn dot_segments_that_stay_inside_the_bucket_are_allowed() {
        let root = tempfile::tempdir().unwrap();
        let resolved = resolve_safe(root.path(), "b", "a/../b.txt").unwrap();
        assert_eq!(resolved, bucket_root_of(root.path()).join("b.txt"));
    }

    #[test]
    fn keys_escaping_the_bucket_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        for key in ["..", "../other", "a/../../other", "%2e%2e/other", "%2E%2E%2Fother", "a/%2e%2e/%2e%2e/other"] {
            assert!(resolve_safe(root.path(), "b", key).is_err(), "key {key}");
        }
    }

    #[test]
    fn a_sibling_bucket_sharing_the_name_prefix_is_not_inside_the_bucket() {
        let root = tempfile::tempdir().unwrap();
        assert!(resolve_safe(root.path(), "b", "../b2/x").is_err());
    }

    #[test]
    fn invalid_bucket_names_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        for bucket in ["", " ", ".", "..", "a/b", "a\\b", "../b"] {
            assert!(bucket_root(root.path(), bucket).is_err(), "bucket {bucket:?}");
        }
    }

    #[test]
    fn decode_handles_percent_escapes_and_keeps_malformed_input_as_is() {
        assert_eq!(decode("%ED%95%9C%EA%B8%80%20%ED%8C%8C%EC%9D%BC.txt"), "한글 파일.txt");
        assert_eq!(decode("100%"), "100%");
        assert_eq!(decode("100%zz"), "100%zz");
    }

    #[test]
    fn decode_turns_plus_into_a_space() {
        assert_eq!(decode("a+b"), "a b");
        assert_eq!(decode("a%2Bb"), "a+b");
    }

    #[test]
    fn folder_keys_end_with_a_slash() {
        assert!(is_folder_key("a/"));
        assert!(!is_folder_key("a"));
        assert_eq!(strip_trailing_slash("a/"), "a");
        assert_eq!(strip_trailing_slash("a"), "a");
    }
}
