mod comfy;
mod config;
mod error;
mod gpu;
mod jobs;
mod models;
mod process;
mod vram;
mod workflow;

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, OriginalUri, Path as UrlPath, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use error::ApiError;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_util::io::ReaderStream;

type ApiResult<T> = Result<T, ApiError>;

struct App {
    gpu: Arc<gpu::Gpu>,
    jobs: Arc<jobs::Jobs>,
    http: reqwest::Client,
    workflows: PathBuf,
    job_timeout: Duration,
    allow: Vec<config::Network>,
    card: Option<vram::Card>,
    launches_comfy: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env();
    tracing_subscriber::fmt()
        .with_env_filter(filter.unwrap_or_else(|_| "info".into()))
        .init();
    process::tie_children_to_us().context("cannot create a job object")?;

    let path = std::env::args().nth(1).unwrap_or("config.toml".into());
    let path = std::path::absolute(path)?;
    let config = config::Config::load(&path)?;
    let home = path.parent().context("config has no folder")?;
    let logs = home.join("logs");
    std::fs::create_dir_all(&logs)?;

    // Everything we call is on this machine, so a system proxy must not get in the way.
    let http = reqwest::Client::builder()
        .no_proxy()
        // Windows needs 2 s to notice that nothing listens on a local port.
        .connect_timeout(Duration::from_millis(500))
        .build()?;
    let on_demand = config.comfy.launch.as_ref().is_some_and(|l| l.on_demand);
    let comfy = comfy::Comfy::new(http.clone(), config.comfy.url, on_demand);
    let comfy_timeout = config
        .comfy
        .launch
        .as_ref()
        .map_or(5, |l| l.start_timeout_secs);
    let launches_comfy = config.comfy.launch.is_some();
    if let Some(launch) = config.comfy.launch {
        tokio::spawn(comfy.clone().supervise(launch, logs.clone()));
    }
    let card = vram::detect(&config.llama).await;
    match &card {
        Some(card) => tracing::info!("graphics card: {} ({})", card.name, card.id),
        None => tracing::warn!("llama-server does not see the graphics card"),
    }
    let gpu = Arc::new(gpu::Gpu::new(
        http.clone(),
        comfy,
        Duration::from_secs(comfy_timeout),
        models::Models::new(path.clone(), config.llama),
        config.server.max_queue,
        logs.join("llama.log"),
    ));
    let watcher = gpu.clone();
    tokio::spawn(async move { watcher.watch().await });

    let allowed: Vec<String> = config.server.allow.iter().map(|n| n.to_string()).collect();
    tracing::info!("allowed besides this computer: {}", allowed.join(", "));
    let app = Arc::new(App {
        gpu,
        jobs: Arc::new(jobs::Jobs::new(home.join(".gateway-cache"))?),
        http,
        workflows: config.server.workflows_dir,
        job_timeout: Duration::from_secs(config.comfy.job_timeout_secs),
        card,
        launches_comfy,
        allow: config.server.allow,
    });
    let listener = tokio::net::TcpListener::bind(config.server.listen)
        .await
        .with_context(|| format!("cannot listen on {}", config.server.listen))?;
    tracing::info!("listening on http://{}", config.server.listen);
    let service = router(app).into_make_service_with_connect_info::<SocketAddr>();
    tokio::select! {
        result = axum::serve(listener, service) => result?,
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
    }
    Ok(())
}

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/completions", post(chat))
        .route("/llm", get(show_llm))
        .route("/llm/switch", post(switch_llm))
        .route("/llm/args", post(set_llm_args))
        .route("/workflows", get(list_workflows))
        .route("/workflows/{name}/run", post(run_workflow))
        .route("/jobs", get(list_jobs))
        .route("/jobs/{id}", get(get_job))
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/jobs/{id}/files/{index}", get(get_file))
        .route("/images", post(upload_image))
        .route("/comfy/models/{folder}", get(list_comfy_models))
        .route("/comfy/start", post(start_comfy))
        .route("/gpu/release", post(release_gpu))
        .route("/health", get(health))
        .route("/", get(status_page))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .layer(DefaultBodyLimit::max(64 << 20))
        .with_state(app)
}

async fn guard(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(reason) = refusal(&app.allow, peer, request.headers()) {
        tracing::warn!("refused a request from {}: {reason}", peer.ip());
        return ApiError::forbidden(reason).into_response();
    }
    next.run(request).await
}

