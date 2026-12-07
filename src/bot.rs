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
use tokio::{
    process::Command,
    sync::{Semaphore, mpsc},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const SPOTIFY_META_TIMEOUT: Duration = Duration::from_secs(120);
const SPOTIFY_URL_TIMEOUT: Duration = Duration::from_secs(120);
// Resolve and download this many tracks at once; audio_info has its own DL_SLOTS limit.
const SPOTIFY_SLOTS: usize = 4;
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
    /// Yandex Music bridge: (base URL, shared secret). None = spotdl → yt-dlp.
    ym: Option<(String, String)>,
    cache: Mutex<HashMap<String, (Instant, String)>>,
}

impl App {
    pub fn new(
        tg: Tg,
        dl: Dl,
        file_dir: PathBuf,
        limit: u64,
        ym: Option<(String, String)>,
    ) -> Self {
        Self {
            tg,
            dl,
            file_dir,
            limit,
            ym,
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

fn tracks_word(n: usize) -> &'static str {
    let (n100, n10) = (n % 100, n % 10);
    if (11..=14).contains(&n100) {
        "треков"
    } else {
        match n10 {
            1 => "трек",
            2..=4 => "трека",
            _ => "треков",
        }
    }
}

fn album_caption(song: &SpotifySong, total: usize) -> String {
    let mut details = Vec::new();
    let artist = song.album_artist.as_deref().unwrap_or(song.artist.as_str());
    if !artist.is_empty() {
        details.push(artist.to_string());
    }
    if let Some(year) = song.year {
        details.push(year.to_string());
    }
    details.push(format!("{total} {}", tracks_word(total)));
    let details = details.join(" · ");
    match song.album.as_deref().filter(|t| !t.is_empty()) {
        Some(title) => format!("{title}\n{details}"),
        None => details,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Youtube,
    Instagram,
    Spotify,
    Yandex,
    Generic,
}

const MUSIC_REFUSAL: &str = "Плейлисты и артисты пока не умею. Кинь трек или альбом.";

#[derive(Debug, Clone, Copy, PartialEq)]
enum MusicLink {
    Track,
    Album,
}

/// Track/album id from a Spotify or Yandex Music link; None for playlists, artists, etc.
fn music_link(text: &str) -> Option<(MusicLink, String)> {
    let url = url::Url::parse(text).ok()?;
    let host = url.host_str()?.to_lowercase();
    if !host.contains("spotify") && !host.contains("music.yandex.") {
        return None;
    }
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    // Spotify intl links look like /intl-de/track/ID.
    let start = segs.iter().position(|s| *s == "track" || *s == "album")?;
    match &segs[start..] {
        ["track", id, ..] => Some((MusicLink::Track, (*id).to_string())),
        ["album", _, "track", id, ..] => Some((MusicLink::Track, (*id).to_string())),
        ["album", id, ..] => Some((MusicLink::Album, (*id).to_string())),
        _ => None,
    }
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
        } else if host.contains("music.yandex.") {
            Kind::Yandex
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
        message(app.clone(), msg).await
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

async fn message(app: Arc<App>, msg: &Value) -> Result<()> {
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
    let link = if matches!(kind, Kind::Spotify | Kind::Yandex) {
        music_link(url)
    } else {
        None
    };
    let initial = match (link.as_ref().map(|(l, _)| *l), kind) {
        (Some(MusicLink::Album), _) => "Ищу альбом…",
        (Some(MusicLink::Track), _) => "Ищу трек…",
        (None, Kind::Spotify | Kind::Yandex) => MUSIC_REFUSAL,
        _ => "Погодь, ищу видос...",
    };
    let sent = app.tg.send_text(chat, opts.clone(), initial).await?;
    let mid = sent["result"]["message_id"].as_i64().unwrap_or_default();
    let res = match kind {
        Kind::Youtube => youtube(&app, chat, mid, url).await,
        Kind::Spotify | Kind::Yandex if link.is_none() => Ok(()),
        Kind::Spotify => spotify(app.clone(), chat, mid, url, &opts).await,
        Kind::Yandex => yandex(app.clone(), chat, mid, url, &opts).await,
        Kind::Instagram | Kind::Generic => generic(&app, chat, mid, url, &opts).await,
    };
    if let Err(e) = res {
        let fail = match link.as_ref().map(|(l, _)| *l) {
            Some(MusicLink::Track) => "Не получилось скачать трек :(",
            Some(MusicLink::Album) => "Не получилось скачать альбом :(",
            None if matches!(kind, Kind::Spotify | Kind::Yandex) => "Не получилось скачать :(",
            None => "Сорян, не вышло :(",
        };
        notify_fail(&app, chat, mid, opts, &e, fail).await;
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

/// Spotify track or album → `spotdl` only resolves links (save + url); the
/// download goes through the same python/ytdlp.py path as every other source.
async fn spotify(app: Arc<App>, chat: i64, mid: i64, url: &str, opts: &Value) -> Result<()> {
    let dir = app.req_dir()?;
    let res = spotify_inner(app.clone(), chat, mid, url, opts, &dir).await;
    let _ = fs::remove_dir_all(&dir);
    res
}

/// Yandex Music track or album → metadata and audio from the bridge.
async fn yandex(app: Arc<App>, chat: i64, mid: i64, url: &str, opts: &Value) -> Result<()> {
    let dir = app.req_dir()?;
    let res = yandex_inner(app.clone(), chat, mid, url, opts, &dir).await;
    let _ = fs::remove_dir_all(&dir);
    res
}

async fn yandex_inner(
    app: Arc<App>,
    chat: i64,
    mid: i64,
    url: &str,
    opts: &Value,
    dir: &Path,
) -> Result<()> {
    let (link, id) = music_link(url).ok_or_else(|| anyhow!("not a Yandex track or album"))?;
    let (base, secret) = app
        .ym
        .as_ref()
        .ok_or_else(|| anyhow!("YM_PROXY_URL is not set"))?;
    let songs = ym_metadata(&reqwest::Client::new(), base, secret, &id, link).await?;
    music_send(app, chat, mid, opts, dir, songs, link == MusicLink::Album).await
}

async fn ym_metadata(
    http: &reqwest::Client,
    base: &str,
    secret: &str,
    id: &str,
    link: MusicLink,
) -> Result<Vec<SpotifySong>> {
    let path = match link {
        MusicLink::Track => "/yandex/track",
        MusicLink::Album => "/yandex/album",
    };
    let res = http
        .post(format!("{}{path}", base.trim_end_matches('/')))
        .header("x-secret", secret)
        .json(&json!({"id": id}))
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    let status = res.status();
    if !status.is_success() {
        bail!(
            "ym-proxy {status}: {}",
            res.text().await.unwrap_or_default()
        );
    }
    let body: Value = res.json().await?;
    let mut songs: Vec<SpotifySong> = body["songs"]
        .as_array()
        .ok_or_else(|| anyhow!("ym-proxy: no songs"))?
        .iter()
        .filter_map(ym_song)
        .collect();
    if songs.is_empty() {
        bail!("ym-proxy: empty track list");
    }
    let album = body["title"].as_str().map(str::to_string);
    let album_artist = body["artist"].as_str().map(str::to_string);
    let year = body["year"].as_u64();
    for song in &mut songs {
        song.album.clone_from(&album);
        song.album_artist.clone_from(&album_artist);
        song.year = year;
    }
    Ok(songs)
}

fn ym_song(v: &Value) -> Option<SpotifySong> {
    Some(SpotifySong {
        title: v["title"].as_str()?.to_string(),
        artist: v["artist"].as_str().unwrap_or_default().to_string(),
        duration: v["duration_s"].as_i64().filter(|d| *d > 0),
        disc: v["disc"].as_u64().unwrap_or(1),
        track: v["track"].as_u64().unwrap_or(u64::MAX),
        url: String::new(),
        cover: v["cover_url"].as_str().map(str::to_string),
        ym_id: v["id"].as_str().map(str::to_string),
        album: None,
        album_artist: None,
        year: None,
    })
}

#[derive(Clone)]
struct SpotifySong {
    title: String,
    artist: String,
    duration: Option<i64>,
    disc: u64,
    track: u64,
    url: String,
    cover: Option<String>,
    /// Yandex Music id when the input was a Yandex link; None for Spotify.
    ym_id: Option<String>,
    album: Option<String>,
    album_artist: Option<String>,
    year: Option<u64>,
}

/// Rejects a resolved video that is obviously not the Spotify track: stems,
/// covers, live or alternate uploads, or a duration that does not fit.
fn spotify_mismatch(info: &Value, song: &SpotifySong) -> Option<String> {
    let title = info["title"]
        .as_str()
        .or_else(|| info["track"].as_str())
        .unwrap_or_default()
        .to_lowercase();
    let uploader = info["uploader"]
        .as_str()
        .or_else(|| info["channel"].as_str())
        .unwrap_or_default()
        .to_lowercase();
    let name = song.title.to_lowercase();
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    };
    let yt_words: Vec<String> = [words(&title), words(&uploader)].concat();
    let name_words = words(&name);
    const BAD: &[&str] = &[
        "live",
        "instrumental",
        "karaoke",
        "cover",
        "remix",
        "slowed",
        "nightcore",
        "acapella",
        "minus",
        "stem",
        "stems",
        "piano",
        "reverb",
        "8d",
        "sped",
        "fortnite",
        "alternate",
    ];
    if let Some(w) = BAD
        .iter()
        .find(|w| yt_words.iter().any(|t| t == *w) && !name_words.iter().any(|t| t == *w))
    {
        return Some((*w).to_string());
    }
    for w in ["минус", "караоке", "кавер", "ремикс", "стем"] {
        if (title.contains(w) || uploader.contains(w)) && !name.contains(w) {
            return Some(w.to_string());
        }
    }
    for phrase in [
        "no drums",
        "bass only",
        "drums only",
        "backing track",
        "piano roll",
    ] {
        if (title.contains(phrase) || uploader.contains(phrase)) && !name.contains(phrase) {
            return Some(phrase.to_string());
        }
    }
    if let Some(live) = info["live_status"].as_str()
        && !live.is_empty()
        && live != "not_live"
        && !name_words.iter().any(|t| t == "live")
    {
        return Some(live.to_string());
    }
    let actual = info["duration"].as_f64().unwrap_or_default();
    if let (Some(expected), true) = (song.duration, actual > 0.0)
        && (actual - expected as f64).abs() > 10.0
    {
        return Some(format!("duration {actual:.0}s vs {expected}s"));
    }
    None
}

fn spotify_creds() -> Option<(String, String)> {
    match (
        env::var("SPOTIFY_CLIENT_ID"),
        env::var("SPOTIFY_CLIENT_SECRET"),
    ) {
        (Ok(id), Ok(secret)) if !id.is_empty() && !secret.is_empty() => Some((id, secret)),
        _ => None,
    }
}

fn add_official(cmd: &mut Command, creds: Option<&(String, String)>) {
    if let Some((id, secret)) = creds {
        // shortcut: the secret is visible in the process args (root inside the container); move to a spotdl config file if that is not acceptable
        cmd.args(["--use-official-api", "--client-id"])
            .arg(id)
            .arg("--client-secret")
            .arg(secret);
    }
}

fn tail(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .last()
        .unwrap_or_default()
        .to_string()
}

/// Parses the `.spotdl` file into album order: disc, then track number.
fn spotify_songs(json: &str) -> Result<Vec<SpotifySong>> {
    let raw: Vec<Value> = serde_json::from_str(json)?;
    let mut songs: Vec<SpotifySong> = raw
        .iter()
        .filter_map(|v| {
            Some(SpotifySong {
                title: v["name"].as_str()?.to_string(),
                artist: v["artist"]
                    .as_str()
                    .or_else(|| v["artists"][0].as_str())
                    .unwrap_or_default()
                    .to_string(),
                duration: v["duration"]
                    .as_i64()
                    .or_else(|| v["duration"].as_f64().map(|d| d as i64)),
                disc: v["disc_number"].as_u64().unwrap_or(1),
                track: v["track_number"].as_u64().unwrap_or(u64::MAX),
                url: v["url"].as_str()?.to_string(),
                cover: v["cover_url"].as_str().map(str::to_string),
                ym_id: None,
                album: v["album_name"].as_str().map(str::to_string),
                album_artist: v["album_artist"].as_str().map(str::to_string),
                year: v["year"].as_u64(),
            })
        })
        .collect();
    if songs.is_empty() {
        bail!("Spotify вернул пустой список треков");
    }
    songs.sort_by_key(|s| (s.disc, s.track));
    Ok(songs)
}

async fn spotify_save(
    bin: &str,
    url: &str,
    dir: &Path,
    creds: Option<&(String, String)>,
) -> Result<Vec<SpotifySong>> {
    let path = dir.join("meta.spotdl");
    let mut cmd = Command::new(bin);
    cmd.args(["save", url, "--lyrics", "--save-file"])
        .arg(&path)
        .kill_on_drop(true);
    add_official(&mut cmd, creds);
    let out = timeout(SPOTIFY_META_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("spotdl save timed out"))??;
    if !out.status.success() {
        bail!("spotdl save: {}", tail(&out.stderr));
    }
    spotify_songs(&fs::read_to_string(&path)?)
}

/// One Spotify track → its YouTube Music link.
async fn spotify_resolve(
    bin: &str,
    track_url: &str,
    creds: Option<&(String, String)>,
) -> Result<String> {
    let mut cmd = Command::new(bin);
    // Search only verified artists: fan uploads, stems ("drums only", "bass only"),
    // covers and "alternate versions" are not verified and were being sent as the track.
    cmd.args(["url", track_url, "--only-verified-results"])
        .kill_on_drop(true);
    add_official(&mut cmd, creds);
    let out = timeout(SPOTIFY_URL_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("spotdl url timed out"))??;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("http") && !l.contains("open.spotify.com"))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("spotdl url: {}", tail(&out.stderr)))
}

/// Fetches one track from the Yandex Music bridge into `dest`.
async fn ym_fetch(
    http: &reqwest::Client,
    base: &str,
    secret: &str,
    song: &SpotifySong,
    dest: &Path,
) -> Result<()> {
    let (path, body) = match &song.ym_id {
        Some(id) => ("/yandex/audio", json!({"id": id})),
        None => (
            "/track",
            json!({
                "title": song.title,
                "artist": song.artist,
                "duration_s": song.duration,
            }),
        ),
    };
    let res = http
        .post(format!("{}{path}", base.trim_end_matches('/')))
        .header("x-secret", secret)
        .json(&body)
        .timeout(Duration::from_secs(120))
        .send()
        .await?;
    let status = res.status();
    if !status.is_success() {
        bail!(
            "ym-proxy {status}: {}",
            res.text().await.unwrap_or_default()
        );
    }
    fs::write(dest, res.bytes().await?)?;
    Ok(())
}

/// Downloads the cover and scales it to Telegram's 320x320 thumbnail limit.
async fn fetch_cover(url: &str, dir: &Path) -> Option<PathBuf> {
    let raw = dir.join("cover.raw");
    let bytes = reqwest::get(url).await.ok()?.bytes().await.ok()?;
    fs::write(&raw, &bytes).ok()?;
    let out = dir.join("cover.jpg");
    let ok = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&raw)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=320:320:force_original_aspect_ratio=decrease",
        ])
        .arg(&out)
        .status()
        .await
        .ok()?
        .success();
    let _ = fs::remove_file(&raw);
    (ok && out.exists()).then_some(out)
}

