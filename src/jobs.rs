//! Workflow jobs. Kept in memory only: a restart forgets them (the files stay on disk).

use crate::{
    comfy::Outcome,
    gpu::{Gpu, Ticket},
    workflow::Lora,
};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

const KEEP_FINISHED: usize = 200;

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Serialize)]
pub struct Job {
    pub id: String,
    pub workflow: String,
    pub status: Status,
    /// The values used, including a random seed.
    pub params: Map<String, Value>,
    pub loras: Vec<Lora>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub files: Vec<Value>,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    #[serde(skip)]
    pub cancel: CancellationToken,
}

pub struct Jobs {
    jobs: Mutex<HashMap<String, Job>>,
    /// Copies of the results, so they can be served while ComfyUI is off.
    cache: PathBuf,
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

impl Jobs {
    /// Empties `cache`: jobs do not survive a restart, so neither do their copies.
    pub fn new(cache: PathBuf) -> Result<Self> {
        if cache.exists() {
            std::fs::remove_dir_all(&cache)?;
        }
        std::fs::create_dir_all(&cache)?;
        Ok(Self {
            jobs: Mutex::default(),
            cache,
        })
    }

    pub fn file_path(&self, id: &str, index: usize) -> PathBuf {
        self.cache.join(id).join(index.to_string())
    }

    pub fn get(&self, id: &str) -> Option<Job> {
        self.jobs.lock().unwrap().get(id).cloned()
    }

    pub fn list(&self) -> Vec<Job> {
        let mut jobs: Vec<Job> = self.jobs.lock().unwrap().values().cloned().collect();
        jobs.sort_by_key(|job| std::cmp::Reverse(job.created_at));
        jobs
    }

    fn update(&self, id: &str, change: impl FnOnce(&mut Job)) {
        if let Some(job) = self.jobs.lock().unwrap().get_mut(id) {
            change(job);
        }
    }

    fn insert(&self, job: Job) {
        let mut jobs = self.jobs.lock().unwrap();
        let mut finished: Vec<(u64, String)> = jobs
            .values()
            .filter_map(|job| Some((job.finished_at?, job.id.clone())))
            .collect();
        finished.sort();
        let excess = (finished.len() + 1).saturating_sub(KEEP_FINISHED);
        for (_, id) in finished.into_iter().take(excess) {
            jobs.remove(&id);
            let _ = std::fs::remove_dir_all(self.cache.join(&id));
        }
        jobs.insert(job.id.clone(), job);
    }
}

pub struct NewJob {
    pub workflow: String,
    pub graph: Value,
    pub params: Map<String, Value>,
    pub loras: Vec<Lora>,
}

pub fn start(jobs: Arc<Jobs>, gpu: Arc<Gpu>, ticket: Ticket, new: NewJob, limit: Duration) -> Job {
    let job = Job {
        id: uuid::Uuid::new_v4().to_string(),
        workflow: new.workflow,
        status: Status::Queued,
        params: new.params,
        loras: new.loras,
        error: None,
        files: Vec::new(),
        created_at: now(),
        started_at: None,
        finished_at: None,
        cancel: CancellationToken::new(),
    };
    jobs.insert(job.clone());
    let (id, cancel) = (job.id.clone(), job.cancel.clone());
    tokio::spawn(async move {
        let result = run(&jobs, &gpu, ticket, &id, &new.graph, &cancel, limit).await;
        jobs.update(&id, |job| {
            job.finished_at = Some(now());
            match result {
                Ok(Some(files)) => {
                    job.status = Status::Succeeded;
                    job.files = files;
                }
                Ok(None) => job.status = Status::Cancelled,
                Err(e) => {
                    tracing::warn!("job {id} failed: {e:#}");
                    job.status = Status::Failed;
                    job.error = Some(format!("{e:#}"));
                }
            }
        });
    });
    job
}

/// `Ok(None)` means cancelled.
async fn run(
    jobs: &Jobs,
    gpu: &Gpu,
    ticket: Ticket,
    id: &str,
    graph: &Value,
    cancel: &CancellationToken,
    limit: Duration,
) -> Result<Option<Vec<Value>>> {
    let _lease = tokio::select! {
        _ = cancel.cancelled() => return Ok(None),
        lease = gpu.lease_for_comfy(ticket) => lease?,
    };
    jobs.update(id, |job| {
        job.status = Status::Running;
        job.started_at = Some(now());
    });
    let prompt = gpu.comfy.submit(graph).await?;
    let start = Instant::now();
    let mut problems = 0;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                stop(gpu, &prompt).await;
                return Ok(None);
            }
            _ = sleep(Duration::from_millis(300)) => {}
        }
        if start.elapsed() > limit {
            stop(gpu, &prompt).await;
            bail!("took longer than {} s", limit.as_secs());
        }
        // Order matters: a prompt leaves the queue before it shows up in the history.
        let active = gpu.comfy.active_prompts().await;
        match (active, gpu.comfy.outcome(&prompt).await) {
            (_, Ok(Some(Outcome::Success(files)))) => {
                return Ok(Some(collect(jobs, gpu, id, files).await?));
            }
            (_, Ok(Some(Outcome::Error(message)))) => bail!(message),
            (Ok(active), Ok(None)) if active.contains(&prompt) => problems = 0,
            // Not in the queue nor the history, or not answering: ComfyUI may have restarted.
            _ => {
                problems += 1;
                if problems >= 20 {
                    bail!("ComfyUI lost the job (did it crash or restart?)");
                }
            }
        }
    }
}

/// Copies the results out of ComfyUI while we still hold the lease, which keeps it running.
async fn collect(jobs: &Jobs, gpu: &Gpu, id: &str, mut files: Vec<Value>) -> Result<Vec<Value>> {
    tokio::fs::create_dir_all(jobs.cache.join(id)).await?;
    for (index, file) in files.iter_mut().enumerate() {
        let kind = gpu.comfy.download(file, &jobs.file_path(id, index)).await;
        file["content_type"] = json!(kind.context("cannot fetch the result from ComfyUI")?);
        file["url"] = json!(format!("/jobs/{id}/files/{index}"));
    }
    Ok(files)
}

/// Stops a prompt and waits until ComfyUI has let go of it.
async fn stop(gpu: &Gpu, prompt: &str) {
    if let Err(e) = gpu.comfy.cancel(prompt).await {
        tracing::warn!("could not cancel in ComfyUI: {e:#}");
    }
    for _ in 0..120 {
        match gpu.comfy.active_prompts().await {
            Ok(active) if active.iter().any(|p| p == prompt) => {
                sleep(Duration::from_millis(500)).await
            }
            _ => return,
        }
    }
}
