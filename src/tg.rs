use anyhow::{Result, anyhow, bail};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// Telegram Bot API client. Mirrors cake.telegram.api.
#[derive(Clone)]
pub struct Tg {
    http: reqwest::Client,
    /// `<api base><token>`, e.g. `https://api.telegram.org/bot123:abc`
    base: String,
    local_files: bool,
    file_dir: PathBuf,
    remote_dir: PathBuf,
}

impl Tg {
    pub fn new(
        api: &str,
        token: &str,
        local_files: bool,
        file_dir: PathBuf,
        remote_dir: PathBuf,
    ) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: format!("{api}{token}"),
            local_files,
            file_dir,
            remote_dir,
        }
    }

    fn url(&self, method: &str) -> String {
        format!("{}/{method}", self.base)
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        Ok(self
            .http
            .post(self.url(method))
            .json(&body)
            .send()
            .await?
            .json()
            .await?)
    }

    pub async fn set_webhook(&self, webhook: &str) -> Result<Value> {
        Ok(self
            .http
            .get(self.url("setWebhook"))
            .query(&[("url", webhook)])
            .send()
            .await?
            .json()
            .await?)
    }

    pub async fn send_text(&self, chat: i64, options: Value, text: &str) -> Result<Value> {
        self.call(
            "sendMessage",
            merge(options, json!({"chat_id": chat, "text": text})),
        )
        .await
    }

    pub async fn edit_text(
        &self,
        chat: i64,
        mid: i64,
        options: Value,
        text: &str,
    ) -> Result<Value> {
        self.call(
            "editMessageText",
            merge(
                options,
                json!({"chat_id": chat, "message_id": mid, "text": text}),
            ),
        )
        .await
    }

    pub async fn delete_text(&self, chat: i64, mid: i64) -> Result<Value> {
        self.call("deleteMessage", json!({"chat_id": chat, "message_id": mid}))
            .await
    }

    pub async fn answer_callback(&self, id: &str) -> Result<Value> {
        self.call(
            "answerCallbackQuery",
            json!({"callback_query_id": id, "text": "", "show_alert": false}),
        )
        .await
    }

    pub async fn chat_action(&self, chat: i64, action: &str) -> Result<Value> {
        self.call("sendChatAction", json!({"chat_id": chat, "action": action}))
            .await
    }

    pub async fn send_video(&self, chat: i64, options: Value, file: &Path) -> Result<Value> {
        check_ext(file, &["mp4"])?;
        let probe = probe(file).await.unwrap_or_else(|| json!({}));
        let body = merge(merge(probe, options), json!({"supports_streaming": true}));
        self.send_file("sendVideo", "video", chat, body, file, None)
            .await
    }

    pub async fn send_audio(
        &self,
        chat: i64,
        options: Value,
        file: &Path,
        thumb: Option<&Path>,
    ) -> Result<Value> {
        check_ext(file, &["mp3", "m4a"])?;
        self.send_file("sendAudio", "audio", chat, options, file, thumb)
            .await
    }

    pub async fn send_photo(&self, chat: i64, options: Value, file: &Path) -> Result<Value> {
        self.send_file("sendPhoto", "photo", chat, options, file, None)
            .await
    }

    /// Local-files mode sends a `file://` reference into the shared volume;
    /// otherwise the file is uploaded as multipart.
    async fn send_file(
        &self,
        method: &str,
        field: &str,
        chat: i64,
        options: Value,
        file: &Path,
        thumb: Option<&Path>,
    ) -> Result<Value> {
        let body = merge(json!({"chat_id": chat}), options);
        if self.local_files {
            let mut body = body;
            body[field] = json!(self.file_ref(file)?);
            if let Some(t) = thumb {
                body["thumbnail"] = json!(self.file_ref(t)?);
            }
            let resp: Value = self
                .http
                .post(self.url(method))
                .timeout(UPLOAD_TIMEOUT)
                .json(&body)
                .send()
                .await?
                .json()
                .await?;
            tracing::info!(method, ok = %resp["ok"], desc = %resp["description"], "send-file");
            Ok(resp)
        } else {
            let mut form = Form::new();
            for (k, v) in body.as_object().into_iter().flatten() {
                let text = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                form = form.text(k.clone(), text);
            }
            form = form.part(field.to_string(), Part::file(file).await?);
            if let Some(t) = thumb {
                form = form
                    .text("thumbnail", "attach://thumb")
                    .part("thumb", Part::file(t).await?);
            }
            Ok(self
                .http
                .post(self.url(method))
                .multipart(form)
                .send()
                .await?
                .json()
                .await?)
        }
    }

    fn file_ref(&self, f: &Path) -> Result<String> {
        let rel: PathBuf = f
            .strip_prefix(&self.file_dir)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| f.file_name().unwrap_or_default().into());
        let remote = self.remote_dir.join(rel);
        url::Url::from_file_path(&remote)
            .map(|u| u.to_string())
            .map_err(|_| anyhow!("remote file path must be absolute: {}", remote.display()))
    }
}

fn merge(base: Value, extra: Value) -> Value {
    let mut base = base;
    if let (Some(b), Value::Object(e)) = (base.as_object_mut(), extra) {
        b.extend(e);
    }
    base
}

fn check_ext(file: &Path, exts: &[&str]) -> Result<()> {
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if exts.iter().any(|e| name.ends_with(e)) {
        return Ok(());
    }
    bail!(
        "Telegram API only supports the following formats: {} for this method. Other formats may be sent using send-document",
        exts.join(", ")
    )
}

async fn probe(file: &Path) -> Option<Value> {
    let out = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_probe(&String::from_utf8_lossy(&out.stdout))
}

/// ffprobe csv output: `width,height` then `duration`, in that order.
fn parse_probe(out: &str) -> Option<Value> {
    let nums: Vec<&str> = out
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter(|s| !s.is_empty())
        .collect();
    let w: i64 = nums.first()?.parse().ok()?;
    let h: i64 = nums.get(1)?.parse().ok()?;
    let mut v = json!({"width": w, "height": h});
    if let Some(d) = nums.get(2).and_then(|d| d.parse::<f64>().ok()) {
        v["duration"] = json!(d as i64);
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_parses_size_and_duration() {
        assert_eq!(
            parse_probe("1080,1920\n12.5\n").unwrap(),
            json!({"width": 1080, "height": 1920, "duration": 12})
        );
        assert_eq!(
            parse_probe("640,360,\n").unwrap(),
            json!({"width": 640, "height": 360})
        );
        assert!(parse_probe("").is_none());
    }

    #[test]
    fn file_ref_maps_into_remote_dir() {
        let tg = Tg::new("x/bot", "t", true, "./files".into(), "/assets".into());
        assert_eq!(
            tg.file_ref(Path::new("./files/123/a b.mp4")).unwrap(),
            "file:///assets/123/a%20b.mp4"
        );
    }
}