async fn spotify_inner(
    app: Arc<App>,
    chat: i64,
    mid: i64,
    url: &str,
    opts: &Value,
    dir: &Path,
) -> Result<()> {
    let bin = env::var("SPOTDL_BIN").unwrap_or_else(|_| "spotdl".into());
    let creds = spotify_creds();
    let songs = spotify_save(&bin, url, dir, creds.as_ref()).await?;
    music_send(app, chat, mid, opts, dir, songs, url.contains("/album/")).await
}

#[allow(clippy::too_many_arguments)]
async fn music_send(
    app: Arc<App>,
    chat: i64,
    mid: i64,
    opts: &Value,
    dir: &Path,
    songs: Vec<SpotifySong>,
    album: bool,
) -> Result<()> {
    let total = songs.len();
    let cover = match songs.first().and_then(|s| s.cover.as_deref()) {
        Some(u) => fetch_cover(u, dir).await,
        None => None,
    };
    let mut status_deleted = false;
    if album && let Some(cover) = &cover {
        // Hide the "Ищу альбом…" status before the cover and the tracks.
        app.tg.delete_text(chat, mid).await?;
        status_deleted = true;
        let photo_opts = match songs.first() {
            Some(song) => json!({"caption": album_caption(song, total)}),
            None => json!({}),
        };
        keep_action(
            &app.tg,
            chat,
            "upload_photo",
            app.tg.send_photo(chat, photo_opts, cover),
        )
        .await?;
    }
    // Album tracks are not replies to the link; a single track stays a reply.
    let audio_opts = if album {
        json!({"disable_notification": true})
    } else {
        opts.clone()
    };

    let bin = env::var("SPOTDL_BIN").unwrap_or_else(|_| "spotdl".into());
    let creds = spotify_creds();
    let sem = Arc::new(Semaphore::new(SPOTIFY_SLOTS));
    let outtmpl = format!("{}/%(title)s.%(ext)s", dir.display());
    let http = reqwest::Client::new();
    let mut set = JoinSet::new();
    for (idx, song) in songs.iter().enumerate() {
        let cmd_bin = bin.clone();
        let creds = creds.clone();
        let task_app = app.clone();
        let outtmpl = outtmpl.clone();
        let track_url = song.url.clone();
        let song = song.clone();
        let sem = sem.clone();
        let http = http.clone();
        let dir = dir.to_path_buf();
        set.spawn(async move {
            let res = async {
                let _permit = sem
                    .acquire_owned()
                    .await
                    .map_err(|_| anyhow!("spotify semaphore closed"))?;
                if let Some((base, secret)) = &task_app.ym {
                    let dest = dir.join(format!("{idx}.mp3"));
                    ym_fetch(&http, base, secret, &song, &dest).await?;
                    return Ok(json!({"audio": dest}));
                }
                let yt = spotify_resolve(&cmd_bin, &track_url, creds.as_ref()).await?;
                let info_json = task_app.dl.info(&yt).await?;
                let info: Value = serde_json::from_str(&info_json)?;
                if let Some(reason) = spotify_mismatch(&info, &song) {
                    bail!("wrong upload ({reason}): {yt}");
                }
                task_app.dl.audio_info(&info_json, &outtmpl, None).await
            }
            .await;
            (idx, res)
        });
    }

    let mut results: Vec<Option<Value>> = (0..total).map(|_| None).collect();
    let mut failed = vec![false; total];
    let mut skipped = 0;
    let mut last_err = None;
    let mut next = 0;
    let mut sent = 0;
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((idx, Ok(out))) => {
                results[idx] = Some(out);
            }
            Ok((idx, Err(e))) => {
                failed[idx] = true;
                tracing::warn!(error = %e, "music track failed");
                last_err = Some(e);
            }
            Err(e) => {
                // The task's index is lost with it; the slot is marked failed below.
                tracing::warn!(error = %e, "music task failed");
                last_err = Some(anyhow!("{e}"));
            }
        }
        // Send whatever is next in album order, even while later tracks still download.
        sent += send_ready(
            &app,
            chat,
            &songs,
            &mut results,
            &failed,
            &mut next,
            &audio_opts,
            cover.as_deref(),
        )
        .await?;
    }
    for slot in next..total {
        if results[slot].is_none() && !failed[slot] {
            failed[slot] = true;
        }
    }
    skipped += failed.iter().filter(|f| **f).count();
    sent += send_ready(
        &app,
        chat,
        &songs,
        &mut results,
        &failed,
        &mut next,
        &audio_opts,
        cover.as_deref(),
    )
    .await?;
    if sent == 0 {
        return Err(last_err.unwrap_or_else(|| anyhow!("ни один трек не скачался")));
    }

    if !status_deleted {
        app.tg.delete_text(chat, mid).await?;
    }
    if album {
        let mut text = "Ну вроде все".to_string();
        if skipped > 0 {
            text.push_str(&format!(" · {skipped} не нашлось"));
        }
        app.tg.send_text(chat, opts.clone(), &text).await?;
    }
    Ok(())
}

