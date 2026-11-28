//! Axum router, authentication middleware, timeouts and the four MVP endpoints.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use application::agent_access::{AgentAccessError, AgentApi};
use application::captures::{CaptureApi, IngestError, Receipt};
use application::context::ContextError;
use application::injection::{ContextApi, InjectionOutcome, InjectionRequest, InjectionTrigger};
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use integration_contracts::capture::{CaptureEnvelope, CAPTURE_ENVELOPE_SCHEMA_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::constant_time_eq;
use crate::discovery::{
    generate_instance_id, remove_runtime_files, write_runtime_files, DiscoveryInfo,
    PROTOCOL_VERSION,
};
use crate::error::ApiError;

/// Default request body limit: 4 MiB (ticket 09 decision 6).
pub const DEFAULT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Default whole-request processing timeout (ticket 09 decision 6).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Runtime configuration for the local API.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Protocol version advertised to adapters.
    pub protocol_version: u32,
    /// Per-session instance identifier.
    pub instance_id: String,
    /// Bearer token required on every endpoint.
    pub token: String,
    /// Maximum accepted body size in bytes.
    pub max_body_bytes: usize,
    /// Whole-request timeout (headers, body read and handler).
    pub request_timeout: Duration,
}

impl ApiConfig {
    /// Builds a config with the ticket defaults for limits and timeout.
    pub fn new(token: String, instance_id: String) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            instance_id,
            token,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }
}

/// Shared router state.
#[derive(Clone)]
struct AppState {
    api: Arc<dyn CaptureApi>,
    services: OptionalServices,
    config: ApiConfig,
}

/// Asks the resident process to show its window (ADR-0019).
pub type ShowWindow = Arc<dyn Fn() + Send + Sync>;

/// Registers a folder in the resident process and returns a clear message.
pub type RegisterProject = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// Use cases whose routes exist only when they are set.
#[derive(Clone, Default)]
pub struct OptionalServices {
    /// Context injection: `POST /v1/context`.
    pub context: Option<Arc<dyn ContextApi>>,
    /// Read-only agent access: `POST /v1/agent/decision` and `/v1/agent/search`.
    pub agent: Option<Arc<dyn AgentApi>>,
    /// Shows the window of a resident process: `POST /v1/app/show`.
    pub show: Option<ShowWindow>,
    /// Registers a folder and drains its quarantine: `POST /v1/projects`.
    pub register_project: Option<RegisterProject>,
}

/// Builds the router with the capture endpoints only.
pub fn router(api: Arc<dyn CaptureApi>, config: ApiConfig) -> Router {
    router_with_services(api, OptionalServices::default(), config)
}

/// Builds the router with the capture endpoints and the services that are set.
pub fn router_with_services(
    api: Arc<dyn CaptureApi>,
    services: OptionalServices,
    config: ApiConfig,
) -> Router {
    let mut routes = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/captures", post(create_capture))
        .route("/v1/captures/{id}", get(get_capture));
    if services.context.is_some() {
        routes = routes.route("/v1/context", post(prepare_context));
    }
    if services.agent.is_some() {
        routes = routes
            .route("/v1/agent/decision", post(agent_decision))
            .route("/v1/agent/search", post(agent_search))
            .route("/v1/agent/file", post(agent_file));
    }
    if services.show.is_some() {
        routes = routes.route("/v1/app/show", post(show_app));
    }
    if services.register_project.is_some() {
        routes = routes.route("/v1/projects", post(register_project));
    }
    let state = AppState {
        api,
        services,
        config: config.clone(),
    };
    routes
        .layer(middleware::from_fn_with_state(state.clone(), authorize))
        .layer(DefaultBodyLimit::max(config.max_body_bytes))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            with_request_timeout,
        ))
        .with_state(state)
}

/// Binds an ephemeral port on IPv4 loopback only.
pub async fn bind_loopback() -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(("127.0.0.1", 0)).await
}

/// Serves the router until the task is dropped or aborted.
pub async fn serve(listener: tokio::net::TcpListener, router: Router) -> std::io::Result<()> {
    axum::serve(listener, router).await
}

