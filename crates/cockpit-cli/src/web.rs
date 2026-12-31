//! A standalone browser UI. Keep the HTTP API explicit: never expose arbitrary
//! Tauri commands, arbitrary filesystem paths, or serialized credential-bearing accounts.
use anyhow::{bail, Context};
use cockpit_core::modules::{
    account_recycle_bin, codex_account, codex_instance,
    codex_oauth::{CodexDeviceAuthStartResponse, HeadlessDeviceLogin},
    codex_quota, cursor_account, github_copilot_account,
    headless_api_service::ApiService,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const MAX_BODY: u64 = 1024 * 1024;
const WORKERS: usize = 4;
const INDEX: &str = include_str!("web/index.html");
const SCRIPT: &str = include_str!("web/app.js");
const STYLE: &str = include_str!("web/style.css");

#[derive(clap::Args)]
pub struct ServeArgs {
    /// Local HTTP port. Access remotely through an SSH tunnel or code-server proxy.
    #[arg(long, default_value_t = 1422)]
    port: u16,
}

#[derive(Clone, Copy)]
enum Platform {
    Codex,
    Cursor,
    Copilot,
}

impl Platform {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "codex" => Some(Self::Codex),
            "cursor" => Some(Self::Cursor),
            "copilot" => Some(Self::Copilot),
            _ => None,
        }
    }
}

#[derive(Serialize)]
struct Quota {
    label: String,
    remaining_percent: f64,
}

#[derive(Serialize)]
struct Account {
    id: String,
    email: String,
    plan: Option<String>,
    tags: Vec<String>,
    updated_at: Option<i64>,
    quotas: Vec<Quota>,
}

fn quota(label: &str, remaining: f64) -> Quota {
    Quota {
        label: label.into(),
        remaining_percent: remaining.clamp(0.0, 100.0),
    }
}

async fn prepare_codex_launch_command(account_id: &str) -> Result<String, String> {
    let instance = codex_instance::get_or_create_account_cli_instance(account_id)?;
    let home = std::path::absolute(Path::new(&instance.user_data_dir))
        .map_err(|err| format!("Could not resolve Codex instance home: {err}"))?;
    codex_account::prepare_account_for_injection_from_auth_dir(account_id, Some(&home)).await?;
    let home = home.to_str().ok_or("Codex instance path must be UTF-8")?;
    let home = home.replace('\'', "'\"'\"'");
    // Using env lets the shell expand both values before either variable changes.
    let bypass = r#""${NO_PROXY:+$NO_PROXY,}${no_proxy:+$no_proxy,}127.0.0.1,127.0.0.0/8,localhost,::1,::1/128""#;
    // Select the auth.json written above even if the instance config prefers a keyring.
    Ok(format!(
        r#"env NO_PROXY={bypass} no_proxy={bypass} CODEX_HOME='{home}' codex -c 'cli_auth_credentials_store="file"'"#
    ))
}

async fn restart_codex_daemon() -> Result<(), (u16, String)> {
    let home = codex_account::get_codex_home();
    let restart_command = |executable: &Path| {
        let mut command = tokio::process::Command::new(executable);
        command
            .args(["app-server", "daemon", "restart"])
            .env("CODEX_HOME", &home)
            .env_remove("COCKPIT_WEB_TOKEN")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    // Codex manages its own graceful shutdown and startup deadlines.
    let output = restart_command(Path::new("codex")).output().await;
    #[cfg(unix)]
    let output = if output
        .as_ref()
        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
    {
        if let Some(user_home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            let executable = Path::new(&user_home).join(".local/bin/codex");
            restart_command(&executable).output().await
        } else {
            output
        }
    } else {
        output
    };
    let output = output.map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            (503, "Codex CLI was not found on the server. Install it or add it to Cockpit's PATH.".into())
        } else {
            (500, "Could not run the Codex CLI on the server. Check that it is executable by the Cockpit user.".into())
        }
    })?;
    if !output.status.success() {
        return Err((502, format!(
            "The Codex daemon restart failed ({}). Run `codex app-server daemon restart` on the server with the same CODEX_HOME to see the CLI error.",
            output.status
        )));
    }

    #[derive(serde::Deserialize)]
    struct RestartResult {
        status: String,
        pid: u32,
    }
    if !serde_json::from_slice::<RestartResult>(&output.stdout)
        .is_ok_and(|result| result.status == "restarted" && result.pid != 0)
    {
        return Err((502, "Codex did not confirm the daemon restart. Check the daemon status on the server before retrying.".into()));
    }
    Ok(())
}