/// There is no login: the caller's address decides who may use the gateway.
fn refusal(allow: &[config::Network], peer: SocketAddr, headers: &HeaderMap) -> Option<String> {
    let ip = peer.ip().to_canonical();
    if !is_local(peer) && !allow.iter().any(|net| net.contains(ip)) {
        return Some(format!("{ip} is not in server.allow in config.toml"));
    }
    let direct = is_direct(headers);
    (!direct).then(|| "open the gateway by its IP address; other websites may not use it".into())
}

/// False if a website made the caller's browser send this. A foreign page gives itself away by
/// its `Origin`, or by its own domain in `Host` when it points that domain at our address.
fn is_direct(headers: &HeaderMap) -> bool {
    let text = |name| headers.get(name).map(|v| v.to_str().unwrap_or_default());
    let host = text(header::HOST).unwrap_or("localhost");
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next(),
        None => host.split(':').next(),
    };
    let name = name.unwrap_or_default();
    // Without a dot it is a computer name, which no website can have.
    let ours = name.parse::<IpAddr>().is_ok() || (!name.is_empty() && !name.contains('.'));
    let same = text(header::ORIGIN).is_none_or(|o| o.strip_prefix("http://") == Some(host));
    ours && same
}

async fn health(State(app): State<Arc<App>>) -> Json<Value> {
    let (comfy, vram_used) = tokio::join!(
        app.gpu.comfy.stats(),
        tokio::task::spawn_blocking(vram::used)
    );
    let comfy = comfy.ok();
    Json(json!({
        "status": "ok",
        "activity": app.gpu.activity(),
        "gpu_queue": app.gpu.pending(),
        "vram": {
            "used": vram_used.ok().flatten(),
            "total": app.card.as_ref().map(|card| card.total),
        },
        "card": app.card.as_ref().map(|card| &card.name),
        "llm_loaded": app.gpu.loaded_model(),
        "comfyui": {
            "running": comfy.is_some(),
            "starting": comfy.is_none() && app.launches_comfy && app.gpu.comfy.is_wanted(),
            "on_demand": app.gpu.comfy.is_on_demand(),
            "version": comfy.as_ref().map(|c| c["system"]["comfyui_version"].clone()),
        },
    }))
}

/// Built into the program, so there is no extra file to install.
async fn status_page() -> Response {
    let policy = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; \
                  connect-src 'self'; img-src blob: data:; base-uri 'none'; form-action 'none'; \
                  frame-ancestors 'none'";
    let headers = [
        (header::CONTENT_SECURITY_POLICY, policy),
        (header::CACHE_CONTROL, "no-cache"),
    ];
    (headers, Html(include_str!("../static/index.html"))).into_response()
}

async fn list_models(State(app): State<Arc<App>>) -> Json<Value> {
    let snapshot = app.gpu.models.snapshot();
    let models = snapshot.models.iter();
    let data: Vec<Value> = models
        .map(|m| json!({ "id": m.name, "object": "model", "owned_by": "local" }))
        .collect();
    Json(json!({ "object": "list", "data": data }))
}

