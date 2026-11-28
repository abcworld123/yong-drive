use std::cmp::Ordering;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use walkdir::WalkDir;

use crate::error::ApiResult;
use crate::models::{BucketInfo, ObjectInfo, TYPE_FILE, TYPE_FOLDER};
use crate::paths;

/// The only place that touches the filesystem. Every call blocks, so async code runs it
/// through `spawn_blocking`.
#[derive(Debug, Clone)]
pub struct Storage {
    root: PathBuf,
}

impl Storage {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Storage { root: root.into() }
    }

    pub fn resolve(&self, bucket: &str, key: &str) -> ApiResult<PathBuf> {
        paths::resolve_safe(&self.root, bucket, key)
    }

    pub fn list_buckets(&self) -> io::Result<Vec<BucketInfo>> {
        let root = paths::storage_root(&self.root);
        if !root.exists() {
            return Ok(Vec::new());
        }
        let mut buckets = Vec::new();
        for entry in fs::read_dir(&root)? {
            let path = entry?.path();
            let Ok(meta) = fs::metadata(&path) else { continue };
            if !meta.is_dir() {
                continue;
            }
            let created: DateTime<Utc> = created_or_modified(&meta).into();
            buckets.push(BucketInfo {
                name: paths::file_name(&path),
                creation_date: created.to_rfc3339_opts(SecondsFormat::AutoSi, true),
            });
        }
        buckets.sort_by(|a, b| java_order(&a.name, &b.name));
        Ok(buckets)
    }

    pub fn list_objects(&self, bucket: &str, prefix: &str) -> ApiResult<Vec<ObjectInfo>> {
        let dir = self.resolve(bucket, prefix)?;
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut objects = Vec::new();
        for entry in fs::read_dir(&dir)? {
            objects.push(object_info(&entry?.path())?);
        }
        objects.sort_by(|a, b| b.is_folder().cmp(&a.is_folder()).then_with(|| java_order(&a.name, &b.name)));
        Ok(objects)
    }

    /// Names in `dir` as listings show them (folders end with `/`), folders first.
    pub fn child_names(&self, dir: &Path) -> io::Result<Vec<String>> {
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let name = paths::file_name(&path);
            names.push(if path.is_dir() { format!("{name}/") } else { name });
        }
        names.sort_by(|a, b| paths::is_folder_key(b).cmp(&paths::is_folder_key(a)).then_with(|| java_order(a, b)));
        Ok(names)
    }

    pub fn create_folder(&self, bucket: &str, key: &str) -> ApiResult<bool> {
        let folder_key = if paths::is_folder_key(key) { key.to_owned() } else { format!("{key}/") };
        let path = self.resolve(bucket, &folder_key)?;
        if path.exists() {
            return Ok(false);
        }
        fs::create_dir_all(&path)?;
        Ok(true)
    }

    /// Resolves every key before deleting anything, so one bad key leaves the disk untouched.
    pub fn delete_keys(&self, bucket: &str, keys: &[String]) -> ApiResult<()> {
        let paths = keys.iter().map(|key| self.resolve(bucket, key)).collect::<ApiResult<Vec<_>>>()?;
        for path in paths {
            delete(&path)?;
        }
        Ok(())
    }

    /// Regular files under `base` as (`/`-separated path relative to `base`, absolute path).
    /// Symlinked folders are not descended into; symlinked files are followed.
    pub fn walk_files(&self, base: &Path) -> Vec<(String, PathBuf)> {
        let mut files = Vec::new();
        for entry in WalkDir::new(base).sort_by_file_name().into_iter().filter_map(Result::ok) {
            if !entry.path().is_file() {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(base) else { continue };
            files.push((relative.to_string_lossy().into_owned(), entry.path().to_path_buf()));
        }
        files
    }
}

pub fn object_info(path: &Path) -> io::Result<ObjectInfo> {
    let meta = fs::metadata(path)?;
    let name = paths::file_name(path);
    if meta.is_dir() {
        let (file_count, size) = folder_stats(path);
        // A directory's mtime moves whenever an entry is added or removed inside it, so folders
        // show their creation (birth) time instead.
        return Ok(ObjectInfo {
            kind: TYPE_FOLDER.to_owned(),
            name: format!("{name}/"),
            size: Some(size),
            mtime: Some(epoch_millis(created_or_modified(&meta))),
            file_count: Some(file_count),
        });
    }
    Ok(ObjectInfo {
        kind: TYPE_FILE.to_owned(),
        name,
        size: Some(meta.len()),
        mtime: Some(epoch_millis(meta.modified()?)),
        file_count: None,
    })
}

