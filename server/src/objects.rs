use axum::Json;
use axum::extract::State;

use crate::auth::Authed;
use crate::cache::ObjectCache;
use crate::error::{ApiError, ApiResult};
use crate::models::{ApiResponse, CreateFolderRequest, DeleteRequest, GetObjectsRequest, ObjectInfo};
use crate::storage::Storage;
use crate::{AppState, JsonBody, blocking};

pub async fn list_buckets(_: Authed, State(state): State<AppState>) -> ApiResult<Json<ApiResponse>> {
    let storage = state.storage.clone();
    let buckets = blocking(move || Ok(storage.list_buckets()?)).await?;
    Ok(Json(ApiResponse { success: true, buckets: Some(buckets), ..Default::default() }))
}

pub async fn list(
    _: Authed,
    State(state): State<AppState>,
    JsonBody(request): JsonBody<GetObjectsRequest>,
) -> ApiResult<Json<ApiResponse>> {
    let objects = list_objects(&state.storage, &state.cache, &request.bucket, &request.path).await?;
    Ok(Json(ApiResponse { success: true, objects: Some(objects), ..Default::default() }))
}

pub async fn create_folder(
    _: Authed,
    State(state): State<AppState>,
    JsonBody(request): JsonBody<CreateFolderRequest>,
) -> ApiResult<Json<ApiResponse>> {
    tokio::spawn(async move { create_folder_in(&state.storage, &state.cache, request).await }).await??;
    Ok(Json(ApiResponse::success()))
}

pub async fn delete(
    _: Authed,
    State(state): State<AppState>,
    JsonBody(request): JsonBody<DeleteRequest>,
) -> ApiResult<Json<ApiResponse>> {
    // Spawned so the cache is still invalidated if the client goes away mid-delete.
    tokio::spawn(async move { delete_in(&state.storage, &state.cache, request).await }).await??;
    Ok(Json(ApiResponse::success()))
}

pub async fn list_objects(
    storage: &Storage,
    cache: &ObjectCache,
    bucket: &str,
    path: &str,
) -> ApiResult<Vec<ObjectInfo>> {
    if let Some(objects) = cache.get(bucket, path).await? {
        return Ok(objects);
    }
    let (storage, b, p) = (storage.clone(), bucket.to_owned(), path.to_owned());
    let objects = blocking(move || storage.list_objects(&b, &p)).await?;
    cache.put(bucket, path, &objects).await?;
    Ok(objects)
}

async fn create_folder_in(storage: &Storage, cache: &ObjectCache, request: CreateFolderRequest) -> ApiResult<()> {
    let folder_key = format!("{}{}/", request.path, request.foldername);
    let (storage, bucket) = (storage.clone(), request.bucket.clone());
    blocking(move || {
        if storage.resolve(&bucket, &folder_key)?.exists() {
            return Err(ApiError::conflict("폴더가 이미 존재합니다."));
        }
        storage.create_folder(&bucket, &folder_key)?;
        Ok(())
    })
    .await?;
    cache.invalidate_tree(&request.bucket, &request.path).await
}

async fn delete_in(storage: &Storage, cache: &ObjectCache, request: DeleteRequest) -> ApiResult<()> {
    let keys: Vec<String> = request.objects.iter().map(|name| format!("{}{name}", request.path)).collect();
    let (storage, bucket) = (storage.clone(), request.bucket.clone());
    let result = blocking(move || storage.delete_keys(&bucket, &keys)).await;
    // Some items may be gone even if a later one failed, so refresh the listings either way.
    cache.invalidate_tree(&request.bucket, &request.path).await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_support::{dir, file, tree};

    fn setup() -> (tempfile::TempDir, Storage, ObjectCache, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path());
        let bucket = dir(root.path(), "b");
        (root, storage, ObjectCache::recording(), bucket)
    }

    fn pair(bucket: &str, path: &str) -> (String, String) {
        (bucket.to_owned(), path.to_owned())
    }

    #[tokio::test]
    async fn create_folder_creates_the_folder_and_invalidates_the_parent_listing() {
        let (_root, storage, cache, bucket) = setup();
        let request = CreateFolderRequest { bucket: "b".into(), path: "docs/".into(), foldername: "new".into() };
        create_folder_in(&storage, &cache, request).await.unwrap();
        assert!(bucket.join("docs/new").is_dir());
        assert_eq!(cache.recorded(), [pair("b", "docs/")]);
    }

    #[tokio::test]
    async fn create_folder_on_an_existing_name_is_a_conflict() {
        let (_root, storage, cache, bucket) = setup();
        dir(&bucket, "docs/new");
        let request = CreateFolderRequest { bucket: "b".into(), path: "docs/".into(), foldername: "new".into() };
        let error = create_folder_in(&storage, &cache, request).await.unwrap_err();
        assert!(matches!(error, ApiError::Conflict(ref m) if m == "폴더가 이미 존재합니다."));
        assert!(cache.recorded().is_empty());
    }

    #[tokio::test]
    async fn delete_removes_the_listed_items_and_invalidates_the_listing() {
        let (_root, storage, cache, bucket) = setup();
        file(&bucket, "docs/a.txt", "");
        file(&bucket, "docs/dir/b.txt", "");
        file(&bucket, "docs/keep.txt", "");
        let request =
            DeleteRequest { bucket: "b".into(), path: "docs/".into(), objects: vec!["a.txt".into(), "dir/".into()] };
        delete_in(&storage, &cache, request).await.unwrap();
        assert_eq!(tree(&bucket).into_keys().collect::<Vec<_>>(), ["docs/keep.txt"]);
        assert_eq!(cache.recorded(), [pair("b", "docs/")]);
    }
}
