//! Management API and embedded WebUI.

use crate::config::{self, Config};
use crate::gateway::RuntimeController;
use crate::identity;
use crate::oauth;
use crate::telemetry::{LogBroker, Metrics};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, patch, post, put};
use axum::{Extension, Router};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use tokio::sync::{mpsc, Semaphore};
use tower::ServiceExt;

use crate::gateway::errors::{json_response, text_response};

const SESSION_COOKIE: &str = "opencode2api_rust_session";
const MAX_LOGIN_FAILURES: usize = 5;
const LOGIN_WINDOW: Duration = Duration::from_secs(5 * 60);
const MAX_LOGIN_WINDOWS: usize = 4096;
const MAX_SESSIONS: usize = 2048;
const MAX_LOGIN_CHECKS: usize = 4;

#[derive(Clone, Debug)]
struct Session {
    username: String,
    auth_version: String,
    csrf: String,
    expires_at: OffsetDateTime,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct PersistedSession {
    #[serde(default)]
    username: String,
    #[serde(default)]
    auth_version: String,
    csrf: String,
    expires_at: i64,
}

#[derive(Clone, Debug, Default)]
struct LoginWindow {
    failures: usize,
    started: Option<Instant>,
}

#[derive(Clone)]
struct PendingOAuth {
    plan: oauth::Plan,
    device_code: String,
    started: OffsetDateTime,
}

pub struct Server {
    manager: Arc<RuntimeController>,
    monitor: Arc<Metrics>,
    logs: Arc<LogBroker>,
    sessions: Mutex<HashMap<String, Session>>,
    session_path: std::path::PathBuf,
    logins: Mutex<HashMap<String, LoginWindow>>,
    oauth: Mutex<HashMap<String, PendingOAuth>>,
    oauth_client: oauth::Client,
    debug_attempts: Mutex<HashMap<String, LoginWindow>>,
    last_inference: Mutex<Option<Value>>,
    proxy_checks: Arc<Semaphore>,
    login_checks: Arc<Semaphore>,
}

impl Server {
    pub fn new(
        manager: Arc<RuntimeController>,
        monitor: Arc<Metrics>,
        logs: Arc<LogBroker>,
    ) -> Self {
        let session_path = std::path::Path::new(manager.config_path())
            .with_file_name("webui-sessions.json")
            .to_path_buf();
        let mut sessions = HashMap::new();
        let cfg = manager.config();
        let auth_version = cfg.webui.auth_version();
        if let Ok(data) = std::fs::read(&session_path) {
            if let Ok(items) = serde_json::from_slice::<HashMap<String, PersistedSession>>(&data) {
                let now = OffsetDateTime::now_utc();
                let mut loaded = Vec::new();
                for (stored, item) in items {
                    if item.auth_version.is_empty() || item.auth_version != auth_version {
                        continue;
                    }
                    if let Ok(expires_at) = OffsetDateTime::from_unix_timestamp(item.expires_at) {
                        if expires_at > now {
                            let key = if is_token_digest(&stored) {
                                stored
                            } else {
                                token_digest(&stored)
                            };
                            loaded.push((
                                key,
                                Session {
                                    username: if item.username.is_empty() {
                                        cfg.webui.username.clone()
                                    } else {
                                        item.username
                                    },
                                    auth_version: item.auth_version,
                                    csrf: item.csrf,
                                    expires_at,
                                },
                            ));
                        }
                    }
                }
                loaded.sort_by_key(|(_, session)| session.expires_at);
                if loaded.len() > MAX_SESSIONS {
                    loaded.drain(..loaded.len() - MAX_SESSIONS);
                }
                sessions.extend(loaded);
            }
        }
        Self {
            manager,
            monitor,
            logs,
            sessions: Mutex::new(sessions),
            session_path,
            logins: Mutex::new(HashMap::new()),
            oauth: Mutex::new(HashMap::new()),
            oauth_client: oauth::Client::new(None),
            debug_attempts: Mutex::new(HashMap::new()),
            last_inference: Mutex::new(None),
            proxy_checks: Arc::new(Semaphore::new(8)),
            login_checks: Arc::new(Semaphore::new(MAX_LOGIN_CHECKS)),
        }
    }

    pub fn handler(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/api/auth/login", post(login))
            .route("/api/auth/session", get(session))
            .route("/api/auth/logout", post(logout))
            .route("/api/config", get(get_config).put(put_config))
            .route("/api/config/reload", post(reload_config))
            .route("/api/config/reveal", post(reveal_config))
            .route("/api/proxies/check", post(check_proxy))
            .route("/api/account", put(update_account))
            .route("/api/monitor", get(monitor_snapshot))
            .route("/api/debug/models", get(debug_models))
            .route("/api/debug/inference", post(debug_inference))
            .route("/api/models/availability", get(availability))
            .route("/api/models/restore", post(restore_model))
            .route("/api/models/manual", post(manual_model))
            .route("/api/models/probe", post(probe_models))
            .route("/api/rotation", get(get_rotation).put(save_rotation))
            .route("/api/rotation/current", post(select_rotation))
            .route("/api/model-quotas", get(model_quotas))
            .route("/api/go/auth", get(go_oauth_status))
            .route("/api/go/auth/start", post(go_oauth_start))
            .route("/api/go/auth/poll", post(go_oauth_poll))
            .route("/api/go/auth", delete(go_oauth_cancel))
            .route("/api/go/connection", delete(go_oauth_disconnect))
            .route("/api/zen/auth", get(zen_oauth_status))
            .route("/api/zen/auth/start", post(zen_oauth_start))
            .route("/api/zen/auth/poll", post(zen_oauth_poll))
            .route("/api/zen/auth", delete(zen_oauth_cancel))
            .route("/api/zen/connection", delete(zen_oauth_disconnect))
            .route("/api/api-keys", get(list_api_keys).post(create_api_key))
            .route(
                "/api/api-keys/{id}",
                patch(update_api_key).delete(delete_api_key),
            )
            .route("/api/logs", get(list_logs))
            .route("/api/logs/stream", get(stream_logs))
            .route("/", get(index))
            .fallback(static_asset)
            .layer(axum::middleware::from_fn(security_headers))
            .with_state(self.clone())
    }

    fn session_for(&self, headers: &HeaderMap) -> Option<(String, Session)> {
        let token = cookie_value(headers, SESSION_COOKIE)?;
        let key = token_digest(&token);
        let auth_version = self.manager.webui_auth_version();
        let mut sessions = self.sessions.lock();
        let session = sessions.get(&key)?.clone();
        if session.expires_at <= OffsetDateTime::now_utc() || session.auth_version != auth_version {
            sessions.remove(&key);
            drop(sessions);
            self.persist_sessions();
            return None;
        }
        Some((key, session))
    }

    fn session_key_valid(&self, key: &str) -> bool {
        let auth_version = self.manager.webui_auth_version();
        let mut sessions = self.sessions.lock();
        let Some(session) = sessions.get(key) else {
            return false;
        };
        if session.expires_at <= OffsetDateTime::now_utc() || session.auth_version != auth_version {
            sessions.remove(key);
            drop(sessions);
            self.persist_sessions();
            return false;
        }
        true
    }

