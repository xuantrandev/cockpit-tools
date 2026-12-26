//! Standalone Codex pool and HTTP gateway. Uses the account store's managed
//! credential refresh; never projects accounts into client profiles.
use super::{atomic_write, codex_account, codex_client_policy, data_paths, headless_chat};
use crate::models::codex::CodexAccount;
use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{watch, Mutex, RwLock, Semaphore},
    task::JoinHandle,
};

const MAX_BODY: usize = 1024 * 1024;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessScope {
    #[default]
    Localhost,
    Lan,
}

impl AccessScope {
    fn bind_host(self) -> std::net::Ipv4Addr {
        match self {
            Self::Localhost => std::net::Ipv4Addr::LOCALHOST,
            Self::Lan => std::net::Ipv4Addr::UNSPECIFIED,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    enabled: bool,
    port: u16,
    #[serde(default)]
    access_scope: AccessScope,
    api_key: String,
    account_ids: Vec<String>,
}

#[derive(Clone, Serialize)]
pub struct AccountView {
    pub id: String,
    pub email: String,
    pub member: bool,
    pub eligible: bool,
    pub reason: Option<String>,
}

#[derive(Serialize)]
pub struct ServiceStatus {
    pub enabled: bool,
    pub running: bool,
    pub port: u16,
    pub access_scope: AccessScope,
    pub bind_host: String,
    pub base_url: String,
    pub error: Option<String>,
    pub accounts: Vec<AccountView>,
    pub member_count: usize,
}

struct Listener {
    stop: watch::Sender<bool>,
    task: JoinHandle<Result<(), std::io::Error>>,
}

/// One owner per data directory. The advisory lock is held for the web server's
/// lifetime, preventing two processes from restoring the same enabled gateway.
#[derive(Clone)]
pub struct ApiService {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    config: RwLock<Config>,
    listener: Mutex<Option<Listener>>,
    transition: Mutex<()>,
    error: RwLock<Option<String>>,
    next: AtomicUsize,
    requests: Arc<Semaphore>,
    _owner: std::fs::File,
}

fn eligibility(account: &CodexAccount) -> Option<&'static str> {
    if account.requires_reauth {
        return Some("Reauthorization required");
    }
    if account.token_source_mode == "chatgpt_web_session" {
        return Some("Web sessions support quota queries only");
    }
    if account.is_agent_identity_auth() {
        return Some("Agent identity requires the desktop gateway");
    }
    if codex_client_policy::is_chatgpt_plan_account(account)
        || account.api_credential_ref.is_some()
        || account.upstream_grok_account_id.is_some()
        || account.bound_oauth_account_id.is_some()
    {
        return Some("This account requires the desktop gateway");
    }
    if account.is_api_key_auth() {
        if account
            .openai_api_key
            .as_deref()
            .unwrap_or("")
            .trim()
            .is_empty()
        {
            return Some("Missing API key");
        }
        if !matches!(
            codex_client_policy::provider_gateway_wire_api_for_account(account).as_str(),
            "responses" | "chat_completions"
        ) {
            return Some("This provider requires protocol conversion in the desktop gateway");
        }
        if upstream_base(account).is_err() {
            return Some("Invalid upstream URL");
        }
    } else if account.tokens.access_token.trim().is_empty() {
        return Some("OAuth authorization is incomplete");
    }
    None
}

fn upstream_base(account: &CodexAccount) -> Result<url::Url, String> {
    let raw = if account.is_api_key_auth() {
        account
            .api_base_url
            .as_deref()
            .unwrap_or("https://api.openai.com/v1")
    } else {
        "https://chatgpt.com/backend-api/codex"
    };
    let mut url = url::Url::parse(raw).map_err(|_| "Invalid upstream URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Invalid upstream URL".into());
    }
    let path = url.path().trim_end_matches('/').to_owned();
    let path = path
        .strip_suffix("/responses")
        .or_else(|| path.strip_suffix("/chat/completions"))
        .unwrap_or(&path);
    url.set_path(&format!("{path}/"));
    Ok(url)
}

