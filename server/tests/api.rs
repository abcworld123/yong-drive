//! Black-box tests over real HTTP. They start the app in-process on a free port, against the local
//! Redis on database 15 (never the dev data in 0). Each test works in its own random bucket, so
//! tests can run in parallel and nothing needs flushing.
//!
//! Set `YD_TEST_BASE_URL` (plus `YD_TEST_STORAGE_ROOT` and `YD_TEST_PASSWORD`) to run the same
//! tests against a server that is already running, e.g. the old Spring build, to compare them.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use reqwest::StatusCode;
use reqwest::header::{self, HeaderMap};
use serde_json::{Value, json};
use yong_drive_server::config::Config;
use yong_drive_server::{App, router};

const PASSWORD: &str = "test-password";
const REDIS_URL: &str = "redis://127.0.0.1:6379/15";

struct Server {
    base: String,
    storage_root: PathBuf,
    password: String,
}

static SERVER: OnceLock<Server> = OnceLock::new();

fn server() -> &'static Server {
    SERVER.get_or_init(|| {
        if let Ok(base) = std::env::var("YD_TEST_BASE_URL") {
            return Server {
                base,
                storage_root: std::env::var("YD_TEST_STORAGE_ROOT").expect("YD_TEST_STORAGE_ROOT").into(),
                password: std::env::var("YD_TEST_PASSWORD").unwrap_or_else(|_| PASSWORD.to_owned()),
            };
        }
        let storage_root = tempfile::tempdir().unwrap().keep();
        let base = start(storage_root.clone(), None);
        Server { base, storage_root, password: PASSWORD.to_owned() }
    })
}

fn start(storage_root: PathBuf, accel_redirect_prefix: Option<String>) -> String {
    let config = Config {
        host: "127.0.0.1".into(),
        port: 0,
        auth_password: bcrypt::hash(PASSWORD, 4).unwrap(),
        storage_root,
        accel_redirect_prefix,
        redis_url: REDIS_URL.into(),
        cors_allowed_origins: vec![],
        cid_ttl: std::time::Duration::from_secs(600),
        object_list_ttl: std::time::Duration::from_secs(600),
    };
    // The server needs a runtime that outlives every test's own runtime.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            axum::serve(listener, router(App::new(config).unwrap())).await.unwrap();
        });
    });
    format!("http://{}", rx.recv().unwrap())
}

struct Test {
    http: reqwest::Client,
    bucket: String,
    cid: Option<String>,
}

impl Test {
    fn new() -> Self {
        let bucket = format!("t{}", rand_suffix());
        std::fs::create_dir_all(server().storage_root.join(&bucket)).unwrap();
        Test { http: reqwest::Client::new(), bucket, cid: None }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", server().base)
    }

    fn root(&self) -> PathBuf {
        server().storage_root.join(&self.bucket)
    }

    fn file(&self, relative: &str, content: &str) {
        let path = self.root().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    async fn login(&mut self) {
        let response = self.post_login(&server().password).await;
        assert_eq!(response.status(), StatusCode::OK);
        self.cid = cookie(response.headers(), "cid");
        assert!(self.cid.is_some(), "login sets a cid cookie");
    }

    async fn post_login(&self, password: &str) -> reqwest::Response {
        self.http.post(self.url("/auth/login")).json(&json!({ "pw": password })).send().await.unwrap()
    }

    fn with_cid(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.cid {
            Some(cid) => request.header(header::COOKIE, format!("cid={cid}")),
            None => request,
        }
    }

    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.with_cid(self.http.post(self.url(path)).json(&body)).send().await.unwrap()
    }

    async fn post_json(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let response = self.post(path, body).await;
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn download(&self, form: &[(&str, &str)], range: Option<&str>) -> reqwest::Response {
        let body: String = form_urlencoded::Serializer::new(String::new()).extend_pairs(form).finish();
        let mut request = self
            .http
            .post(self.url("/object/download?dl=1"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body);
        if let Some(range) = range {
            request = request.header(header::RANGE, range);
        }
        self.with_cid(request).send().await.unwrap()
    }
}

fn rand_suffix() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{n}", nanos % 1_000_000_000_000)
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next()?.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_owned())
}

