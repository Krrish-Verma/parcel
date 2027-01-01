use crate::{
    error::{self, ApiError, Result},
    protocol::{CHUNK_SIZE, Created, Details, EXPIRATIONS, MAX_CHUNKS, Manifest, Share, Status},
    store::{State, random, stripe, token_hash},
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, State as ExtractState},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::{io, path::PathBuf, sync::atomic::Ordering::Relaxed, time::Duration};
use tokio::{fs, io::AsyncWriteExt};
use tower_http::{
    services::{ServeDir, ServeFile},
    set_header::SetResponseHeaderLayer,
};

pub fn router(state: State, frontend: PathBuf) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/config", get(config))
        .route("/transfers", post(create))
        .route("/transfers/{id}", get(status).delete(delete_transfer))
        .route("/transfers/{id}/chunks/{index}", put(upload))
        .route("/transfers/{id}/share", post(share).delete(revoke))
        .route("/shares/{token}", get(details))
        .route("/shares/{token}/download", get(download))
        .route("/metrics", get(metrics))
        .fallback(|| async { error::MISSING })
        .layer(DefaultBodyLimit::max(1200 * 1024))
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ));
    Router::new()
        .nest("/api", api)
        .route_service("/s/{token}", ServeFile::new(frontend.join("index.html")))
        .fallback_service(
            ServeDir::new(&frontend).not_found_service(ServeFile::new(frontend.join("index.html"))),
        )
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .with_state(state)
}

async fn health(ExtractState(state): ExtractState<State>) -> Result<&'static str> {
    sqlx::query("SELECT 1")
        .execute(&state.0.db)
        .await
        .map_err(error::internal)?;
    Ok("ok\n")
}

async fn config(ExtractState(state): ExtractState<State>) -> impl IntoResponse {
    let max_file_bytes = state
        .0
        .max_file
        .min(state.0.quota)
        .min(CHUNK_SIZE * MAX_CHUNKS);
    Json(serde_json::json!({
        "max_file_bytes": max_file_bytes,
        "chunk_bytes": CHUNK_SIZE,
        "expiration_hours": EXPIRATIONS,
    }))
}

fn staging_error(error: io::Error) -> ApiError {
    if error.kind() == io::ErrorKind::StorageFull {
        return ApiError(StatusCode::INSUFFICIENT_STORAGE, "Parcel storage is full");
    }
    error::internal(error)
}

async fn create(
    ExtractState(state): ExtractState<State>,
    Json(manifest): Json<Manifest>,
) -> Result<(StatusCode, Json<Created>)> {
    let store = &state.0;
    if !manifest.valid(store.max_file.min(store.quota)) {
        return Err(error::INVALID);
    }
    if !store.create_limit.lock().await.take() {
        return Err(error::BUSY);
    }
    let id = random::<16>()?;
    let owner_token = random::<32>()?;
    let expires = store
        .reserve(&id, token_hash(&owner_token), &manifest)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(Created {
            status: Status {
                id,
                content_id: manifest.content_id(),
                confirmed: vec![],
                confirmed_bytes: 0,
                expires,
                complete: false,
                sharing: false,
            },
            owner_token,
        }),
    ))
}

async fn status(
    ExtractState(state): ExtractState<State>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Status>> {
    let store = &state.0;
    store.owner(&id, &headers).await?;
    let _guard = store.writes[stripe(&id)].lock().await;
    let transfer = store.owner(&id, &headers).await?;
    Ok(Json(store.status(&transfer).await?))
}

struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let path = self.0.clone();
        tokio::spawn(async move {
            if let Err(error) = fs::remove_file(path).await
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "could not remove staging file");
            }
        });
    }
}

async fn stage(body: Body, path: &PathBuf, length: u64, expected: &str) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(staging_error)?;
    let mut stream = body.into_data_stream();
    let mut hash = Sha256::new();
    let mut written = 0;
    while let Some(frame) = stream.next().await {
        let data = frame.map_err(|_| error::INVALID)?;
        written += data.len() as u64;
        if written > length {
            return Err(error::INVALID);
        }
        hash.update(&data);
        file.write_all(&data).await.map_err(staging_error)?;
    }
    if written != length {
        return Err(error::INVALID);
    }
    if hex::encode(hash.finalize()) != expected {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Chunk digest does not match",
        ));
    }
    file.sync_all().await.map_err(staging_error)?;
    Ok(())
}

