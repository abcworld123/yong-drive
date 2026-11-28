use std::collections::HashMap;

use serde::{Deserialize, Serialize};

pub const TYPE_FILE: &str = "file";
pub const TYPE_FOLDER: &str = "folder";

pub const MODE_COPY: &str = "copy";
pub const MODE_CUT: &str = "cut";

pub const RESOLVE_OVERWRITE: &str = "overwrite";
pub const RESOLVE_SKIP: &str = "skip";
pub const RESOLVE_RENAME: &str = "rename";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectInfo {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Epoch millis: a file's last-modified time, but a folder's creation time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_count: Option<u64>,
}

impl ObjectInfo {
    pub fn is_folder(&self) -> bool {
        self.kind == TYPE_FOLDER
    }
}

#[derive(Debug, Serialize)]
pub struct BucketInfo {
    #[serde(rename = "Name")]
    pub name: String,
    /// ISO-8601 like Java's `Instant.toString()`, which the client parses as a `Date`.
    #[serde(rename = "CreationDate")]
    pub creation_date: String,
}

#[derive(Debug, Serialize)]
pub struct PasteConflict {
    pub name: String,
    pub src: ObjectInfo,
    pub dst: ObjectInfo,
}

#[derive(Debug, Default, Serialize)]
pub struct ApiResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buckets: Option<Vec<BucketInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objects: Option<Vec<ObjectInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflicts: Option<Vec<PasteConflict>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<Vec<String>>,
}

impl ApiResponse {
    pub fn success() -> Self {
        ApiResponse { success: true, ..Default::default() }
    }

    pub fn failure() -> Self {
        ApiResponse::default()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LoginRequest {
    pub pw: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct GetObjectsRequest {
    pub bucket: String,
    pub path: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct CreateFolderRequest {
    pub bucket: String,
    pub path: String,
    pub foldername: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct DeleteRequest {
    pub bucket: String,
    pub path: String,
    pub objects: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PasteRequest {
    pub bucket: String,
    pub bucket_to: String,
    pub path_from: String,
    pub path_to: String,
    pub objects: Vec<String>,
    pub mode: String,
    pub resolutions: HashMap<String, String>,
}

impl Default for PasteRequest {
    fn default() -> Self {
        PasteRequest {
            bucket: String::new(),
            bucket_to: String::new(),
            path_from: String::new(),
            path_to: String::new(),
            objects: Vec::new(),
            mode: MODE_COPY.to_owned(),
            resolutions: HashMap::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct UploadQuery {
    pub bucket: String,
    pub path: String,
    pub filename: String,
}

#[derive(Debug, Default)]
pub struct DownloadRequest {
    pub bucket: String,
    pub path: String,
    pub filenames: Vec<String>,
}
