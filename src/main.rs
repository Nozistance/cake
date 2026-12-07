mod bot;
mod tg;
mod ytdlp;

use anyhow::{Context, Result};
use axum::{Router, body::Bytes, extract::State, http::StatusCode};
use serde_json::Value;
use std::{env, fs, path::Path, sync::Arc};

fn env_or(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// Empties the download directory, as the Clojure version does on startup.
fn clear_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        let _ = if p.is_dir() {
            fs::remove_dir_all(&p)
        } else {
            fs::remove_file(&p)
        };
    }
    Ok(())
}

async fn receive(State(app): State<Arc<bot::App>>, body: Bytes) -> StatusCode {
    match serde_json::from_slice::<Value>(&body) {
        Ok(update) => {
            tracing::info!(id = %update["update_id"], "Update");
            tokio::spawn(bot::dispatch(app, update));
            StatusCode::OK
        }
        Err(_) => StatusCode::BAD_REQUEST,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let level = env_or("LOG_LEVEL", "info")
        .parse::<tracing::Level>()
        .unwrap_or(tracing::Level::INFO);
    tracing_subscriber::fmt().with_max_level(level).init();

    let token = env::var("BOT_TOKEN").context("BOT_TOKEN is not set")?;
    let file_dir_s = env_or("FILE_DIR", "/assets");
    let file_dir = Path::new(&file_dir_s).to_path_buf();
    let remote_dir = Path::new(&env_or("REMOTE_FILE_DIR", &file_dir_s)).to_path_buf();
    let local_files = env_or("LOCAL_FILES", "true") == "true";
    let limit_kb: u64 = env_or("FILE_LIMIT_KB", "2097152")
        .parse()
        .context("FILE_LIMIT_KB")?;
    let port: u16 = env_or("PORT", "3000").parse().context("PORT")?;
    let webhook = env_or("WEBHOOK_URL", "https://cake.tryzub.ru");
    let api = env_or("TELEGRAM_API_URL", "https://api.telegram.org/bot");
    let dl = ytdlp::Dl::new(
        env_or("PYTHON_BIN", "/opt/venv/bin/python3"),
        env_or("YTDLP_SCRIPT", "python/ytdlp.py").into(),
    )?;
    let ym = match (env::var("YM_PROXY_URL"), env::var("YM_PROXY_SECRET")) {
        (Ok(url), Ok(secret)) if !url.is_empty() && !secret.is_empty() => Some((url, secret)),
        _ => None,
    };
    if ym.is_none() {
        tracing::info!("YM_PROXY_URL not set, Spotify audio comes from spotdl → yt-dlp");
    }

    tracing::info!(dir = %file_dir_s, "Clearing leftover files");
    clear_dir(&file_dir)?;

    let tg = tg::Tg::new(&api, &token, local_files, file_dir.clone(), remote_dir);
    let app = Arc::new(bot::App::new(tg.clone(), dl, file_dir, limit_kb * 1024, ym));

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    tracing::info!(port, "Starting server");
    let router = Router::new().fallback(receive).with_state(app);
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    tracing::info!(webhook = %webhook, tg_api = %api, local_files, "Setting webhook");
    if let Err(e) = tg.set_webhook(&webhook).await {
        tracing::warn!(error = %e, "Webhook not set, continuing");
    }

    server.await??;
    Ok(())
}