    fn persist_sessions(&self) {
        let mut sessions = self.sessions.lock();
        let auth_version = self.manager.webui_auth_version();
        sessions.retain(|_, session| {
            session.expires_at > OffsetDateTime::now_utc() && session.auth_version == auth_version
        });
        let items: HashMap<String, PersistedSession> = sessions
            .iter()
            .map(|(key, session)| {
                (
                    key.clone(),
                    PersistedSession {
                        username: session.username.clone(),
                        auth_version: session.auth_version.clone(),
                        csrf: session.csrf.clone(),
                        expires_at: session.expires_at.unix_timestamp(),
                    },
                )
            })
            .collect();
        drop(sessions);
        let Ok(data) = serde_json::to_vec(&items) else {
            return;
        };
        if let Some(parent) = self.session_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let temporary = self.session_path.with_extension("json.tmp");
        if std::fs::write(&temporary, &data).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::rename(&temporary, &self.session_path);
    }

    fn require_session(&self, headers: &HeaderMap) -> Result<Session, Response> {
        self.session_for(headers)
            .map(|(_, session)| session)
            .ok_or_else(|| {
                admin_error(
                    StatusCode::UNAUTHORIZED,
                    "authentication_required",
                    "login required",
                )
            })
    }

    fn require_csrf(&self, headers: &HeaderMap) -> Result<Session, Response> {
        let session = self.require_session(headers)?;
        let token = headers
            .get("x-csrf-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if token.is_empty() || !constant_time_eq(token, &session.csrf) {
            return Err(admin_error(
                StatusCode::FORBIDDEN,
                "csrf_failed",
                "invalid CSRF token",
            ));
        }
        if !origin_allowed(headers) {
            return Err(admin_error(
                StatusCode::FORBIDDEN,
                "origin_failed",
                "request origin does not match this server",
            ));
        }
        Ok(session)
    }
}

fn token_digest(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

fn is_token_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return true;
    };
    if origin.is_empty() {
        return true;
    }
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let scheme = if request_is_secure(headers) {
        "https"
    } else {
        "http"
    };
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    let Ok(expected) = url::Url::parse(&format!("{scheme}://{host}")) else {
        return false;
    };
    parsed.scheme().eq_ignore_ascii_case(expected.scheme())
        && parsed.host_str() == expected.host_str()
        && parsed.port_or_known_default() == expected.port_or_known_default()
}

fn request_is_secure(headers: &HeaderMap) -> bool {
    let forwarded_proto = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .map(|value| value.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    if forwarded_proto {
        return true;
    }
    headers
        .get("forwarded")
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value.split(',').any(|part| {
                part.split(';')
                    .any(|pair| pair.trim().eq_ignore_ascii_case("proto=https"))
            })
        })
        .unwrap_or(false)
}

fn session_cookie(token: &str, ttl: Duration, secure: bool) -> String {
    let format = time::macros::format_description!(
        "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
    );
    let expires = (OffsetDateTime::now_utc()
        + time::Duration::seconds(ttl.as_secs().min(i64::MAX as u64) as i64))
    .format(&format)
    .unwrap_or_else(|_| "Thu, 01 Jan 1970 00:00:00 GMT".to_string());
    let mut cookie = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}; Expires={expires}",
        ttl.as_secs()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

fn cleared_session_cookie(secure: bool) -> String {
    let mut cookie = format!(
        "{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT"
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn security_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        "Content-Security-Policy",
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self'; script-src 'self'; connect-src 'self'; img-src 'self' data:",
        ),
    );
    headers.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    headers.insert(
        "Permissions-Policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    headers.insert(
        "Cross-Origin-Opener-Policy",
        HeaderValue::from_static("same-origin"),
    );
    response
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

fn peer_ip(remote: Option<&Extension<ConnectInfo<SocketAddr>>>) -> String {
    remote
        .map(|Extension(ConnectInfo(address))| address.ip().to_string())
        .unwrap_or_else(|| "local".to_string())
}

fn verify_admin_password_values(hash: &str, plain: &str, supplied: &str) -> bool {
    if !hash.is_empty() {
        config::verify_password(hash, supplied)
    } else {
        !plain.is_empty() && constant_time_eq(supplied, plain)
    }
}

async fn verify_admin_password(hash: String, plain: String, supplied: String) -> bool {
    tokio::task::spawn_blocking(move || verify_admin_password_values(&hash, &plain, &supplied))
        .await
        .unwrap_or(false)
}

fn format_log_time(time: OffsetDateTime) -> String {
    time.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn remove_oldest_login_window(logins: &mut HashMap<String, LoginWindow>) {
    let oldest = logins
        .iter()
        .min_by_key(|(_, window)| window.started)
        .map(|(client, _)| client.clone());
    if let Some(client) = oldest {
        logins.remove(&client);
    }
}

fn reserve_login_attempt(server: &Server, client: &str) -> bool {
    let now = Instant::now();
    let mut logins = server.logins.lock();
    if logins.len() > 1024 {
        logins.retain(|_, window| {
            window
                .started
                .map(|started| now.saturating_duration_since(started) <= LOGIN_WINDOW)
                .unwrap_or(false)
        });
    }
    let expired = logins
        .get(client)
        .map(|window| {
            window
                .started
                .map(|started| now.saturating_duration_since(started) > LOGIN_WINDOW)
                .unwrap_or(true)
        })
        .unwrap_or(true);
    if expired {
        if !logins.contains_key(client) && logins.len() >= MAX_LOGIN_WINDOWS {
            remove_oldest_login_window(&mut logins);
        }
        logins.insert(
            client.to_string(),
            LoginWindow {
                failures: 0,
                started: Some(now),
            },
        );
    }
    let Some(window) = logins.get_mut(client) else {
        return false;
    };
    if window.failures >= MAX_LOGIN_FAILURES {
        return false;
    }
    window.failures += 1;
    true
}

fn remove_earliest_session(sessions: &mut HashMap<String, Session>) {
    let earliest = sessions
        .iter()
        .min_by_key(|(_, session)| session.expires_at)
        .map(|(key, _)| key.clone());
    if let Some(key) = earliest {
        sessions.remove(&key);
    }
}

async fn login(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    remote: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    let client = peer_ip(remote.as_ref());
    let request: LoginRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("invalid login request: {error}"),
            )
        }
    };
    let Ok(_permit) = server.login_checks.clone().try_acquire_owned() else {
        return admin_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many login attempts; try again later",
        );
    };
    if !reserve_login_attempt(&server, &client) {
        return admin_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many login attempts; try again later",
        );
    }
    let cfg = server.manager.config();
    let valid_user = constant_time_eq(&request.username, &cfg.webui.username);
    let valid_password = verify_admin_password(
        cfg.webui.password_hash.clone(),
        cfg.webui.password.clone(),
        request.password.clone(),
    )
    .await;
    if !valid_user || !valid_password {
        tracing::warn!(
            component = "auth",
            event = "login_failed",
            client_ip = %client,
            "admin login failed"
        );
        return admin_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "invalid username or password",
        );
    }
    let token = identity::random_id("adm", 32);
    let csrf = identity::random_id("csrf", 24);
    let ttl_minutes = cfg.webui.session_ttl_minutes.max(1);
    let ttl = Duration::from_secs(ttl_minutes as u64 * 60);
    let now = OffsetDateTime::now_utc();
    let expires_at = now + time::Duration::seconds(ttl_minutes * 60);
    {
        let mut logins = server.logins.lock();
        logins.remove(&client);
    }
    {
        let mut sessions = server.sessions.lock();
        sessions.retain(|_, session| session.expires_at > now);
        if sessions.len() >= MAX_SESSIONS {
            remove_earliest_session(&mut sessions);
        }
        sessions.insert(
            token_digest(&token),
            Session {
                username: cfg.webui.username.clone(),
                auth_version: cfg.webui.auth_version(),
                csrf: csrf.clone(),
                expires_at,
            },
        );
    }
    server.persist_sessions();
    tracing::info!(
        component = "auth",
        event = "login_succeeded",
        client_ip = %client,
        "admin login succeeded"
    );
    let mut response = json_response(
        StatusCode::OK,
        &json!({
            "authenticated": true,
            "username": cfg.webui.username,
            "csrf_token": csrf,
            "expires_at": format_log_time(expires_at),
        }),
        "",
    );
    let cookie = session_cookie(&token, ttl, request_is_secure(&headers));
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    no_store(response)
}

