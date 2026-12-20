use std::fs::File;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::io::ReaderStream;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::auth::Authed;
use crate::error::{ApiError, ApiResult};
use crate::models::{ApiResponse, DownloadRequest, UploadQuery};
use crate::storage::Storage;
use crate::{AppState, blocking, paths};

/// Uploads are written in blocks this big, so the blocking pool is entered once per block
/// rather than once per network chunk (Spring's per-chunk hop capped the Pi at ~13MB/s).
const WRITE_BLOCK: usize = 1024 * 1024;
const READ_BLOCK: usize = 256 * 1024;
const ZIP_BLOCK: usize = 256 * 1024;

type WriteTask = JoinHandle<io::Result<(File, Vec<u8>)>>;

pub async fn upload(
    _: Authed,
    State(state): State<AppState>,
    query: Result<Query<UploadQuery>, QueryRejection>,
    body: Body,
) -> ApiResult<Json<ApiResponse>> {
    let Query(query) = query.map_err(|rejection| ApiError::Rejected(rejection.status()))?;
    let key = format!("{}{}", query.path, query.filename);
    let (storage, bucket) = (state.storage.clone(), query.bucket.clone());
    let file = blocking(move || {
        let path = storage.resolve(&bucket, &key)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(File::create(&path)?)
    })
    .await?;
    write_body(file, body).await?;
    state.cache.invalidate_tree(&query.bucket, &query.path).await?;
    Ok(Json(ApiResponse::success()))
}

/// Collects the body into blocks and writes each on the blocking pool while the next one fills.
async fn write_body(file: File, body: Body) -> ApiResult<()> {
    let mut stream = body.into_data_stream();
    let mut idle = Some((file, Vec::with_capacity(WRITE_BLOCK)));
    let mut pending: Option<WriteTask> = None;
    let mut block = Vec::with_capacity(WRITE_BLOCK);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ApiError::bad_request(format!("업로드가 중간에 끊겼습니다: {e}")))?;
        block.extend_from_slice(&chunk);
        if block.len() >= WRITE_BLOCK {
            if let Some(task) = pending.take() {
                idle = Some(task.await??);
            }
            let (mut file, mut spare) = idle.take().expect("file is idle when no write is pending");
            spare.clear();
            let full = std::mem::replace(&mut block, spare);
            pending = Some(tokio::task::spawn_blocking(move || {
                file.write_all(&full)?;
                Ok((file, full))
            }));
        }
    }
    if let Some(task) = pending.take() {
        idle = Some(task.await??);
    }
    let (mut file, _) = idle.expect("file is idle after the last write");
    blocking(move || {
        file.write_all(&block)?;
        Ok(())
    })
    .await
}

/// Browser downloads are a native form POST (`bucket`, `path`, repeated `filenames`), so the
/// file streams to disk instead of into a blob. One file is sent as is; anything else is a zip.
pub async fn download(
    _: Authed,
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let request = parse_form(&body);
    if let [name] = request.filenames.as_slice()
        && !paths::is_folder_key(name)
    {
        let key = format!("{}{name}", request.path);
        let path = state.storage.resolve(&request.bucket, &key)?;
        if let Some(prefix) = &state.config.accel_redirect_prefix {
            return accel_redirect(prefix, &paths::storage_root(&state.config.storage_root), path, name).await;
        }
        return single_file(path, name, &headers).await;
    }
    zip_response(&state.storage, request).await
}

fn parse_form(body: &[u8]) -> DownloadRequest {
    let mut request = DownloadRequest::default();
    let (mut bucket, mut path) = (None, None);
    for (key, value) in form_urlencoded::parse(body) {
        match key.as_ref() {
            "bucket" => bucket = bucket.or(Some(value.into_owned())),
            "path" => path = path.or(Some(value.into_owned())),
            "filenames" => request.filenames.push(value.into_owned()),
            _ => {}
        }
    }
    request.bucket = bucket.unwrap_or_default();
    request.path = path.unwrap_or_default();
    request
}

