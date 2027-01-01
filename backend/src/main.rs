mod api;
mod cli;
mod error;
mod protocol;
mod storage;
mod store;

use clap::{Parser, Subcommand};
use std::{net::SocketAddr, path::PathBuf, time::Duration};
use store::{Store, anyhow_result::Result};

#[derive(Parser)]
#[command(version, about = "Resumable file transfers")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    Serve {
        #[arg(long, env = "PARCEL_BIND", default_value = "127.0.0.1:3000")]
        bind: SocketAddr,
        #[arg(long, env = "PARCEL_DATA", default_value = "parcel-data")]
        data: PathBuf,
        #[arg(long, env = "PARCEL_FRONTEND", default_value = "frontend/dist")]
        frontend: PathBuf,
        #[arg(long, env = "PARCEL_MAX_FILE", default_value_t = 16 * 1024 * 1024 * 1024)]
        max_file: u64,
        #[arg(long, env = "PARCEL_QUOTA", default_value_t = 64 * 1024 * 1024 * 1024)]
        quota: u64,
        #[arg(long, env = "PARCEL_MAX_TRANSFERS", default_value_t = 1024)]
        max_transfers: u32,
        #[arg(long, env = "PARCEL_CONCURRENCY", default_value_t = 16)]
        concurrency: usize,
        #[arg(long, env = "PARCEL_CREATES_PER_MINUTE", default_value_t = 60)]
        creates_per_minute: u32,
        #[arg(long, env = "PARCEL_SCRUB_ON_START")]
        scrub: bool,
        #[command(flatten)]
        storage: storage::StorageArgs,
    },
    Upload(cli::Upload),
    Download(cli::Download),
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "parcel=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let command = args.command.unwrap_or_else(|| {
        Args::parse_from(["parcel", "serve"])
            .command
            .expect("serve subcommand")
    });
    match command {
        Command::Serve {
            bind,
            data,
            frontend,
            max_file,
            quota,
            max_transfers,
            concurrency,
            creates_per_minute,
            scrub,
            storage,
        } => {
            if quota > i64::MAX as u64
                || max_transfers == 0
                || creates_per_minute == 0
                || !(1..=4096).contains(&concurrency)
            {
                return Err(
                    "Invalid storage quota, transfer limit, or concurrency (1–4096)".into(),
                );
            }
            std::fs::create_dir_all(&data)?;
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(data.join("parcel.lock"))?;
            lock.try_lock()?;
            let storage = storage::Storage::from_args(storage)?;
            let state = Store::open(
                data,
                max_file,
                quota,
                max_transfers,
                concurrency,
                creates_per_minute,
                storage,
            )
            .await?;
            state.0.reconcile(scrub).await?;
            let cleanup = state.0.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    if let Err(error) = cleanup.reap().await {
                        tracing::warn!(%error, "transfer cleanup failed");
                    }
                }
            });
            let listener = tokio::net::TcpListener::bind(bind).await?;
            tracing::info!(address = %listener.local_addr()?, "Parcel listening");
            axum::serve(listener, api::router(state, frontend))
                .with_graceful_shutdown(shutdown())
                .await?;
            drop(lock);
            Ok(())
        }
        Command::Upload(args) => cli::upload(args).await,
        Command::Download(args) => cli::download(args).await,
    }
}

async fn shutdown() {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => (),
                _ = terminate.recv() => (),
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