/// The models and their settings, for the status page.
async fn show_llm(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Json<Value> {
    let snapshot = app.gpu.models.snapshot();
    let default = snapshot.default_model().map(|model| &model.name);
    let loaded = app.gpu.loaded_model();
    let models: Vec<Value> = snapshot
        .models
        .iter()
        .map(|model| {
            json!({
                "name": model.name,
                "size": model.size,
                "vision": model.mmproj.is_some(),
                "args": model.args,
                "default": default == Some(&model.name),
                "loaded": loaded.as_ref() == Some(&model.name),
            })
        })
        .collect();
    Json(json!({
        "models": models,
        "shared_args": snapshot.llama.args,
        "models_dir": snapshot.llama.models_dir,
        "problems": snapshot.problems,
        "can_edit": is_local(peer),
    }))
}

fn is_local(peer: SocketAddr) -> bool {
    peer.ip().to_canonical().is_loopback()
}

#[derive(serde::Deserialize)]
struct SwitchRequest {
    model: String,
}

/// Loads a model and, if that worked, makes it the default.
async fn switch_llm(
    State(app): State<Arc<App>>,
    Json(request): Json<SwitchRequest>,
) -> ApiResult<Json<Value>> {
    let models = &app.gpu.models;
    let snapshot = models.snapshot();
    let model = snapshot.find(&request.model);
    let model = model.ok_or_else(|| ApiError::not_found("no such model"))?;
    let ticket = app.gpu.ticket()?;
    let lease = app
        .gpu
        .lease_for_llama(ticket, &snapshot.launch(model))
        .await;
    drop(lease.map_err(|e| ApiError::backend(format!("{e:#}")))?);
    if snapshot.llama.default_model.as_ref() != Some(&model.name) {
        let saved = models.set_default(&model.name);
        saved.map_err(|e| ApiError::internal(format!("loaded, but not saved: {e:#}")))?;
    }
    Ok(Json(json!({ "default": model.name })))
}

#[derive(serde::Deserialize)]
struct ArgsRequest {
    model: String,
    args: Vec<String>,
}

/// Only from this computer: llama-server's options include reading and writing files.
async fn set_llm_args(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(request): Json<ArgsRequest>,
) -> ApiResult<StatusCode> {
    if !is_local(peer) {
        return Err(ApiError::forbidden(
            "settings can only be changed on the computer itself, at http://127.0.0.1",
        ));
    }
    let models = &app.gpu.models;
    if models.snapshot().find(&request.model).is_none() {
        return Err(ApiError::not_found("no such model"));
    }
    let saved = models.set_args(&request.model, &request.args);
    saved.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn chat(
    State(app): State<Arc<App>>,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> ApiResult<Response> {
    let request: Value = serde_json::from_slice(&body)
        .map_err(|e| ApiError::bad_request(format!("invalid JSON: {e}")))?;
    let snapshot = app.gpu.models.snapshot();
    let model = match request.get("model").and_then(Value::as_str) {
        Some(name) => snapshot.find(name),
        None => snapshot.default_model(),
    };
    let model = model.ok_or_else(|| ApiError::not_found("no such model; see /v1/models"))?;

    let ticket = app.gpu.ticket()?;
    // If the caller hangs up while waiting, axum drops this future and with it our queue place.
    let lease = app
        .gpu
        .lease_for_llama(ticket, &snapshot.launch(model))
        .await;
    let (lease, url, key) = lease.map_err(|e| ApiError::backend(format!("{e:#}")))?;
    let upstream = app
        .http
        .post(format!("{url}{}", uri.path()))
        .bearer_auth(key)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| ApiError::backend(format!("llama-server: {e}")))?;

    let mut response = Response::builder().status(upstream.status());
    if let Some(kind) = upstream.headers().get(header::CONTENT_TYPE) {
        response = response.header(header::CONTENT_TYPE, kind);
    }
    // Buffering here means a slow reader cannot keep the GPU to itself.
    let (sender, receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let _lease = lease;
        let mut chunks = upstream.bytes_stream();
        loop {
            tokio::select! {
                // The caller hung up: dropping the upstream request stops the generation.
                _ = sender.closed() => break,
                chunk = chunks.next() => match chunk {
                    Some(chunk) => if sender.send(chunk).is_err() { break },
                    None => break,
                },
            }
        }
    });
    let body = Body::from_stream(UnboundedReceiverStream::new(receiver));
    response
        .body(body)
        .map_err(|e| ApiError::internal(e.to_string()))
}

async fn list_workflows(State(app): State<Arc<App>>) -> ApiResult<Json<Value>> {
    let mut all = Vec::new();
    for name in workflow::list(&app.workflows)? {
        // One broken file should not hide the others.
        all.push(match workflow::Workflow::load(&app.workflows, &name) {
            Ok(mut workflow) => workflow.describe(&name),
            Err(e) => json!({ "name": name, "error": e.message }),
        });
    }
    Ok(Json(json!({ "workflows": all })))
}

async fn run_workflow(
    State(app): State<Arc<App>>,
    UrlPath(name): UrlPath<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let request: workflow::RunRequest = if body.is_empty() {
        Default::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("invalid JSON: {e}")))?
    };
    let mut workflow = workflow::Workflow::load(&app.workflows, &name)?;
    let params = workflow.apply(&request)?;
    let new = jobs::NewJob {
        workflow: name,
        graph: Value::Object(workflow.graph),
        params,
        loras: request.loras,
    };
    let ticket = app.gpu.ticket()?;
    let job = jobs::start(
        app.jobs.clone(),
        app.gpu.clone(),
        ticket,
        new,
        app.job_timeout,
    );
    Ok((StatusCode::ACCEPTED, Json(job)).into_response())
}

async fn list_jobs(State(app): State<Arc<App>>) -> Json<Value> {
    Json(json!({ "jobs": app.jobs.list() }))
}