/// Configuration for [`ApiServer::start`].
#[derive(Clone)]
pub struct ApiServerConfig {
    /// The use case the API exposes.
    pub api: Arc<dyn CaptureApi>,
    /// Optional use cases; their routes exist only when set.
    pub services: OptionalServices,
    /// Directory receiving `discovery.json` and `api-token`.
    pub runtime_dir: PathBuf,
    /// Protocol version advertised to adapters.
    pub protocol_version: u32,
    /// Maximum accepted body size in bytes.
    pub max_body_bytes: usize,
    /// Whole-request timeout (headers, body read and handler).
    pub request_timeout: Duration,
}

impl ApiServerConfig {
    /// Builds a config with the ticket defaults for limits and timeout.
    pub fn new(api: Arc<dyn CaptureApi>, runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            api,
            services: OptionalServices::default(),
            runtime_dir: runtime_dir.into(),
            protocol_version: PROTOCOL_VERSION,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }
}

/// Failure while starting the local API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiServerError {
    /// Binding, file writing or thread setup failed.
    Io(String),
    /// The system RNG could not provide token entropy.
    Entropy(String),
}

impl std::fmt::Display for ApiServerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "local API setup failed: {message}"),
            Self::Entropy(message) => write!(formatter, "local API token failed: {message}"),
        }
    }
}

impl std::error::Error for ApiServerError {}

/// A running local API: its address, discovery data, token and shutdown handle.
pub struct RunningApi {
    address: SocketAddr,
    discovery: DiscoveryInfo,
    token: String,
    runtime_dir: PathBuf,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RunningApi {
    /// Actual bound loopback address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Discovery data written for the adapter.
    pub fn discovery(&self) -> &DiscoveryInfo {
        &self.discovery
    }

    /// Bearer token required by every endpoint.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Stops the server, joins its runtime thread and removes the session files.
    pub fn shutdown(mut self) {
        self.stop();
    }

    /// Idempotent stop used by [`RunningApi::shutdown`] and `Drop`.
    fn stop(&mut self) {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        remove_runtime_files(&self.runtime_dir);
    }
}

impl Drop for RunningApi {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts the loopback API on its own Tokio runtime thread.
pub struct ApiServer;

impl ApiServer {
    /// Binds loopback, writes discovery/token and serves until shutdown.
    pub fn start(config: ApiServerConfig) -> Result<RunningApi, ApiServerError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| ApiServerError::Io(error.to_string()))?;
        let listener = runtime
            .block_on(bind_loopback())
            .map_err(|error| ApiServerError::Io(error.to_string()))?;
        let address = listener
            .local_addr()
            .map_err(|error| ApiServerError::Io(error.to_string()))?;
        let token = crate::auth::generate_token()
            .map_err(|error| ApiServerError::Entropy(error.to_string()))?;
        let instance_id = generate_instance_id();
        let discovery = DiscoveryInfo {
            protocol_version: config.protocol_version,
            port: address.port(),
            instance_id: instance_id.clone(),
        };
        write_runtime_files(&config.runtime_dir, &discovery, &token)
            .map_err(|error| ApiServerError::Io(error.to_string()))?;

        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let router = router_with_services(
            config.api,
            config.services,
            ApiConfig {
                protocol_version: config.protocol_version,
                instance_id,
                token: token.clone(),
                max_body_bytes: config.max_body_bytes,
                request_timeout: config.request_timeout,
            },
        );

        let runtime_dir = config.runtime_dir.clone();
        let thread = match std::thread::Builder::new()
            .name("xemnas-local-api".to_string())
            .spawn(move || {
                let _ = runtime.block_on(async move {
                    axum::serve(listener, router)
                        .with_graceful_shutdown(async {
                            let _ = shutdown_rx.await;
                        })
                        .await
                });
            }) {
            Ok(thread) => thread,
            Err(error) => {
                remove_runtime_files(&runtime_dir);
                return Err(ApiServerError::Io(error.to_string()));
            }
        };

        Ok(RunningApi {
            address,
            discovery,
            token,
            runtime_dir,
            shutdown: Some(shutdown),
            thread: Some(thread),
        })
    }
}