fn tree(root: &Path) -> Vec<String> {
    let mut files: Vec<String> = walk(root, root);
    files.sort();
    files
}

fn walk(root: &Path, dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walk(root, &path));
        } else {
            out.push(path.strip_prefix(root).unwrap().to_string_lossy().into_owned());
        }
    }
    out
}

#[tokio::test]
async fn guarded_endpoints_are_401_without_a_login() {
    let t = Test::new();
    let (status, body) = t.post_json("/bucket/get", json!({})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["status"], 401);
    let (status, _) = t.post_json("/object/get", json!({ "bucket": t.bucket, "path": "" })).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let check: Value = t.http.get(t.url("/auth/check")).send().await.unwrap().json().await.unwrap();
    assert_eq!(check["success"], false);
}

#[tokio::test]
async fn a_wrong_password_is_a_200_with_success_false_and_sets_no_cid() {
    let t = Test::new();
    let response = t.post_login("wrong").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(cookie(response.headers(), "cid"), None);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["success"], false);
}

#[tokio::test]
async fn the_cid_cookie_opens_the_guarded_endpoints() {
    let mut t = Test::new();
    t.login().await;
    let check: Value = t.with_cid(t.http.get(t.url("/auth/check"))).send().await.unwrap().json().await.unwrap();
    assert_eq!(check["success"], true);
    let (status, body) = t.post_json("/bucket/get", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    let bucket = body["buckets"].as_array().unwrap().iter().find(|b| b["Name"] == t.bucket.as_str()).unwrap();
    assert!(bucket["CreationDate"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test]
async fn an_unknown_cid_falls_through_as_anonymous() {
    let mut t = Test::new();
    t.cid = Some("stale".into());
    let check: Value = t.with_cid(t.http.get(t.url("/auth/check"))).send().await.unwrap().json().await.unwrap();
    assert_eq!(check["success"], false);
    let (status, _) = t.post_json("/bucket/get", json!({})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn listing_returns_folders_first_with_their_recursive_totals() {
    let mut t = Test::new();
    t.file("docs/a.txt", "12345");
    t.file("z.txt", "1");
    t.login().await;
    let (status, body) = t.post_json("/object/get", json!({ "bucket": t.bucket, "path": "" })).await;
    assert_eq!(status, StatusCode::OK);
    let objects = &body["objects"];
    assert_eq!(objects[0]["type"], "folder");
    assert_eq!(objects[0]["name"], "docs/");
    assert_eq!(objects[0]["fileCount"], 1);
    assert_eq!(objects[0]["size"], 5);
    assert!(objects[0]["mtime"].as_i64().unwrap() > 0);
    assert_eq!(objects[1]["name"], "z.txt");
    assert_eq!(objects[1]["type"], "file");
    assert!(objects[1].get("fileCount").is_none());
}

#[tokio::test]
async fn a_change_in_a_subfolder_refreshes_the_cached_ancestor_listings() {
    let mut t = Test::new();
    t.file("docs/sub/a.txt", "1");
    t.login().await;
    let root = json!({ "bucket": t.bucket, "path": "" });
    assert_eq!(t.post_json("/object/get", root.clone()).await.1["objects"][0]["fileCount"], 1);

    let response = t
        .with_cid(t.http.post(t.url("/object/upload")))
        .query(&[("bucket", t.bucket.as_str()), ("path", "docs/sub/"), ("filename", "b.txt")])
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(std::fs::read_to_string(t.root().join("docs/sub/b.txt")).unwrap(), "hello");
    assert_eq!(t.post_json("/object/get", root).await.1["objects"][0]["fileCount"], 2);
}

#[tokio::test]
async fn a_large_upload_arrives_intact() {
    let mut t = Test::new();
    t.login().await;
    let data: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    let response = t
        .with_cid(t.http.post(t.url("/object/upload")))
        .query(&[("bucket", t.bucket.as_str()), ("path", ""), ("filename", "big.bin")])
        .body(data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(std::fs::read(t.root().join("big.bin")).unwrap(), data);
}

#[tokio::test]
async fn an_upload_without_its_query_is_a_400_problem() {
    let mut t = Test::new();
    t.login().await;
    let response = t.with_cid(t.http.post(t.url("/object/upload"))).body("x").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_existing_folder_is_a_409_problem_detail_with_a_user_facing_message() {
    let mut t = Test::new();
    std::fs::create_dir_all(t.root().join("docs")).unwrap();
    t.login().await;
    let response = t.post("/object/create", json!({ "bucket": t.bucket, "path": "", "foldername": "docs" })).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/problem+json");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], 409);
    assert_eq!(body["detail"], "폴더가 이미 존재합니다.");
}

#[tokio::test]
async fn create_then_delete_a_folder() {
    let mut t = Test::new();
    t.login().await;
    let (status, _) =
        t.post_json("/object/create", json!({ "bucket": t.bucket, "path": "", "foldername": "new" })).await;
    assert_eq!(status, StatusCode::OK);
    assert!(t.root().join("new").is_dir());
    let (status, _) =
        t.post_json("/object/delete", json!({ "bucket": t.bucket, "path": "", "objects": ["new/"] })).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!t.root().join("new").exists());
}

#[tokio::test]
async fn a_rejected_paste_is_a_400_problem_detail() {
    let mut t = Test::new();
    t.file("a.txt", "x");
    t.login().await;
    let body = json!({ "bucket": t.bucket, "pathFrom": "", "pathTo": "", "objects": ["a.txt"], "mode": "move" });
    let (status, body) = t.post_json("/object/paste", body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "알 수 없는 붙여넣기 방식입니다: move");
}

#[tokio::test]
async fn paste_conflicts_then_paste_with_a_resolution() {
    let mut t = Test::new();
    t.file("from/a.txt", "new");
    t.file("to/a.txt", "old");
    t.login().await;
    let body = json!({ "bucket": t.bucket, "pathFrom": "from/", "pathTo": "to/", "objects": ["a.txt"], "mode": "cut" });
    let (status, check) = t.post_json("/object/paste/conflicts", body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(check["conflicts"][0]["name"], "a.txt");
    assert_eq!(check["conflicts"][0]["src"]["size"], 3);
    assert_eq!(check["missing"], json!([]));

    assert_eq!(t.post_json("/object/paste", body.clone()).await.0, StatusCode::CONFLICT);
    let mut resolved = body;
    resolved["resolutions"] = json!({ "a.txt": "overwrite" });
    assert_eq!(t.post_json("/object/paste", resolved).await.0, StatusCode::OK);
    assert_eq!(std::fs::read_to_string(t.root().join("to/a.txt")).unwrap(), "new");
    assert_eq!(tree(&t.root()), ["to/a.txt"]);
}

#[tokio::test]
async fn path_traversal_is_a_400() {
    let mut t = Test::new();
    let secret = format!("secret-of-{}.txt", t.bucket);
    std::fs::write(server().storage_root.join(&secret), "s").unwrap();
    t.login().await;
    let (status, _) = t.post_json("/object/get", json!({ "bucket": t.bucket, "path": "../" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) =
        t.post_json("/object/delete", json!({ "bucket": t.bucket, "path": "%2e%2e/", "objects": [secret] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(server().storage_root.join(&secret).exists());
    std::fs::remove_file(server().storage_root.join(&secret)).unwrap();
}

#[tokio::test]
async fn malformed_json_is_a_400_problem() {
    let mut t = Test::new();
    t.login().await;
    let response = t
        .with_cid(t.http.post(t.url("/object/get")))
        .header(header::CONTENT_TYPE, "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/problem+json");
}

#[tokio::test]
async fn download_reads_the_form_body_and_sends_one_file_raw() {
    let mut t = Test::new();
    t.file("docs/a b.txt", "A");
    t.login().await;
    let response = t.download(&[("bucket", &t.bucket), ("path", "docs/"), ("filenames", "a b.txt")], None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_DISPOSITION], "attachment; filename=\"a%20b.txt\"");
    assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "1");
    assert_eq!(response.text().await.unwrap(), "A");
}

#[tokio::test]
async fn with_an_accel_prefix_one_file_is_handed_to_nginx_and_a_zip_is_not() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("b")).unwrap();
    std::fs::write(root.path().join("b/a b.txt"), "A").unwrap();
    std::fs::write(root.path().join("b/c.txt"), "C").unwrap();
    let base = start(root.path().to_owned(), Some("/_files".into()));
    let http = reqwest::Client::new();
    let login = http.post(format!("{base}/auth/login")).json(&json!({ "pw": PASSWORD })).send().await.unwrap();
    let cid = cookie(login.headers(), "cid").unwrap();
    let download = async |form: &'static str, cid: &str| {
        http.post(format!("{base}/object/download"))
            .header(header::COOKIE, format!("cid={cid}"))
            .body(form)
            .send()
            .await
            .unwrap()
    };

    let response = download("bucket=b&path=&filenames=a+b.txt", &cid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-accel-redirect"], "/_files/b/a%20b.txt");
    assert_eq!(response.headers()[header::CONTENT_DISPOSITION], "attachment; filename=\"a%20b.txt\"");
    assert_eq!(response.text().await.unwrap(), "");

    let response = download("bucket=b&path=&filenames=gone.txt", &cid).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = download("bucket=b&path=&filenames=a+b.txt&filenames=c.txt", &cid).await;
    assert!(!response.headers().contains_key("x-accel-redirect"));
    assert!(response.bytes().await.unwrap().starts_with(b"PK"));

    let response = download("bucket=b&path=&filenames=a+b.txt", "wrong").await;
    assert!(!response.status().is_success());
    assert!(!response.headers().contains_key("x-accel-redirect"));
}

#[tokio::test]
async fn download_honors_a_range() {
    let mut t = Test::new();
    t.file("a.txt", "0123456789");
    t.login().await;
    let form = [("bucket", t.bucket.as_str()), ("path", ""), ("filenames", "a.txt")];
    let response = t.download(&form, Some("bytes=2-5")).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-5/10");
    assert_eq!(response.text().await.unwrap(), "2345");

    let response = t.download(&form, Some("bytes=7-")).await;
    assert_eq!(response.text().await.unwrap(), "789");
    let response = t.download(&form, Some("bytes=-3")).await;
    assert_eq!(response.text().await.unwrap(), "789");
    let response = t.download(&form, Some("bytes=10-")).await;
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
}

#[tokio::test]
async fn download_of_a_missing_file_is_a_404() {
    let mut t = Test::new();
    t.login().await;
    let response = t.download(&[("bucket", &t.bucket), ("path", ""), ("filenames", "nope.txt")], None).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn several_items_download_as_one_zip() {
    let mut t = Test::new();
    t.file("docs/a.txt", "A");
    t.file("docs/dir/b.txt", "B");
    t.login().await;
    let form = [("bucket", t.bucket.as_str()), ("path", "docs/"), ("filenames", "a.txt"), ("filenames", "dir/")];
    let response = t.download(&form, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/zip");
    assert_eq!(response.headers()[header::CONTENT_DISPOSITION], "attachment; filename=\"docs.zip\"");
    assert_eq!(unzip(response.bytes().await.unwrap().to_vec()), ["a.txt=A", "dir/b.txt=B"]);
}

#[tokio::test]
async fn one_folder_downloads_as_a_zip_of_its_contents() {
    let mut t = Test::new();
    t.file("사진/a.jpg", "A");
    t.file("사진/2026/b.jpg", "B");
    t.login().await;
    let response = t.download(&[("bucket", &t.bucket), ("path", ""), ("filenames", "사진/")], None).await;
    assert_eq!(response.headers()[header::CONTENT_DISPOSITION], "attachment; filename=\"%EC%82%AC%EC%A7%84.zip\"");
    assert_eq!(unzip(response.bytes().await.unwrap().to_vec()), ["2026/b.jpg=B", "a.jpg=A"]);
}

fn unzip(bytes: Vec<u8>) -> Vec<String> {
    use std::io::Read;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut entries = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).unwrap();
        let mut content = String::new();
        entry.read_to_string(&mut content).unwrap();
        entries.push(format!("{}={content}", entry.name().unwrap()));
    }
    entries.sort();
    entries
}