fn accounts(platform: Platform) -> Result<Value, String> {
    let (rows, warning, active_account_id): (Vec<Account>, _, _) = match platform {
        Platform::Codex => {
            let rows = codex_account::list_accounts_checked()?;
            let active_account_id = codex_account::resolve_local_active_account_id(&rows);
            let rows = rows
                .into_iter()
                .map(|a| {
                    let mut quotas = Vec::new();
                    if let Some(q) = a.quota {
                        if q.hourly_window_present != Some(false) {
                            quotas.push(quota("Primary window", q.hourly_percentage.into()));
                        }
                        if q.weekly_window_present != Some(false) {
                            quotas.push(quota("Secondary window", q.weekly_percentage.into()));
                        }
                    }
                    Account {
                        id: a.id,
                        email: a.email,
                        plan: a.plan_type,
                        tags: a.tags.unwrap_or_default(),
                        updated_at: a.usage_updated_at,
                        quotas,
                    }
                })
                .collect();
            (rows, None, active_account_id)
        }
        Platform::Cursor => {
            let (rows, warning) = cursor_account::list_accounts_for_cli()?;
            let active_account_id = cursor_account::resolve_local_active_account_id(&rows);
            (
                rows.into_iter()
                    .map(|a| Account {
                        id: a.id,
                        email: a.email,
                        plan: a.membership_type,
                        tags: a.tags.unwrap_or_default(),
                        updated_at: a.usage_updated_at,
                        quotas: a
                            .sand_usage
                            .filter(|q| !q.stale)
                            .map(|q| vec![quota("Usage", 100.0 - q.percent_used)])
                            .unwrap_or_default(),
                    })
                    .collect(),
                warning,
                active_account_id,
            )
        }
        Platform::Copilot => {
            let (rows, warning) = github_copilot_account::list_accounts_for_cli()?;
            (
                rows.into_iter()
                    .map(|a| {
                        let mut quotas = Vec::new();
                        if let Some(snapshots) = a.copilot_quota_snapshots.as_ref() {
                            let premium_key = if snapshots.get("premium_models").is_some() {
                                "premium_models"
                            } else {
                                "premium_interactions"
                            };
                            for (key, label) in [
                                (premium_key, "Premium interactions"),
                                ("chat", "Chat"),
                                ("completions", "Completions"),
                            ] {
                                let snapshot = &snapshots[key];
                                if snapshot["unlimited"].as_bool() == Some(true) {
                                    continue;
                                }
                                if let Some(remaining) = snapshot["percent_remaining"].as_f64() {
                                    quotas.push(quota(label, remaining));
                                }
                            }
                        }
                        Account {
                            id: a.id,
                            email: a
                                .github_email
                                .filter(|s| !s.is_empty())
                                .unwrap_or(a.github_login),
                            plan: a.copilot_plan,
                            tags: a.tags.unwrap_or_default(),
                            updated_at: a.usage_updated_at,
                            quotas,
                        }
                    })
                    .collect(),
                warning,
                None,
            )
        }
    };
    Ok(json!({ "accounts": rows, "warning": warning, "active_account_id": active_account_id }))
}

// Check IDs against the saved index before passing them into file-based APIs.
fn validate_account(platform: Platform, id: &str) -> Result<(), String> {
    let list = accounts(platform)?;
    if !list["accounts"]
        .as_array()
        .expect("account list")
        .iter()
        .any(|a| a["id"] == id)
    {
        return Err("Account not found. Reload the account list.".into());
    }
    Ok(())
}

#[derive(Clone, Serialize, Default)]
struct RefreshJob {
    running: bool,
    total: usize,
    completed: usize,
    results: Vec<Value>,
}

