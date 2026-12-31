//! Client for ComfyUI's HTTP API, plus the task that keeps ComfyUI running.

use crate::{config, process};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{fs::File, io::AsyncWriteExt, process::Command, sync::watch, time::sleep};

const SHORT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct Comfy {
    http: Client,
    url: String,
    /// It may be holding models. True until we know better.
    used: Arc<AtomicBool>,
    /// A ComfyUI that we started, and may end, is alive.
    ours: Arc<AtomicBool>,
    /// Whether the supervisor should keep ComfyUI running.
    wanted: watch::Sender<bool>,
    on_demand: bool,
}

/// How a prompt ended, taken from ComfyUI's history.
pub enum Outcome {
    Success(Vec<Value>),
    Error(String),
}

impl Comfy {
    pub fn new(http: Client, url: String, on_demand: bool) -> Self {
        Self {
            http,
            url,
            used: Arc::new(AtomicBool::new(true)),
            ours: Arc::default(),
            wanted: watch::Sender::new(!on_demand),
            on_demand,
        }
    }

    pub fn is_on_demand(&self) -> bool {
        self.on_demand
    }

    pub fn is_wanted(&self) -> bool {
        *self.wanted.borrow()
    }

    pub fn start(&self) {
        self.wanted.send_replace(true);
    }

    pub fn mark_used(&self) {
        self.used.store(true, Ordering::Relaxed);
    }