async fn upload(
    ExtractState(state): ExtractState<State>,
    Path((id, index)): Path<(String, usize)>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode> {
    let store = &state.0;
    let transfer = store.owner(&id, &headers).await?;
    let manifest = transfer.manifest()?;
    let length = manifest.chunk_len(index).ok_or(error::INVALID)?;
    let _permit = store.uploads.try_acquire().map_err(|_| error::BUSY)?;
    let slot = stripe(&id);
    let _lease = store.readers[slot].read().await;
    {
        let _guard = store.writes[slot].lock().await;
        store.owner(&id, &headers).await?;
        if confirmed(&state, &id, index).await? {
            store.retries.fetch_add(1, Relaxed);
            return Ok(StatusCode::NO_CONTENT);
        }
        match fs::create_dir(store.dir(&id)).await {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error::internal(error)),
        }
    }
    let staging = Staging(store.dir(&id).join(format!(".part-{}", random::<16>()?)));
    let outcome = tokio::time::timeout(
        Duration::from_secs(180),
        stage(body, &staging.0, length, &manifest.hashes[index]),
    )
    .await
    .unwrap_or(Err(ApiError(
        StatusCode::REQUEST_TIMEOUT,
        "Chunk upload timed out",
    )));
    if let Err(error) = outcome {
        store.rejected.fetch_add(1, Relaxed);
        return Err(error);
    }
    let _guard = store.writes[slot].lock().await;
    store.owner(&id, &headers).await?;
    if confirmed(&state, &id, index).await? {
        store.retries.fetch_add(1, Relaxed);
        return Ok(StatusCode::NO_CONTENT);
    }

    // Commit the SQLite checkpoint only after the chunk and its directory entries are durable.
    store
        .storage
        .commit(&store.root, &id, index, &staging.0)
        .await
        .map_err(error::internal)?;
    sqlx::query("INSERT INTO chunks (transfer_id, idx) VALUES (?, ?)")
        .bind(&id)
        .bind(index as i64)
        .execute(&store.db)
        .await
        .map_err(error::internal)?;
    store.accepted.fetch_add(length, Relaxed);
    Ok(StatusCode::NO_CONTENT)
}

async fn confirmed(state: &State, id: &str, index: usize) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM chunks WHERE transfer_id = ? AND idx = ?)")
        .bind(id)
        .bind(index as i64)
        .fetch_one(&state.0.db)
        .await
        .map_err(error::internal)
}

