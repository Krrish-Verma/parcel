use crate::storage::Storage;
use crate::{
    error::{self, ApiError, Result},
    protocol::{self, Manifest, Status},
};
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicU64},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    fs,
    sync::{Mutex, RwLock, Semaphore},
};

#[derive(Clone)]
pub struct State(pub Arc<Store>);

pub struct Store {
    pub db: SqlitePool,
    pub storage: Storage,
    pub root: PathBuf,
    pub max_file: u64,
    pub quota: u64,
    pub max_transfers: u32,
    pub create_limit: Mutex<CreateLimit>,
    pub uploads: Semaphore,
    pub downloads: Arc<Semaphore>,
    pub writes: [Mutex<()>; 128],
    pub readers: [Arc<RwLock<()>>; 128],
    pub accepted: AtomicU64,
    pub retries: AtomicU64,
    pub rejected: AtomicU64,
    pub downloaded: AtomicU64,
}

pub struct CreateLimit {
    capacity: f64,
    tokens: f64,
    last: Instant,
}

impl CreateLimit {
    fn new(per_minute: u32) -> Self {
        let capacity = f64::from(per_minute);
        Self {
            capacity,
            tokens: capacity,
            last: Instant::now(),
        }
    }

    pub fn take(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.capacity / 60.0).min(self.capacity);
        self.last = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[derive(sqlx::FromRow)]
pub struct Transfer {
    pub id: String,
    pub manifest: String,
    pub expires: i64,
    pub complete: bool,
    pub share_hash: Option<String>,
}

impl Transfer {
    pub fn manifest(&self) -> Result<Manifest> {
        serde_json::from_str(&self.manifest).map_err(error::internal)
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn random<const N: usize>() -> Result<String> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).map_err(error::internal)?;
    Ok(hex::encode(bytes))
}

pub fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token))
}

pub fn stripe(id: &str) -> usize {
    usize::from_str_radix(&id[..2], 16).expect("validated transfer id") % 128
}

pub async fn sync_dir(path: &Path) -> io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || std::fs::File::open(path)?.sync_all()).await?
}