/// Leaves the bytes, `Range` and `Content-Length` to nginx, which can `sendfile` them.
async fn accel_redirect(prefix: &str, root: &Path, path: PathBuf, name: &str) -> ApiResult<Response> {
    let uri = accel_uri(prefix, root, &path);
    if !blocking(move || Ok(path.is_file())).await? {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let headers = [
        (HeaderName::from_static("x-accel-redirect"), HeaderValue::from_str(&uri).map_err(io::Error::other)?),
        (header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream")),
        (header::CONTENT_DISPOSITION, disposition(name)),
    ];
    Ok(headers.into_response())
}

fn accel_uri(prefix: &str, root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).expect("resolved paths are inside the storage root");
    let mut uri = prefix.trim_end_matches('/').to_owned();
    for part in relative {
        uri.push('/');
        uri.push_str(&percent_encode(part.as_bytes()));
    }
    uri
}

/// Supports a single `Range` so download managers can resume and split (IDM). Several ranges
/// at once are answered with the whole file, which RFC 9110 allows.
async fn single_file(path: PathBuf, name: &str, headers: &HeaderMap) -> ApiResult<Response> {
    let opened = blocking(move || {
        let file = File::open(&path).ok();
        Ok(file.and_then(|f| f.metadata().ok().filter(|m| m.is_file()).map(|m| (f, m.len()))))
    })
    .await?;
    let Some((file, len)) = opened else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };

    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(|v| parse_range(v, len));
    let (status, start, end) = match range {
        Some(RangeResult::Satisfiable(start, end)) => (StatusCode::PARTIAL_CONTENT, start, end),
        Some(RangeResult::Unsatisfiable) => {
            let content_range = format!("bytes */{len}");
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, content_range)]).into_response());
        }
        Some(RangeResult::Ignored) | None => (StatusCode::OK, 0, len.saturating_sub(1)),
    };
    let body_len = if len == 0 { 0 } else { end - start + 1 };

    let mut file = tokio::fs::File::from_std(file);
    if start > 0 {
        file.seek(io::SeekFrom::Start(start)).await?;
    }
    let body = Body::from_stream(ReaderStream::with_capacity(file.take(body_len), READ_BLOCK));
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::CONTENT_DISPOSITION, disposition(name));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body_len));
    if status == StatusCode::PARTIAL_CONTENT {
        headers.insert(header::CONTENT_RANGE, header_value(&format!("bytes {start}-{end}/{len}")));
    }
    Ok(response)
}

#[derive(Debug, PartialEq)]
enum RangeResult {
    Satisfiable(u64, u64),
    Unsatisfiable,
    Ignored,
}

fn parse_range(value: &str, len: u64) -> RangeResult {
    let Some(spec) = value.trim().strip_prefix("bytes=") else { return RangeResult::Ignored };
    if spec.contains(',') || len == 0 {
        return RangeResult::Ignored;
    }
    let Some((first, last)) = spec.trim().split_once('-') else { return RangeResult::Ignored };
    let (first, last) = (first.trim(), last.trim());
    if first.is_empty() {
        return match last.parse::<u64>() {
            Ok(0) => RangeResult::Unsatisfiable,
            Ok(suffix) => RangeResult::Satisfiable(len - suffix.min(len), len - 1),
            Err(_) => RangeResult::Ignored,
        };
    }
    let Ok(start) = first.parse::<u64>() else { return RangeResult::Ignored };
    let end = match last {
        "" => len - 1,
        last => match last.parse::<u64>() {
            Ok(end) if end >= start => end.min(len - 1),
            _ => return RangeResult::Ignored,
        },
    };
    if start >= len { RangeResult::Unsatisfiable } else { RangeResult::Satisfiable(start, end) }
}