/// Recursive (file count, total size) of regular files, without following symlinks.
/// An unreadable entry shouldn't fail the whole listing; it just isn't counted.
fn folder_stats(dir: &Path) -> (u64, u64) {
    let mut count = 0;
    let mut size = 0;
    for entry in WalkDir::new(dir).into_iter().filter_map(Result::ok) {
        if entry.file_type().is_file() {
            count += 1;
            size += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    (count, size)
}

/// Like `Path::exists`, but a dangling symlink still counts as an occupied name.
pub fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub fn delete(path: &Path) -> io::Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else { return Ok(()) };
    if meta.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) }
}

/// The caller must make sure `dst` is free; rename(2) would silently replace an existing file.
pub fn move_path(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(src, dst) {
        // src and dst are on different filesystems (a mount inside the storage root).
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            copy_path(src, dst)?;
            delete(src)
        }
        result => result,
    }
}

pub fn copy_path(src: &Path, dst: &Path) -> io::Result<()> {
    if !src.is_dir() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dst)?;
        return Ok(());
    }
    for entry in WalkDir::new(src) {
        let entry = entry.map_err(io::Error::other)?;
        let relative = entry.path().strip_prefix(src).map_err(io::Error::other)?;
        let target = dst.join(relative);
        if entry.path().is_dir() {
            fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Where the filesystem has no birth time, fall back to the mtime like the JDK did.
fn created_or_modified(meta: &Metadata) -> SystemTime {
    meta.created().or_else(|_| meta.modified()).unwrap_or(UNIX_EPOCH)
}

pub fn epoch_millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

/// Java's `String.compareTo` (UTF-16 code units), so listings keep the order they had.
fn java_order(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

#[cfg(test)]
pub mod test_support {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    pub fn file(base: &Path, relative: &str, content: &str) -> PathBuf {
        let path = base.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    pub fn dir(base: &Path, relative: &str) -> PathBuf {
        let path = base.join(relative);
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// Every regular file under `base` as "relative/path" → content, for whole-tree assertions.
    pub fn tree(base: &Path) -> BTreeMap<String, String> {
        walkdir::WalkDir::new(base)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .map(|e| {
                let relative = e.path().strip_prefix(base).unwrap().to_string_lossy().into_owned();
                (relative, fs::read_to_string(e.path()).unwrap())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{dir, file, tree};
    use super::*;

    fn setup() -> (tempfile::TempDir, Storage, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path());
        let bucket = dir(root.path(), "b");
        (root, storage, bucket)
    }

    fn names(objects: &[ObjectInfo]) -> Vec<&str> {
        objects.iter().map(|o| o.name.as_str()).collect()
    }

    #[test]
    fn lists_buckets_sorted_by_name_and_ignores_loose_files() {
        let (root, storage, _) = setup();
        dir(root.path(), "a");
        file(root.path(), "stray.txt", "x");
        let buckets = storage.list_buckets().unwrap();
        assert_eq!(buckets.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(buckets[0].creation_date.ends_with('Z'));
    }

    #[test]
    fn lists_folders_before_files_each_sorted_by_name() {
        let (_root, storage, bucket) = setup();
        file(&bucket, "z.txt", "");
        file(&bucket, "a.txt", "");
        dir(&bucket, "y");
        dir(&bucket, "b");
        assert_eq!(names(&storage.list_objects("b", "").unwrap()), ["b/", "y/", "a.txt", "z.txt"]);
    }

    #[test]
    fn folder_entries_carry_recursive_file_count_and_size() {
        let (_root, storage, bucket) = setup();
        file(&bucket, "docs/a.txt", "12345");
        file(&bucket, "docs/sub/b.txt", "123");
        dir(&bucket, "docs/empty");
        let objects = storage.list_objects("b", "").unwrap();
        let docs = &objects[0];
        assert_eq!(objects.len(), 1);
        assert_eq!(docs.kind, TYPE_FOLDER);
        assert_eq!(docs.file_count, Some(2));
        assert_eq!(docs.size, Some(8));
    }

    #[test]
    fn folder_time_is_its_creation_time_and_ignores_changes_inside_it() {
        let (_root, storage, bucket) = setup();
        let docs = dir(&bucket, "docs");
        let Ok(created) = fs::metadata(&docs).unwrap().created() else {
            return; // filesystem has no birth time
        };
        file(&docs, "a.txt", "x");
        let later = created + std::time::Duration::from_secs(86_400);
        fs::File::open(&docs).unwrap().set_modified(later).unwrap();
        assert_eq!(storage.list_objects("b", "").unwrap()[0].mtime, Some(epoch_millis(created)));
    }

    #[test]
    fn file_entries_carry_size_and_mtime() {
        let (_root, storage, bucket) = setup();
        file(&bucket, "a.txt", "hello");
        let info = &storage.list_objects("b", "").unwrap()[0];
        assert_eq!(info.kind, TYPE_FILE);
        assert_eq!(info.size, Some(5));
        assert!(info.mtime.unwrap() > 0);
        assert_eq!(info.file_count, None);
    }

    #[test]
    fn listing_a_missing_folder_or_a_file_is_empty() {
        let (_root, storage, bucket) = setup();
        file(&bucket, "a.txt", "");
        assert!(storage.list_objects("b", "nope/").unwrap().is_empty());
        assert!(storage.list_objects("b", "a.txt").unwrap().is_empty());
    }

    #[test]
    fn create_folder_makes_nested_folders_and_refuses_an_existing_one() {
        let (_root, storage, bucket) = setup();
        assert!(storage.create_folder("b", "x/y").unwrap());
        assert!(bucket.join("x/y").is_dir());
        assert!(!storage.create_folder("b", "x/y/").unwrap());
    }

    #[test]
    fn delete_removes_files_and_whole_folders() {
        let (_root, storage, bucket) = setup();
        file(&bucket, "a.txt", "");
        file(&bucket, "dir/sub/c.txt", "");
        file(&bucket, "keep.txt", "");
        let keys = ["a.txt", "dir/", "missing.txt"].map(String::from);
        storage.delete_keys("b", &keys).unwrap();
        assert_eq!(tree(&bucket).into_keys().collect::<Vec<_>>(), ["keep.txt"]);
    }

    #[test]
    fn delete_cannot_reach_outside_the_bucket() {
        let (root, storage, bucket) = setup();
        file(root.path(), "other/secret.txt", "s");
        file(&bucket, "a.txt", "");
        let keys = ["a.txt", "../other/secret.txt"].map(String::from);
        assert!(storage.delete_keys("b", &keys).is_err());
        assert!(root.path().join("other/secret.txt").exists());
        assert!(bucket.join("a.txt").exists());
    }

    #[test]
    fn move_renames_a_folder_with_its_contents() {
        let (_root, _storage, bucket) = setup();
        file(&bucket, "from/dir/a.txt", "A");
        move_path(&bucket.join("from/dir"), &bucket.join("to/dir")).unwrap();
        assert_eq!(tree(&bucket), [("to/dir/a.txt".to_owned(), "A".to_owned())].into());
        assert!(!bucket.join("from/dir").exists());
    }

    #[test]
    fn copy_duplicates_a_folder_tree_and_keeps_the_source() {
        let (_root, _storage, bucket) = setup();
        file(&bucket, "src/a.txt", "A");
        file(&bucket, "src/sub/b.txt", "B");
        dir(&bucket, "src/emptyDir");
        copy_path(&bucket.join("src"), &bucket.join("dst")).unwrap();
        let expected = [("dst/a.txt", "A"), ("dst/sub/b.txt", "B"), ("src/a.txt", "A"), ("src/sub/b.txt", "B")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()));
        assert_eq!(tree(&bucket), expected.into());
        assert!(bucket.join("dst/emptyDir").is_dir());
    }

    #[test]
    fn walk_files_returns_slash_separated_paths_relative_to_the_folder() {
        let (_root, storage, bucket) = setup();
        file(&bucket, "d/a.txt", "");
        file(&bucket, "d/sub/b.txt", "");
        let relative: Vec<String> = storage.walk_files(&bucket.join("d")).into_iter().map(|(r, _)| r).collect();
        assert_eq!(relative, ["a.txt", "sub/b.txt"]);
    }

    #[test]
    fn listing_order_matches_java_string_order() {
        assert_eq!(java_order("B", "a"), Ordering::Less);
        // UTF-8 byte order puts U+FF5E before an emoji; UTF-16 puts it after the surrogate pair.
        assert_eq!(java_order("\u{FF5E}", "\u{1F600}"), Ordering::Greater);
    }
}