impl Store {
    pub async fn open(
        root: PathBuf,
        max_file: u64,
        quota: u64,
        max_transfers: u32,
        concurrency: usize,
        creates_per_minute: u32,
        storage: Storage,
    ) -> anyhow_result::Result<State> {
        fs::create_dir_all(root.join("chunks")).await?;
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(root.join("parcel.sqlite3"))
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .synchronous(SqliteSynchronous::Full)
                    .foreign_keys(true)
                    .busy_timeout(Duration::from_secs(5)),
            )
            .await?;
        sqlx::raw_sql("
            CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS transfers (
                id TEXT PRIMARY KEY, owner_hash TEXT NOT NULL, manifest TEXT NOT NULL,
                size INTEGER NOT NULL, expires INTEGER NOT NULL, complete INTEGER NOT NULL DEFAULT 0,
                share_hash TEXT UNIQUE, deleted INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS transfer_expiry ON transfers(expires);
            CREATE TABLE IF NOT EXISTS chunks (
                transfer_id TEXT NOT NULL REFERENCES transfers(id) ON DELETE CASCADE,
                idx INTEGER NOT NULL, PRIMARY KEY (transfer_id, idx)
            );
        ").execute(&db).await?;
        sqlx::query("INSERT OR IGNORE INTO settings (key, value) VALUES ('storage', ?)")
            .bind(storage.identity())
            .execute(&db)
            .await?;
        let identity: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'storage'")
                .fetch_one(&db)
                .await?;
        if identity != storage.identity() {
            return Err("The configured storage does not match this data directory".into());
        }
        Ok(State(Arc::new(Self {
            db,
            storage,
            root: root.join("chunks"),
            max_file,
            quota,
            max_transfers,
            create_limit: Mutex::new(CreateLimit::new(creates_per_minute)),
            uploads: Semaphore::new(concurrency),
            downloads: Arc::new(Semaphore::new(concurrency)),
            writes: std::array::from_fn(|_| Mutex::new(())),
            readers: std::array::from_fn(|_| Arc::new(RwLock::new(()))),
            accepted: 0.into(),
            retries: 0.into(),
            rejected: 0.into(),
            downloaded: 0.into(),
        })))
    }

    pub fn dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    pub async fn owner(&self, id: &str, headers: &HeaderMap) -> Result<Transfer> {
        let token = headers
            .get(AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .filter(|h| protocol::is_hex(h, 64))
            .ok_or(error::MISSING)?;
        if !protocol::is_hex(id, 32) {
            return Err(error::MISSING);
        }
        sqlx::query_as("SELECT id, manifest, expires, complete, share_hash FROM transfers WHERE id = ? AND owner_hash = ? AND deleted = 0 AND expires > ?")
            .bind(id).bind(token_hash(token)).bind(now()).fetch_optional(&self.db)
            .await.map_err(error::internal)?.ok_or(error::MISSING)
    }

    pub async fn shared(&self, token: &str) -> Result<Transfer> {
        if !protocol::is_hex(token, 64) {
            return Err(error::MISSING);
        }
        sqlx::query_as("SELECT id, manifest, expires, complete, share_hash FROM transfers WHERE share_hash = ? AND complete = 1 AND deleted = 0 AND expires > ?")
            .bind(token_hash(token)).bind(now()).fetch_optional(&self.db)
            .await.map_err(error::internal)?.ok_or(error::MISSING)
    }

    pub async fn status(&self, transfer: &Transfer) -> Result<Status> {
        let manifest = transfer.manifest()?;
        let indices: Vec<i64> =
            sqlx::query_scalar("SELECT idx FROM chunks WHERE transfer_id = ? ORDER BY idx")
                .bind(&transfer.id)
                .fetch_all(&self.db)
                .await
                .map_err(error::internal)?;
        let confirmed: Vec<_> = indices.into_iter().map(|idx| idx as usize).collect();
        Ok(Status {
            id: transfer.id.clone(),
            content_id: manifest.content_id(),
            confirmed_bytes: confirmed
                .iter()
                .filter_map(|&idx| manifest.chunk_len(idx))
                .sum(),
            confirmed,
            expires: transfer.expires,
            complete: transfer.complete,
            sharing: transfer.share_hash.is_some(),
        })
    }

    pub async fn reap(&self) -> anyhow_result::Result<()> {
        let ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM transfers WHERE deleted = 1 OR expires <= ?")
                .bind(now())
                .fetch_all(&self.db)
                .await?;
        for id in ids {
            let slot = stripe(&id);
            let Ok(_write) = self.writes[slot].try_lock() else {
                continue;
            };
            let Ok(_readers) = self.readers[slot].try_write() else {
                continue;
            };
            self.storage.purge(&self.root, &id).await?;
            sqlx::query("DELETE FROM transfers WHERE id = ?")
                .bind(id)
                .execute(&self.db)
                .await?;
        }
        Ok(())
    }

    pub async fn reconcile(&self, scrub: bool) -> anyhow_result::Result<()> {
        self.reap().await?;
        let transfers: Vec<Transfer> =
            sqlx::query_as("SELECT id, manifest, expires, complete, share_hash FROM transfers")
                .fetch_all(&self.db)
                .await?;
        for transfer in transfers {
            let manifest: Manifest = serde_json::from_str(&transfer.manifest)?;
            let dir = self.dir(&transfer.id);
            let confirmed: Vec<i64> =
                sqlx::query_scalar("SELECT idx FROM chunks WHERE transfer_id = ?")
                    .bind(&transfer.id)
                    .fetch_all(&self.db)
                    .await?;
            let mut keep = std::collections::HashSet::new();
            for index in confirmed {
                let index_usize = index as usize;
                let size = self
                    .storage
                    .size(&self.root, &transfer.id, index_usize)
                    .await?;
                let mut valid = size.is_some() && size == manifest.chunk_len(index_usize);
                if scrub && valid {
                    let mut hash = Sha256::new();
                    let mut stream = self
                        .storage
                        .read(dir.clone(), &transfer.id, index_usize, 0..size.unwrap())
                        .await?;
                    while let Some(bytes) = stream.try_next().await? {
                        hash.update(bytes);
                    }
                    valid = hex::encode(hash.finalize()) == manifest.hashes[index_usize];
                }
                if valid {
                    keep.insert(index.to_string());
                } else {
                    let mut tx = self.db.begin().await?;
                    sqlx::query("DELETE FROM chunks WHERE transfer_id = ? AND idx = ?")
                        .bind(&transfer.id)
                        .bind(index)
                        .execute(&mut *tx)
                        .await?;
                    sqlx::query(
                        "UPDATE transfers SET complete = 0, share_hash = NULL WHERE id = ?",
                    )
                    .bind(&transfer.id)
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    tracing::warn!(id = %transfer.id, index, "invalid checkpoint removed");
                }
            }
            let mut entries = match fs::read_dir(dir).await {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            while let Some(entry) = entries.next_entry().await? {
                if !keep.contains(&entry.file_name().to_string_lossy().into_owned()) {
                    fs::remove_file(entry.path()).await?;
                }
            }
        }
        Ok(())
    }

    pub async fn reserve(&self, id: &str, owner_hash: String, manifest: &Manifest) -> Result<i64> {
        let expires = now() + (manifest.hours * 3600) as i64;
        let manifest_json = serde_json::to_string(manifest).map_err(error::internal)?;
        let result = sqlx::query(
            "
            INSERT INTO transfers (id, owner_hash, manifest, size, expires)
            SELECT ?, ?, ?, ?, ?
            WHERE (SELECT coalesce(sum(size), 0) FROM transfers) <= ?
              AND (SELECT count(*) FROM transfers) < ?
        ",
        )
        .bind(id)
        .bind(owner_hash)
        .bind(manifest_json)
        .bind(manifest.size as i64)
        .bind(expires)
        .bind(self.quota.saturating_sub(manifest.size) as i64)
        .bind(self.max_transfers)
        .execute(&self.db)
        .await
        .map_err(error::internal)?;
        if result.rows_affected() == 0 {
            return Err(ApiError(
                StatusCode::INSUFFICIENT_STORAGE,
                "Transfer storage quota reached",
            ));
        }
        Ok(expires)
    }
}

pub mod anyhow_result {
    pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
}
