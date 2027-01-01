use crate::{
    protocol::{CHUNK_SIZE, Created, MAX_CHUNKS, Manifest, Share, Status, is_hex},
    store::anyhow_result::Result,
};
use clap::Args;
use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::{Client, Url, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};

#[derive(Args)]
pub struct Upload {
    pub file: PathBuf,
    #[arg(long, env = "PARCEL_URL", default_value = "http://127.0.0.1:3000")]
    pub server: Url,
    #[arg(long, default_value_t = 24)]
    pub hours: u64,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=16))]
    pub parallel: u8,
    #[arg(
        long,
        help = "Adjust concurrency up to --parallel using observed goodput and retries"
    )]
    pub adaptive: bool,
    #[arg(long)]
    pub state: Option<PathBuf>,
}

#[derive(Args)]
pub struct Download {
    pub link: Url,
    #[arg(short, long)]
    pub output: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Session {
    server: Url,
    id: String,
    content_id: String,
    owner_token: String,
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(45))
        .build()?)
}

fn check_url(url: &Url) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Use an HTTP or HTTPS Parcel URL without embedded credentials".into());
    }
    Ok(())
}

fn private_file(path: &Path, new: bool) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).truncate(false);
    if new {
        options.create_new(true);
    } else {
        options.create(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

async fn fingerprint(path: &Path, hours: u64) -> Result<Manifest> {
    let mut file = fs::File::open(path).await?;
    let metadata = file.metadata().await?;
    let size = metadata.len();
    if !metadata.is_file() || size.div_ceil(CHUNK_SIZE) > MAX_CHUNKS {
        return Err("Select a regular file within the Parcel protocol size limit".into());
    }
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("A UTF-8 filename is required")?;
    let mut hashes = Vec::new();
    let mut remaining = size;
    let mut buf = vec![0; CHUNK_SIZE as usize];
    while remaining > 0 {
        let length = remaining.min(CHUNK_SIZE) as usize;
        file.read_exact(&mut buf[..length]).await?;
        hashes.push(hex::encode(Sha256::digest(&buf[..length])));
        remaining -= length as u64;
    }
    let manifest = Manifest {
        filename: filename.into(),
        size,
        hashes,
        hours,
    };
    Ok(manifest)
}

pub async fn upload(args: Upload) -> Result<()> {
    check_url(&args.server)?;
    let http = client()?;
    let manifest = fingerprint(&args.file, args.hours).await?;
    if !manifest.valid(u64::MAX) {
        return Err("Invalid file name or expiration (use 1, 24, or 72 hours)".into());
    }
    let content_id = manifest.content_id();
    let state_path = args
        .state
        .unwrap_or_else(|| sibling(&args.file, ".parcel-upload"));
    let lock = private_file(&sibling(&state_path, ".lock"), false)?;
    lock.try_lock()?;
    let base = args.server.join("/api/transfers")?;
    let (session, status) = match fs::read(&state_path).await {
        Ok(bytes) => {
            let session: Session = serde_json::from_slice(&bytes)?;
            if session.content_id != content_id
                || session.server != args.server
                || !is_hex(&session.id, 32)
            {
                return Err("Saved session belongs to a different file or server; specify another --state path".into());
            }
            let url = args
                .server
                .join(&format!("/api/transfers/{}", session.id))?;
            let status: Status = http
                .get(url)
                .bearer_auth(&session.owner_token)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if status.content_id != content_id {
                return Err("Server checkpoint belongs to another file".into());
            }
            (session, status)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let created: Created = http
                .post(base)
                .json(&manifest)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let session = Session {
                server: args.server.clone(),
                id: created.status.id.clone(),
                content_id,
                owner_token: created.owner_token,
            };
            let temporary = sibling(
                &state_path,
                &format!(
                    ".{}",
                    crate::store::random::<8>()
                        .map_err(|_| "could not generate temporary filename")?
                ),
            );
            let mut file = fs::File::from_std(private_file(&temporary, true)?);
            file.write_all(&serde_json::to_vec(&session)?).await?;
            file.sync_all().await?;
            fs::rename(&temporary, &state_path).await?;
            (session, created.status)
        }
        Err(error) => return Err(error.into()),
    };
    let checkpoint: std::collections::HashSet<_> = status.confirmed.into_iter().collect();
    let missing = manifest
        .hashes
        .iter()
        .enumerate()
        .filter_map(|(i, _)| (!checkpoint.contains(&i)).then_some(i));
    let transfer = args
        .server
        .join(&format!("/api/transfers/{}/", session.id))?;
    eprintln!("Resuming with {} confirmed bytes", status.confirmed_bytes);
    let send = |index| {
        send_chunk(
            &http,
            &transfer,
            &session.owner_token,
            &args.file,
            &manifest,
            index,
        )
    };
    let limit = usize::from(args.parallel);
    if args.adaptive {
        let mut missing = missing.peekable();
        let mut concurrency = limit.min(2);
        let mut previous = 0.0;
        while missing.peek().is_some() {
            let start = Instant::now();
            let completed = stream::iter(missing.by_ref().take(concurrency))
                .map(send)
                .buffer_unordered(concurrency)
                .try_collect::<Vec<_>>()
                .await?;
            let bytes = completed.iter().map(|(size, _)| size).sum::<u64>();
            let speed = bytes as f64 / start.elapsed().as_secs_f64();
            if completed.iter().any(|(_, retried)| *retried) || speed < previous * 0.75 {
                concurrency = concurrency.saturating_sub(1).max(1);
            } else if previous == 0.0 || speed > previous * 1.10 {
                concurrency = (concurrency + 1).min(limit);
            }
            previous = speed;
        }
    } else {
        stream::iter(missing)
            .map(send)
            .buffer_unordered(limit)
            .try_collect::<Vec<_>>()
            .await?;
    }
    let share: Share = http
        .post(transfer.join("share")?)
        .bearer_auth(&session.owner_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    println!("{}", args.server.join(&format!("/s/{}", share.token))?);
    Ok(())
}

async fn send_chunk(
    http: &Client,
    transfer: &Url,
    token: &str,
    path: &Path,
    manifest: &Manifest,
    index: usize,
) -> Result<(u64, bool)> {
    let size = manifest.chunk_len(index).ok_or("Invalid chunk index")?;
    let mut file = fs::File::open(path).await?;
    file.seek(io::SeekFrom::Start(index as u64 * CHUNK_SIZE))
        .await?;
    let mut data = vec![0; size as usize];
    file.read_exact(&mut data).await?;
    if hex::encode(Sha256::digest(&data)) != manifest.hashes[index] {
        return Err("Source file changed during upload".into());
    }
    let data = axum::body::Bytes::from(data);
    let url = transfer.join(&format!("chunks/{index}"))?;
    for attempt in 0..5 {
        let outcome = http
            .put(url.clone())
            .bearer_auth(token)
            .body(data.clone())
            .send()
            .await;
        let transient = match &outcome {
            Ok(response) => {
                response.status().is_server_error() || response.status().as_u16() == 429
            }
            Err(error) => error.is_request() || error.is_timeout(),
        };
        if !transient || attempt == 4 {
            outcome?.error_for_status()?;
            return Ok((size, attempt > 0));
        }
        tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
    }
    unreachable!()
}

pub async fn download(args: Download) -> Result<()> {
    check_url(&args.link)?;
    let token = args
        .link
        .path()
        .strip_prefix("/s/")
        .filter(|token| is_hex(token, 64))
        .ok_or("Use a Parcel share link")?;
    let endpoint = args.link.join(&format!("/api/shares/{token}/download"))?;
    let http = client()?;
    let path = sibling(&args.output, ".parcel-part");
    let validator_path = sibling(&args.output, ".parcel-etag");
    let partial = private_file(&path, false)?;
    partial.try_lock()?;
    if fs::try_exists(&args.output).await? {
        return Err("Output already exists".into());
    }
    let mut file = fs::File::from_std(partial);
    let length = file.metadata().await?.len();
    let validator = match fs::read_to_string(&validator_path).await {
        Ok(value) => Some(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };

    let head = http
        .head(endpoint.clone())
        .send()
        .await?
        .error_for_status()?;
    let etag = head
        .headers()
        .get(header::ETAG)
        .ok_or("Missing download ETag")?
        .to_str()?;
    let size: u64 = head
        .headers()
        .get(header::CONTENT_LENGTH)
        .ok_or("Missing download length")?
        .to_str()?
        .parse()?;
    let mut offset = if validator.as_deref() == Some(etag) && length <= size {
        length
    } else {
        0
    };
    if offset < size {
        let mut request = http.get(endpoint);
        if offset > 0 {
            request = request
                .header(header::RANGE, format!("bytes={offset}-"))
                .header(header::IF_RANGE, etag);
        }
        let mut response = request.send().await?.error_for_status()?;
        if response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            != Some(etag)
        {
            return Err("Download changed during resume".into());
        }
        if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            let expected = format!("bytes {offset}-{}/{size}", size - 1);
            if response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                != Some(expected.as_str())
            {
                return Err("Server returned an unexpected byte range".into());
            }
        } else {
            offset = 0;
        }
        file.set_len(offset).await?;
        fs::write(&validator_path, etag).await?;
        file.seek(io::SeekFrom::Start(offset)).await?;
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() as u64 > size - offset {
                return Err("Download exceeded its advertised length".into());
            }
            file.write_all(&chunk).await?;
            offset += chunk.len() as u64;
        }
    }
    if offset != size {
        return Err("Download ended early; rerun the command to resume".into());
    }
    file.set_len(size).await?;
    file.sync_all().await?;
    let downloaded = fingerprint(&path, 1).await?;
    if format!("\"{}\"", downloaded.content_id()) != etag {
        file.set_len(0).await?;
        file.sync_all().await?;
        return Err(
            "Downloaded bytes did not match the server manifest; restart the download".into(),
        );
    }
    fs::hard_link(&path, &args.output).await?;
    fs::remove_file(path).await?;
    if let Err(error) = fs::remove_file(validator_path).await
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error.into());
    }
    Ok(())
}
