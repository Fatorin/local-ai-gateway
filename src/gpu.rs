//! Decides who may use the GPU. One lease exists; tokio's mutex hands it out in FIFO order.
//! Taking it for one backend first makes the other one give up its VRAM.

use crate::{
    comfy::Comfy,
    error::ApiError,
    models::{Launch, Models},
    process,
};
use anyhow::{Result, bail};
use reqwest::Client;
use serde::Serialize;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command},
    sync::{Mutex, OwnedMutexGuard},
    time::sleep,
};

pub struct Gpu {
    pub comfy: Comfy,
    pub models: Models,
    comfy_timeout: Duration,
    http: Client,
    log: PathBuf,
    state: Arc<Mutex<State>>,
    loaded: StdMutex<Option<String>>,
    activity: Arc<StdMutex<Activity>>,
    pending: Arc<AtomicUsize>,
    max_queue: usize,
}

#[derive(Default)]
struct State {
    llama: Option<Running>,
}

struct Running {
    launch: Launch,
    key: String,
    child: Child,
    ready: bool,
    last_used: Instant,
}

/// A place in the queue; counted from arrival until the work is done.
pub struct Ticket(Arc<AtomicUsize>);

impl Drop for Ticket {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What the lease is being used for, for the status page.
#[derive(Clone, Copy, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Activity {
    #[default]
    Idle,
    /// Unloading one side or loading the other.
    Switching,
    Llm,
    Comfyui,
}

/// Goes back to idle when dropped, however the work ended.
struct ActivityGuard(Arc<StdMutex<Activity>>);

impl ActivityGuard {
    fn set(&self, activity: Activity) {
        *self.0.lock().unwrap() = activity;
    }
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.set(Activity::Idle);
    }
}

/// Exclusive use of the GPU until dropped. Fields drop in order, so the lock must stay last:
/// otherwise we could overwrite the next holder's activity.
pub struct Lease {
    _activity: ActivityGuard,
    _ticket: Ticket,
    state: OwnedMutexGuard<State>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(running) = &mut self.state.llama {
            running.last_used = Instant::now();
        }
    }
}

impl Gpu {
    pub fn new(
        http: Client,
        comfy: Comfy,
        comfy_timeout: Duration,
        models: Models,
        max_queue: usize,
        log: PathBuf,
    ) -> Self {
        Self {
            comfy,
            models,
            comfy_timeout,
            http,
            log,
            state: Arc::default(),
            loaded: StdMutex::default(),
            activity: Arc::default(),
            pending: Arc::default(),
            max_queue,
        }
    }

