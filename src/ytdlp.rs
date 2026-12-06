use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{Semaphore, mpsc},
    time::timeout,
};

/// `(got, total)` byte counts reported by the helper's `PROGRESS` lines.
pub type Progress = mpsc::UnboundedSender<(u64, u64)>;

const HARD_TIMEOUT: Duration = Duration::from_secs(60 * 60);

// shortcut: fixed 4 slots, no disk budget; 4 parallel 2 GiB downloads with merge temp files can exceed free disk, lower this or add a byte budget if disk fills up
const DL_SLOTS: usize = 4;

/// Runs python/ytdlp.py once per request. Mirrors cake.python.
pub struct Dl {
    python: String,
    script: PathBuf,
    slots: Semaphore,
}

impl Dl {
    pub fn new(python: String, script: PathBuf) -> Result<Self> {
        if !script.exists() {
            bail!("ytdlp.py not found: {}", script.display());
        }
        Ok(Self {
            python,
            script,
            slots: Semaphore::new(DL_SLOTS),
        })
    }

    async fn run(&self, req: Value, progress: Option<Progress>) -> Result<String> {
        tracing::info!(cmd = %req["cmd"], "python run");
        let mut child = Command::new(&self.python)
            .arg(&self.script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("failed to start python")?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let stderr = child.stderr.take().context("no stderr")?;

        let feed = async move {
            stdin.write_all(req.to_string().as_bytes()).await?;
            drop(stdin);
            anyhow::Ok(())
        };
        let read_out = async move {
            let mut s = String::new();
            BufReader::new(stdout).read_to_string(&mut s).await?;
            anyhow::Ok(s)
        };
        let work = async {
            let (fed, out, errs) = tokio::join!(feed, read_out, pump_stderr(stderr, progress));
            fed?;
            let status = child.wait().await?;
            anyhow::Ok((out?, status, errs))
        };
        let (out, status, errs) = timeout(HARD_TIMEOUT, work)
            .await
            .map_err(|_| anyhow!("yt-dlp timed out after 60m"))??;

        tracing::info!(exit = ?status.code(), stderr_lines = errs.len(), "python done");
        if !status.success() {
            let tail: Vec<String> = errs.iter().rev().take(20).rev().cloned().collect();
            tracing::error!(code = ?status.code(), "yt-dlp failed");
            bail!(
                "yt-dlp exited {}: {}",
                status.code().unwrap_or(-1),
                tail.join(" | ")
            );
        }
        Ok(out.trim().to_string())
    }

    pub async fn info(&self, url: &str) -> Result<String> {
        self.run(json!({"cmd": "info", "url": url}), None).await
    }

    pub async fn sizes(&self, info: &str, selectors: &Value) -> Result<Value> {
        let out = self
            .run(
                json!({"cmd": "sizes", "info": info, "selectors": selectors.to_string()}),
                None,
            )
            .await?;
        Ok(serde_json::from_str(&out)?)
    }

    pub async fn download_info(
        &self,
        info: &str,
        fmt: &str,
        outtmpl: &str,
        progress: Option<Progress>,
    ) -> Result<String> {
        let _slot = self.slots.acquire().await?;
        self.run(
            json!({"cmd": "download_info", "info": info, "fmt": fmt, "outtmpl": outtmpl}),
            progress,
        )
        .await
    }

    pub async fn audio_info(
        &self,
        info: &str,
        outtmpl: &str,
        progress: Option<Progress>,
    ) -> Result<Value> {
        let _slot = self.slots.acquire().await?;
        let out = self
            .run(
                json!({"cmd": "audio_info", "info": info, "outtmpl": outtmpl}),
                progress,
            )
            .await?;
        Ok(serde_json::from_str(&out)?)
    }
}

/// Forwards `PROGRESS got total` lines; returns every other stderr line.
async fn pump_stderr<R: AsyncRead + Unpin>(stderr: R, progress: Option<Progress>) -> Vec<String> {
    let mut lines = BufReader::new(stderr).lines();
    let mut rest = Vec::new();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(body) = line.strip_prefix("PROGRESS ") {
            let mut it = body.split_whitespace().map(str::parse::<u64>);
            if let (Some(Ok(got)), Some(Ok(total))) = (it.next(), it.next())
                && let Some(tx) = &progress
            {
                let _ = tx.send((got, total));
            }
        } else {
            tracing::warn!(line = %line, "ytdlp stderr");
            rest.push(line);
        }
    }
    rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pump_forwards_progress_and_keeps_other_lines() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let input: &[u8] = b"PROGRESS 5 10\nsome warning\nPROGRESS x y\n";
        let rest = pump_stderr(input, Some(tx)).await;
        assert_eq!(rest, vec!["some warning".to_string()]);
        assert_eq!(rx.recv().await, Some((5, 10)));
        assert!(rx.recv().await.is_none());
    }
}