/// Rejects browser origins and enforces the bearer token.
async fn authorize(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if request.headers().contains_key(axum::http::header::ORIGIN) {
        return ApiError::Forbidden.into_response();
    }
    let provided = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match provided {
        Some(token) if constant_time_eq(token.as_bytes(), state.config.token.as_bytes()) => {
            next.run(request).await
        }
        _ => ApiError::Unauthorized.into_response(),
    }
}

/// Applies the whole-request timeout around the inner service.
async fn with_request_timeout(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    match tokio::time::timeout(state.config.request_timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_elapsed) => ApiError::GatewayTimeout.into_response(),
    }
}

/// Health probe.
async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "protocol_version": state.config.protocol_version,
        "instance_id": state.config.instance_id,
    }))
}

/// Adapter-facing capabilities.
async fn capabilities(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "protocol_version": state.config.protocol_version,
        "capture_schema_versions": [CAPTURE_ENVELOPE_SCHEMA_VERSION],
        "max_body_bytes": state.config.max_body_bytes,
        "context": state.services.context.is_some(),
        "agent": state.services.agent.is_some(),
        "app_show": state.services.show.is_some(),
        "register_project": state.services.register_project.is_some(),
    }))
}

/// Body of `POST /v1/projects`.
#[derive(Debug, Deserialize)]
struct RegisterBody {
    directory: String,
}

/// Registers a folder in the resident process; the CLI delegates here when
/// another instance owns the database.
async fn register_project(
    State(state): State<AppState>,
    payload: Result<Json<RegisterBody>, JsonRejection>,
) -> Response {
    let Some(register) = state.services.register_project.clone() else {
        return ApiError::NotFound.into_response();
    };
    let Ok(Json(body)) = payload else {
        return ApiError::BadRequest.into_response();
    };
    match register(body.directory.trim()) {
        Ok(message) => Json(json!({ "message": message })).into_response(),
        Err(message) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
        }
    }
}

/// Asks the resident process to show its window; a second launch uses it.
async fn show_app(State(state): State<AppState>) -> Json<Value> {
    let shown = if let Some(show) = &state.services.show {
        show();
        true
    } else {
        false
    };
    Json(json!({ "shown": shown }))
}

/// Most files one `POST /v1/context` may name.
const MAX_CONTEXT_FILES: usize = 50;

/// Body of `POST /v1/context`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextBody {
    canonical_path: String,
    session_id: String,
    /// The user's prompt; may be empty for an edit.
    #[serde(default)]
    prompt: String,
    /// Files involved: cited, recently edited or just edited (ADR-0005).
    #[serde(default)]
    files: Vec<String>,
    /// `prompt` (default) or `edit`.
    #[serde(default)]
    trigger: Option<String>,
}

/// Response of `POST /v1/context`.
#[derive(Serialize)]
struct ContextResponse {
    mode: &'static str,
    context: Option<String>,
    tokens: usize,
    items: usize,
    omitted: usize,
}

impl From<InjectionOutcome> for ContextResponse {
    fn from(outcome: InjectionOutcome) -> Self {
        Self {
            mode: outcome.mode.as_str(),
            context: outcome.block,
            tokens: outcome.tokens,
            items: outcome.items,
            omitted: outcome.omitted,
        }
    }
}

/// `POST /v1/context`: the compact block for one agent turn; the prompt is never logged.
async fn prepare_context(
    State(state): State<AppState>,
    payload: Result<Json<ContextBody>, JsonRejection>,
) -> Response {
    let Some(context) = state.services.context.clone() else {
        return ApiError::NotFound.into_response();
    };
    let body = match payload {
        Ok(Json(body)) => body,
        Err(rejection) => return json_rejection_to_api_error(rejection).into_response(),
    };
    let trigger = match body.trigger.as_deref() {
        None => InjectionTrigger::Prompt,
        Some(value) => match InjectionTrigger::parse(value) {
            Some(trigger) => trigger,
            None => return ApiError::BadRequest.into_response(),
        },
    };
    if body.files.len() > MAX_CONTEXT_FILES {
        return ApiError::BadRequest.into_response();
    }
    let request = InjectionRequest {
        canonical_path: body.canonical_path,
        session_id: body.session_id,
        prompt: body.prompt,
        files: body.files,
        trigger,
    };
    match run_blocking(move || context.prepare(request)).await {
        Ok(Ok(outcome)) => Json(ContextResponse::from(outcome)).into_response(),
        Ok(Err(ContextError::InvalidRequest(_))) => ApiError::BadRequest.into_response(),
        Ok(Err(error)) => {
            tracing::error!(
                code = error.code(),
                operation = "prepare_context",
                "context injection failed"
            );
            ApiError::Internal.into_response()
        }
        Err(error) => error.into_response(),
    }
}