impl ApiService {
    pub fn open() -> Result<Self, String> {
        use fs2::FileExt;
        let root = data_paths::resolve_data_dir()?;
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let owner = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("headless_api_service.lock"))
            .map_err(|e| e.to_string())?;
        owner
            .try_lock_exclusive()
            .map_err(|_| "Another headless web server is using this data directory")?;
        let path = root.join("headless_api_service.json");
        let config = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Config>(&bytes).map_err(|_| {
                "Invalid headless API service configuration; restore it before starting"
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config {
                enabled: false,
                port: 0,
                access_scope: AccessScope::Localhost,
                api_key: format!(
                    "sk-cockpit-{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                ),
                account_ids: vec![],
            },
            Err(e) => return Err(e.to_string()),
        };
        if !path.exists() {
            atomic_write::write_secret_string_atomic(
                &path,
                &serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?,
            )?;
        }
        if config.api_key.len() < 32 || !config.api_key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("Invalid headless API service key".into());
        }
        Ok(Self {
            inner: Arc::new(Inner {
                path,
                config: RwLock::new(config),
                listener: Mutex::new(None),
                transition: Mutex::new(()),
                error: RwLock::new(None),
                next: AtomicUsize::new(0),
                requests: Arc::new(Semaphore::new(16)),
                _owner: owner,
            }),
        })
    }

    fn save(&self, config: &Config) -> Result<(), String> {
        atomic_write::write_secret_string_atomic(
            &self.inner.path,
            &serde_json::to_string_pretty(config).map_err(|e| e.to_string())?,
        )
    }

    pub async fn status(&self) -> Result<ServiceStatus, String> {
        let config = self.inner.config.read().await.clone();
        let saved = tokio::task::spawn_blocking(codex_account::list_accounts_checked)
            .await
            .map_err(|e| e.to_string())??;
        let mut accounts: Vec<_> = saved
            .into_iter()
            .map(|a| {
                let reason = eligibility(&a).map(str::to_owned);
                AccountView {
                    member: config.account_ids.contains(&a.id),
                    id: a.id,
                    email: a.email,
                    eligible: reason.is_none(),
                    reason,
                }
            })
            .collect();
        for id in &config.account_ids {
            if !accounts.iter().any(|a| &a.id == id) {
                accounts.push(AccountView {
                    id: id.clone(),
                    email: "Missing saved account".into(),
                    member: true,
                    eligible: false,
                    reason: Some("Saved account no longer exists".into()),
                });
            }
        }
        let listener = self.inner.listener.lock().await;
        let running = listener.as_ref().is_some_and(|l| !l.task.is_finished());
        let error = self.inner.error.read().await.clone().or_else(|| {
            (config.enabled && !running)
                .then(|| "API listener is not running. Try Start again.".into())
        });
        Ok(ServiceStatus {
            enabled: config.enabled,
            running,
            port: config.port,
            access_scope: config.access_scope,
            bind_host: config.access_scope.bind_host().to_string(),
            base_url: format!("http://127.0.0.1:{}/v1", config.port),
            error,
            accounts,
            member_count: config.account_ids.len(),
        })
    }

    pub async fn connection(&self) -> Value {
        let c = self.inner.config.read().await;
        json!({ "base_url": format!("http://127.0.0.1:{}/v1", c.port), "api_key": c.api_key, "access_scope": c.access_scope, "bind_host": c.access_scope.bind_host().to_string() })
    }

    /// Change the endpoint only while stopped so saved and live settings agree.
    pub async fn configure(&self, access_scope: AccessScope, port: u16) -> Result<(), String> {
        let _guard = self.inner.transition.lock().await;
        if self
            .inner
            .listener
            .lock()
            .await
            .as_ref()
            .is_some_and(|l| !l.task.is_finished())
        {
            return Err("Stop the API service before changing its access scope or port".into());
        }
        let mut config = self.inner.config.read().await.clone();
        config.access_scope = access_scope;
        config.port = port;
        self.save(&config)?;
        *self.inner.config.write().await = config;
        *self.inner.error.write().await = None;
        Ok(())
    }