    pub fn ticket(&self) -> Result<Ticket, ApiError> {
        let ticket = Ticket(self.pending.clone());
        if self.pending.fetch_add(1, Ordering::Relaxed) >= self.max_queue {
            return Err(ApiError::busy());
        }
        Ok(ticket)
    }

    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }

    pub fn loaded_model(&self) -> Option<String> {
        self.loaded.lock().unwrap().clone()
    }

    pub fn activity(&self) -> Activity {
        *self.activity.lock().unwrap()
    }

    /// Call only while holding the lock on `state`.
    fn begin(&self) -> ActivityGuard {
        let guard = ActivityGuard(self.activity.clone());
        guard.set(Activity::Switching);
        guard
    }

    /// Starts ComfyUI if it is off and waits until it answers.
    pub async fn start_comfy(&self) -> Result<()> {
        self.comfy.start();
        self.comfy.wait_ready(self.comfy_timeout).await
    }

    pub async fn lease_for_comfy(&self, ticket: Ticket) -> Result<Lease> {
        // Waiting for ComfyUI to boot must not block chat requests. When it runs on demand it can
        // only start later, once the LLM is gone.
        if !self.comfy.is_on_demand() {
            self.comfy.wait_ready(self.comfy_timeout).await?;
        }
        let mut state = self.state.clone().lock_owned().await;
        let activity = self.begin();
        self.stop_llama(&mut state).await;
        // Even if it was up before, it may have been restarted while we were queued.
        self.start_comfy().await?;
        self.comfy.mark_used();
        activity.set(Activity::Comfyui);
        Ok(Lease {
            _activity: activity,
            _ticket: ticket,
            state,
        })
    }

    /// The lease, plus a request builder's worth of address: (base url, key).
    pub async fn lease_for_llama(
        &self,
        ticket: Ticket,
        launch: &Launch,
    ) -> Result<(Lease, String, String)> {
        let mut state = self.state.clone().lock_owned().await;
        let activity = self.begin();
        self.quiet_comfy().await;
        let key = self.start_llama(&mut state, launch).await?;
        activity.set(Activity::Llm);
        let lease = Lease {
            _activity: activity,
            _ticket: ticket,
            state,
        };
        Ok((lease, format!("http://127.0.0.1:{}", launch.port), key))
    }

    /// Unloads everything, e.g. before playing a game.
    pub async fn release_all(&self) {
        let mut state = self.state.lock().await;
        self.stop_llama(&mut state).await;
        self.comfy.mark_used();
        self.quiet_comfy().await;
    }

    /// Waits for prompts queued straight from the ComfyUI page, then has ComfyUI free its VRAM.
    async fn quiet_comfy(&self) {
        // An error means ComfyUI is not running, so it holds nothing.
        while let Ok(active) = self.comfy.active_prompts().await {
            if active.is_empty() {
                if let Err(e) = self.comfy.give_back_vram().await {
                    tracing::warn!("ComfyUI did not free its VRAM: {e:#}");
                }
                return;
            }
            self.comfy.mark_used();
            sleep(Duration::from_millis(500)).await;
        }
    }

    /// Cancel-safe: a dropped request leaves the model loading, and the next one picks it up.
    async fn start_llama(&self, state: &mut State, launch: &Launch) -> Result<String> {
        let name = &launch.model;
        if let Some(running) = &mut state.llama {
            let alive = running.child.try_wait()?.is_none();
            // Also differs when the settings were changed.
            let same = running.launch.exe == launch.exe && running.launch.args == launch.args;
            if alive && running.ready && same {
                return Ok(running.key.clone());
            }
            if !alive || !same {
                self.stop_llama(state).await;
            }
        }
        if state.llama.is_none() {
            // Otherwise we could end up talking to somebody else's server.
            if std::net::TcpListener::bind(("127.0.0.1", launch.port)).is_err() {
                bail!("port {} is in use; change llama.port", launch.port);
            }
            let key = uuid::Uuid::new_v4().to_string();
            let mut command = Command::new(&launch.exe);
            command.args(&launch.args).env("LLAMA_API_KEY", &key);
            tracing::info!("loading {name}");
            state.llama = Some(Running {
                launch: launch.clone(),
                key,
                child: process::spawn(&mut command, &self.log)?,
                ready: false,
                last_used: Instant::now(),
            });
        }
        let health = format!("http://127.0.0.1:{}/health", launch.port);
        let start = Instant::now();
        while let Some(running) = &mut state.llama {
            if let Some(status) = running.child.try_wait()? {
                state.llama = None;
                tracing::error!("llama-server exited:\n{}", process::log_tail(&self.log));
                let reason = process::log_errors(&self.log);
                bail!("could not load {name} ({status}); see logs/llama.log. {reason}");
            }
            let request = self.http.get(&health).timeout(Duration::from_secs(2));
            if matches!(request.send().await, Ok(r) if r.status().is_success()) {
                running.ready = true;
                *self.loaded.lock().unwrap() = Some(name.clone());
                tracing::info!("{name} ready after {:.1?}", start.elapsed());
                return Ok(running.key.clone());
            }
            if start.elapsed() > Duration::from_secs(launch.start_timeout_secs) {
                self.stop_llama(state).await;
                bail!("{name} did not finish loading in time");
            }
            sleep(Duration::from_millis(200)).await;
        }
        bail!("{name} was unloaded while loading")
    }

    /// Ending the process is the one unload that works the same on every GPU vendor.
    async fn stop_llama(&self, state: &mut State) {
        if let Some(running) = &mut state.llama {
            if let Err(e) = running.child.kill().await {
                tracing::warn!("could not stop llama-server: {e}");
            }
            tracing::info!("unloaded {}", running.launch.model);
            state.llama = None;
        }
        *self.loaded.lock().unwrap() = None;
    }

    /// Unloads an idle LLM, and makes room when someone uses the ComfyUI page directly.
    pub async fn watch(&self) {
        loop {
            sleep(Duration::from_secs(1)).await;
            let page_in_use =
                matches!(self.comfy.active_prompts().await, Ok(active) if !active.is_empty());
            if page_in_use {
                self.comfy.mark_used();
            }
            let Ok(mut state) = self.state.try_lock() else {
                continue;
            };
            let idle = Duration::from_secs(self.models.settings().0.idle_unload_secs);
            let expired = matches!(&state.llama, Some(running)
                if !idle.is_zero() && running.last_used.elapsed() > idle);
            if state.llama.is_some() && (page_in_use || expired) {
                self.stop_llama(&mut state).await;
            }
        }
    }
}