async fn session(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    no_store(json_response(
        StatusCode::OK,
        &json!({
            "authenticated": true,
            "username": session.username,
            "csrf_token": session.csrf,
            "expires_at": format_log_time(session.expires_at),
        }),
        "",
    ))
}

async fn logout(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    if let Some(token) = cookie_value(&headers, SESSION_COOKIE) {
        server.sessions.lock().remove(&token_digest(&token));
        server.persist_sessions();
    }
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    let cookie = cleared_session_cookie(request_is_secure(&headers));
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie)
            .unwrap_or_else(|_| HeaderValue::from_static("opencode2api_rust_session=")),
    );
    response
}

fn config_view(cfg: &Config) -> Value {
    let secrets = |values: &[String]| -> Vec<Value> {
        values
            .iter()
            .map(|value| {
                json!({
                    "id": config::fingerprint(value),
                    "display": config::mask_value(value),
                })
            })
            .collect()
    };
    let proxies = cfg
        .proxies
        .iter()
        .map(|value| {
            json!({
                "id": config::fingerprint(value),
                "display": config::redact_url(value),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "listen": cfg.listen,
        "server_keys": secrets(&cfg.server_keys),
        "zen_keys": secrets(&cfg.zen_keys),
        "go_keys": secrets(&cfg.go_keys),
        "anonymous": cfg.anonymous,
        "keys_direct": cfg.keys_direct,
        "warp": cfg.warp,
        "proxies": proxies,
        "proxyfile": cfg.proxyfile,
        "proxy_bindings": cfg.proxy_bindings,
        "upstream": cfg.upstream,
        "retry": cfg.retry,
        "models": cfg.models,
        "performance": cfg.performance,
        "logging": cfg.logging,
        "prefer": cfg.prefer,
        "reasoning": cfg.reasoning,
        "webui": {
            "enabled": cfg.webui.enabled,
            "listen": cfg.webui.listen,
            "username": cfg.webui.username,
            "session_ttl_minutes": cfg.webui.session_ttl_minutes,
        },
        "oauth": {
            "go": cfg.go_oauth.is_some(),
            "zen": cfg.zen_oauth.is_some(),
        },
        "effective": {
            "listen": cfg.listen,
            "webui_listen": cfg.webui.listen,
        },
    })
}

async fn get_config(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    let (effective, restart) = server.manager.restart_status();
    let mut view = config_view(&server.manager.config());
    if let Some(object) = view.as_object_mut() {
        object.insert(
            "effective".into(),
            json!({
                "listen": effective.api,
                "webui_listen": effective.webui,
                "webui_enabled": effective.webui_enabled,
            }),
        );
        if !restart.is_empty() {
            object.insert("restart_required_fields".into(), json!(restart));
        }
    }
    json_response(StatusCode::OK, &view, "")
}

async fn put_config(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let request: Value = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("invalid configuration: {error}"),
            )
        }
    };
    let current = server.manager.config();
    let mut candidate = current.clone();
    match resolve_secret_inputs(request.get("server_keys"), &current.server_keys) {
        Ok(value) => candidate.server_keys = value,
        Err(error) => return admin_error(StatusCode::BAD_REQUEST, "invalid_server_keys", &error),
    }
    match resolve_secret_inputs(request.get("zen_keys"), &current.zen_keys) {
        Ok(value) => candidate.zen_keys = value,
        Err(error) => return admin_error(StatusCode::BAD_REQUEST, "invalid_zen_keys", &error),
    }
    match resolve_secret_inputs(request.get("go_keys"), &current.go_keys) {
        Ok(value) => candidate.go_keys = value,
        Err(error) => return admin_error(StatusCode::BAD_REQUEST, "invalid_go_keys", &error),
    }
    match resolve_secret_inputs(request.get("proxies"), &current.proxies) {
        Ok(value) => candidate.proxies = value,
        Err(error) => return admin_error(StatusCode::BAD_REQUEST, "invalid_proxies", &error),
    }
    if let Some(value) = request.get("listen").and_then(Value::as_str) {
        candidate.listen = value.to_string();
    }
    if let Some(value) = request.get("anonymous").and_then(Value::as_bool) {
        candidate.anonymous = value;
    }
    if let Some(value) = request.get("keys_direct").and_then(Value::as_bool) {
        candidate.keys_direct = value;
    }
    if let Some(value) = request.get("proxyfile").and_then(Value::as_str) {
        candidate.proxyfile = value.to_string();
    }
    if let Some(value) = request.get("proxy_bindings") {
        if let Ok(bindings) = serde_json::from_value(value.clone()) {
            candidate.proxy_bindings = bindings;
        }
    }
    let replacement_errors = [
        replace_config_field(&request, "warp", &mut candidate.warp),
        replace_config_field(&request, "upstream", &mut candidate.upstream),
        replace_config_field(&request, "retry", &mut candidate.retry),
        replace_config_field(&request, "models", &mut candidate.models),
        replace_config_field(&request, "performance", &mut candidate.performance),
        replace_config_field(&request, "logging", &mut candidate.logging),
        replace_config_field(&request, "reasoning", &mut candidate.reasoning),
        replace_config_field(&request, "prefer", &mut candidate.prefer),
    ];
    if let Some(error) = replacement_errors.into_iter().flatten().next() {
        return admin_error(StatusCode::BAD_REQUEST, "invalid_request", &error);
    }
    if let Some(webui) = request.get("webui") {
        if let Some(value) = webui.get("enabled").and_then(Value::as_bool) {
            candidate.webui.enabled = value;
        }
        if let Some(value) = webui.get("listen").and_then(Value::as_str) {
            candidate.webui.listen = value.to_string();
        }
        if let Some(value) = webui.get("username").and_then(Value::as_str) {
            candidate.webui.username = value.to_string();
        }
        if let Some(value) = webui.get("session_ttl_minutes").and_then(Value::as_i64) {
            candidate.webui.session_ttl_minutes = value;
        }
    }
    match server.manager.apply(candidate, true).await {
        Ok(result) => {
            let mut response = json_response(
                StatusCode::OK,
                &json!({"result": result, "config": config_view(&server.manager.config())}),
                "",
            );
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "configuration_rejected",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

fn resolve_secret_inputs(value: Option<&Value>, current: &[String]) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(current.to_vec());
    };
    if value.is_null() {
        return Ok(current.to_vec());
    }
    let Some(items) = value.as_array() else {
        return Err("secret lists must be arrays".to_string());
    };
    let mut resolved = Vec::new();
    for item in items {
        if let Some(text) = item.as_str() {
            resolved.push(text.to_string());
            continue;
        }
        let Some(object) = item.as_object() else {
            return Err("secret entries must be strings or objects".to_string());
        };
        if let Some(text) = object.get("value").and_then(Value::as_str) {
            if !text.is_empty() {
                resolved.push(text.to_string());
                continue;
            }
        }
        let id = object.get("id").and_then(Value::as_str).unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let Some(found) = current
            .iter()
            .find(|entry| config::fingerprint(entry) == id)
        else {
            return Err(format!("unknown secret id {id}"));
        };
        resolved.push(found.to_string());
    }
    Ok(resolved)
}