/// Sends finished tracks strictly in album order; returns how many were sent.
#[allow(clippy::too_many_arguments)]
async fn send_ready(
    app: &App,
    chat: i64,
    songs: &[SpotifySong],
    results: &mut [Option<Value>],
    failed: &[bool],
    next: &mut usize,
    audio_opts: &Value,
    cover: Option<&Path>,
) -> Result<usize> {
    let mut sent = 0;
    while *next < songs.len() {
        if let Some(out) = results[*next].take() {
            send_spotify_track(app, chat, &songs[*next], audio_opts, out, cover).await?;
            *next += 1;
            sent += 1;
        } else if failed[*next] {
            *next += 1;
        } else {
            break;
        }
    }
    Ok(sent)
}

async fn send_spotify_track(
    app: &App,
    chat: i64,
    song: &SpotifySong,
    opts: &Value,
    out: Value,
    cover: Option<&Path>,
) -> Result<()> {
    let audio = PathBuf::from(out["audio"].as_str().unwrap_or_default());
    let yt_thumb = out["thumb"].as_str().map(PathBuf::from);
    let thumb = cover.or(yt_thumb.as_deref());
    let mut meta = opts.clone();
    meta["title"] = json!(song.title);
    if !song.artist.is_empty() {
        meta["performer"] = json!(song.artist);
    }
    if let Some(d) = song.duration {
        meta["duration"] = json!(d);
    }
    keep_action(
        &app.tg,
        chat,
        "upload_voice",
        app.tg.send_audio(chat, meta, &audio, thumb),
    )
    .await?;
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
        notify_fail(app, chat, mid, json!({}), &e, "Сорян, не вышло :(").await;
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

async fn notify_fail(app: &App, chat: i64, mid: i64, opts: Value, e: &anyhow::Error, msg: &str) {
    tracing::error!(error = %e, "Download failed");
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
        assert_eq!(
            classify("https://music.yandex.ru/album/4846?si=x"),
            Some(Kind::Yandex)
        );
        assert_eq!(
            classify("https://music.yandex.com/track/18860"),
            Some(Kind::Yandex)
        );
        assert_eq!(classify("youtube.com/x"), None);
        assert_eq!(classify("see https://youtu.be/x"), None);
    }

    #[test]
    fn music_links_map_to_track_or_album() {
        assert_eq!(
            music_link("https://open.spotify.com/track/abc?si=1"),
            Some((MusicLink::Track, "abc".into()))
        );
        assert_eq!(
            music_link("https://open.spotify.com/intl-de/album/def"),
            Some((MusicLink::Album, "def".into()))
        );
        assert_eq!(
            music_link("https://music.yandex.ru/track/18860"),
            Some((MusicLink::Track, "18860".into()))
        );
        assert_eq!(
            music_link("https://music.yandex.ru/album/4846"),
            Some((MusicLink::Album, "4846".into()))
        );
        assert_eq!(
            music_link("https://music.yandex.ru/album/4846/track/18860"),
            Some((MusicLink::Track, "18860".into()))
        );
        assert_eq!(
            music_link("https://music.yandex.ru/users/u/playlists/1"),
            None
        );
        assert_eq!(music_link("https://open.spotify.com/playlist/abc"), None);
        assert_eq!(music_link("https://example.com/track/abc"), None);
    }

    #[test]
    fn track_word_pluralizes() {
        assert_eq!(tracks_word(1), "трек");
        assert_eq!(tracks_word(2), "трека");
        assert_eq!(tracks_word(5), "треков");
        assert_eq!(tracks_word(11), "треков");
        assert_eq!(tracks_word(21), "трек");
    }

    #[test]
    fn album_caption_has_title_artist_year_and_count() {
        let mut song = SpotifySong {
            title: "Lose Yourself".into(),
            artist: "Eminem".into(),
            duration: Some(320),
            disc: 1,
            track: 1,
            url: String::new(),
            cover: None,
            ym_id: None,
            album: Some("Curtain Call: The Hits".into()),
            album_artist: Some("Eminem".into()),
            year: Some(2005),
        };
        assert_eq!(
            album_caption(&song, 24),
            "Curtain Call: The Hits\nEminem · 2005 · 24 трека"
        );
        song.album = None;
        song.year = None;
        assert_eq!(album_caption(&song, 1), "Eminem · 1 трек");
    }

    #[test]
    fn spotify_mismatch_rejects_wrong_uploads() {
        let song = SpotifySong {
            title: "Garbage".into(),
            artist: "Twenty One Pilots".into(),
            duration: Some(196),
            disc: 1,
            track: 1,
            url: String::new(),
            cover: None,
            ym_id: None,
            album: None,
            album_artist: None,
            year: None,
        };
        let base = || {
            json!({"title": "Twenty One Pilots - Garbage",
                   "uploader": "Twenty One Pilots - Topic",
                   "duration": 196})
        };
        assert_eq!(spotify_mismatch(&base(), &song), None);

        let mut v = base();
        v["title"] = json!("Bass Only – Garbage");
        assert!(spotify_mismatch(&v, &song).is_some());

        let mut v = base();
        v["title"] = json!("Garbage (Live)");
        assert!(spotify_mismatch(&v, &song).is_some());

        // "Oliver" contains the letters of "live"; a token check must not fire.
        let mut v = base();
        v["uploader"] = json!("Oliver Tree");
        assert_eq!(spotify_mismatch(&v, &song), None);

        let mut v = base();
        v["duration"] = json!(300);
        assert!(spotify_mismatch(&v, &song).is_some());

        // A live release is fine when Spotify itself says it is live.
        let live = SpotifySong {
            title: "Garbage (Live)".into(),
            ..song.clone()
        };
        let mut v = base();
        v["title"] = json!("Garbage (Live)");
        assert_eq!(spotify_mismatch(&v, &live), None);
    }

    #[test]
    fn start_command_ignores_bot_suffix() {
        assert!(is_start(
            &json!({"message": {"text": "/start@cake_bot hi"}})
        ));
        assert!(!is_start(&json!({"message": {"text": "/startx"}})));
    }

    #[test]
    fn spotify_songs_follow_album_order() {
        let songs = spotify_songs(
            r#"[
              {"name":"B","artist":"X","disc_number":1,"track_number":2,"duration":185,
               "url":"https://open.spotify.com/track/b","cover_url":"https://c/1"},
              {"name":"A","artists":["Y"],"album_name":"Album","album_artist":"AA","year":2005,
               "disc_number":1,"track_number":1,"duration":100.0,
               "url":"https://open.spotify.com/track/a"}
            ]"#,
        )
        .unwrap();
        assert_eq!(songs[0].title, "A");
        assert_eq!(songs[0].artist, "Y");
        assert_eq!(songs[0].duration, Some(100));
        assert_eq!(songs[0].cover, None);
        assert_eq!(songs[0].album.as_deref(), Some("Album"));
        assert_eq!(songs[0].album_artist.as_deref(), Some("AA"));
        assert_eq!(songs[0].year, Some(2005));
        assert_eq!(songs[1].title, "B");
        assert_eq!(songs[1].duration, Some(185));
        assert_eq!(songs[1].cover.as_deref(), Some("https://c/1"));
        assert!(spotify_songs("[]").is_err());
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
