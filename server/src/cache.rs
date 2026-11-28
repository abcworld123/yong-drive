use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;

use redis::AsyncCommands;
use redis::aio::ConnectionManager;
use tokio::sync::OnceCell;

use crate::error::ApiResult;
use crate::models::ObjectInfo;

/// Redis holds both the login tokens (`cid`, value "") and the object-list cache
/// (`"{bucket}/{path}"` → JSON). The keys never collide: a cid has no `/`.
pub struct Redis {
    client: redis::Client,
    // Connected on first use, so the server still starts when Redis comes up after it.
    conn: OnceCell<ConnectionManager>,
}

impl Redis {
    pub fn new(url: &str) -> redis::RedisResult<Self> {
        Ok(Redis { client: redis::Client::open(url)?, conn: OnceCell::new() })
    }

    pub async fn conn(&self) -> redis::RedisResult<ConnectionManager> {
        let conn = self.conn.get_or_try_init(|| ConnectionManager::new(self.client.clone())).await?;
        Ok(conn.clone())
    }

    pub async fn exists(&self, key: &str) -> redis::RedisResult<bool> {
        self.conn().await?.exists(key).await
    }

    pub async fn set_ex(&self, key: &str, value: &str, ttl: Duration) -> redis::RedisResult<()> {
        self.conn().await?.set_ex(key, value, ttl.as_secs()).await
    }
}

pub enum ObjectCache {
    Redis {
        redis: Arc<Redis>,
        ttl: Duration,
    },
    /// Never hits and records `invalidate_tree` calls, so service tests need no Redis.
    #[cfg(test)]
    Recording(Mutex<Vec<(String, String)>>),
}

impl ObjectCache {
    pub async fn get(&self, bucket: &str, path: &str) -> ApiResult<Option<Vec<ObjectInfo>>> {
        let redis = match self {
            ObjectCache::Redis { redis, .. } => redis,
            #[cfg(test)]
            ObjectCache::Recording(_) => return Ok(None),
        };
        let json: Option<String> = redis.conn().await?.get(key(bucket, path)).await?;
        let Some(json) = json else { return Ok(None) };
        match serde_json::from_str(&json) {
            Ok(objects) => Ok(Some(objects)),
            Err(e) => {
                tracing::warn!("dropping unreadable cache entry {}: {e}", key(bucket, path));
                Ok(None)
            }
        }
    }

    pub async fn put(&self, bucket: &str, path: &str, objects: &[ObjectInfo]) -> ApiResult<()> {
        let (redis, ttl) = match self {
            ObjectCache::Redis { redis, ttl } => (redis, ttl),
            #[cfg(test)]
            ObjectCache::Recording(_) => return Ok(()),
        };
        let json = serde_json::to_string(objects).map_err(crate::error::ApiError::internal)?;
        redis.set_ex(&key(bucket, path), &json, *ttl).await?;
        Ok(())
    }

    /// Folder entries carry recursive file counts and sizes, so a change under `path` makes
    /// every ancestor listing stale too, not just `path` and its descendants.
    pub async fn invalidate_tree(&self, bucket: &str, path: &str) -> ApiResult<()> {
        let redis = match self {
            ObjectCache::Redis { redis, .. } => redis,
            #[cfg(test)]
            ObjectCache::Recording(calls) => {
                calls.lock().unwrap().push((bucket.to_owned(), path.to_owned()));
                return Ok(());
            }
        };
        let mut conn = redis.conn().await?;
        let pattern = format!("{}*", escape_glob(&key(bucket, path)));
        let mut keys: Vec<String> = ancestor_paths(path).iter().map(|p| key(bucket, p)).collect();
        let mut cursor: u64 = 0;
        loop {
            let (next, batch): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(1000)
                .query_async(&mut conn)
                .await?;
            keys.extend(batch);
            if next == 0 {
                break;
            }
            cursor = next;
        }
        if !keys.is_empty() {
            let _: () = conn.del(keys).await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn recording() -> Self {
        ObjectCache::Recording(Mutex::new(Vec::new()))
    }

    #[cfg(test)]
    pub fn recorded(&self) -> Vec<(String, String)> {
        match self {
            ObjectCache::Recording(calls) => calls.lock().unwrap().clone(),
            ObjectCache::Redis { .. } => Vec::new(),
        }
    }
}

fn key(bucket: &str, path: &str) -> String {
    format!("{bucket}/{path}")
}

/// "a/b/" → ["", "a/"]: every listing above `path` whose folder totals include it.
fn ancestor_paths(path: &str) -> Vec<String> {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    (0..segments.len()).map(|depth| segments[..depth].iter().map(|s| format!("{s}/")).collect()).collect()
}

/// Names may contain `*`, `?` or `[`, which SCAN MATCH would treat as wildcards.
fn escape_glob(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestors_of_a_path() {
        assert_eq!(ancestor_paths(""), Vec::<String>::new());
        assert_eq!(ancestor_paths("a/"), [""]);
        assert_eq!(ancestor_paths("a/b/"), ["", "a/"]);
    }

    #[test]
    fn glob_characters_are_escaped() {
        assert_eq!(escape_glob("b/[x]*?.txt"), "b/\\[x\\]\\*\\?.txt");
    }
}