struct WebContext {
    service: ApiService,
    codex_login: tokio::sync::Mutex<Option<(CodexDeviceAuthStartResponse, HeadlessDeviceLogin)>>,
    operations: Arc<tokio::sync::Mutex<()>>,
    refresh: Arc<tokio::sync::Mutex<RefreshJob>>,
    refresh_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl WebContext {
    async fn start_refresh(&self) -> Result<Value, (u16, String)> {
        let mut job = self.refresh.lock().await;
        if job.running {
            return Err((409, "An account refresh is already running".into()));
        }
        let mut tasks = vec![];
        let mut results = vec![];
        for (name, platform) in [
            ("codex", Platform::Codex),
            ("cursor", Platform::Cursor),
            ("copilot", Platform::Copilot),
        ] {
            match accounts(platform) {
                Ok(list) => for account in list["accounts"].as_array().expect("account list") {
                    tasks.push((name, platform, account["id"].as_str().expect("account ID").to_owned()));
                },
                Err(_) => results.push(json!({ "platform": name, "success": false, "error": "Could not read saved accounts for this provider" })),
            }
        }
        *job = RefreshJob {
            running: !tasks.is_empty(),
            total: tasks.len(),
            completed: 0,
            results,
        };
        let initial = serde_json::to_value(&*job).expect("refresh job serialization");
        let (progress, operations) = (self.refresh.clone(), self.operations.clone());
        *self.refresh_task.lock().await = Some(tokio::spawn(async move {
            // Preserve account mutation ordering and avoid provider request bursts.
            for (name, platform, id) in tasks {
                let _guard = operations.lock().await;
                let quota_unavailable = matches!(platform, Platform::Codex)
                    && codex_account::load_account(&id).is_some_and(|a| a.is_api_key_auth());
                let result = tokio::time::timeout(std::time::Duration::from_secs(90), async {
                    if quota_unavailable {
                        return Ok(());
                    }
                    match platform {
                        Platform::Codex => {
                            codex_quota::refresh_account_quota(&id).await.map(|_| ())
                        }
                        Platform::Cursor => {
                            let account = cursor_account::refresh_account_async(&id).await?;
                            if account.quota_query_last_error.is_some() {
                                Err("Cursor quota refresh failed".to_owned())
                            } else {
                                Ok(())
                            }
                        }
                        Platform::Copilot => github_copilot_account::refresh_account_token(&id)
                            .await
                            .map(|_| ()),
                    }
                })
                .await;
                let success = matches!(result, Ok(Ok(())));
                let error = match result {
                    Err(_) => Some("Refresh timed out. Try this account individually."),
                    Ok(Err(_)) => Some("Refresh failed. Check this account's authorization and retry individually."),
                    Ok(Ok(())) => None,
                };
                let mut job = progress.lock().await;
                job.completed += 1;
                job.results.push(json!({ "platform": name, "account_id": id, "success": success, "error": error,
                    "note": quota_unavailable.then_some("Quota refresh is unavailable for API key accounts; saved account retained.") }));
            }
            progress.lock().await.running = false;
        }));
        Ok(initial)
    }
}

async fn dispatch(
    context: &WebContext,
    method: &Method,
    path: &str,
    body: &str,
) -> Result<Value, (u16, String)> {
    if path == "/api/accounts/refresh-all" {
        return match method {
            Method::Get => {
                Ok(serde_json::to_value(&*context.refresh.lock().await).expect("refresh job"))
            }
            Method::Post => context.start_refresh().await,
            _ => Err((405, "Method not supported".into())),
        };
    }
    if path == "/api/api-service" && method == &Method::Get {
        return context
            .service
            .status()
            .await
            .map(|v| serde_json::to_value(v).expect("service status"))
            .map_err(|e| (500, e));
    }
    if path == "/api/api-service/connection" && method == &Method::Get {
        return Ok(context.service.connection().await);
    }
    if path.starts_with("/api/api-service/") {
        if method != &Method::Post {
            return Err((405, "Method not supported".into()));
        }
        return match path {
            "/api/api-service/config" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Settings {
                    access_scope: cockpit_core::modules::headless_api_service::AccessScope,
                    port: u16,
                }
                let settings: Settings = serde_json::from_str(body).map_err(|_| {
                    (
                        400,
                        "Expected access_scope (localhost or lan) and port (0–65535)".into(),
                    )
                })?;
                context
                    .service
                    .configure(settings.access_scope, settings.port)
                    .await
                    .map(|_| json!({"ok": true}))
                    .map_err(|e| (409, e))
            }
            "/api/api-service/start" => context
                .service
                .start()
                .await
                .map(|_| json!({"ok": true}))
                .map_err(|e| (409, e)),
            "/api/api-service/stop" => context
                .service
                .stop()
                .await
                .map(|_| json!({"ok": true}))
                .map_err(|e| (409, e)),
            "/api/api-service/accounts/add" | "/api/api-service/accounts/remove" => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Members {
                    account_ids: Vec<String>,
                }
                let members: Members = serde_json::from_str(body).map_err(|_| {
                    (
                        400,
                        "Expected account_ids: an array of saved account IDs".into(),
                    )
                })?;
                if members.account_ids.is_empty()
                    || members.account_ids.len() > 1000
                    || members
                        .account_ids
                        .iter()
                        .any(|id| id.trim().is_empty() || id.len() > 256)
                {
                    return Err((400, "Supply between 1 and 1000 nonempty account IDs".into()));
                }
                let _guard = context.operations.lock().await;
                if path.ends_with("/add") {
                    context.service.add(members.account_ids).await
                } else {
                    context.service.remove(members.account_ids).await
                }
                .map_err(|e| (400, e))
            }
            _ => Err((404, "Unknown endpoint".into())),
        };
    }
    if path == "/api/accounts/codex/login/start" && method == &Method::Post {
        let mut login = context.codex_login.lock().await;
        if let Some((response, _)) = login.as_ref().filter(|(_, flow)| !flow.is_expired()) {
            return Ok(json!(response));
        }
        let (flow, response) = HeadlessDeviceLogin::start().await.map_err(|_| {
            (
                502,
                "Could not start Codex sign-in. Check the server connection and try again.".into(),
            )
        })?;
        let result = json!(response);
        *login = Some((response, flow));
        return Ok(result);
    }
    if matches!(
        path,
        "/api/accounts/codex/login/poll" | "/api/accounts/codex/login/cancel"
    ) && method == &Method::Post
    {
        #[derive(serde::Deserialize)]
        struct LoginRequest {
            login_id: String,
        }
        let input: LoginRequest =
            serde_json::from_str(body).map_err(|_| (400, "Expected login_id".into()))?;
        let mut login = context.codex_login.lock().await;
        let (_, flow) = login
            .as_mut()
            .filter(|(response, _)| response.login_id == input.login_id)
            .ok_or((
                404,
                "Codex sign-in was cancelled or expired. Start again for a new code.".into(),
            ))?;
        if path.ends_with("/cancel") {
            *login = None;
            return Ok(json!({ "ok": true }));
        }
        match flow.poll().await {
            Ok(None) => return Ok(json!({ "status": "pending" })),
            Ok(Some(tokens)) => {
                *login = None;
                let _guard = context.operations.lock().await;
                codex_account::upsert_account(tokens).map_err(|_| (500, "Sign-in succeeded but the account could not be saved. Check server storage and sign in again.".into()))?;
                return Ok(json!({ "status": "completed" }));
            }
            Err(_) => {
                *login = None;
                return Err((
                    400,
                    "Codex sign-in failed or expired. Start again for a new code.".into(),
                ));
            }
        }
    }
    let _guard = context.operations.lock().await;
    dispatch_accounts(context, method, path, body).await
}