fn replace_config_field<T: serde::de::DeserializeOwned>(
    request: &Value,
    key: &str,
    target: &mut T,
) -> Option<String> {
    let value = request.get(key)?;
    match serde_json::from_value(value.clone()) {
        Ok(parsed) => {
            *target = parsed;
            None
        }
        Err(error) => Some(format!("invalid {key}: {error}")),
    }
}

async fn reload_config(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    match server.manager.reload().await {
        Ok(result) => no_store(json_response(StatusCode::OK, &json!(result), "")),
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "reload_failed",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn reveal_config(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let request: Value = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("invalid request: {error}"),
            )
        }
    };
    let password = request
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let cfg = server.manager.config();
    let valid = verify_admin_password(
        cfg.webui.password_hash.clone(),
        cfg.webui.password.clone(),
        password,
    )
    .await;
    if !valid {
        return admin_error(
            StatusCode::FORBIDDEN,
            "verification_failed",
            "password verification failed",
        );
    }
    no_store(json_response(
        StatusCode::OK,
        &json!({
            "server_keys": cfg.server_keys,
            "zen_keys": cfg.zen_keys,
            "go_keys": cfg.go_keys,
            "proxies": cfg.proxies,
        }),
        "",
    ))
}

#[derive(Deserialize)]
struct ProxyCheckInput {
    #[serde(default)]
    id: String,
    #[serde(default)]
    value: String,
}

fn admin_error(status: StatusCode, code: &str, message: &str) -> Response {
    let mut response = json_response(
        status,
        &json!({"error": {"code": code, "message": message}}),
        "",
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn check_proxy(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let input: ProxyCheckInput = match serde_json::from_slice(&body) {
        Ok(input) => input,
        Err(_) => {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "provide exactly one proxy id or value",
            )
        }
    };
    let id = input.id.trim().to_string();
    let mut value = input.value.trim().to_string();
    if id.is_empty() == value.is_empty() || value.len() > (16 << 10) {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "invalid_proxy",
            "provide exactly one proxy id or value of at most 16 KiB",
        );
    }
    let cfg = server.manager.config();
    if !id.is_empty() {
        value = cfg
            .proxies
            .iter()
            .find(|existing| config::fingerprint(existing) == id)
            .cloned()
            .unwrap_or_default();
        if value.is_empty() {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "unknown_proxy_id",
                "proxy id is unknown or stale; reload the configuration",
            );
        }
    }
    if !config::valid_proxy_entry(&value) {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "invalid_proxy",
            "proxy must be direct (dual stack), direct4 (IPv4), direct6 (IPv6), or an HTTP, HTTPS, SOCKS5 or SOCKS5H URL",
        );
    }
    let Ok(_permit) = server.proxy_checks.clone().try_acquire_owned() else {
        let mut response = admin_error(
            StatusCode::TOO_MANY_REQUESTS,
            "proxy_checks_busy",
            "too many proxy checks; retry shortly",
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        return response;
    };
    let checked = server.manager.check_proxy(&value).await;
    let mut response = json_response(
        StatusCode::OK,
        &serde_json::to_value(checked).unwrap_or(Value::Null),
        "",
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountUpdateRequest {
    current_password: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    new_password: String,
}

async fn update_account(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    remote: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let request: AccountUpdateRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("invalid request: {error}"),
            )
        }
    };
    let cfg = server.manager.config();
    let verified = verify_admin_password(
        cfg.webui.password_hash.clone(),
        cfg.webui.password.clone(),
        request.current_password,
    )
    .await;
    if !verified {
        return admin_error(
            StatusCode::FORBIDDEN,
            "verification_failed",
            "current password is incorrect",
        );
    }
    let new_hash = if request.new_password.is_empty() {
        None
    } else {
        if request.new_password.chars().count() < 6 {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "account_update_failed",
                "webui.password must contain at least 6 characters",
            );
        }
        let password = request.new_password;
        match tokio::task::spawn_blocking(move || config::hash_password(&password)).await {
            Ok(Ok(hash)) => Some(hash),
            Ok(Err(error)) => {
                return admin_error(
                    StatusCode::BAD_REQUEST,
                    "account_update_failed",
                    &error.to_string(),
                )
            }
            Err(_) => {
                return admin_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "could not update the account",
                )
            }
        }
    };
    let expected_version = cfg.webui.auth_version();
    let username = request.username.trim().to_string();
    let result = server
        .manager
        .update(move |cfg| {
            if cfg.webui.auth_version() != expected_version {
                return Err(anyhow::anyhow!("management account changed; sign in again"));
            }
            if !username.is_empty() {
                cfg.webui.username = username;
            }
            if let Some(hash) = new_hash {
                cfg.webui.password_hash = hash;
                cfg.webui.password.clear();
            }
            Ok(())
        })
        .await;
    match result {
        Ok(_) => {
            server.sessions.lock().clear();
            server.persist_sessions();
            server.oauth.lock().clear();
            let client = peer_ip(remote.as_ref());
            tracing::info!(
                component = "auth",
                event = "account_updated",
                client_ip = %client,
                "admin account updated"
            );
            let mut response = json_response(
                StatusCode::OK,
                &json!({"ok": true, "updated": true, "reauthenticate": true}),
                "",
            );
            let cookie = cleared_session_cookie(request_is_secure(&headers));
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().insert(header::SET_COOKIE, value);
            }
            no_store(response)
        }
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "account_update_failed",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn monitor_snapshot(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    let metrics = server.monitor.snapshot();
    let usage = metrics.usage.clone();
    let upstream = metrics.upstream.clone();
    no_store(json_response(
        StatusCode::OK,
        &json!({
            "version": crate::buildinfo::VERSION,
            "metrics": metrics,
            "usage": usage,
            "upstream": upstream,
            "resources": server.manager.resources(),
        }),
        "",
    ))
}