/// `POST /v1/captures`: the eight ingest steps of MVP-SPEC §7.3.
async fn create_capture(
    State(state): State<AppState>,
    headers: HeaderMap,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let value = match payload {
        Ok(Json(value)) => value,
        Err(rejection) => return json_rejection_to_api_error(rejection).into_response(),
    };

    let Some(idempotency_key) = headers
        .get("Idempotency-Key")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
    else {
        return ApiError::BadRequest.into_response();
    };

    if let Err(error) = integration_contracts::capture::validate_envelope(&value) {
        tracing::warn!(
            operation = "validate_capture",
            error_count = error.error_count(),
            keyword = error.keywords().first().map(String::as_str).unwrap_or(""),
            "capture envelope failed schema validation"
        );
        return ApiError::Unprocessable.into_response();
    }

    let envelope: CaptureEnvelope = match serde_json::from_value(value) {
        Ok(envelope) => envelope,
        Err(error) => {
            tracing::warn!(
                operation = "deserialize_capture",
                line = error.line(),
                column = error.column(),
                "capture envelope failed deserialization"
            );
            return ApiError::Unprocessable.into_response();
        }
    };

    if envelope.idempotency_key != idempotency_key {
        return ApiError::BadRequest.into_response();
    }

    let api = state.api.clone();
    let key_for_call = idempotency_key.clone();
    let outcome = run_blocking(move || api.ingest(&envelope, &key_for_call)).await;

    match outcome {
        Ok(Ok(outcome)) => {
            let status = if outcome.replayed {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            (status, Json(ReceiptBody::from(outcome.receipt))).into_response()
        }
        Ok(Err(error)) => ingest_error_response(error),
        Err(error) => error.into_response(),
    }
}

/// `GET /v1/captures/{id}`: the stored receipt or 404.
async fn get_capture(State(state): State<AppState>, Path(capture_id): Path<String>) -> Response {
    let api = state.api.clone();
    let result = run_blocking(move || api.receipt(&capture_id)).await;
    match result {
        Ok(Ok(receipt)) => Json(ReceiptBody::from(receipt)).into_response(),
        Ok(Err(error)) => ingest_error_response(error),
        Err(error) => error.into_response(),
    }
}

/// Body of `POST /v1/agent/decision`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentDecisionBody {
    canonical_path: String,
    reference: String,
}

/// Body of `POST /v1/agent/search`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentSearchBody {
    canonical_path: String,
    query: String,
    budget_tokens: Option<usize>,
    /// A file the task touches; what the project map ties to it comes first.
    path: Option<String>,
}

/// Body of `POST /v1/agent/file`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentFileBody {
    canonical_path: String,
    path: String,
    budget_tokens: Option<usize>,
}

/// `POST /v1/agent/decision`: the full decision behind a short reference.
async fn agent_decision(
    State(state): State<AppState>,
    payload: Result<Json<AgentDecisionBody>, JsonRejection>,
) -> Response {
    let Some(agent) = state.services.agent.clone() else {
        return ApiError::NotFound.into_response();
    };
    let body = match payload {
        Ok(Json(body)) => body,
        Err(rejection) => return json_rejection_to_api_error(rejection).into_response(),
    };
    match run_blocking(move || agent.decision(&body.canonical_path, &body.reference)).await {
        Ok(Ok(text)) => Json(json!({ "text": text })).into_response(),
        Ok(Err(error)) => agent_error_response(error),
        Err(error) => error.into_response(),
    }
}