    pub async fn add(&self, ids: Vec<String>) -> Result<Value, String> {
        let _guard = self.inner.transition.lock().await;
        let saved = tokio::task::spawn_blocking(codex_account::list_accounts_checked)
            .await
            .map_err(|e| e.to_string())??;
        let mut c = self.inner.config.read().await.clone();
        let (mut added, mut skipped) = (vec![], vec![]);
        for id in ids {
            if c.account_ids.contains(&id) {
                continue;
            }
            let reason = saved
                .iter()
                .find(|a| a.id == id)
                .map_or(Some("Account not found"), eligibility);
            if let Some(reason) = reason {
                skipped.push(json!({"account_id": id, "reason": reason}));
            } else {
                c.account_ids.push(id.clone());
                added.push(id);
            }
        }
        self.save(&c)?;
        *self.inner.config.write().await = c;
        Ok(json!({ "added_account_ids": added, "skipped_accounts": skipped }))
    }

    pub async fn remove(&self, ids: Vec<String>) -> Result<Value, String> {
        let _guard = self.inner.transition.lock().await;
        let mut c = self.inner.config.read().await.clone();
        let removed: Vec<_> = c
            .account_ids
            .iter()
            .filter(|id| ids.contains(id))
            .cloned()
            .collect();
        c.account_ids.retain(|id| !ids.contains(id));
        self.save(&c)?;
        *self.inner.config.write().await = c;
        Ok(json!({ "removed_account_ids": removed }))
    }

    pub async fn restore(&self) {
        if self.inner.config.read().await.enabled {
            if let Err(e) = self.start().await {
                *self.inner.error.write().await = Some(e);
            }
        }
    }

    pub async fn start(&self) -> Result<(), String> {
        let _guard = self.inner.transition.lock().await;
        let mut running = self.inner.listener.lock().await;
        if running.as_ref().is_some_and(|l| !l.task.is_finished()) {
            return Ok(());
        }
        let mut c = self.inner.config.read().await.clone();
        if c.account_ids.is_empty() {
            return Err("Add saved accounts to the pool first".into());
        }
        let listener = match TcpListener::bind((c.access_scope.bind_host(), c.port)).await {
            Ok(listener) => listener,
            Err(_) => {
                let error = format!(
                    "Could not bind API service port {}. Stop the other listener and retry.",
                    c.port
                );
                *self.inner.error.write().await = Some(error.clone());
                return Err(error);
            }
        };
        c.port = listener.local_addr().map_err(|e| e.to_string())?.port();
        c.enabled = true;
        self.save(&c)?;
        *self.inner.config.write().await = c;
        let (stop, receiver) = watch::channel(false);
        let app = Router::new()
            .route("/v1/models", get(proxy))
            .route("/v1/responses", post(proxy))
            .route("/v1/chat/completions", post(proxy))
            .layer(DefaultBodyLimit::max(MAX_BODY))
            .with_state(Gateway {
                service: self.clone(),
                stop: receiver.clone(),
            });
        let task = tokio::spawn(async move {
            let mut receiver = receiver;
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = receiver.changed().await;
                })
                .await
        });
        *running = Some(Listener { stop, task });
        *self.inner.error.write().await = None;
        Ok(())
    }

    pub async fn stop(&self) -> Result<(), String> {
        let _guard = self.inner.transition.lock().await;
        let mut c = self.inner.config.read().await.clone();
        c.enabled = false;
        self.save(&c)?;
        *self.inner.config.write().await = c;
        self.shutdown().await;
        *self.inner.error.write().await = None;
        Ok(())
    }

    /// Stop this process's listener without changing the saved enabled preference.
    pub async fn shutdown(&self) {
        if let Some(mut listener) = self.inner.listener.lock().await.take() {
            let _ = listener.stop.send(true);
            if tokio::time::timeout(Duration::from_secs(5), &mut listener.task)
                .await
                .is_err()
            {
                listener.task.abort();
                let _ = listener.task.await;
            }
        }
    }
}