async fn dispatch_accounts(
    context: &WebContext,
    method: &Method,
    path: &str,
    body: &str,
) -> Result<Value, (u16, String)> {
    let parts: Vec<_> = path.split('/').collect();
    let platform = parts
        .get(3)
        .and_then(|p| Platform::parse(p))
        .ok_or((404, "Unknown platform or endpoint".into()))?;
    if parts.get(1) != Some(&"api") || parts.get(2) != Some(&"accounts") {
        return Err((404, "Unknown endpoint".into()));
    }
    match (method, parts.len(), parts.get(4).copied()) {
        (&Method::Get, 4, _) => accounts(platform).map_err(|e| (500, e)),
        (&Method::Get, 5, Some("bin")) => {
            let entries = account_recycle_bin::list(parts[3]).map_err(|e| (500, e))?;
            Ok(json!({ "accounts": entries }))
        }
        (&Method::Post, 7, Some("bin")) if parts[6] == "restore" => {
            account_recycle_bin::restore(parts[3], parts[5])
                .await
                .map_err(|e| (400, e))?;
            Ok(json!({ "ok": true }))
        }
        (&Method::Post, 5, Some("restart-daemon")) if matches!(platform, Platform::Codex) => {
            restart_codex_daemon().await?;
            Ok(json!({ "ok": true }))
        }
        (&Method::Post, 5, Some("import")) => {
            let count = match platform {
                Platform::Codex => codex_account::import_from_json(body).await.map(|a| a.len()),
                Platform::Cursor => cursor_account::import_from_json(body).map(|a| a.len()),
                Platform::Copilot => {
                    github_copilot_account::import_from_json(body).map(|a| a.len())
                }
            }
            .map_err(|e| (400, e))?;
            Ok(json!({ "imported": count }))
        }
        (&Method::Post, 6, Some(id)) => {
            let id = urlencoding::decode(id).map_err(|_| (400, "Invalid account ID".into()))?;
            let id = id.as_ref();
            validate_account(platform, id).map_err(|e| (404, e))?;
            match parts[5] {
                "cli-command" if matches!(platform, Platform::Codex) => {
                    let command = prepare_codex_launch_command(id)
                        .await
                        .map_err(|e| (400, e))?;
                    return Ok(json!({ "launch_command": command }));
                }
                "bin" => {
                    account_recycle_bin::move_to_bin(parts[3], id).map_err(|e| (400, e))?;
                    if matches!(platform, Platform::Codex) {
                        context.service.remove(vec![id.to_owned()]).await.map_err(|_| (500,
                            "Account moved to bin, but service pool cleanup failed. Reload service status and remove its pool entry.".into()))?;
                    }
                    Ok(())
                }
                "refresh" => match platform {
                    Platform::Codex => codex_quota::refresh_account_quota(id).await.map(|_| ()),
                    Platform::Cursor => cursor_account::refresh_account_async(id).await.map(|_| ()),
                    Platform::Copilot => github_copilot_account::refresh_account_token(id)
                        .await
                        .map(|_| ()),
                },
                "switch" => match platform {
                    Platform::Codex => codex_account::switch_account_managed(id).await.map(|_| ()),
                    Platform::Cursor => cursor_account::inject_to_cursor(id),
                    Platform::Copilot => {
                        return Err((409, "Copilot switching requires the desktop app.".into()))
                    }
                },
                _ => return Err((404, "Unknown action".into())),
            }
            .map_err(|e| (400, e))?;
            Ok(json!({ "ok": true }))
        }
        _ => Err((405, "Method or endpoint not supported".into())),
    }
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

// Validate an authority without accepting URL paths, credentials, or forwarded headers.
fn host_parts(host: &str) -> Option<(&str, Option<u16>)> {
    let (name, suffix) = if let Some(rest) = host.strip_prefix('[') {
        let (address, suffix) = rest.split_once(']')?;
        address.parse::<std::net::Ipv6Addr>().ok()?;
        (&host[..address.len() + 2], suffix)
    } else {
        let (name, suffix) = host.find(':').map_or((host, ""), |at| host.split_at(at));
        let dns = name.strip_suffix('.').unwrap_or(name);
        if dns.is_empty()
            || dns.len() > 253
            || !dns.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return None;
        }
        (name, suffix)
    };
    let port = if suffix.is_empty() {
        None
    } else {
        let digits = suffix.strip_prefix(':')?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = digits.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        Some(port)
    };
    Some((name, port))
}

