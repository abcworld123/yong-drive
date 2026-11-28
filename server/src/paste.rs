use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use axum::Json;
use axum::extract::State;

use crate::auth::Authed;
use crate::cache::ObjectCache;
use crate::error::{ApiError, ApiResult};
use crate::models::{
    ApiResponse, MODE_COPY, MODE_CUT, PasteConflict, PasteRequest, RESOLVE_OVERWRITE, RESOLVE_RENAME, RESOLVE_SKIP,
};
use crate::storage::{self, Storage};
use crate::{AppState, JsonBody, blocking, paths};

const MAX_NAME_BYTES: usize = 255;

pub async fn check_handler(
    _: Authed,
    State(state): State<AppState>,
    JsonBody(request): JsonBody<PasteRequest>,
) -> ApiResult<Json<ApiResponse>> {
    let (conflicts, missing) = check(&state.storage, request).await?;
    Ok(Json(ApiResponse { success: true, conflicts: Some(conflicts), missing: Some(missing), ..Default::default() }))
}

pub async fn paste_handler(
    _: Authed,
    State(state): State<AppState>,
    JsonBody(request): JsonBody<PasteRequest>,
) -> ApiResult<Json<ApiResponse>> {
    // A spawned task keeps running if the client goes away, so the cache is still invalidated
    // after the moves that already happened.
    tokio::spawn(async move { paste(&state.storage, &state.cache, request).await }).await??;
    Ok(Json(ApiResponse::success()))
}

pub async fn check(storage: &Storage, request: PasteRequest) -> ApiResult<(Vec<PasteConflict>, Vec<String>)> {
    let storage = storage.clone();
    blocking(move || {
        let plan = plan(&storage, &request)?;
        let mut conflicts = Vec::new();
        for item in plan.items.iter().filter(|it| it.dst != it.src && storage::exists(&it.dst)) {
            conflicts.push(PasteConflict {
                name: item.name.clone(),
                src: storage::object_info(&item.src)?,
                dst: storage::object_info(&item.dst)?,
            });
        }
        Ok((conflicts, plan.missing))
    })
    .await
}

/// Cut moves with rename(2), so it takes the same time regardless of size; copy still writes
/// every byte. Every item is validated and resolved before the first change, so a bad request
/// leaves the disk untouched.
pub async fn paste(storage: &Storage, cache: &ObjectCache, request: PasteRequest) -> ApiResult<()> {
    let cut = request.mode == MODE_CUT;
    let (bucket, path_from, path_to) = (request.bucket.clone(), request.path_from.clone(), request.path_to.clone());
    let bucket_to = bucket_to(&request).to_owned();
    let storage = storage.clone();
    let result = blocking(move || {
        let plan = plan(&storage, &request)?;
        for action in decide(&plan.items, &request.resolutions, cut)? {
            let item = &plan.items[action.item];
            if action.replace {
                storage::delete(&action.target)?;
            }
            if cut {
                storage::move_path(&item.src, &action.target)?;
            } else {
                storage::copy_path(&item.src, &action.target)?;
            }
        }
        Ok(())
    })
    .await;
    // A failure halfway still leaves earlier items moved, so the listings are refreshed either way.
    if cut {
        cache.invalidate_tree(&bucket, &path_from).await?;
    }
    cache.invalidate_tree(&bucket_to, &path_to).await?;
    result
}

struct Item {
    name: String,
    display: String,
    src: PathBuf,
    dst: PathBuf,
    is_folder: bool,
}

struct Plan {
    items: Vec<Item>,
    missing: Vec<String>,
}

struct Action {
    item: usize,
    target: PathBuf,
    replace: bool,
}

fn bucket_to(request: &PasteRequest) -> &str {
    if request.bucket_to.trim().is_empty() { &request.bucket } else { &request.bucket_to }
}

