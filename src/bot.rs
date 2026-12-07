use crate::{
    tg::Tg,
    ytdlp::{Dl, Progress},
};
use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    env, fs,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{process::Command, sync::mpsc, task::JoinHandle, time::timeout};

const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
// An album of ~10 tracks takes ~9 min at ~50 s per track; 30 min leaves room for slow ones.
const SPOTDL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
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
    Spotify,
    Generic,
}

fn classify(text: &str) -> Option<Kind> {
    // java.net.URI rejected spaces and other raw characters; url::Url is more lenient, so reject whitespace here.
    if text.chars().any(char::is_whitespace) {
        return None;
    }
    let host = url::Url::parse(text).ok()?.host_str()?.to_lowercase();
    Some(
        if host.contains("youtube.com") || host.contains("youtu.be") {
            Kind::Youtube
        } else if host.contains("instagram") {
            Kind::Instagram
        } else if host.contains("spotify") {
            Kind::Spotify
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
        Kind::Spotify => spotify(app, chat, mid, url, &opts).await,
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

/// Spotify track or album → spotdl finds each song on YouTube Music and saves it as mp3.
async fn spotify(app: &App, chat: i64, mid: i64, url: &str, opts: &Value) -> Result<()> {
    if !(url.contains("/track/") || url.contains("/album/")) {
        app.tg
            .edit_text(
                chat,
                mid,
                opts.clone(),
                "Пока умею только треки и альбомы Spotify, без плейлистов",
            )
            .await?;
        return Ok(());
    }
    let dir = app.req_dir()?;
    let res = spotify_inner(app, chat, mid, url, opts, &dir).await;
    let _ = fs::remove_dir_all(&dir);
    res
}

async fn spotify_inner(
    app: &App,
    chat: i64,
    mid: i64,
    url: &str,
    opts: &Value,
    dir: &Path,
) -> Result<()> {
    app.tg
        .edit_text(chat, mid, json!({}), "Качаю с Spotify…")
        .await?;
    let bin = env::var("SPOTDL_BIN").unwrap_or_else(|_| "spotdl".into());
    let bgutil =
        env::var("BGUTIL_BASE_URL").unwrap_or_else(|_| "http://bgutil-provider:4416".into());
    let creds = match (
        env::var("SPOTIFY_CLIENT_ID"),
        env::var("SPOTIFY_CLIENT_SECRET"),
    ) {
        (Ok(id), Ok(secret)) if !id.is_empty() && !secret.is_empty() => Some((id, secret)),
        _ => None,
    };
    let run = Command::new(&bin)
        .args(spotdl_args(url, dir, &bgutil, creds.as_ref()))
        .kill_on_drop(true)
        .output();
    let out = timeout(SPOTDL_TIMEOUT, run)
        .await
        .map_err(|_| anyhow!("spotdl timed out"))??;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "spotdl exited {:?}: {}",
            out.status.code(),
            err.lines().last().unwrap_or_default()
        );
    }
    let mut files: Vec<(u32, PathBuf)> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "mp3"))
        .map(|p| (track_no(&p), p))
        .collect();
    if files.is_empty() {
        bail!("spotdl wrote no mp3 (track not found on YouTube Music?)");
    }
    files.sort();
    app.tg.delete_text(chat, mid).await?;
    if let Some(cover) = extract_cover(&files[0].1, dir).await {
        keep_action(
            &app.tg,
            chat,
            "upload_photo",
            app.tg.send_photo(chat, json!({}), &cover),
        )
        .await?;
    }
    let total = files.len();
    for (_, file) in files {
        let (performer, title) = artist_title(&file);
        let mut meta = opts.clone();
        meta["title"] = json!(title);
        if !performer.is_empty() {
            meta["performer"] = json!(performer);
        }
        keep_action(
            &app.tg,
            chat,
            "upload_voice",
            app.tg.send_audio(chat, meta, &file, None),
        )
        .await?;
    }
    if total > 1 {
        app.tg
            .send_text(
                chat,
                opts.clone(),
                &format!("Альбом скачан, треков: {total}"),
            )
            .await?;
    }
    Ok(())
}