async fn debug_models(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    let (diagnostics, metadata) = server.manager.debug_models();
    let resources = server.manager.resources();
    let keys = server.manager.debug_keys();
    let relays = server.manager.debug_relays();
    let last = server.last_inference.lock().clone();
    let mut response = json_response(
        StatusCode::OK,
        &json!({
            "models": diagnostics,
            "keys": keys,
            "metadata": metadata,
            "catalog": resources.models,
            "relays": relays,
            "last_inference": last,
        }),
        "",
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn allow_debug(server: &Server, client: &str) -> bool {
    let mut attempts = server.debug_attempts.lock();
    let now = Instant::now();
    let expired = attempts
        .get(client)
        .map(|window| {
            window
                .started
                .map(|started| now.saturating_duration_since(started) >= Duration::from_secs(60))
                .unwrap_or(true)
        })
        .unwrap_or(true);
    if expired {
        if !attempts.contains_key(client) && attempts.len() >= 4096 {
            remove_oldest_login_window(&mut attempts);
        }
        attempts.insert(
            client.to_string(),
            LoginWindow {
                failures: 0,
                started: Some(now),
            },
        );
    }
    let Some(window) = attempts.get_mut(client) else {
        return false;
    };
    if window.failures >= 12 {
        return false;
    }
    window.failures += 1;
    if attempts.len() > 1024 {
        attempts.retain(|_, candidate| {
            candidate
                .started
                .map(|started| now.saturating_duration_since(started) < Duration::from_secs(60))
                .unwrap_or(false)
        });
    }
    true
}

fn sensitive_debug_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "authorization",
        "cookie",
        "password",
        "secret",
        "api_key",
        "api-key",
        "x-api-key",
        "access_token",
        "refresh_token",
        "set-cookie",
        "credential",
    ]
    .iter()
    .any(|hint| key.contains(hint))
}

fn sanitize_debug_value(value: &Value, redact: &dyn Fn(&str) -> String) -> Value {
    match value {
        Value::Object(object) => {
            let mut result = serde_json::Map::new();
            for (key, item) in object {
                if sensitive_debug_key(key) {
                    result.insert(key.clone(), Value::String("***".into()));
                    continue;
                }
                result.insert(key.clone(), sanitize_debug_value(item, redact));
            }
            Value::Object(result)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sanitize_debug_value(item, redact))
                .collect(),
        ),
        Value::String(text) => Value::String(redact(text)),
        other => other.clone(),
    }
}

fn classify_key_test(status: u16) -> String {
    match status {
        200..=299 => "usable",
        401 | 403 => "rejected",
        429 => "rate_limited",
        0 => "unavailable",
        500..=599 => "upstream_error",
        400..=499 => "request_error",
        _ => "request_error",
    }
    .to_string()
}

async fn debug_inference(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    remote: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let ip = peer_ip(remote.as_ref());
    if !allow_debug(&server, &ip) {
        return admin_error(
            StatusCode::TOO_MANY_REQUESTS,
            "debug_rate_limited",
            "too many Playground requests; retry in one minute",
        );
    }
    let request: Value = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &error.to_string(),
            )
        }
    };
    let protocol_name = request
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("chat");
    let Some(protocol) = crate::protocol::Protocol::from_str(protocol_name) else {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "invalid_protocol",
            "protocol must be chat, responses, or anthropic",
        );
    };
    let Some(mut payload) = request.get("request").and_then(Value::as_object).cloned() else {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request must be a JSON object",
        );
    };
    payload.insert("stream".into(), Value::Bool(false));
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if model.is_empty() {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request.model is required",
        );
    }
    let key = request
        .get("key")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut key_mode = key
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_string();
    if key_mode.is_empty() {
        key_mode = "auto".to_string();
    }
    if key_mode != "auto" && key_mode != "selected" {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "invalid_key_mode",
            "key.mode must be auto or selected",
        );
    }
    let mut selected_key: Option<debug_key_view::View> = None;
    if key_mode == "selected" {
        let tier = key.get("tier").and_then(Value::as_str).unwrap_or_default();
        let id = key.get("id").and_then(Value::as_str).unwrap_or_default();
        let keys = server.manager.debug_keys();
        let found = keys
            .get(tier)
            .and_then(|items| items.iter().find(|item| item.id == id))
            .cloned();
        let Some(found) = found else {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "unknown_key_id",
                "selected key is not configured",
            );
        };
        selected_key = Some(debug_key_view::View {
            id: found.id,
            tier: found.tier,
            display: found.display,
        });
    }
    if let Some(relay) = request.get("relay").and_then(Value::as_object) {
        let empty =
            relay.is_empty() || (relay.get("index").is_none() && relay.get("name").is_none());
        if !empty {
            let known = server.manager.debug_relays();
            let name = relay
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let index = relay.get("index").and_then(Value::as_u64);
            let matched = known.iter().enumerate().any(|(position, candidate)| {
                if let Some(index) = index {
                    if index as usize != position {
                        return false;
                    }
                }
                name.is_empty() || name == candidate
            });
            if !matched {
                return admin_error(
                    StatusCode::BAD_REQUEST,
                    "unknown_relay",
                    "relay.index or relay.name does not match a configured relay",
                );
            }
        }
    }
    let route = server
        .manager
        .debug_route(&model, protocol)
        .unwrap_or_default();
    let cfg = server.manager.config();
    let server_key = cfg.first_enabled_server_key();
    if server_key.is_empty() {
        return admin_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "debug_unavailable",
            "no local server key is configured",
        );
    }
    let encoded = match serde_json::to_vec(&Value::Object(payload)) {
        Ok(encoded) => encoded,
        Err(_) => {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "request contains unsupported JSON values",
            )
        }
    };
    let path = protocol.path();
    let internal = axum::http::Request::builder()
        .method("POST")
        .uri(format!("http://gateway.local{path}"))
        .header("Authorization", format!("Bearer {server_key}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header(
            "x-opencode-session",
            identity::canonical_session_id(&identity::random_id("playground", 16)),
        )
        .body(Body::from(encoded));
    let internal = match internal {
        Ok(internal) => internal,
        Err(_) => {
            return admin_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "debug_request_failed",
                "could not construct Gateway request",
            )
        }
    };
    let started = Instant::now();
    let response = server.manager.handler().oneshot(internal).await;
    let duration = started.elapsed();
    let response = match response {
        Ok(response) => response,
        Err(_) => {
            return admin_error(
                StatusCode::BAD_GATEWAY,
                "debug_request_failed",
                "gateway request failed",
            )
        }
    };
    let status = response.status();
    let request_id = response
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let body = axum::body::to_bytes(response.into_body(), 64 << 20)
        .await
        .unwrap_or_default();
    let raw = serde_json::from_slice::<Value>(&body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).to_string()));
    let redact = |value: &str| server.manager.redact(value);
    let sanitized = sanitize_debug_value(&raw, &redact);
    let key_test = if selected_key.is_some() {
        classify_key_test(status.as_u16())
    } else {
        String::new()
    };
    let result = json!({
        "ok": status.is_success(),
        "http_status": status.as_u16(),
        "duration_ms": duration.as_millis() as i64,
        "request_id": request_id,
        "route": route,
        "selected_key": selected_key,
        "key_test": key_test,
        "relay_test": "",
        "response": sanitized,
    });
    *server.last_inference.lock() = Some(result.clone());
    let mut response = json_response(StatusCode::OK, &result, "");
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

mod debug_key_view {
    use serde::Serialize;

    #[derive(Clone, Debug, Default, Serialize)]
    pub struct View {
        pub id: String,
        pub tier: String,
        pub display: String,
    }
}

async fn availability(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    let resources = server.manager.resources();
    let items = server.manager.availability_snapshot();
    no_store(json_response(
        StatusCode::OK,
        &json!({"models": resources.models, "availability": items}),
        "",
    ))
}