async fn share(
    ExtractState(state): ExtractState<State>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Share>> {
    let store = &state.0;
    store.owner(&id, &headers).await?;
    let _guard = store.writes[stripe(&id)].lock().await;
    let transfer = store.owner(&id, &headers).await?;
    let manifest = transfer.manifest()?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM chunks WHERE transfer_id = ?")
        .bind(&id)
        .fetch_one(&store.db)
        .await
        .map_err(error::internal)?;
    if count as usize != manifest.hashes.len() {
        return Err(error::CONFLICT);
    }
    let token = random::<32>()?;
    sqlx::query("UPDATE transfers SET complete = 1, share_hash = ? WHERE id = ?")
        .bind(token_hash(&token))
        .bind(id)
        .execute(&store.db)
        .await
        .map_err(error::internal)?;
    Ok(Json(Share { token }))
}

async fn revoke(
    ExtractState(state): ExtractState<State>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode> {
    let store = &state.0;
    store.owner(&id, &headers).await?;
    let _guard = store.writes[stripe(&id)].lock().await;
    store.owner(&id, &headers).await?;
    sqlx::query("UPDATE transfers SET share_hash = NULL WHERE id = ?")
        .bind(id)
        .execute(&store.db)
        .await
        .map_err(error::internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_transfer(
    ExtractState(state): ExtractState<State>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode> {
    let store = &state.0;
    store.owner(&id, &headers).await?;
    let _guard = store.writes[stripe(&id)].lock().await;
    store.owner(&id, &headers).await?;
    sqlx::query("UPDATE transfers SET deleted = 1, share_hash = NULL WHERE id = ?")
        .bind(id)
        .execute(&store.db)
        .await
        .map_err(error::internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn details(
    ExtractState(state): ExtractState<State>,
    Path(token): Path<String>,
) -> Result<Json<Details>> {
    let transfer = state.0.shared(&token).await?;
    let manifest = transfer.manifest()?;
    Ok(Json(Details {
        filename: manifest.filename,
        size: manifest.size,
        expires: transfer.expires,
    }))
}

fn byte_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    let number = |text: &str| {
        text.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| text.parse::<u64>().ok())
            .flatten()
    };
    if start.is_empty() {
        let suffix = number(end)?;
        return (size > 0 && suffix > 0).then(|| (size.saturating_sub(suffix), size));
    }
    let start = number(start)?;
    let end = if end.is_empty() {
        size
    } else {
        number(end)?.saturating_add(1).min(size)
    };
    (start < end).then_some((start, end))
}

fn attachment(filename: &str) -> String {
    let fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for byte in filename.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(encoded, "%{byte:02X}").expect("writing to a string succeeds");
        }
    }
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

async fn download(
    ExtractState(state): ExtractState<State>,
    Path(token): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let store = state.0.clone();
    let candidate = store.shared(&token).await?;
    let slot = stripe(&candidate.id);
    let lease = store.readers[slot].clone().read_owned().await;
    let transfer = store.shared(&token).await?;
    if transfer.id != candidate.id {
        return Err(error::MISSING);
    }
    let manifest = transfer.manifest()?;
    let size = manifest.size;
    let etag = format!("\"{}\"", manifest.content_id());
    let range = headers.get(header::RANGE).filter(|_| {
        headers
            .get(header::IF_RANGE)
            .is_none_or(|value| value.as_bytes() == etag.as_bytes())
    });
    let (start, end, code) = match range {
        Some(value) => match value
            .to_str()
            .ok()
            .and_then(|value| byte_range(value, size))
        {
            Some((start, end)) => (start, end, StatusCode::PARTIAL_CONTENT),
            None => {
                return Ok((
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{size}"))],
                )
                    .into_response());
            }
        },
        None => (0, size, StatusCode::OK),
    };

    let mut response = Response::builder()
        .status(code)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, end - start)
        .header(header::ETAG, etag)
        .header(header::CONTENT_DISPOSITION, attachment(&manifest.filename));
    if code == StatusCode::PARTIAL_CONTENT {
        response = response.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{size}", end - 1),
        );
    }
    let body = if method == Method::HEAD || start == end {
        Body::empty()
    } else {
        // Own the lease and permit for the lifetime of the response, including client backpressure.
        let permit = store
            .downloads
            .clone()
            .try_acquire_owned()
            .map_err(|_| error::BUSY)?;
        let dir = store.dir(&transfer.id);
        let stream = async_stream::try_stream! {
            let _lease = lease;
            let _permit = permit;
            let mut position = start;
            while position < end {
                let index = (position / CHUNK_SIZE) as usize;
                let offset = position % CHUNK_SIZE;
                let length = (end - position).min(CHUNK_SIZE - offset);
                let mut chunks = store.storage.read(dir.clone(), &transfer.id, index, offset..offset + length).await?;
                let mut remaining = length;
                while let Some(data) = chunks.next().await {
                    let data = data?;
                    let count = data.len() as u64;
                    if count > remaining {
                        Err(io::Error::new(io::ErrorKind::InvalidData, "storage exceeded requested range"))?;
                    }
                    remaining -= count;
                    store.downloaded.fetch_add(count, Relaxed);
                    yield data;
                }
                if remaining != 0 {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete storage response"))?;
                }
                position += length;
            }
        };
        Body::from_stream(stream.map(|item: io::Result<Bytes>| item))
    };
    response.body(body).map_err(error::internal)
}

async fn metrics(ExtractState(state): ExtractState<State>) -> impl IntoResponse {
    let store = &state.0;
    let mut output = String::new();
    for (name, value) in [
        ("upload_confirmed_bytes", store.accepted.load(Relaxed)),
        ("upload_duplicate_chunks", store.retries.load(Relaxed)),
        ("upload_rejected_chunks", store.rejected.load(Relaxed)),
        ("download_streamed_bytes", store.downloaded.load(Relaxed)),
    ] {
        use std::fmt::Write;
        writeln!(
            output,
            "# TYPE parcel_{name}_total counter\nparcel_{name}_total {value}"
        )
        .expect("writing to string succeeds");
    }
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        output,
    )
}