async fn zip_response(storage: &Storage, request: DownloadRequest) -> ApiResult<Response> {
    let zip_name = zip_name(&request.path, &request.filenames);
    let storage = storage.clone();
    // Resolve every item before the response starts, so a bad path is still a 400.
    let items = blocking(move || {
        let (base, names) = match request.filenames.as_slice() {
            // One folder: zip what is inside it, without the folder itself as the top level.
            [folder] if paths::is_folder_key(folder) => {
                let base = format!("{}{folder}", request.path);
                let names = storage.child_names(&storage.resolve(&request.bucket, &base)?)?;
                (base, names)
            }
            _ => (request.path.clone(), request.filenames.clone()),
        };
        let mut items = Vec::new();
        for name in names {
            let path = storage.resolve(&request.bucket, &format!("{base}{name}"))?;
            items.push((name, path));
        }
        Ok((storage, items))
    })
    .await?;

    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(4);
    tokio::task::spawn_blocking(move || {
        let (storage, items) = items;
        let writer = ChannelWriter { tx: tx.clone(), buf: Vec::with_capacity(ZIP_BLOCK) };
        if let Err(e) = write_zip(&storage, &items, writer) {
            // A closed channel means the client went away, which is not worth an error log.
            if e.kind() != io::ErrorKind::BrokenPipe {
                tracing::error!("zip download failed: {e}");
                let _ = tx.blocking_send(Err(e));
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) });

    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    headers.insert(header::CONTENT_DISPOSITION, disposition(&format!("{zip_name}.zip")));
    Ok(response)
}

/// Streams a zip (Deflate level 1, like Spring's `BEST_SPEED`) into `writer`. Empty folders
/// are left out, and items that vanished since the listing are skipped.
fn write_zip<W: Write>(storage: &Storage, items: &[(String, PathBuf)], writer: W) -> io::Result<W> {
    let mut zip = ZipWriter::new_stream(writer);
    for (name, path) in items {
        if paths::is_folder_key(name) {
            for (relative, file) in storage.walk_files(path) {
                add_file(&mut zip, &format!("{name}{relative}"), &file)?;
            }
        } else if path.is_file() {
            add_file(&mut zip, name, path)?;
        }
    }
    let mut writer = zip.finish().map_err(io::Error::other)?.into_inner();
    writer.flush()?;
    Ok(writer)
}

fn add_file<W: Write>(zip: &mut ZipWriter<zip::write::StreamWriter<W>>, entry: &str, path: &PathBuf) -> io::Result<()> {
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    let mut options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1))
        // The size isn't written ahead in a stream, so zip64 has to be chosen up front.
        .large_file(meta.len() >= u32::MAX as u64);
    if let Some(time) = meta.modified().ok().and_then(zip_time) {
        options = options.last_modified_time(time);
    }
    zip.start_file(entry, options).map_err(io::Error::other)?;
    io::copy(&mut file, zip)?;
    Ok(())
}

/// Zip timestamps are local wall-clock time without a zone.
fn zip_time(time: std::time::SystemTime) -> Option<zip::DateTime> {
    use chrono::{Datelike, Timelike};
    let local: chrono::DateTime<chrono::Local> = time.into();
    zip::DateTime::from_date_and_time(
        u16::try_from(local.year()).ok()?,
        local.month() as u8,
        local.day() as u8,
        local.hour() as u8,
        local.minute() as u8,
        local.second() as u8,
    )
    .ok()
}

struct ChannelWriter {
    tx: mpsc::Sender<io::Result<Bytes>>,
    buf: Vec<u8>,
}

impl ChannelWriter {
    fn send(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let block = Bytes::from(std::mem::replace(&mut self.buf, Vec::with_capacity(ZIP_BLOCK)));
        self.tx.blocking_send(Ok(block)).map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= ZIP_BLOCK {
            self.send()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send()
    }
}

fn zip_name(path: &str, filenames: &[String]) -> String {
    if let [folder] = filenames
        && paths::is_folder_key(folder)
    {
        return paths::strip_trailing_slash(folder).to_owned();
    }
    path.split('/').rfind(|s| !s.is_empty()).unwrap_or("index").to_owned()
}

fn disposition(filename: &str) -> HeaderValue {
    header_value(&format!("attachment; filename=\"{}\"", percent_encode(filename.as_bytes())))
}

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

/// Java's `URLEncoder.encode` with `+` turned back into `%20`, which the client decodes.
fn percent_encode(name: &[u8]) -> String {
    let mut out = String::with_capacity(name.len());
    for &byte in name {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'*' | b'_') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Cursor, Read};