async fn restore_model(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if model.is_empty() {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "model is required",
        );
    }
    match server.manager.restore_model(model) {
        Ok(()) => json_response(StatusCode::OK, &json!({"ok": true}), ""),
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "restore_failed",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn manual_model(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if model.is_empty() {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "model is required",
        );
    }
    let manual = request
        .get("manual")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match server.manager.set_manual_model(model, manual) {
        Ok(()) => json_response(StatusCode::OK, &json!({"ok": true}), ""),
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "manual_failed",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn probe_models(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let pricing = server.manager.refresh_pricing().await;
    server.manager.refresh_catalog().await;
    let manager = server.manager.clone();
    tokio::spawn(async move {
        manager.check_free_models().await;
    });
    match pricing {
        Ok(()) => json_response(StatusCode::OK, &json!({"ok": true}), ""),
        Err(error) => admin_error(
            StatusCode::BAD_GATEWAY,
            "probe_failed",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn get_rotation(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    json_response(
        StatusCode::OK,
        &json!(server.manager.rotation_snapshot()),
        "",
    )
}

async fn save_rotation(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let mut candidate = server.manager.config();
    candidate.rotation = match serde_json::from_slice(&body) {
        Ok(rotation) => rotation,
        Err(error) => {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("invalid rotation configuration: {error}"),
            )
        }
    };
    match server.manager.apply(candidate, true).await {
        Ok(_) => json_response(StatusCode::OK, &json!({"ok": true}), ""),
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "rotation_rejected",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn select_rotation(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let group = request
        .get("group")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match server.manager.select_rotation(group, model) {
        Ok(()) => json_response(StatusCode::OK, &json!({"ok": true}), ""),
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "rotation_rejected",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn fetch_quota(endpoint: &str, key: &str) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "暂时无法连接 OpenCode，请稍后刷新".to_string())?;
    let session =
        identity::canonical_session_id(&format!("quota\u{0}{}", config::fingerprint(key)));
    let response = client
        .get(endpoint)
        .header("Authorization", format!("Bearer {key}"))
        .header("User-Agent", crate::httpx::v2_user_agent())
        .header("Accept", "application/json")
        .header("x-opencode-client", "cli")
        .header("x-opencode-session", &session)
        .header("x-opencode-session-id", &session)
        .send()
        .await
        .map_err(|_| "暂时无法连接 OpenCode，请稍后刷新".to_string())?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(match status {
            401 => "Go API Key 无效或已被撤销".to_string(),
            403 => "此 Key 未获准读取 Go 套餐额度".to_string(),
            429 => "额度查询过于频繁，请稍后刷新".to_string(),
            other => format!("OpenCode 额度接口返回 HTTP {other}"),
        });
    }
    let body = response
        .bytes()
        .await
        .map_err(|_| "OpenCode 返回的额度格式无法识别".to_string())?;
    let value: Value =
        serde_json::from_slice(&body).map_err(|_| "OpenCode 返回的额度格式无法识别".to_string())?;
    let usage = value
        .get("usage")
        .and_then(Value::as_object)
        .ok_or_else(|| "OpenCode 返回的额度格式无法识别".to_string())?;
    let mut windows = serde_json::Map::new();
    for name in ["rolling", "weekly", "monthly"] {
        let Some(item) = usage.get(name).and_then(Value::as_object) else {
            return Err("OpenCode 返回的额度窗口不完整".to_string());
        };
        let percent = item.get("percent").and_then(Value::as_f64);
        let status = item
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let resets_at = item
            .get("resetsAt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(percent) = percent else {
            return Err("OpenCode 返回的额度窗口不完整".to_string());
        };
        if !(0.0..=100.0).contains(&percent)
            || resets_at.is_empty()
            || (status != "ok" && status != "rate-limited")
            || time::OffsetDateTime::parse(
                resets_at,
                &time::format_description::well_known::Rfc3339,
            )
            .is_err()
        {
            return Err("OpenCode 返回的额度窗口不完整".to_string());
        }
        windows.insert(
            name.to_string(),
            json!({
                "status": status,
                "used_percent": percent,
                "remaining_percent": 100.0 - percent,
                "resets_at": resets_at,
            }),
        );
    }
    Ok(Value::Object(windows))
}

async fn model_quotas(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    let cfg = server.manager.config();
    let mut accounts: Vec<Value> = Vec::new();
    let mut source = String::new();
    if let Some(connection) = cfg.go_oauth.as_ref() {
        accounts.push(json!({
            "id": config::fingerprint(&format!(
                "{}\u{0}{}",
                connection.credential.account_id, connection.credential.organization_id
            )),
            "display": "Go OAuth",
            "status": "unavailable",
            "checked_at": OffsetDateTime::now_utc(),
            "error": "OpenCode 未提供已验证的 OAuth 订阅额度接口，额度保持未知。",
        }));
    } else {
        source = format!("{}/v1/usage", cfg.upstream.go.trim_end_matches('/'));
        for key in &cfg.go_keys {
            let id = config::fingerprint(key);
            let display = config::mask_value(key);
            let checked_at = OffsetDateTime::now_utc();
            match fetch_quota(&source, key).await {
                Ok(windows) => accounts.push(json!({
                    "id": id,
                    "display": display,
                    "status": "ok",
                    "fetched_at": checked_at,
                    "checked_at": checked_at,
                    "windows": windows,
                })),
                Err(error) => accounts.push(json!({
                    "id": id,
                    "display": display,
                    "status": "unavailable",
                    "error": error,
                    "checked_at": checked_at,
                })),
            }
        }
    }
    let (diagnostics, _) = server.manager.debug_models();
    let mut models = Vec::new();
    for model in diagnostics {
        if !model.available_go || !model.route_error.is_empty() {
            continue;
        }
        let protocol = model
            .native_protocols
            .get(&crate::config::Tier::Go)
            .copied()
            .unwrap_or(model.native_protocol);
        models.push(json!({"id": model.model, "protocol": protocol.as_str()}));
    }
    let note = if cfg.go_oauth.is_some() {
        "OAuth 订阅使用官方 Go 推理路由；未提供已验证的订阅额度接口，不查询手动 Go Key 或按量计费余额。"
    } else {
        "OpenCode 返回套餐共享额度，未提供逐模型独立余额；多个 Go Key 可能属于同一套餐，不能相加。百分比由上游取整。"
    };
    let resources = server.manager.resources();
    let mut response = json_response(
        StatusCode::OK,
        &json!({
            "models": models,
            "accounts": accounts,
            "scope": "shared_subscription",
            "source": source,
            "cache_seconds": 60,
            "catalog": resources.models,
            "note": note,
        }),
        "",
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn oauth_status(server: &Server, plan: oauth::Plan) -> Response {
    let cfg = server.manager.config();
    let connection = match plan {
        oauth::Plan::Go => cfg.go_oauth,
        oauth::Plan::Zen => cfg.zen_oauth,
    };
    match connection {
        Some(connection) => json_response(
            StatusCode::OK,
            &json!({
                "connected": true,
                "email": connection.credential.email,
                "account_id": connection.credential.account_id,
                "organization_id": connection.credential.organization_id,
                "routes": connection.routes.len(),
                "expires_at": connection.credential.expires_at,
            }),
            "",
        ),
        None => json_response(StatusCode::OK, &json!({"connected": false}), ""),
    }
}

async fn oauth_start(server: &Server, plan: oauth::Plan) -> Response {
    match server.oauth_client.start().await {
        Ok(device) => {
            let key = plan.as_str().to_string();
            server.oauth.lock().insert(
                key,
                PendingOAuth {
                    plan,
                    device_code: device.device_code,
                    started: OffsetDateTime::now_utc(),
                },
            );
            json_response(
                StatusCode::OK,
                &json!({
                    "user_code": device.user_code,
                    "verification_uri": device.verification_uri,
                    "expires_at": device.expires_at,
                    "interval_seconds": device.interval.as_secs(),
                }),
                "",
            )
        }
        Err(error) => admin_error(
            StatusCode::BAD_GATEWAY,
            "oauth_start_failed",
            &error.to_string(),
        ),
    }
}

async fn oauth_poll(server: &Server, plan: oauth::Plan) -> Response {
    let pending = server.oauth.lock().get(plan.as_str()).cloned();
    let Some(pending) = pending else {
        return admin_error(
            StatusCode::BAD_REQUEST,
            "login_not_found",
            "no sign-in is in progress",
        );
    };
    if OffsetDateTime::now_utc() - pending.started > time::Duration::minutes(15) {
        server.oauth.lock().remove(plan.as_str());
        return admin_error(
            StatusCode::BAD_REQUEST,
            "login_not_found",
            "sign-in expired, start a new one",
        );
    }
    let token = match server.oauth_client.poll(&pending.device_code).await {
        Ok(token) => token,
        Err(error) => {
            let message = error.to_string();
            if message.contains("awaiting approval") || message.contains("slow down") {
                return json_response(StatusCode::ACCEPTED, &json!({"pending": true}), "");
            }
            return admin_error(StatusCode::BAD_GATEWAY, "oauth_poll_failed", &message);
        }
    };
    let (user, _organizations) = match server.oauth_client.identify(&token).await {
        Ok(value) => value,
        Err(error) => {
            return admin_error(
                StatusCode::BAD_GATEWAY,
                "oauth_poll_failed",
                &error.to_string(),
            )
        }
    };
    let routes = match server
        .oauth_client
        .discover_for_plan(
            &oauth::Credential {
                access_token: token.access_token.clone(),
                refresh_token: token.refresh_token.clone(),
                expires_at: token.expires_at,
                ..Default::default()
            },
            pending.plan,
        )
        .await
    {
        Ok(routes) => routes,
        Err(error) => {
            return admin_error(
                StatusCode::BAD_GATEWAY,
                "oauth_poll_failed",
                &error.to_string(),
            )
        }
    };
    let credential = oauth::Credential {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at: token.expires_at,
        account_id: user.id,
        email: user.email,
        organization_id: token.organization_id,
        organization_name: String::new(),
    };
    let connection = oauth::connection_from_credential(credential, routes, String::new());
    let result = server
        .manager
        .update(|cfg| {
            match pending.plan {
                oauth::Plan::Go => cfg.go_oauth = Some(connection.clone()),
                oauth::Plan::Zen => cfg.zen_oauth = Some(connection.clone()),
            }
            Ok(())
        })
        .await;
    match result {
        Ok(_) => {
            server.oauth.lock().remove(pending.plan.as_str());
            json_response(
                StatusCode::OK,
                &json!({"connected": true, "email": connection.credential.email}),
                "",
            )
        }
        Err(error) => admin_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn oauth_cancel(server: &Server, plan: oauth::Plan) -> Response {
    server.oauth.lock().remove(plan.as_str());
    json_response(StatusCode::OK, &json!({"ok": true}), "")
}

async fn oauth_disconnect(server: &Server, plan: oauth::Plan) -> Response {
    let result = server
        .manager
        .update(|cfg| {
            match plan {
                oauth::Plan::Go => cfg.go_oauth = None,
                oauth::Plan::Zen => cfg.zen_oauth = None,
            }
            Ok(())
        })
        .await;
    match result {
        Ok(_) => json_response(StatusCode::OK, &json!({"ok": true}), ""),
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "disconnect_failed",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn go_oauth_status(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    oauth_status(&server, oauth::Plan::Go).await
}

async fn go_oauth_start(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    oauth_start(&server, oauth::Plan::Go).await
}

async fn go_oauth_poll(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    oauth_poll(&server, oauth::Plan::Go).await
}

async fn go_oauth_cancel(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    oauth_cancel(&server, oauth::Plan::Go).await
}

async fn go_oauth_disconnect(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    oauth_disconnect(&server, oauth::Plan::Go).await
}

async fn zen_oauth_status(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    oauth_status(&server, oauth::Plan::Zen).await
}

async fn zen_oauth_start(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    oauth_start(&server, oauth::Plan::Zen).await
}

async fn zen_oauth_poll(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    oauth_poll(&server, oauth::Plan::Zen).await
}

async fn zen_oauth_cancel(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    oauth_cancel(&server, oauth::Plan::Zen).await
}

async fn zen_oauth_disconnect(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    oauth_disconnect(&server, oauth::Plan::Zen).await
}

fn api_key_view(cfg: &Config, monitor: &Metrics) -> Vec<Value> {
    let (lifetime, window) = monitor.server_key_usage();
    cfg.server_keys
        .iter()
        .enumerate()
        .map(|(index, key)| {
            let id = config::fingerprint(key);
            let metadata = cfg.server_key_metadata.get(&id);
            let name = metadata
                .map(|item| item.name.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("已有 Key {}", index + 1));
            let disabled = metadata.map(|item| item.disabled).unwrap_or(false);
            json!({
                "id": id,
                "name": name,
                "display": config::mask_value(key),
                "enabled": !disabled,
                "created_at": metadata.and_then(|item| item.created_at),
                "usage": {
                    "lifetime": lifetime.get(&id).cloned().unwrap_or_default(),
                    "last_hour": window.get(&id).cloned().unwrap_or_default(),
                },
            })
        })
        .collect()
}

async fn list_api_keys(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    let mut response = json_response(
        StatusCode::OK,
        &json!({"keys": api_key_view(&server.manager.config(), &server.monitor)}),
        "",
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn validate_key_name(name: &str) -> Result<(), String> {
    let length = name.chars().count();
    if length == 0 || length > 80 {
        return Err("名称需为 1–80 个字符".to_string());
    }
    Ok(())
}

fn validate_custom_key(key: &str) -> Result<(), String> {
    if key.len() < 16 || key.len() > 256 {
        return Err("自定义 Key 需为 16–256 位".to_string());
    }
    if !key
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
    {
        return Err("Key 仅支持英文字母、数字、短横线、下划线和点".to_string());
    }
    Ok(())
}

#[derive(Deserialize)]
struct CreateKeyRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: String,
}

async fn create_api_key(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let input: CreateKeyRequest = match serde_json::from_slice(&body) {
        Ok(input) => input,
        Err(error) => {
            return admin_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("invalid request: {error}"),
            )
        }
    };
    let name = input.name.trim().to_string();
    let key = if input.value.is_empty() {
        format!("sk-local-{}", identity::fastrand_hex(24))
    } else {
        input.value
    };
    let id = config::fingerprint(&key);
    let result = server
        .manager
        .update(|cfg| {
            validate_key_name(&name).map_err(|error| anyhow::anyhow!(error))?;
            validate_custom_key(&key).map_err(|error| anyhow::anyhow!(error))?;
            if cfg.server_keys.len() >= 200 {
                return Err(anyhow::anyhow!("最多创建 200 个 API Key"));
            }
            if cfg
                .server_keys
                .iter()
                .any(|existing| config::fingerprint(existing) == id)
            {
                return Err(anyhow::anyhow!("此 API Key 已存在"));
            }
            cfg.server_keys.push(key.clone());
            let metadata = cfg.server_key_metadata.entry(id.clone()).or_default();
            metadata.name = name.clone();
            metadata.created_at = Some(OffsetDateTime::now_utc());
            Ok(())
        })
        .await;
    match result {
        Ok(_) => {
            let view = api_key_view(&server.manager.config(), &server.monitor);
            let mut response =
                json_response(StatusCode::CREATED, &json!({"key": key, "keys": view}), "");
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "key_create_failed",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

fn change_api_key(
    cfg: &mut Config,
    id: &str,
    name: Option<&str>,
    enabled: Option<bool>,
    remove: bool,
) -> anyhow::Result<()> {
    let index = cfg
        .server_keys
        .iter()
        .position(|key| config::fingerprint(key) == id)
        .ok_or_else(|| anyhow::anyhow!("API Key 不存在，请刷新列表"))?;
    if remove {
        cfg.server_keys.remove(index);
        cfg.server_key_metadata.remove(id);
    } else {
        let metadata = cfg.server_key_metadata.entry(id.to_string()).or_default();
        if let Some(name) = name {
            let name = name.trim();
            validate_key_name(name).map_err(|error| anyhow::anyhow!(error))?;
            metadata.name = name.to_string();
        }
        if let Some(enabled) = enabled {
            metadata.disabled = !enabled;
        }
    }
    if cfg.first_enabled_server_key().is_empty() {
        return Err(anyhow::anyhow!(
            "至少保留一个启用的 API Key，请先创建替代密钥"
        ));
    }
    Ok(())
}

async fn update_api_key(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let name = request
        .get("name")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string());
    let enabled = request.get("enabled").and_then(Value::as_bool);
    let result = server
        .manager
        .update(|cfg| change_api_key(cfg, &id, name.as_deref(), enabled, false))
        .await;
    match result {
        Ok(_) => {
            let mut response = json_response(
                StatusCode::OK,
                &json!({"keys": api_key_view(&server.manager.config(), &server.monitor)}),
                "",
            );
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "key_update_failed",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

async fn delete_api_key(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = server.require_csrf(&headers) {
        return response;
    }
    let result = server
        .manager
        .update(|cfg| change_api_key(cfg, &id, None, None, true))
        .await;
    match result {
        Ok(_) => {
            let mut response = json_response(
                StatusCode::OK,
                &json!({"keys": api_key_view(&server.manager.config(), &server.monitor)}),
                "",
            );
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => admin_error(
            StatusCode::BAD_REQUEST,
            "key_delete_failed",
            &server.manager.redact(&error.to_string()),
        ),
    }
}

#[derive(Default, Deserialize)]
struct LogsQuery {
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn list_logs(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    Query(query): Query<LogsQuery>,
) -> Response {
    if let Err(response) = server.require_session(&headers) {
        return response;
    }
    let after = query
        .after
        .or_else(|| {
            headers
                .get("x-log-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let limit = query.limit.unwrap_or(1000);
    let (events, gap) = server.logs.recent(after, limit);
    no_store(json_response(
        StatusCode::OK,
        &json!({"events": events, "gap": gap}),
        "",
    ))
}

fn sse_log_frame(event: &crate::telemetry::LogEvent) -> Bytes {
    Bytes::from(format!(
        "event: log\nid: {}\ndata: {}\n\n",
        event.seq,
        serde_json::to_string(event).unwrap_or_default()
    ))
}

fn sse_gap_frame(data: &Value) -> Bytes {
    Bytes::from(format!(
        "event: gap\ndata: {}\n\n",
        serde_json::to_string(data).unwrap_or_default()
    ))
}

async fn stream_logs(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    Query(query): Query<LogsQuery>,
) -> Response {
    let session = match server.require_session(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    let Some(token) = cookie_value(&headers, SESSION_COOKIE) else {
        return admin_error(
            StatusCode::UNAUTHORIZED,
            "authentication_required",
            "login required",
        );
    };
    let session_key = token_digest(&token);
    let mut after = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    if let Some(query_after) = query.after {
        if query_after > after {
            after = query_after;
        }
    }
    let mut receiver = server.logs.subscribe();
    let (recent, gap) = server.logs.recent(after, 2000);
    let (sender, channel) = mpsc::channel::<Result<Bytes, std::convert::Infallible>>(64);
    tokio::spawn(async move {
        if gap {
            let payload = json!({"message": "older log events have expired"});
            if sender.send(Ok(sse_gap_frame(&payload))).await.is_err() {
                return;
            }
        }
        let mut last_sent = after;
        for event in recent {
            if sender.send(Ok(sse_log_frame(&event))).await.is_err() {
                return;
            }
            last_sent = last_sent.max(event.seq);
        }
        let mut keepalive = tokio::time::interval(Duration::from_secs(20));
        keepalive.tick().await;
        let mut gap_announced = false;
        loop {
            tokio::select! {
                result = receiver.recv() => match result {
                    Ok(event) => {
                        if event.seq <= last_sent {
                            continue;
                        }
                        if !server.session_key_valid(&session_key) {
                            break;
                        }
                        if !gap_announced
                            && last_sent > 0
                            && event.seq > last_sent.saturating_add(1)
                        {
                            let payload = json!({
                                "message": "slow client missed log events",
                                "after": last_sent,
                                "next": event.seq,
                            });
                            if sender.send(Ok(sse_gap_frame(&payload))).await.is_err() {
                                break;
                            }
                        }
                        gap_announced = false;
                        if sender.send(Ok(sse_log_frame(&event))).await.is_err() {
                            break;
                        }
                        last_sent = event.seq;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        if !server.session_key_valid(&session_key) {
                            break;
                        }
                        let payload = json!({
                            "message": "slow client missed log events",
                            "after": last_sent,
                            "skipped": skipped,
                        });
                        if sender.send(Ok(sse_gap_frame(&payload))).await.is_err() {
                            break;
                        }
                        gap_announced = true;
                    }
                    Err(_) => break,
                },
                _ = keepalive.tick() => {
                    if !server.session_key_valid(&session_key) {
                        break;
                    }
                    if sender
                        .send(Ok(Bytes::from_static(b": keepalive\n\n")))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
    let stream = futures_util::stream::unfold(channel, |mut channel| async move {
        channel.recv().await.map(|item| (item, channel))
    });
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store"),
    );
    response
        .headers_mut()
        .insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    response
}

async fn index() -> Response {
    serve_asset("index.html")
}

async fn static_asset(
    State(_server): State<Arc<Server>>,
    request: axum::extract::Request,
) -> Response {
    let path = request.uri().path().trim_start_matches('/').to_string();
    if path.starts_with("api/") {
        return admin_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "management endpoint not found",
        );
    }
    if path.is_empty() {
        return serve_asset("index.html");
    }
    let response = serve_asset(&path);
    if response.status() == StatusCode::NOT_FOUND {
        serve_asset("index.html")
    } else {
        response
    }
}

fn serve_asset(path: &str) -> Response {
    let Some(file) = crate::webui::get(path) else {
        return text_response(StatusCode::NOT_FOUND, "not found", "");
    };
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let mut response = Response::new(Body::from(file.data.into_owned()));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime.as_ref())
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie.split(';') {
        let mut pieces = part.trim().splitn(2, '=');
        let key = pieces.next().unwrap_or_default();
        if key == name {
            return Some(pieces.next().unwrap_or_default().to_string());
        }
    }
    None
}