fn plan(storage: &Storage, request: &PasteRequest) -> ApiResult<Plan> {
    let cut = match request.mode.as_str() {
        MODE_CUT => true,
        MODE_COPY => false,
        other => return Err(ApiError::bad_request(format!("알 수 없는 붙여넣기 방식입니다: {other}"))),
    };
    let bucket_to = bucket_to(request);
    let from_dir = storage.resolve(&request.bucket, &request.path_from)?;
    let to_dir = storage.resolve(bucket_to, &request.path_to)?;
    if storage::exists(&to_dir) && !to_dir.is_dir() {
        return Err(ApiError::bad_request("붙여넣을 위치가 폴더가 아닙니다."));
    }

    let mut items = Vec::new();
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    for name in request.objects.iter().filter(|name| seen.insert(name.as_str())) {
        let display = paths::strip_trailing_slash(name).to_owned();
        let src = storage.resolve(&request.bucket, &format!("{}{name}", request.path_from))?;
        let dst = storage.resolve(bucket_to, &format!("{}{name}", request.path_to))?;
        // Names must be direct children of pathFrom; this also rejects "", "..", and names hiding a "/".
        if src.parent() != Some(from_dir.as_path()) || dst.parent() != Some(to_dir.as_path()) {
            return Err(ApiError::bad_request(format!("잘못된 이름입니다: {display}")));
        }
        if !storage::exists(&src) {
            missing.push(name.clone());
            continue;
        }
        let is_folder = src.is_dir();
        if is_folder && dst != src && dst.starts_with(&src) {
            let verb = if cut { "옮길" } else { "복사할" };
            return Err(ApiError::bad_request(format!("'{display}' 폴더를 자기 자신 안으로 {verb} 수 없습니다.")));
        }
        items.push(Item { name: name.clone(), display, src, dst, is_folder });
    }
    Ok(Plan { items, missing })
}

fn decide(items: &[Item], resolutions: &HashMap<String, String>, cut: bool) -> ApiResult<Vec<Action>> {
    // Names of the other incoming items are taken too: renaming "a" to "a (1)" must not collide
    // with an "a (1)" that is pasted later in the same batch.
    let mut reserved: HashSet<String> = items.iter().map(|it| paths::file_name(&it.dst)).collect();
    let mut actions = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if item.dst == item.src {
            if !cut {
                actions.push(Action { item: index, target: free_name(item, &mut reserved)?, replace: false });
            }
            continue;
        }
        if !storage::exists(&item.dst) {
            actions.push(Action { item: index, target: item.dst.clone(), replace: false });
            continue;
        }
        match resolutions.get(&item.name).map(String::as_str) {
            Some(RESOLVE_SKIP) => {}
            Some(RESOLVE_RENAME) => {
                actions.push(Action { item: index, target: free_name(item, &mut reserved)?, replace: false });
            }
            Some(RESOLVE_OVERWRITE) => {
                if item.src.starts_with(&item.dst) {
                    return Err(ApiError::bad_request(format!(
                        "'{}' 안에 원본이 있어서 덮어쓸 수 없습니다.",
                        item.display
                    )));
                }
                actions.push(Action { item: index, target: item.dst.clone(), replace: true });
            }
            // Something appeared at the destination after the client's conflict check.
            None => {
                return Err(ApiError::conflict(format!(
                    "'{}'이(가) 이미 있습니다. 다시 붙여넣어 주세요.",
                    item.display
                )));
            }
            Some(other) => return Err(ApiError::bad_request(format!("알 수 없는 선택입니다: {other}"))),
        }
    }
    Ok(actions)
}

fn free_name(item: &Item, reserved: &mut HashSet<String>) -> ApiResult<PathBuf> {
    let name = paths::file_name(&item.dst);
    for n in 1.. {
        let candidate = numbered_name(&name, item.is_folder, n);
        if candidate.len() > MAX_NAME_BYTES {
            return Err(ApiError::bad_request(format!(
                "'{}'은(는) 이름이 너무 길어서 번호를 붙일 수 없습니다.",
                item.display
            )));
        }
        let path = item.dst.with_file_name(&candidate);
        if !reserved.contains(&candidate) && !storage::exists(&path) {
            reserved.insert(candidate);
            return Ok(path);
        }
    }
    unreachable!()
}