    use super::*;
    use crate::storage::test_support::{dir, file};

    fn unzip(bytes: Vec<u8>) -> BTreeMap<String, String> {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut entries = BTreeMap::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let mut content = String::new();
            entry.read_to_string(&mut content).unwrap();
            entries.insert(entry.name().unwrap().into_owned(), content);
        }
        entries
    }

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn several_items_zip_with_folder_contents_and_skip_missing_ones() {
        let root = tempfile::tempdir().unwrap();
        let bucket = dir(root.path(), "b");
        file(&bucket, "docs/a.txt", "A");
        file(&bucket, "docs/dir/b.txt", "B");
        file(&bucket, "docs/dir/sub/c.txt", "C");
        let storage = Storage::new(root.path());
        let items: Vec<(String, PathBuf)> = ["a.txt", "dir/", "gone.txt"]
            .iter()
            .map(|n| (n.to_string(), storage.resolve("b", &format!("docs/{n}")).unwrap()))
            .collect();
        let bytes = write_zip(&storage, &items, Cursor::new(Vec::new())).unwrap().into_inner();
        assert_eq!(unzip(bytes), map(&[("a.txt", "A"), ("dir/b.txt", "B"), ("dir/sub/c.txt", "C")]));
    }

    #[test]
    fn zip_names() {
        assert_eq!(zip_name("docs/", &["a.txt".into(), "dir/".into()]), "docs");
        assert_eq!(zip_name("", &["photos/".into()]), "photos");
        assert_eq!(zip_name("", &["a.txt".into(), "b.txt".into()]), "index");
        assert_eq!(zip_name("a/b/", &[]), "b");
    }

    #[test]
    fn filenames_are_percent_encoded_like_java() {
        assert_eq!(percent_encode("a b.txt".as_bytes()), "a%20b.txt");
        assert_eq!(percent_encode("사진.zip".as_bytes()), "%EC%82%AC%EC%A7%84.zip");
        assert_eq!(percent_encode("a+b(1)~.txt".as_bytes()), "a%2Bb%281%29%7E.txt");
    }

    #[test]
    fn accel_uris_encode_each_part_so_nginx_decodes_the_exact_name() {
        let uri = |path: &str| accel_uri("/_files/", Path::new("/data/storage"), Path::new(path));
        assert_eq!(uri("/data/storage/b/사진/a b.txt"), "/_files/b/%EC%82%AC%EC%A7%84/a%20b.txt");
        assert_eq!(uri("/data/storage/b/100%?#+.txt"), "/_files/b/100%25%3F%23%2B.txt");
    }

    #[test]
    fn parses_the_download_form_with_repeated_filenames() {
        let request = parse_form(b"bucket=b&path=docs%2F&filenames=a+b.txt&filenames=dir%2F");
        assert_eq!(request.bucket, "b");
        assert_eq!(request.path, "docs/");
        assert_eq!(request.filenames, ["a b.txt", "dir/"]);
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), RangeResult::Satisfiable(0, 99));
        assert_eq!(parse_range("bytes=500-", 1000), RangeResult::Satisfiable(500, 999));
        assert_eq!(parse_range("bytes=900-2000", 1000), RangeResult::Satisfiable(900, 999));
        assert_eq!(parse_range("bytes=-100", 1000), RangeResult::Satisfiable(900, 999));
        assert_eq!(parse_range("bytes=-5000", 1000), RangeResult::Satisfiable(0, 999));
        assert_eq!(parse_range("bytes=1000-", 1000), RangeResult::Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", 1000), RangeResult::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-1,5-6", 1000), RangeResult::Ignored);
        assert_eq!(parse_range("items=0-1", 1000), RangeResult::Ignored);
        assert_eq!(parse_range("bytes=5-1", 1000), RangeResult::Ignored);
    }
}