fn allowed_origin(origin: &str, host: &str) -> bool {
    let (authority, default_port) = if let Some(authority) = origin.strip_prefix("https://") {
        (authority, 443)
    } else if let Some(authority) = origin.strip_prefix("http://") {
        (authority, 80)
    } else {
        return false;
    };
    match (host_parts(authority), host_parts(host)) {
        (Some((origin_name, origin_port)), Some((host_name, host_port))) => {
            origin_name.eq_ignore_ascii_case(host_name)
                && origin_port.unwrap_or(default_port) == host_port.unwrap_or(default_port)
        }
        _ => false,
    }
}

fn authorized(provided: Option<&str>, token: &str) -> bool {
    let expected = format!("Bearer {token}");
    let Some(provided) = provided else {
        return false;
    };
    // Compare all bytes, avoiding an early return based on the first mismatch.
    provided.len() == expected.len()
        && provided
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |a, (b, c)| a | (b ^ c))
            == 0
}

fn respond(request: Request, status: u16, content_type: &str, body: &str) {
    let mut response = Response::from_string(body).with_status_code(StatusCode(status));
    for (name, value) in [
        ("Content-Type", content_type),
        ("Cache-Control", "no-store"),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "no-referrer"),
        ("Content-Security-Policy", "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"),
    ] {
        response.add_header(Header::from_bytes(name, value).expect("static HTTP header"));
    }
    let _ = request.respond(response);
}

fn error(request: Request, status: u16, message: &str) {
    respond(
        request,
        status,
        "application/json",
        &json!({ "error": message }).to_string(),
    );
}

