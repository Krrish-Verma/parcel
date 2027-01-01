use crate::store::{anyhow_result::Result, sync_dir};
use axum::body::Bytes;
use clap::Args;
use futures_util::{Stream, StreamExt, TryStreamExt};
use object_store::{
    GetOptions, GetRange, ObjectStore, aws::AmazonS3Builder, path::Path as ObjectPath,
};
use std::{
    io,
    ops::Range,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt},
};

pub type ChunkStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

#[derive(Args)]
pub struct StorageArgs {
    #[arg(long, env = "PARCEL_S3_BUCKET")]
    s3_bucket: Option<String>,
    #[arg(long, env = "PARCEL_S3_ENDPOINT", requires = "s3_bucket")]
    s3_endpoint: Option<url::Url>,
    #[arg(long, env = "PARCEL_S3_PREFIX", requires = "s3_bucket")]
    s3_prefix: Option<String>,
    #[arg(long, env = "PARCEL_S3_REGION", default_value = "auto")]
    s3_region: String,
    #[arg(long, env = "PARCEL_S3_ALLOW_HTTP", default_value_t = false)]
    s3_allow_http: bool,
}

pub enum Storage {
    Local,
    Object {
        client: Arc<dyn ObjectStore>,
        prefix: String,
        identity: String,
    },
}

impl Storage {
    pub fn from_args(args: StorageArgs) -> Result<Self> {
        let Some(bucket) = args.s3_bucket else {
            return Ok(Self::Local);
        };
        let endpoint = args
            .s3_endpoint
            .ok_or("Set PARCEL_S3_ENDPOINT for the object store")?;
        let prefix = args
            .s3_prefix
            .ok_or("Set PARCEL_S3_PREFIX to a unique path for this deployment")?;
        if !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || !matches!(endpoint.scheme(), "https" | "http")
            || prefix.is_empty()
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("Use a plain S3 endpoint URL and an alphanumeric storage prefix (hyphens and underscores allowed)".into());
        }
        let client = AmazonS3Builder::from_env()
            .with_bucket_name(&bucket)
            .with_region(args.s3_region)
            .with_endpoint(endpoint.as_str())
            .with_allow_http(args.s3_allow_http)
            .with_virtual_hosted_style_request(false)
            .build()?;
        Ok(Self::Object {
            client: Arc::new(client),
            identity: format!("s3:{endpoint}:{bucket}:{prefix}"),
            prefix,
        })
    }

    pub fn identity(&self) -> &str {
        match self {
            Self::Local => "local",
            Self::Object { identity, .. } => identity,
        }
    }

    pub async fn commit(&self, root: &Path, id: &str, index: usize, staging: &Path) -> Result<()> {
        match self {
            Self::Local => {
                let dir = root.join(id);
                fs::rename(staging, dir.join(index.to_string())).await?;
                sync_dir(&dir).await?;
                sync_dir(root).await?;
            }
            Self::Object { client, prefix, .. } => {
                let key = ObjectPath::from(format!("{prefix}/{id}/{index}"));
                // The staging file has already passed the manifest check and is at most one chunk.
                client.put(&key, fs::read(staging).await?.into()).await?;
            }
        }
        Ok(())
    }

    pub async fn size(&self, root: &Path, id: &str, index: usize) -> Result<Option<u64>> {
        match self {
            Self::Local => match fs::metadata(root.join(id).join(index.to_string())).await {
                Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
                Ok(_) => Ok(None),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.into()),
            },
            Self::Object { client, prefix, .. } => {
                let key = ObjectPath::from(format!("{prefix}/{id}/{index}"));
                match client.head(&key).await {
                    Ok(metadata) => Ok(Some(metadata.size)),
                    Err(object_store::Error::NotFound { .. }) => Ok(None),
                    Err(error) => Err(error.into()),
                }
            }
        }
    }

    pub async fn read(
        &self,
        dir: PathBuf,
        id: &str,
        index: usize,
        range: Range<u64>,
    ) -> io::Result<ChunkStream> {
        match self {
            Self::Local => {
                let mut file = fs::File::open(dir.join(index.to_string())).await?;
                file.seek(io::SeekFrom::Start(range.start)).await?;
                let mut remaining = range.end - range.start;
                let stream = async_stream::try_stream! {
                    while remaining > 0 {
                        let mut buffer = vec![0; remaining.min(64 * 1024) as usize];
                        file.read_exact(&mut buffer).await?;
                        remaining -= buffer.len() as u64;
                        yield Bytes::from(buffer);
                    }
                };
                Ok(Box::pin(stream))
            }
            Self::Object { client, prefix, .. } => {
                let key = ObjectPath::from(format!("{prefix}/{id}/{index}"));
                let response = client
                    .get_opts(
                        &key,
                        GetOptions {
                            range: Some(GetRange::Bounded(range)),
                            ..GetOptions::default()
                        },
                    )
                    .await
                    .map_err(io::Error::other)?;
                Ok(Box::pin(response.into_stream().map_err(io::Error::other)))
            }
        }
    }

    pub async fn purge(&self, root: &Path, id: &str) -> Result<()> {
        if let Self::Object { client, prefix, .. } = self {
            let prefix = ObjectPath::from(format!("{prefix}/{id}"));
            let keys = client.list(Some(&prefix)).map_ok(|object| object.location);
            let mut deletions = client.delete_stream(keys.boxed());
            while let Some(result) = deletions.next().await {
                match result {
                    Ok(_) | Err(object_store::Error::NotFound { .. }) => (),
                    Err(error) => return Err(error.into()),
                }
            }
        }
        match fs::remove_dir_all(root.join(id)).await {
            Ok(()) => sync_dir(root).await?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
}