#[derive(Clone)]
struct Gateway {
    service: ApiService,
    stop: watch::Receiver<bool>,
}

fn failure(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({ "error": { "message": message, "type": "api_error" } })),
    )
        .into_response()
}

async fn proxy(State(g): State<Gateway>, headers: HeaderMap, uri: Uri, body: Bytes) -> Response {
    let mut stop = g.stop.clone();
    if *stop.borrow() {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "API service is stopping");
    }
    tokio::select! {
        _ = stop.changed() => failure(StatusCode::SERVICE_UNAVAILABLE, "API service is stopping"),
        response = forward(g, headers, uri, body) => response,
    }
}

async fn forward(g: Gateway, headers: HeaderMap, uri: Uri, body: Bytes) -> Response {
    let c = g.service.inner.config.read().await.clone();
    let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
    else {
        return failure(StatusCode::UNAUTHORIZED, "Invalid API service key");
    };
    let expected = format!("Bearer {}", c.api_key);
    if auth.len() != expected.len()
        || auth
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |a, (b, c)| a | b ^ c)
            != 0
    {
        return failure(StatusCode::UNAUTHORIZED, "Invalid API service key");
    }
    let Ok(permit) = g.service.inner.requests.clone().try_acquire_owned() else {
        return failure(StatusCode::TOO_MANY_REQUESTS, "API service is busy");
    };
    let models = uri.path() == "/v1/models";
    let mut payload: Value = if models {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) if v.is_object() && v["model"].as_str().is_some_and(|m| !m.trim().is_empty()) => {
                v
            }
            _ => {
                return failure(
                    StatusCode::BAD_REQUEST,
                    "Expected a JSON object with a model",
                )
            }
        }
    };
    let start = g.service.inner.next.fetch_add(1, Ordering::Relaxed);
    let mut selected = None;
    let mut responses_fallback = None;
    let chat = uri.path() == "/v1/chat/completions";
    let client_stream = payload["stream"].as_bool().unwrap_or(false);
    let include_usage = payload["stream_options"]["include_usage"]
        .as_bool()
        .unwrap_or(false);
    let model = payload["model"].as_str().unwrap_or_default().to_owned();
    for offset in 0..c.account_ids.len() {
        let id = &c.account_ids[start.wrapping_add(offset) % c.account_ids.len()];
        let Ok(account) = codex_account::ensure_managed_account_fresh(id).await else {
            continue;
        };
        if eligibility(&account).is_some() {
            continue;
        }
        let wire = codex_client_policy::provider_gateway_wire_api_for_account(&account);
        if !account.is_api_key_auth()
            && account.quota.as_ref().is_some_and(|q| {
                (q.hourly_window_present != Some(false)
                    && q.hourly_percentage == 0
                    && q.hourly_reset_time
                        .is_some_and(|t| t > chrono::Utc::now().timestamp()))
                    || (q.weekly_window_present != Some(false)
                        && q.weekly_percentage == 0
                        && q.weekly_reset_time
                            .is_some_and(|t| t > chrono::Utc::now().timestamp()))
            })
        {
            continue;
        }
        if chat && wire == "responses" {
            if responses_fallback.is_none() {
                responses_fallback = Some(account);
            }
            continue;
        }
        if !models && !chat && wire != "responses" {
            continue;
        }
        selected = Some(account);
        break;
    }
    let Some(account) = selected.or(responses_fallback) else {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "No usable pool account supports this endpoint",
        );
    };
    let oauth = !account.is_api_key_auth();
    let translate =
        chat && codex_client_policy::provider_gateway_wire_api_for_account(&account) == "responses";
    if translate {
        payload = match headless_chat::request(&payload, oauth) {
            Ok(payload) => payload,
            Err(message) => return failure(StatusCode::BAD_REQUEST, &message),
        };
    }
    let mut base = match upstream_base(&account) {
        Ok(b) => b,
        Err(_) => return failure(StatusCode::BAD_GATEWAY, "Invalid upstream configuration"),
    };
    let path = if translate {
        "responses"
    } else {
        uri.path().trim_start_matches("/v1/")
    };
    // Only append fixed, allowlisted endpoint names, never a client-supplied URL.
    base = match base.join(path) {
        Ok(b) => b,
        Err(_) => return failure(StatusCode::BAD_GATEWAY, "Invalid upstream endpoint"),
    };
    if base.port_or_known_default() == Some(c.port)
        && matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "::1"))
    {
        return failure(
            StatusCode::BAD_GATEWAY,
            "An account points back to this API service",
        );
    }
    if models && oauth {
        base.query_pairs_mut()
            .append_pair("client_version", "0.134.0");
    }
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(180));
    if let Some(proxy) = account
        .egress_proxy_url
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        match reqwest::Proxy::all(proxy) {
            Ok(proxy) => builder = builder.proxy(proxy),
            Err(_) => return failure(StatusCode::BAD_GATEWAY, "Invalid account proxy"),
        }
    }
    let Ok(client) = builder.build() else {
        return failure(
            StatusCode::BAD_GATEWAY,
            "Could not initialize upstream connection",
        );
    };
    let key = if oauth {
        &account.tokens.access_token
    } else {
        account.openai_api_key.as_deref().unwrap_or_default()
    };
    let mut request = if models {
        client.get(base)
    } else {
        client.post(base)
    }
    .bearer_auth(key);
    if oauth {
        request = request
            .header("originator", "codex_cli_rs")
            .header("openai-beta", "responses=experimental")
            .header(header::USER_AGENT, "codex_cli_rs/0.134.0");
        if let Some(id) = account.account_id.as_deref() {
            request = request.header("chatgpt-account-id", id);
        }
        if !models {
            payload["store"] = json!(false);
            payload["stream"] = json!(true);
            if payload.get("instructions").is_none() {
                payload["instructions"] = json!("");
            }
            if let Some(input) = payload["input"].as_str() {
                payload["input"] = json!([{ "role": "user", "content": [{ "type": "input_text", "text": input }] }]);
            }
        }
    }
    for name in [
        "accept",
        "session_id",
        "conversation_id",
        "x-codex-turn-metadata",
    ] {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    if !models {
        request = request.json(&payload);
    }
    let Ok(upstream) = request.send().await else {
        return failure(
            StatusCode::BAD_GATEWAY,
            "Upstream connection failed or timed out",
        );
    };
    let status = upstream.status();
    // Provider errors may echo request credentials. Keep those server-side and
    // return only an actionable status; never replay a possibly executed request.
    if !status.is_success() {
        return failure(
            status,
            "Upstream rejected the request. Check the selected model, account status, and quota.",
        );
    }
    if models {
        let mut chunks = upstream.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = chunks.next().await {
            let Ok(chunk) = chunk else {
                return failure(StatusCode::BAD_GATEWAY, "Model listing interrupted");
            };
            if bytes.len() + chunk.len() > 16 * MAX_BODY {
                return failure(StatusCode::BAD_GATEWAY, "Model listing exceeds limit");
            }
            bytes.extend_from_slice(&chunk);
        }
        return match serde_json::from_slice(&bytes)
            .ok()
            .and_then(|v| headless_chat::models(&v).ok())
        {
            Some(value) => Json(value).into_response(),
            None => failure(StatusCode::BAD_GATEWAY, "Invalid upstream model list"),
        };
    }
    if translate {
        let response = headless_chat::response(upstream, model, client_stream, include_usage).await;
        let (parts, body) = response.into_parts();
        let mut stop = g.stop;
        let stream = body.into_data_stream().take_until(async move {
            let _permit = permit;
            if !*stop.borrow() {
                let _ = stop.changed().await;
            }
        });
        return Response::from_parts(parts, Body::from_stream(stream));
    }
    let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
    if oauth
        && !models
        && !client_stream
        && content_type
            .as_ref()
            .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"))
    {
        let mut stream = upstream.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else {
                return failure(StatusCode::BAD_GATEWAY, "Upstream stream was interrupted");
            };
            if bytes.len() + chunk.len() > 16 * MAX_BODY {
                return failure(
                    StatusCode::BAD_GATEWAY,
                    "Upstream response exceeds limit; use streaming",
                );
            }
            bytes.extend_from_slice(&chunk);
        }
        for line in String::from_utf8_lossy(&bytes).lines() {
            if let Some(data) = line.strip_prefix("data:").map(str::trim) {
                if let Ok(value) = serde_json::from_str::<Value>(data) {
                    if value["type"] == "response.completed" {
                        return Json(value["response"].clone()).into_response();
                    }
                }
            }
        }
        return failure(
            StatusCode::BAD_GATEWAY,
            "Upstream did not complete the response",
        );
    }
    let mut stop = g.stop;
    let stream = upstream
        .bytes_stream()
        .map_err(std::io::Error::other)
        .take_until(async move {
            let _permit = permit;
            if !*stop.borrow() {
                let _ = stop.changed().await;
            }
        });
    let mut response = Body::from_stream(stream).into_response();
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if let Some(content_type) = content_type {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::codex::{CodexAuthMode, CodexTokens};

    fn account() -> CodexAccount {
        CodexAccount::new(
            "fixture".into(),
            "fixture@example.test".into(),
            CodexTokens {
                id_token: String::new(),
                access_token: "fixture-access-token".into(),
                refresh_token: None,
            },
        )
    }

    #[test]
    fn excludes_incomplete_and_desktop_only_credentials() {
        let mut a = account();
        assert!(eligibility(&a).is_none());
        a.tokens.access_token.clear();
        assert!(eligibility(&a).unwrap().contains("incomplete"));
        a.tokens.access_token = "fixture".into();
        a.token_source_mode = "chatgpt_web_session".into();
        assert!(eligibility(&a).unwrap().contains("quota"));
        a.token_source_mode = "managed".into();
        a.requires_reauth = true;
        assert!(eligibility(&a).unwrap().contains("Reauthorization"));
        a.requires_reauth = false;
        a.bound_oauth_account_id = Some("desktop-grant".into());
        assert!(eligibility(&a).unwrap().contains("desktop"));
    }

    #[test]
    fn preserves_provider_prefixes_without_credentials_or_query_in_upstream_urls() {
        let mut a = account();
        a.auth_mode = CodexAuthMode::Apikey;
        a.openai_api_key = Some("fixture-key".into());
        for suffix in ["", "/responses", "/chat/completions"] {
            a.api_base_url = Some(format!("http://127.0.0.1:9999/prefix/v1{suffix}"));
            assert_eq!(
                upstream_base(&a).unwrap().as_str(),
                "http://127.0.0.1:9999/prefix/v1/"
            );
            assert!(eligibility(&a).is_none());
        }
        for invalid in [
            "file:///etc/passwd",
            "http://user:password@localhost/v1",
            "http://localhost/v1?api_key=secret",
            "http://localhost/v1#fragment",
        ] {
            a.api_base_url = Some(invalid.into());
            assert!(upstream_base(&a).is_err());
            assert!(eligibility(&a).is_some());
        }
        a.api_base_url = None;
        a.api_wire_api = Some("anthropic".into());
        assert!(eligibility(&a).unwrap().contains("protocol conversion"));
    }
}