/// `POST /v1/agent/search`: a compact block for an explicit query; the query is never logged.
async fn agent_search(
    State(state): State<AppState>,
    payload: Result<Json<AgentSearchBody>, JsonRejection>,
) -> Response {
    let Some(agent) = state.services.agent.clone() else {
        return ApiError::NotFound.into_response();
    };
    let body = match payload {
        Ok(Json(body)) => body,
        Err(rejection) => return json_rejection_to_api_error(rejection).into_response(),
    };
    let result = run_blocking(move || {
        agent.search(
            &body.canonical_path,
            &body.query,
            body.budget_tokens,
            body.path.as_deref(),
        )
    })
    .await;
    match result {
        Ok(Ok(text)) => Json(json!({ "text": text })).into_response(),
        Ok(Err(error)) => agent_error_response(error),
        Err(error) => error.into_response(),
    }
}

/// `POST /v1/agent/file`: what holds for one file (ADR-0005); the path is never logged.
async fn agent_file(
    State(state): State<AppState>,
    payload: Result<Json<AgentFileBody>, JsonRejection>,
) -> Response {
    let Some(agent) = state.services.agent.clone() else {
        return ApiError::NotFound.into_response();
    };
    let body = match payload {
        Ok(Json(body)) => body,
        Err(rejection) => return json_rejection_to_api_error(rejection).into_response(),
    };
    let result = run_blocking(move || {
        agent.file_context(&body.canonical_path, &body.path, body.budget_tokens)
    })
    .await;
    match result {
        Ok(Ok(text)) => Json(json!({ "text": text })).into_response(),
        Ok(Err(error)) => agent_error_response(error),
        Err(error) => error.into_response(),
    }
}

fn agent_error_response(error: AgentAccessError) -> Response {
    match error {
        AgentAccessError::NotFound => ApiError::NotFound.into_response(),
        AgentAccessError::Ambiguous => ApiError::Conflict.into_response(),
        AgentAccessError::ProjectNotFound => ApiError::Forbidden.into_response(),
        AgentAccessError::InvalidRequest(_) => ApiError::BadRequest.into_response(),
        AgentAccessError::Storage(_) => {
            tracing::error!(
                code = error.code(),
                operation = "agent_access",
                "agent read failed"
            );
            ApiError::Internal.into_response()
        }
    }
}

/// Maps a use-case failure onto the HTTP surface, logging storage detail only.
fn ingest_error_response(error: IngestError) -> Response {
    match error {
        IngestError::Forbidden => ApiError::Forbidden.into_response(),
        IngestError::Conflict => ApiError::Conflict.into_response(),
        IngestError::InvalidFingerprint => ApiError::Unprocessable.into_response(),
        IngestError::NotFound => ApiError::NotFound.into_response(),
        IngestError::Storage(message) => {
            tracing::error!(
                error = %message,
                operation = "capture_ingest",
                "capture persistence failed"
            );
            ApiError::Internal.into_response()
        }
    }
}

/// Maps an extractor rejection to our error surface.
fn json_rejection_to_api_error(rejection: JsonRejection) -> ApiError {
    match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::PayloadTooLarge,
        StatusCode::UNPROCESSABLE_ENTITY => ApiError::Unprocessable,
        _ => ApiError::BadRequest,
    }
}

/// Runs a blocking use-case call on the blocking pool.
async fn run_blocking<T, F>(task: F) -> Result<T, ApiError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(task).await {
        Ok(value) => Ok(value),
        Err(_join_error) => Err(ApiError::Internal),
    }
}

/// Receipt wire shape returned to the adapter.
#[derive(Debug, Serialize)]
struct ReceiptBody {
    capture_id: String,
    idempotency_key: String,
    received_at: String,
    artifact_count: i64,
}

impl From<Receipt> for ReceiptBody {
    fn from(receipt: Receipt) -> Self {
        Self {
            capture_id: receipt.capture_id,
            idempotency_key: receipt.idempotency_key,
            received_at: receipt.received_at,
            artifact_count: receipt.artifact_count,
        }
    }
}