    /// Makes ComfyUI give back its VRAM, if it may be holding any.
    pub async fn give_back_vram(&self) -> Result<()> {
        if self.used.load(Ordering::Relaxed) && !self.stop().await {
            self.free().await?;
            self.used.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Ends the ComfyUI process. Returns false, having done nothing, if that is not ours to do.
    async fn stop(&self) -> bool {
        if !self.on_demand || !self.ours.load(Ordering::Relaxed) {
            return false;
        }
        // ComfyUI-Manager answers this; without it there is no install to interrupt.
        let manager = self.get("/v2/manager/queue/status").await;
        if matches!(manager, Ok(status) if status["is_processing"] == true) {
            tracing::info!("ComfyUI-Manager is installing something, so ComfyUI stays on");
            return false;
        }
        self.wanted.send_replace(false);
        // A venv's python.exe only launches the real one, so also wait for the port to be let go.
        let url = reqwest::Url::parse(&self.url).ok();
        let port = url.and_then(|url| url.port_or_known_default()).unwrap_or(0);
        let start = Instant::now();
        while self.ours.load(Ordering::Relaxed) || TcpListener::bind(("127.0.0.1", port)).is_err() {
            if start.elapsed() > Duration::from_secs(10) {
                tracing::warn!("ComfyUI is slow to stop");
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        true
    }

    async fn get(&self, path: &str) -> Result<Value> {
        let request = self.http.get(format!("{}{path}", self.url)).timeout(SHORT);
        Ok(request.send().await?.error_for_status()?.json().await?)
    }

    pub async fn stats(&self) -> Result<Value> {
        self.get("/system_stats").await
    }

    pub async fn models(&self, folder: &str) -> Result<Value> {
        self.get(&format!("/models/{folder}")).await
    }

    /// Ids of every prompt that is running or waiting, including ones queued from the ComfyUI page.
    pub async fn active_prompts(&self) -> Result<Vec<String>> {
        let queue = self.get("/queue").await?;
        Ok(["queue_running", "queue_pending"]
            .iter()
            .filter_map(|key| queue[key].as_array())
            .flatten()
            .filter_map(|item| Some(item.get(1)?.as_str()?.to_owned()))
            .collect())
    }

    pub async fn submit(&self, graph: &Value) -> Result<String> {
        let request = self.http.post(format!("{}/prompt", self.url));
        let response = request
            .timeout(Duration::from_secs(60))
            .json(&json!({ "prompt": graph }))
            .send()
            .await?;
        let ok = response.status().is_success();
        let body: Value = response.json().await?;
        if !ok {
            bail!(
                "ComfyUI rejected the workflow: {}",
                describe_rejection(&body)
            );
        }
        let id = body["prompt_id"]
            .as_str()
            .context("no prompt_id in reply")?;
        Ok(id.to_owned())
    }

    /// `None` while the prompt has not finished.
    pub async fn outcome(&self, prompt_id: &str) -> Result<Option<Outcome>> {
        let history = self.get(&format!("/history/{prompt_id}")).await?;
        let Some(entry) = history.get(prompt_id) else {
            return Ok(None);
        };
        if entry["status"]["status_str"] == "success" {
            return Ok(Some(Outcome::Success(files(&entry["outputs"]))));
        }
        let message = entry["status"]["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m[0] == "execution_error")
            .map(|m| {
                let node = m[1]["node_type"].as_str().unwrap_or("?");
                let text = m[1]["exception_message"].as_str().unwrap_or("?").trim();
                format!("{node}: {text}")
            });
        Ok(Some(Outcome::Error(
            message.unwrap_or_else(|| "interrupted in ComfyUI".into()),
        )))
    }

    pub async fn cancel(&self, prompt_id: &str) -> Result<()> {
        let url = format!("{}/api/jobs/{prompt_id}/cancel", self.url);
        let request = self.http.post(url).timeout(SHORT);
        request.send().await?.error_for_status()?;
        Ok(())
    }

    /// Asks ComfyUI to drop its models and waits until it has. `/free` only sets a flag, so its
    /// 200 means nothing yet. The free-VRAM figure may or may not count other programs, depending
    /// on the driver, so we also accept "stopped changing".
    async fn free(&self) -> Result<()> {
        let body = json!({ "unload_models": true, "free_memory": true });
        let request = self.http.post(format!("{}/free", self.url)).timeout(SHORT);
        request.json(&body).send().await?.error_for_status()?;
        let start = Instant::now();
        let (mut last, mut steady_since) = (0u64, Instant::now());
        while start.elapsed() < Duration::from_secs(20) {
            sleep(Duration::from_millis(250)).await;
            let stats = self.stats().await?;
            let device = &stats["devices"][0];
            let free = device["vram_free"].as_u64().unwrap_or(0);
            let total = device["vram_total"].as_u64().unwrap_or(0);
            if free >= total / 10 * 9 {
                break;
            }
            if free.abs_diff(last) > 64 << 20 {
                steady_since = Instant::now();
            }
            last = free;
            if steady_since.elapsed() > Duration::from_secs(2) {
                break;
            }
        }
        tracing::info!("ComfyUI released its models in {:.1?}", start.elapsed());
        Ok(())
    }

    /// Saves an output file and returns its content type.
    pub async fn download(&self, file: &Value, to: &Path) -> Result<String> {
        let query: Vec<(&str, &str)> = ["filename", "subfolder", "type"]
            .into_iter()
            .filter_map(|key| Some((key, file[key].as_str()?)))
            .collect();
        let request = self.http.get(format!("{}/view", self.url)).query(&query);
        let response = request.send().await?.error_for_status()?;
        let kind = response.headers().get("content-type");
        let kind = kind.and_then(|kind| kind.to_str().ok());
        let kind = kind.unwrap_or("application/octet-stream").to_owned();
        let mut out = File::create(to).await?;
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            out.write_all(&chunk?).await?;
        }
        out.flush().await?;
        Ok(kind)
    }

    pub async fn upload(&self, content_type: &str, body: axum::body::Bytes) -> Result<Value> {
        let request = self.http.post(format!("{}/upload/image", self.url));
        let request = request.header("content-type", content_type).body(body);
        Ok(request.send().await?.error_for_status()?.json().await?)
    }

    pub async fn wait_ready(&self, limit: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            match self.stats().await {
                Ok(_) => return Ok(()),
                Err(e) if start.elapsed() > limit => {
                    return Err(e.context(format!("ComfyUI is not answering at {}", self.url)));
                }
                Err(_) => sleep(Duration::from_millis(500)).await,
            }
        }
    }

    /// While ComfyUI is wanted: starts it if nothing answers at its URL, and again when it exits.
    pub async fn supervise(self, launch: config::Launch, logs: PathBuf) {
        let log = logs.join("comfyui.log");
        let mut wanted = self.wanted.subscribe();
        loop {
            // Cannot fail: we hold the sender ourselves.
            let _ = wanted.wait_for(|wanted| *wanted).await;
            if self.stats().await.is_ok() {
                self.mark_used();
                tracing::info!("using the ComfyUI already running at {}", self.url);
                while self.stats().await.is_ok() {
                    sleep(Duration::from_secs(5)).await;
                }
            }
            let mut command = Command::new(&launch.python);
            command
                .arg("-s")
                .arg("main.py")
                .args(&launch.args)
                .current_dir(&launch.dir)
                .env("PYTHONIOENCODING", "utf-8")
                // Makes ComfyUI-Manager's "Restart" button exit, so that we start it again,
                // instead of it replacing itself with a process we don't know about.
                .env("__COMFY_CLI_SESSION__", logs.join("comfyui-session"));
            tracing::info!("starting ComfyUI, log: {}", log.display());
            match process::spawn(&mut command, &log) {
                Ok(mut child) => {
                    self.used.store(false, Ordering::Relaxed);
                    self.ours.store(true, Ordering::Relaxed);
                    let status = tokio::select! {
                        status = child.wait() => Some(status),
                        _ = wanted.wait_for(|wanted| !*wanted) => None,
                    };
                    if status.is_none()
                        && let Err(e) = child.kill().await
                    {
                        tracing::warn!("could not stop ComfyUI: {e}");
                    }
                    self.ours.store(false, Ordering::Relaxed);
                    let Some(status) = status else {
                        tracing::info!("stopped ComfyUI");
                        continue;
                    };
                    tracing::warn!("ComfyUI exited ({status:?})\n{}", process::log_tail(&log));
                }
                Err(e) => tracing::error!("{e:#}"),
            }
            sleep(Duration::from_secs(3)).await;
        }
    }
}

fn describe_rejection(body: &Value) -> String {
    let mut parts = vec![body["error"]["message"].as_str().unwrap_or("?").to_owned()];
    for (node, info) in body["node_errors"].as_object().into_iter().flatten() {
        for error in info["errors"].as_array().into_iter().flatten() {
            let text = |key: &str| error[key].as_str().unwrap_or("").to_owned();
            parts.push(format!(
                "node {node}: {} {}",
                text("message"),
                text("details")
            ));
        }
    }
    parts.join("; ")
}

/// Every output file (images, video, audio...) in a history entry.
fn files(outputs: &Value) -> Vec<Value> {
    outputs
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, node)| node.as_object())
        .flatten()
        .filter_map(|(_, items)| items.as_array())
        .flatten()
        .filter(|item| item["filename"].is_string())
        .map(|item| {
            json!({ "filename": item["filename"], "subfolder": item["subfolder"], "type": item["type"] })
        })
        .collect()
}