fn find_job(app: &App, id: &str) -> ApiResult<jobs::Job> {
    let job = app.jobs.get(id);
    job.ok_or_else(|| ApiError::not_found("no such job"))
}

async fn get_job(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Json<jobs::Job>> {
    find_job(&app, &id).map(Json)
}

async fn cancel_job(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Response> {
    let job = find_job(&app, &id)?;
    job.cancel.cancel();
    // The job turns "cancelled" once ComfyUI has really stopped; finished jobs stay as they are.
    Ok((StatusCode::ACCEPTED, Json(job)).into_response())
}

async fn get_file(
    State(app): State<Arc<App>>,
    UrlPath((id, index)): UrlPath<(String, usize)>,
) -> ApiResult<Response> {
    let job = find_job(&app, &id)?;
    let file = job.files.get(index);
    let file = file.ok_or_else(|| ApiError::not_found("no such file"))?;
    let data = tokio::fs::File::open(app.jobs.file_path(&job.id, index)).await;
    let data = data.map_err(|e| ApiError::internal(format!("result is gone: {e}")))?;
    let kind = file["content_type"].as_str().unwrap_or_default().to_owned();
    let body = Body::from_stream(ReaderStream::new(data));
    Ok(([(header::CONTENT_TYPE, kind)], body).into_response())
}

/// Multipart upload with an `image` field; use the returned name in a workflow's LoadImage param.
async fn upload_image(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let kind = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let kind = kind.filter(|k| k.starts_with("multipart/form-data"));
    let kind = kind.ok_or_else(|| ApiError::bad_request("send multipart/form-data"))?;
    app.gpu.start_comfy().await.map_err(ApiError::backend)?;
    let reply = app.gpu.comfy.upload(kind, body).await;
    reply.map(Json).map_err(ApiError::backend)
}

/// What ComfyUI has installed, e.g. /comfy/models/loras.
async fn list_comfy_models(
    State(app): State<Arc<App>>,
    UrlPath(folder): UrlPath<String>,
) -> ApiResult<Json<Value>> {
    if !folder
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(ApiError::not_found("no such folder"));
    }
    app.gpu.start_comfy().await.map_err(ApiError::backend)?;
    let names = app.gpu.comfy.models(&folder).await;
    let names = names.map_err(ApiError::backend)?;
    Ok(Json(json!({ "folder": folder, "files": names })))
}

/// For opening the ComfyUI page while it is off. Does not wait for it.
async fn start_comfy(State(app): State<Arc<App>>) -> StatusCode {
    app.gpu.comfy.start();
    StatusCode::ACCEPTED
}

async fn release_gpu(State(app): State<Arc<App>>) -> StatusCode {
    app.gpu.release_all().await;
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_this_computer_is_local() {
        let local = |ip: &str| super::is_local((ip.parse::<std::net::IpAddr>().unwrap(), 1).into());
        assert!(local("127.0.0.1") && local("::1") && local("::ffff:127.0.0.1"));
        assert!(!local("192.168.1.5") && !local("::ffff:192.168.1.5"));
    }

    #[test]
    fn only_listed_addresses_get_in() {
        let allow = [super::config::Network::try_from("192.168.1.0/24".to_owned()).unwrap()];
        let refused = |ip: &str| {
            let peer = (ip.parse::<std::net::IpAddr>().unwrap(), 5000).into();
            super::refusal(&allow, peer, &super::HeaderMap::new()).is_some()
        };
        assert!(!refused("127.0.0.1") && !refused("192.168.1.7") && !refused("::ffff:192.168.1.7"));
        assert!(refused("192.168.2.7") && refused("26.1.2.3") && refused("8.8.8.8"));
    }

    #[test]
    fn websites_cannot_use_a_visitors_browser() {
        let direct = |host: &str, origin: Option<&str>| {
            let mut headers = super::HeaderMap::new();
            headers.insert("host", host.parse().unwrap());
            if let Some(origin) = origin {
                headers.insert("origin", origin.parse().unwrap());
            }
            super::is_direct(&headers)
        };
        assert!(direct("26.1.2.3:9000", None) && direct("[::1]:9000", None));
        assert!(direct("my-pc:9000", Some("http://my-pc:9000")));
        assert!(!direct("127.0.0.1:9000", Some("https://evil.example")));
        assert!(!direct("127.0.0.1:9000", Some("null")));
        assert!(!direct("127.0.0.1:9000", Some("http://127.0.0.1:3000")));
        assert!(!direct(
            "evil.example:9000",
            Some("http://evil.example:9000")
        ));
    }
}
