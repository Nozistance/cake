use crate::{
    tg::Tg,
    ytdlp::{Dl, Progress},
};
use anyhow::{Result, anyhow};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    fs,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::mpsc, task::JoinHandle};

const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const BEST_FMT: &str = "bv*[vcodec^=avc1]+ba[ext=m4a]/bv*[ext=mp4]+ba/b[ext=mp4]/bv*+ba/b";
const START_TEXT: &str = "Бот для скачивания коротких глупеньких видосов с\nYT (Shorts), TikTok, Instagram Reels, Facebook, etc.\nПросто кинь сюда ссылку, чтобы получить видос 🙌";

// Mirrors :quality and :quality-dict in config/parameters.edn. Label "%.2f" gets the size in MB.
const QUALITY: [(&str, &str, &str); 4] = [
    (
        "worst",
        "worstvideo[vcodec^=avc1]+worstaudio[ext=m4a]/worstvideo[ext=mp4]+worstaudio[ext=m4a]/worst",
        "Плохое (%.2f MB)",
    ),
    (
        "medium",
        "bestvideo[height<=720][vcodec^=avc1]+bestaudio[ext=m4a]/bestvideo[height<=720][ext=mp4]+bestaudio[ext=m4a]/best[height<=720]",
        "Хорошее (А больше и не надо) (%.2f MB)",
    ),
    (
        "best",
        "bestvideo[vcodec^=avc1]+bestaudio[ext=m4a]/bestvideo[ext=mp4]+bestaudio[ext=m4a]/best",
        "Лучшее (%.2f MB)",
    ),
    (
        "audio",
        "bestaudio[ext=m4a]/bestaudio/best",
        "Только аудио (%.2f MB)",
    ),
];

fn quality_sel(key: &str) -> Option<&'static str> {
    QUALITY
        .iter()
        .find(|(k, _, _)| *k == key)
        .map(|(_, sel, _)| *sel)
}

fn selectors_json() -> Value {
    Value::Object(
        QUALITY
            .iter()
            .map(|(k, sel, _)| (k.to_string(), json!(sel)))
            .collect::<Map<_, _>>(),
    )
}

pub struct App {
    pub tg: Tg,
    pub dl: Dl,
    file_dir: PathBuf,
    /// Max file size in bytes (FILE_LIMIT_KB * 1024).
    limit: u64,
    cache: Mutex<HashMap<String, (Instant, String)>>,
}