/// Arguments for `spotdl download`. The bgutil PO-token provider is required on
/// servers, or YouTube asks for a sign-in. Official Spotify credentials skip the
/// anonymous client's per-call bootstrap, which costs several seconds per track.
fn spotdl_args(
    url: &str,
    dir: &Path,
    bgutil: &str,
    creds: Option<&(String, String)>,
) -> Vec<String> {
    let out = dir.join("{track-number}. {artists} - {title}.{output-ext}");
    let mut args: Vec<String> = vec![
        "download".into(),
        url.into(),
        // `--lyrics` with no providers turns lyrics off; the default lookup adds ~20s per track.
        "--lyrics".into(),
        "--audio".into(),
        "youtube-music".into(),
        "--format".into(),
        "mp3".into(),
        "--bitrate".into(),
        "128k".into(),
        "--yt-dlp-args".into(),
        format!(
            "--extractor-args youtubepot-bgutilhttp:base_url={bgutil} --remote-components ejs:github"
        ),
        "--output".into(),
        out.to_string_lossy().into_owned(),
    ];
    if let Some((id, secret)) = creds {
        // shortcut: the secret is visible in the process args (root inside the container); move to a spotdl config file if that is not acceptable
        args.extend([
            "--use-official-api".into(),
            "--client-id".into(),
            id.clone(),
            "--client-secret".into(),
            secret.clone(),
        ]);
    }
    args
}

/// Track number from a `"3. Artist - Title"` filename; unnumbered files sort last.
fn track_no(p: &Path) -> u32 {
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    numbered(stem).map_or(u32::MAX, |(n, _)| n)
}

/// Splits `"3. Artist - Title"` into `(performer, title)`. Name only, no tags.
// shortcut: artist and title come from the filename spotdl wrote; an artist containing " - " splits wrong, read ID3 tags if that shows up
fn artist_title(p: &Path) -> (&str, &str) {
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let rest = numbered(stem).map_or(stem, |(_, rest)| rest);
    rest.split_once(" - ").unwrap_or(("", rest))
}

/// `"3. rest"` → `(3, "rest")`. Only a numeric prefix counts, so `"Dr. Dre"` stays whole.
fn numbered(stem: &str) -> Option<(u32, &str)> {
    let (n, rest) = stem.split_once(". ")?;
    Some((n.parse().ok()?, rest))
}

/// Pulls the cover that spotdl embedded in the mp3. None when there is no picture.
async fn extract_cover(mp3: &Path, dir: &Path) -> Option<PathBuf> {
    let out = dir.join("cover.jpg");
    let ok = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(mp3)
        .args(["-an", "-c:v", "copy"])
        .arg(&out)
        .status()
        .await
        .ok()?
        .success();
    (ok && out.exists()).then_some(out)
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
            Some(Kind::Spotify)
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
    fn track_number_orders_and_strips() {
        let p = Path::new("/d/3. De Staat - THE NOISE.mp3");
        assert_eq!(track_no(p), 3);
        assert_eq!(artist_title(p), ("De Staat", "THE NOISE"));
        // "Dr. Dre" must not be read as track 0, nor lose its "Dr. " prefix
        let dre = Path::new("/d/Dr. Dre - X.mp3");
        assert_eq!(track_no(dre), u32::MAX);
        assert_eq!(artist_title(dre), ("Dr. Dre", "X"));
    }

    #[test]
    fn spotdl_args_pin_bgutil_and_numbering() {
        let args = spotdl_args(
            "https://open.spotify.com/album/x",
            Path::new("/o"),
            "http://b:4416",
            None,
        );
        assert!(args.contains(&"--lyrics".to_string()));
        assert!(args.iter().any(|a| a.contains("base_url=http://b:4416")));
        assert!(!args.contains(&"--use-official-api".to_string()));
        assert!(args.last().unwrap().starts_with("/o/{track-number}. "));
    }

    #[test]
    fn spotdl_args_use_official_api_when_creds_set() {
        let creds = ("id".to_string(), "secret".to_string());
        let args = spotdl_args(
            "https://open.spotify.com/track/x",
            Path::new("/o"),
            "http://b",
            Some(&creds),
        );
        let pos = |flag: &str| args.iter().position(|a| a == flag).unwrap();
        assert!(pos("--use-official-api") < pos("--client-id"));
        assert_eq!(args[pos("--client-id") + 1], "id");
        assert_eq!(args[pos("--client-secret") + 1], "secret");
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