fn handle(
    mut request: Request,
    token: &str,
    runtime: &tokio::runtime::Handle,
    context: &WebContext,
) {
    let host = header(&request, "Host").unwrap_or_default();
    if host_parts(host).is_none() {
        return error(request, 403, "Invalid Host header");
    }
    if let Some(origin) = header(&request, "Origin") {
        if !allowed_origin(origin, host) {
            return error(request, 403, "Cross-origin requests are not allowed");
        }
    }
    let path = request.url().to_owned();
    if request.method() == &Method::Get {
        let asset = match path.as_str() {
            "/" => Some(("text/html; charset=utf-8", INDEX)),
            "/app.js" => Some(("text/javascript; charset=utf-8", SCRIPT)),
            "/style.css" => Some(("text/css; charset=utf-8", STYLE)),
            _ => None,
        };
        if let Some((content_type, body)) = asset {
            return respond(request, 200, content_type, body);
        }
    }
    if !path.starts_with("/api/") {
        return error(request, 404, "Not found");
    }
    if !authorized(header(&request, "Authorization"), token) {
        return error(request, 401, "Enter the server access token to connect.");
    }
    if request.method() == &Method::Post
        && header(&request, "Content-Type").and_then(|v| v.split(';').next())
            != Some("application/json")
    {
        return error(request, 415, "Expected application/json");
    }
    if request
        .body_length()
        .is_some_and(|len| len > MAX_BODY as usize)
    {
        return error(request, 413, "Import exceeds the 1 MiB limit");
    }
    let mut body = String::new();
    if request
        .as_reader()
        .take(MAX_BODY + 1)
        .read_to_string(&mut body)
        .is_err()
    {
        return error(request, 400, "Unable to read request body");
    }
    if body.len() > MAX_BODY as usize {
        return error(request, 413, "Import exceeds the 1 MiB limit");
    }
    let result =
        runtime.block_on(async { dispatch(context, request.method(), &path, &body).await });
    match result {
        Ok(value) => respond(request, 200, "application/json", &value.to_string()),
        Err((status, message)) => error(request, status, &message),
    }
}

pub async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    let supplied = std::env::var("COCKPIT_WEB_TOKEN").ok();
    let token = supplied.clone().unwrap_or_else(|| {
        format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        )
    });
    if token.len() < 32 || !token.bytes().all(|b| b.is_ascii_graphic()) {
        bail!(
            "COCKPIT_WEB_TOKEN must contain at least 32 printable ASCII characters without spaces."
        );
    }
    let server = Arc::new(
        Server::http(("127.0.0.1", args.port))
            .map_err(|e| anyhow::anyhow!("Start browser server: {e}"))?,
    );
    let port = server
        .server_addr()
        .to_ip()
        .context("Expected TCP listener")?
        .port();
    let service = ApiService::open().map_err(anyhow::Error::msg)?;
    service.restore().await;
    eprintln!("Cockpit browser UI: http://127.0.0.1:{port}");
    if supplied.is_none() {
        eprintln!("Access token: {token}");
    } else {
        eprintln!("Access token: use COCKPIT_WEB_TOKEN.");
    }
    eprintln!("Account operations affect this server's OS user. Press Ctrl+C to stop.");
    let stopping = Arc::new(AtomicBool::new(false));
    let context = Arc::new(WebContext {
        service,
        codex_login: tokio::sync::Mutex::new(None),
        operations: Arc::new(tokio::sync::Mutex::new(())),
        refresh: Arc::new(tokio::sync::Mutex::new(RefreshJob::default())),
        refresh_task: tokio::sync::Mutex::new(None),
    });
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..WORKERS {
        let (server, stopping, token, context, runtime) = (
            server.clone(),
            stopping.clone(),
            token.clone(),
            context.clone(),
            tokio::runtime::Handle::current(),
        );
        workers.spawn_blocking(move || {
            while !stopping.load(Ordering::Relaxed) {
                match server.recv() {
                    Ok(request) => handle(request, &token, &runtime, &context),
                    Err(_) => break,
                }
            }
        });
    }
    let result = tokio::select! {
        signal = shutdown_signal() => signal.context("Listen for shutdown"),
        worker = workers.join_next() => Err(anyhow::anyhow!("Browser worker exited unexpectedly: {worker:?}")),
    };
    if let Some(task) = context.refresh_task.lock().await.take() {
        task.abort();
        let _ = task.await;
    }
    stopping.store(true, Ordering::Relaxed);
    for _ in 0..WORKERS {
        server.unblock();
    }
    while workers.join_next().await.is_some() {}
    context.service.shutdown().await;
    result
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