impl App {
    pub fn new(tg: Tg, dl: Dl, file_dir: PathBuf, limit: u64) -> Self {
        Self {
            tg,
            dl,
            file_dir,
            limit,
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn req_dir(&self) -> Result<PathBuf> {
        let d = self.file_dir.join(nanos());
        fs::create_dir_all(&d)?;
        Ok(d)
    }

    fn cache_put(&self, code: String, info: String) {
        let now = Instant::now();
        let mut m = self.cache.lock().unwrap();
        m.retain(|_, (t, _)| now.duration_since(*t) < CACHE_TTL);
        m.insert(code, (now, info));
    }

    /// Takes the entry out of the cache, so a callback can only be used once.
    fn cache_take(&self, code: &str) -> Option<String> {
        let (t, v) = self.cache.lock().unwrap().remove(code)?;
        (t.elapsed() < CACHE_TTL).then_some(v)
    }
}

fn nanos() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_string()
}

fn mb(bytes: f64) -> f64 {
    bytes / 1048576.0
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Youtube,
    Instagram,
    Generic,
}

fn classify(text: &str) -> Option<Kind> {
    // java.net.URI rejected spaces and other raw characters; url::Url is more lenient, so reject whitespace here.
    if text.chars().any(char::is_whitespace) {
        return None;
    }
    let host = url::Url::parse(text).ok()?.host_str()?.to_lowercase();
    // Spotify is not supported; this falls through to the "strange link" reply.
    if host.contains("spotify") {
        return None;
    }
    Some(
        if host.contains("youtube.com") || host.contains("youtu.be") {
            Kind::Youtube
        } else if host.contains("instagram") {
            Kind::Instagram
        } else {
            Kind::Generic
        },
    )
}

fn chat_id(msg: &Value) -> Result<i64> {
    msg["chat"]["id"]
        .as_i64()
        .ok_or_else(|| anyhow!("message has no chat id"))
}

fn reply_options(msg: &Value) -> Value {
    json!({
        "disable_notification": true,
        "reply_parameters": {
            "quote_parse_mode": "HTML",
            "chat_id": msg["chat"]["id"],
            "message_id": msg["message_id"],
            "quote": msg["text"],
        }
    })
}

/// Routes one Telegram update. Mirrors cake.telegram.handlers order: /start, callback, message.
pub async fn dispatch(app: Arc<App>, update: Value) {
    let res = if is_start(&update) {
        start(&app, &update["message"]).await
    } else if let Some(cq) = update.get("callback_query") {
        callback(&app, cq).await
    } else if let Some(msg) = update.get("message") {
        message(&app, msg).await
    } else {
        Ok(())
    };
    if let Err(e) = res {
        tracing::error!(error = %e, "Dispatch crashed");
    }
}

fn is_start(update: &Value) -> bool {
    update["message"]["text"]
        .as_str()
        .and_then(|t| t.split_whitespace().next())
        .and_then(|w| w.split('@').next())
        == Some("/start")
}

async fn start(app: &App, msg: &Value) -> Result<()> {
    app.tg
        .send_text(chat_id(msg)?, json!({}), START_TEXT)
        .await?;
    Ok(())
}

async fn message(app: &App, msg: &Value) -> Result<()> {
    let chat = chat_id(msg)?;
    let opts = reply_options(msg);
    let text = msg["text"].as_str();
    let (Some(url), Some(kind)) = (text, text.and_then(classify)) else {
        app.tg
            .send_text(chat, opts, "Странная ссылка какая-то. Давай другую")
            .await?;
        return Ok(());
    };
    tracing::info!(id = %msg["message_id"], uri = url, ?kind, "Handling");
    if kind == Kind::Instagram {
        app.tg.send_text(chat, opts.clone(), "С инстой не всегда выходит. Иногда там возрастные ограничения, иногда — приватный аккаунт. Просто предупреждаю").await?;
    }
    let sent = app
        .tg
        .send_text(chat, opts.clone(), "Погодь, ищу видос...")
        .await?;
    let mid = sent["result"]["message_id"].as_i64().unwrap_or_default();
    let res = match kind {
        Kind::Youtube => youtube(app, chat, mid, url).await,
        Kind::Instagram | Kind::Generic => generic(app, chat, mid, url, &opts).await,
    };
    if let Err(e) = res {
        notify_fail(app, chat, mid, opts, &e).await;
    }
    Ok(())
}

async fn youtube(app: &App, chat: i64, mid: i64, url: &str) -> Result<()> {
    let info = app.dl.info(url).await?;
    let sizes = app.dl.sizes(&info, &selectors_json()).await?;
    let code = nanos();
    let mut rows = Vec::new();
    for (key, _, label) in QUALITY {
        let Some(size) = sizes[key].as_f64() else {
            continue;
        };
        if size > 0.0 && size < app.limit as f64 {
            let text = label.replace("%.2f", &format!("{:.2}", mb(size)));
            let data = json!({"quality": key, "code": code, "edit_id": mid}).to_string();
            rows.push(json!([{"text": text, "callback_data": data}]));
        }
    }
    tracing::info!(count = rows.len(), sizes = %sizes, "sizes result");
    app.cache_put(code, info);
    let markup = json!({"reply_markup": {"inline_keyboard": rows}});
    app.tg
        .edit_text(
            chat,
            mid,
            markup,
            "Выбери качество видоса :O\n\n*Для музыки или подкаста жми «Только аудио»",
        )
        .await?;
    Ok(())
}

async fn generic(app: &App, chat: i64, mid: i64, url: &str, opts: &Value) -> Result<()> {
    let dir = app.req_dir()?;
    let res = generic_inner(app, chat, mid, url, opts, &dir).await;
    let _ = fs::remove_dir_all(&dir);
    res
}

async fn generic_inner(
    app: &App,
    chat: i64,
    mid: i64,
    url: &str,
    opts: &Value,
    dir: &Path,
) -> Result<()> {
    let info = app.dl.info(url).await?;
    let sizes = app.dl.sizes(&info, &json!({"best": BEST_FMT})).await?;
    let size = sizes["best"].as_f64().unwrap_or(0.0);
    if size > 0.0 && size >= app.limit as f64 {
        return too_big(app, chat, mid, size).await;
    }
    let outtmpl = dir.join("%(id)s.%(ext)s").display().to_string();
    let reporter = Reporter::start(app.tg.clone(), chat, mid);
    let path = app
        .dl
        .download_info(&info, BEST_FMT, &outtmpl, Some(reporter.tx.clone()))
        .await;
    reporter.finish().await;
    let path = path?;
    let actual = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    tracing::info!(path = %path, size = actual, "downloaded");
    if actual > app.limit {
        return too_big(app, chat, mid, actual as f64).await;
    }
    app.tg.delete_text(chat, mid).await?;
    let resp = keep_action(
        &app.tg,
        chat,
        "upload_video",
        app.tg.send_video(chat, opts.clone(), Path::new(&path)),
    )
    .await?;
    tracing::info!(ok = %resp["ok"], "send-video response");
    Ok(())
}

async fn too_big(app: &App, chat: i64, mid: i64, bytes: f64) -> Result<()> {
    let text = format!(
        "Слишком большой видос: {:.1} ГБ, лимит {:.1} ГБ :(",
        mb(bytes) / 1024.0,
        mb(app.limit as f64) / 1024.0
    );
    app.tg.edit_text(chat, mid, json!({}), &text).await?;
    Ok(())
}

async fn callback(app: &App, cq: &Value) -> Result<()> {
    let chat = cq["from"]["id"]
        .as_i64()
        .ok_or_else(|| anyhow!("callback has no user id"))?;
    let data: Value = serde_json::from_str(cq["data"].as_str().unwrap_or("null"))?;
    let code = data["code"].as_str().unwrap_or_default().to_string();
    let mid = data["edit_id"].as_i64().unwrap_or_default();
    let quality = data["quality"].as_str().unwrap_or_default().to_string();

    let info = app.cache_take(&code);
    app.tg
        .answer_callback(cq["id"].as_str().unwrap_or_default())
        .await?;
    let Some(info) = info else {
        app.tg.delete_text(chat, mid).await?;
        app.tg
            .send_text(chat, json!({}), "Кинь ссылку заново, я потерял 0_o")
            .await?;
        return Ok(());
    };

    let dir = app.req_dir()?;
    let reporter = Reporter::start(app.tg.clone(), chat, mid);
    let res = fetch_selected(app, chat, mid, &quality, &info, &dir, reporter.tx.clone()).await;
    reporter.finish().await;
    if let Err(e) = res {
        notify_fail(app, chat, mid, json!({}), &e).await;
    }
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

async fn fetch_selected(
    app: &App,
    chat: i64,
    mid: i64,
    quality: &str,
    info: &str,
    dir: &Path,
    tx: Progress,
) -> Result<()> {
    app.tg
        .edit_text(chat, mid, json!({}), "Погоди, качаю…")
        .await?;
    if quality == "audio" {
        let outtmpl = format!("{}/%(title)s.%(ext)s", dir.display());
        let out = app.dl.audio_info(info, &outtmpl, Some(tx)).await?;
        let meta: Value = serde_json::from_str(info)?;
        let audio = PathBuf::from(out["audio"].as_str().unwrap_or_default());
        let thumb = out["thumb"].as_str().map(PathBuf::from);
        let mut opts = json!({});
        if let Some(d) = meta["duration"].as_f64() {
            opts["duration"] = json!(d as i64);
        }
        if let Some(t) = meta["track"].as_str().or(meta["title"].as_str()) {
            opts["title"] = json!(t);
        }
        if let Some(p) = meta["artist"]
            .as_str()
            .or(meta["uploader"].as_str())
            .or(meta["channel"].as_str())
        {
            opts["performer"] = json!(p);
        }
        app.tg.delete_text(chat, mid).await?;
        keep_action(
            &app.tg,
            chat,
            "upload_voice",
            app.tg.send_audio(chat, opts, &audio, thumb.as_deref()),
        )
        .await?;
    } else {
        let sel = quality_sel(quality).ok_or_else(|| anyhow!("unknown quality {quality:?}"))?;
        let outtmpl = format!("{}/%(id)s.%(ext)s", dir.display());
        let path = app.dl.download_info(info, sel, &outtmpl, Some(tx)).await?;
        app.tg.delete_text(chat, mid).await?;
        keep_action(
            &app.tg,
            chat,
            "upload_video",
            app.tg.send_video(chat, json!({}), Path::new(&path)),
        )
        .await?;
    }
    Ok(())
}

async fn notify_fail(app: &App, chat: i64, mid: i64, opts: Value, e: &anyhow::Error) {
    tracing::error!(error = %e, "Download failed");
    let msg = "Сорян, не вышло :(";
    if app
        .tg
        .edit_text(chat, mid, opts.clone(), msg)
        .await
        .is_err()
    {
        let _ = app.tg.send_text(chat, opts, msg).await;
    }
}

/// Sends a chat action now and every second while `body` runs. Mirrors keep-action!.
async fn keep_action<T>(
    tg: &Tg,
    chat: i64,
    action: &'static str,
    body: impl Future<Output = Result<T>>,
) -> Result<T> {
    let tg = tg.clone();
    let ticker = tokio::spawn(async move {
        loop {
            let _ = tg.chat_action(chat, action).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    let out = body.await;
    ticker.abort();
    out
}

/// Edits the status message with download progress, at most once per 2.5 s and only when the percentage changes.
struct Reporter {
    tx: Progress,
    task: JoinHandle<()>,
}

impl Reporter {
    fn start(tg: Tg, chat: i64, mid: i64) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<(u64, u64)>();
        let task = tokio::spawn(async move {
            let mut last: Option<(Instant, i64)> = None;
            while let Some((got, total)) = rx.recv().await {
                let pct = (got * 100).checked_div(total).map_or(-1, |p| p as i64);
                let now = Instant::now();
                let last_pct = last.map_or(-2, |(_, p)| p);
                let due =
                    last.is_none_or(|(t, _)| now.duration_since(t) >= Duration::from_millis(2500));
                if pct != last_pct && due {
                    last = Some((now, pct));
                    let text = if total > 0 {
                        format!(
                            "Погоди, качаю…   {pct}% ({:.1} / {:.1} MB)",
                            mb(got as f64),
                            mb(total as f64)
                        )
                    } else {
                        "Погоди, качаю…".to_string()
                    };
                    let _ = tg.edit_text(chat, mid, json!({}), &text).await;
                }
            }
        });
        Self { tx, task }
    }

    /// Closes the channel and waits for the last edit, so no progress edit lands after the caller moves on.
    async fn finish(self) {
        drop(self.tx);
        let _ = self.task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_links() {
        assert_eq!(classify("https://youtu.be/abc"), Some(Kind::Youtube));
        assert_eq!(
            classify("https://www.YouTube.com/shorts/x"),
            Some(Kind::Youtube)
        );
        assert_eq!(
            classify("https://www.instagram.com/reel/x"),
            Some(Kind::Instagram)
        );
        assert_eq!(
            classify("https://www.tiktok.com/@a/video/1"),
            Some(Kind::Generic)
        );
        assert_eq!(
            classify("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT?si=x"),
            None
        );
        assert_eq!(classify("youtube.com/x"), None);
        assert_eq!(classify("see https://youtu.be/x"), None);
    }

    #[test]
    fn start_command_ignores_bot_suffix() {
        assert!(is_start(
            &json!({"message": {"text": "/start@cake_bot hi"}})
        ));
        assert!(!is_start(&json!({"message": {"text": "/startx"}})));
    }

    #[test]
    fn quality_selectors_lookup() {
        assert_eq!(
            quality_sel("audio"),
            Some("bestaudio[ext=m4a]/bestaudio/best")
        );
        assert_eq!(quality_sel("nope"), None);
    }
}