fn numbered_name(name: &str, is_folder: bool, n: u32) -> String {
    // A dot at 0 keeps dotfiles like ".env" whole instead of treating the entire name as an extension.
    match name.rfind('.') {
        Some(dot) if !is_folder && dot > 0 => format!("{} ({n}){}", &name[..dot], &name[dot..]),
        _ => format!("{name} ({n})"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::*;
    use crate::storage::test_support::{dir, file, tree};

    struct Env {
        root: tempfile::TempDir,
        storage: Storage,
        cache: ObjectCache,
    }

    impl Env {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            dir(root.path(), "b");
            Env { storage: Storage::new(root.path()), root, cache: ObjectCache::recording() }
        }

        fn bucket(&self) -> PathBuf {
            self.root.path().join("b")
        }

        async fn paste(&self, request: PasteRequest) -> ApiResult<()> {
            paste(&self.storage, &self.cache, request).await
        }
    }

    fn request(objects: &[&str]) -> PasteRequest {
        PasteRequest {
            bucket: "b".into(),
            path_from: "from/".into(),
            path_to: "to/".into(),
            objects: objects.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn cut(mut request: PasteRequest) -> PasteRequest {
        request.mode = MODE_CUT.into();
        request
    }

    fn resolve(mut request: PasteRequest, name: &str, resolution: &str) -> PasteRequest {
        request.resolutions.insert(name.into(), resolution.into());
        request
    }

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn keys(base: &Path) -> Vec<String> {
        tree(base).into_keys().collect()
    }

    fn is_bad_request(result: ApiResult<()>) -> bool {
        matches!(result, Err(ApiError::BadRequest(_)))
    }

    #[tokio::test]
    async fn copy_duplicates_files_and_folders_and_keeps_the_sources() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "A");
        file(&env.bucket(), "from/dir/b.txt", "B");
        dir(&env.bucket(), "to");
        env.paste(request(&["a.txt", "dir/"])).await.unwrap();
        let expected = map(&[("from/a.txt", "A"), ("from/dir/b.txt", "B"), ("to/a.txt", "A"), ("to/dir/b.txt", "B")]);
        assert_eq!(tree(&env.bucket()), expected);
    }

    #[tokio::test]
    async fn cut_moves_items_and_invalidates_both_source_and_destination_listings() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "A");
        file(&env.bucket(), "from/dir/b.txt", "B");
        env.paste(cut(request(&["a.txt", "dir/"]))).await.unwrap();
        assert_eq!(tree(&env.bucket()), map(&[("to/a.txt", "A"), ("to/dir/b.txt", "B")]));
        assert_eq!(env.cache.recorded(), [("b".into(), "from/".into()), ("b".into(), "to/".into())]);
    }

    #[tokio::test]
    async fn copy_only_invalidates_the_destination() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "x");
        env.paste(request(&["a.txt"])).await.unwrap();
        assert_eq!(env.cache.recorded(), [("b".into(), "to/".into())]);
    }

    #[tokio::test]
    async fn pastes_into_another_bucket() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "A");
        let other = dir(env.root.path(), "c");
        let mut req = cut(request(&["a.txt"]));
        req.path_to = "".into();
        req.bucket_to = "c".into();
        env.paste(req).await.unwrap();
        assert_eq!(tree(&other), map(&[("a.txt", "A")]));
        assert!(tree(&env.bucket()).is_empty());
    }

    #[tokio::test]
    async fn check_reports_conflicts_and_missing_sources() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "new");
        file(&env.bucket(), "from/free.txt", "x");
        file(&env.bucket(), "to/a.txt", "old!");
        let (conflicts, missing) = check(&env.storage, request(&["a.txt", "free.txt", "gone.txt"])).await.unwrap();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].name, "a.txt");
        assert_eq!(conflicts[0].src.size, Some(3));
        assert_eq!(conflicts[0].dst.size, Some(4));
        assert_eq!(missing, ["gone.txt"]);
    }

    #[tokio::test]
    async fn a_conflict_without_a_resolution_is_a_409_and_changes_nothing() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "new");
        file(&env.bucket(), "from/b.txt", "B");
        file(&env.bucket(), "to/b.txt", "old");
        let before = tree(&env.bucket());
        // a.txt is free and comes first, so this also proves nothing is written before every item is resolved.
        let result = env.paste(request(&["a.txt", "b.txt"])).await;
        assert!(matches!(result, Err(ApiError::Conflict(_))));
        assert_eq!(tree(&env.bucket()), before);
    }

    #[tokio::test]
    async fn skip_leaves_the_destination_alone() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "new");
        file(&env.bucket(), "to/a.txt", "old");
        env.paste(resolve(cut(request(&["a.txt"])), "a.txt", RESOLVE_SKIP)).await.unwrap();
        assert_eq!(tree(&env.bucket()), map(&[("from/a.txt", "new"), ("to/a.txt", "old")]));
    }

    #[tokio::test]
    async fn overwrite_replaces_a_folder_instead_of_merging_into_it() {
        let env = Env::new();
        file(&env.bucket(), "from/dir/new.txt", "N");
        file(&env.bucket(), "to/dir/old.txt", "O");
        env.paste(resolve(request(&["dir/"]), "dir/", RESOLVE_OVERWRITE)).await.unwrap();
        assert_eq!(keys(&env.bucket()), ["from/dir/new.txt", "to/dir/new.txt"]);
    }

    #[tokio::test]
    async fn rename_numbers_files_before_the_extension() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "new");
        file(&env.bucket(), "to/a.txt", "old");
        file(&env.bucket(), "to/a (1).txt", "taken");
        env.paste(resolve(request(&["a.txt"]), "a.txt", RESOLVE_RENAME)).await.unwrap();
        assert_eq!(tree(&env.bucket())["to/a (2).txt"], "new");
    }

    #[tokio::test]
    async fn rename_puts_the_number_at_the_end_for_folders_and_dotfiles() {
        let env = Env::new();
        file(&env.bucket(), "from/.env", "new");
        file(&env.bucket(), "from/my.dir/x.txt", "X");
        file(&env.bucket(), "to/.env", "old");
        file(&env.bucket(), "to/my.dir/x.txt", "old");
        let req = resolve(resolve(request(&[".env", "my.dir/"]), ".env", RESOLVE_RENAME), "my.dir/", RESOLVE_RENAME);
        env.paste(req).await.unwrap();
        let tree = tree(&env.bucket());
        assert_eq!(tree["to/.env (1)"], "new");
        assert_eq!(tree["to/my.dir (1)/x.txt"], "X");
    }

    #[tokio::test]
    async fn rename_avoids_names_that_other_items_in_the_same_batch_will_take() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "first");
        file(&env.bucket(), "from/a (1).txt", "second");
        file(&env.bucket(), "to/a.txt", "old");
        env.paste(resolve(request(&["a.txt", "a (1).txt"]), "a.txt", RESOLVE_RENAME)).await.unwrap();
        let tree = tree(&env.bucket());
        assert_eq!(tree["to/a.txt"], "old");
        assert_eq!(tree["to/a (1).txt"], "second");
        assert_eq!(tree["to/a (2).txt"], "first");
    }

    #[tokio::test]
    async fn copy_into_the_same_folder_auto_renames_and_cut_is_a_no_op() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "A");
        let mut req = request(&["a.txt"]);
        req.path_to = "from/".into();
        env.paste(req).await.unwrap();
        assert_eq!(tree(&env.bucket()), map(&[("from/a (1).txt", "A"), ("from/a.txt", "A")]));

        let mut req = cut(request(&["a.txt"]));
        req.path_to = "from/".into();
        env.paste(req).await.unwrap();
        assert_eq!(keys(&env.bucket()), ["from/a (1).txt", "from/a.txt"]);
    }

    #[tokio::test]
    async fn missing_sources_are_skipped() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "A");
        env.paste(cut(request(&["a.txt", "gone.txt"]))).await.unwrap();
        assert_eq!(tree(&env.bucket()), map(&[("to/a.txt", "A")]));
    }

    #[tokio::test]
    async fn a_folder_cannot_go_into_itself_or_its_descendant() {
        let env = Env::new();
        file(&env.bucket(), "from/dir/sub/a.txt", "x");
        let before = tree(&env.bucket());
        let mut req = request(&["dir/"]);
        req.path_to = "from/dir/".into();
        match env.paste(req).await {
            Err(ApiError::BadRequest(message)) => assert!(message.contains("자기 자신 안으로")),
            other => panic!("expected a 400, got {other:?}"),
        }
        let mut req = cut(request(&["dir/"]));
        req.path_to = "from/dir/sub/".into();
        assert!(is_bad_request(env.paste(req).await));
        assert_eq!(tree(&env.bucket()), before);
    }

    #[tokio::test]
    async fn overwriting_a_folder_that_contains_the_source_is_rejected() {
        let env = Env::new();
        file(&env.bucket(), "to/x/x/a.txt", "A");
        let before = tree(&env.bucket());
        let mut req = resolve(cut(request(&["x/"])), "x/", RESOLVE_OVERWRITE);
        req.path_from = "to/x/".into();
        req.path_to = "to/".into();
        assert!(is_bad_request(env.paste(req).await));
        assert_eq!(tree(&env.bucket()), before);
    }

    #[tokio::test]
    async fn names_must_be_direct_children_of_path_from() {
        let env = Env::new();
        file(&env.bucket(), "from/sub/a.txt", "x");
        file(&env.bucket(), "secret.txt", "x");
        for name in ["sub/a.txt", "../secret.txt", "", ".."] {
            assert!(is_bad_request(env.paste(request(&[name])).await), "name {name:?}");
        }
    }

    #[tokio::test]
    async fn pasting_onto_a_file_path_is_rejected() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "x");
        file(&env.bucket(), "to.txt", "x");
        let mut req = request(&["a.txt"]);
        req.path_to = "to.txt/".into();
        assert!(is_bad_request(env.paste(req).await));
    }

    #[tokio::test]
    async fn unknown_mode_and_resolution_values_are_rejected() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "x");
        file(&env.bucket(), "to/a.txt", "x");
        let mut req = request(&["a.txt"]);
        req.mode = "move".into();
        assert!(is_bad_request(env.paste(req).await));
        assert!(is_bad_request(env.paste(resolve(request(&["a.txt"]), "a.txt", "merge")).await));
    }

    #[tokio::test]
    async fn cache_is_invalidated_even_when_the_paste_is_rejected() {
        let env = Env::new();
        file(&env.bucket(), "from/a.txt", "x");
        let mut req = request(&["a.txt"]);
        req.mode = "move".into();
        assert!(is_bad_request(env.paste(req).await));
        assert_eq!(env.cache.recorded(), [("b".into(), "to/".into())]);
    }

    #[test]
    fn numbered_names() {
        assert_eq!(numbered_name("a.txt", false, 1), "a (1).txt");
        assert_eq!(numbered_name("a.tar.gz", false, 2), "a.tar (2).gz");
        assert_eq!(numbered_name(".env", false, 1), ".env (1)");
        assert_eq!(numbered_name("my.dir", true, 1), "my.dir (1)");
    }
}
