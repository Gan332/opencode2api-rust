//! OpenCode device authorization and OAuth route discovery.

use crate::httpx;
use crate::protocol::Protocol;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use time::OffsetDateTime;
use url::Url;

pub const CONSOLE_URL: &str = "https://opencode.ai/console";
pub const CLIENT_ID: &str = "opencode-cli";
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const RESPONSE_LIMIT: usize = 2 << 20;
pub const MAXIMUM_TOKEN_SIZE: usize = 16 << 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Plan {
    #[default]
    Go,
    Zen,
}

impl Plan {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Go => "go",
            Self::Zen => "zen",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub organization_id: String,
    #[serde(default)]
    pub organization_name: String,
}

#[derive(Clone, Debug)]
pub struct Device {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_at: OffsetDateTime,
    pub interval: Duration,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Token {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[serde(default)]
    pub organization_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub email: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Organization {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    pub model_id: String,
    pub protocol: Protocol,
    pub base_url: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub credential: Credential,
    pub routes: HashMap<String, Route>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub proxy: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_login: bool,
}

#[derive(Clone, Debug)]
pub struct OAuthError {
    pub code: String,
}

impl OAuthError {
    pub fn new(code: &str) -> Self {
        Self {
            code: code.to_string(),
        }
    }
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self.code.as_str() {
            "authorization_pending" => "OpenCode authorization is awaiting approval",
            "slow_down" => "OpenCode authorization polling must slow down",
            "invalid_grant" | "expired_token" => {
                "OpenCode authorization expired or was revoked; sign in again"
            }
            "access_denied" => "OpenCode authorization was denied",
            "unauthorized" => "OpenCode sign-in is no longer authorized; sign in again",
            "sso_required" => "OpenCode workspace requires a new SSO sign-in",
            "no_go_oauth" => "OpenCode did not provide a supported Go OAuth route",
            "no_zen_oauth" => "OpenCode did not provide a supported Zen OAuth pay-as-you-go route",
            "invalid_plan" => "OpenCode authorization plan is invalid",
            "rate_limited" => "OpenCode authorization service is rate limited; try again later",
            "invalid_credential" => "OpenCode OAuth credential is invalid",
            "invalid_response" => "OpenCode authorization service returned an invalid response",
            "request_timeout" => "OpenCode authorization request timed out",
            "connection_failed" => "OpenCode authorization service could not be reached",
            _ => "OpenCode authorization service rejected the request",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for OAuthError {}

impl Credential {
    pub fn validate(&self) -> Result<()> {
        if !valid_opaque(&self.access_token, MAXIMUM_TOKEN_SIZE)
            || !valid_opaque(&self.refresh_token, MAXIMUM_TOKEN_SIZE)
            || self.expires_at.unix_timestamp() == 0
        {
            return Err(OAuthError::new("invalid_credential").into());
        }
        if !self.organization_id.is_empty() && !valid_opaque(&self.organization_id, 1024) {
            return Err(OAuthError::new("invalid_credential").into());
        }
        if !valid_text(&self.account_id, 1024)
            || !valid_text(&self.email, 1024)
            || !valid_text(&self.organization_name, 4096)
        {
            return Err(OAuthError::new("invalid_credential").into());
        }
        Ok(())
    }
}

impl Connection {
    pub fn validate(&self) -> Result<()> {
        self.validate_for_plan(Plan::Go)
    }

    pub fn validate_for_plan(&self, plan: Plan) -> Result<()> {
        self.credential.validate()?;
        if !valid_text(&self.proxy, 8192) {
            return Err(OAuthError::new("invalid_credential").into());
        }
        if self.routes.is_empty() {
            return Err(no_routes_error(plan).into());
        }
        for (model, route) in &self.routes {
            let base =
                normalize_base_for_plan(&route.base_url, route.protocol, plan).unwrap_or_default();
            if !valid_opaque(model, 1024)
                || !valid_opaque(&route.model_id, 1024)
                || base != route.base_url
            {
                return Err(OAuthError::new("invalid_credential").into());
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
}

impl Default for Client {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Client {
    pub fn new(client: Option<reqwest::Client>) -> Self {
        let http = client.unwrap_or_else(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(REQUEST_TIMEOUT)
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        });
        Self { http }
    }

    pub async fn start(&self) -> Result<Device> {
        let body = self
            .request(
                reqwest::Method::POST,
                "/auth/device/code",
                Some(&json!({"client_id": CLIENT_ID, "supports_org_scope": true})),
                None,
            )
            .await?;
        let response: Value =
            serde_json::from_slice(&body).map_err(|_| OAuthError::new("invalid_response"))?;
        let device_code = response
            .get("device_code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let user_code = response
            .get("user_code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let verification = response
            .get("verification_uri_complete")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let expires_in = response
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let interval = response
            .get("interval")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if !valid_opaque(device_code, MAXIMUM_TOKEN_SIZE)
            || !valid_opaque(user_code, 256)
            || !valid_text(verification, 8192)
            || !(1..=86400).contains(&expires_in)
            || !(0..=300).contains(&interval)
        {
            return Err(OAuthError::new("invalid_response").into());
        }
        let base = Url::parse(&(CONSOLE_URL.to_string() + "/"))?;
        let parsed = base.join(verification)?;
        if !official_url(&parsed) {
            return Err(OAuthError::new("invalid_response").into());
        }
        let interval = if interval == 0 { 5 } else { interval };
        Ok(Device {
            device_code: device_code.to_string(),
            user_code: user_code.to_string(),
            verification_uri: parsed.to_string(),
            expires_at: OffsetDateTime::now_utc() + time::Duration::seconds(expires_in),
            interval: Duration::from_secs(interval as u64),
        })
    }

    pub async fn poll(&self, device_code: &str) -> Result<Token> {
        if !valid_opaque(device_code, MAXIMUM_TOKEN_SIZE) {
            return Err(OAuthError::new("invalid_credential").into());
        }
        self.exchange(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", device_code),
            ("client_id", CLIENT_ID),
        ])
        .await
    }

    pub async fn identify(&self, token: &Token) -> Result<(User, Vec<Organization>)> {
        if !valid_opaque(&token.access_token, MAXIMUM_TOKEN_SIZE) {
            return Err(OAuthError::new("invalid_credential").into());
        }
        let credential = Credential {
            access_token: token.access_token.clone(),
            ..Default::default()
        };
        let body = self
            .request(reqwest::Method::GET, "/api/user", None, Some(&credential))
            .await?;
        let user: User =
            serde_json::from_slice(&body).map_err(|_| OAuthError::new("invalid_response"))?;
        if user.id.is_empty() || !valid_text(&user.id, 1024) || !valid_text(&user.email, 1024) {
            return Err(OAuthError::new("invalid_response").into());
        }
        let body = self
            .request(reqwest::Method::GET, "/api/orgs", None, Some(&credential))
            .await?;
        let organizations: Vec<Organization> =
            serde_json::from_slice(&body).map_err(|_| OAuthError::new("invalid_response"))?;
        if organizations.len() > 4096 {
            return Err(OAuthError::new("invalid_response").into());
        }
        let mut seen = HashMap::new();
        for organization in &organizations {
            if !valid_opaque(&organization.id, 1024)
                || !valid_text(&organization.name, 4096)
                || seen.insert(organization.id.clone(), ()).is_some()
            {
                return Err(OAuthError::new("invalid_response").into());
            }
        }
        if !token.organization_id.is_empty() && !seen.contains_key(&token.organization_id) {
            return Err(OAuthError::new("access_denied").into());
        }
        Ok((user, organizations))
    }

    pub async fn refresh(&self, credential: &Credential) -> Result<Credential> {
        credential.validate()?;
        let token = self
            .exchange(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &credential.refresh_token),
                ("client_id", CLIENT_ID),
            ])
            .await?;
        let mut refreshed = credential.clone();
        refreshed.access_token = token.access_token;
        refreshed.refresh_token = token.refresh_token;
        refreshed.expires_at = token.expires_at;
        if !token.organization_id.is_empty() {
            if refreshed.organization_id != token.organization_id {
                refreshed.organization_name = token.organization_id.clone();
            }
            refreshed.organization_id = token.organization_id;
        }
        Ok(refreshed)
    }

    pub async fn discover(&self, credential: &Credential) -> Result<HashMap<String, Route>> {
        self.discover_for_plan(credential, Plan::Go).await
    }

    pub async fn discover_for_plan(
        &self,
        credential: &Credential,
        plan: Plan,
    ) -> Result<HashMap<String, Route>> {
        credential.validate()?;
        let body = self
            .request(
                reqwest::Method::GET,
                "/api/v2/config",
                None,
                Some(credential),
            )
            .await?;
        let response: Value =
            serde_json::from_slice(&body).map_err(|_| OAuthError::new("invalid_response"))?;
        let providers = response
            .get("providers")
            .and_then(Value::as_object)
            .ok_or_else(|| OAuthError::new("invalid_response"))?;
        let mut routes: HashMap<String, Route> = HashMap::new();
        let mut ambiguous: HashMap<String, bool> = HashMap::new();
        for provider in providers.values() {
            if provider
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let provider_package = provider
                .get("package")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let provider_base = provider
                .get("settings")
                .and_then(|settings| settings.get("baseURL"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(models) = provider.get("models").and_then(Value::as_object) else {
                continue;
            };
            for (name, model) in models {
                if model
                    .get("disabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || !valid_opaque(name, 1024)
                    || ambiguous.contains_key(name)
                {
                    continue;
                }
                let model_id = model
                    .get("modelID")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(name);
                if !valid_opaque(model_id, 1024) {
                    continue;
                }
                let package = model
                    .get("package")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(provider_package);
                let Some(protocol) = package_protocol(package) else {
                    continue;
                };
                let base_url = model
                    .get("settings")
                    .and_then(|settings| settings.get("baseURL"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(provider_base);
                let Some(base_url) = normalize_base_for_plan(base_url, protocol, plan) else {
                    continue;
                };
                let route = Route {
                    model_id: model_id.to_string(),
                    protocol,
                    base_url,
                };
                if let Some(existing) = routes.get(name) {
                    if existing.model_id != route.model_id
                        || existing.protocol != route.protocol
                        || existing.base_url != route.base_url
                    {
                        routes.remove(name);
                        ambiguous.insert(name.clone(), true);
                        continue;
                    }
                }
                routes.insert(name.clone(), route);
            }
        }
        if routes.is_empty() {
            return Err(no_routes_error(plan).into());
        }
        Ok(routes)
    }

    async fn exchange(&self, payload: &[(&str, &str)]) -> Result<Token> {
        let mut object = serde_json::Map::new();
        for (key, value) in payload {
            object.insert((*key).to_string(), Value::String((*value).to_string()));
        }
        let body = self
            .request(
                reqwest::Method::POST,
                "/auth/device/token",
                Some(&Value::Object(object)),
                None,
            )
            .await?;
        let response: Value =
            serde_json::from_slice(&body).map_err(|_| OAuthError::new("invalid_response"))?;
        if let Some(error) = response.get("error").and_then(Value::as_str) {
            if !error.is_empty() {
                return Err(response_error(400, &response).into());
            }
        }
        let access_token = response
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let refresh_token = response
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let expires_in = response
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let organization_id = response
            .get("org_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !valid_opaque(access_token, MAXIMUM_TOKEN_SIZE)
            || !valid_opaque(refresh_token, MAXIMUM_TOKEN_SIZE)
            || !(1..=30 * 86400).contains(&expires_in)
            || (!organization_id.is_empty() && !valid_opaque(organization_id, 1024))
        {
            return Err(OAuthError::new("invalid_response").into());
        }
        Ok(Token {
            access_token: access_token.to_string(),
            refresh_token: refresh_token.to_string(),
            expires_at: OffsetDateTime::now_utc() + time::Duration::seconds(expires_in),
            organization_id: organization_id.to_string(),
        })
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        payload: Option<&Value>,
        credential: Option<&Credential>,
    ) -> Result<Vec<u8>> {
        let url = format!("{CONSOLE_URL}{path}");
        let mut request = self
            .http
            .request(method, url)
            .header("Accept", "application/json")
            .header("User-Agent", httpx::v2_user_agent());
        if let Some(payload) = payload {
            request = request.json(payload);
        }
        if let Some(credential) = credential {
            request = request.header(
                "Authorization",
                format!("Bearer {}", credential.access_token),
            );
            if !credential.organization_id.is_empty() {
                request = request.header("x-org-id", &credential.organization_id);
            }
        }
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                OAuthError::new("request_timeout")
            } else {
                OAuthError::new("connection_failed")
            }
        })?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|_| OAuthError::new("invalid_response"))?;
        if body.len() > RESPONSE_LIMIT {
            return Err(OAuthError::new("invalid_response").into());
        }
        if !status.is_success() {
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            return Err(response_error(status.as_u16(), &value).into());
        }
        Ok(body.to_vec())
    }
}

fn response_error(status: u16, body: &Value) -> OAuthError {
    let tag = body.get("_tag").and_then(Value::as_str).unwrap_or_default();
    if tag == "SsoRequired" {
        return OAuthError::new("sso_required");
    }
    if tag == "Unauthorized" {
        return OAuthError::new("unauthorized");
    }
    let error = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if matches!(
        error,
        "authorization_pending" | "slow_down" | "invalid_grant" | "expired_token" | "access_denied"
    ) {
        return OAuthError::new(error);
    }
    match status {
        401 => OAuthError::new("unauthorized"),
        403 => OAuthError::new("access_denied"),
        429 => OAuthError::new("rate_limited"),
        _ => OAuthError::new("upstream_error"),
    }
}

fn no_routes_error(plan: Plan) -> OAuthError {
    if plan == Plan::Zen {
        OAuthError::new("no_zen_oauth")
    } else {
        OAuthError::new("no_go_oauth")
    }
}

fn package_protocol(package: &str) -> Option<Protocol> {
    let mut package = package;
    if let Some(rest) = package.strip_prefix("aisdk:") {
        package = rest;
    }
    let normalized;
    if let Some(rest) = package.strip_prefix("@opencode-ai/ai/providers/") {
        normalized = format!("@opencode/ai/providers/{rest}");
        package = &normalized;
    }
    match package {
        "@ai-sdk/openai-compatible"
        | "@opencode/ai/providers/openai-compatible"
        | "@opencode/ai/providers/openai/chat" => Some(Protocol::Chat),
        "@ai-sdk/openai"
        | "@opencode/ai/providers/openai"
        | "@opencode/ai/providers/openai/responses"
        | "@opencode/ai/providers/openai-compatible/responses"
        | "@opencode/ai/providers/openai-compatible-responses" => Some(Protocol::Responses),
        "@ai-sdk/anthropic"
        | "@opencode/ai/providers/anthropic"
        | "@opencode/ai/providers/anthropic-compatible" => Some(Protocol::Anthropic),
        _ => None,
    }
}

fn normalize_base_for_plan(raw: &str, protocol: Protocol, plan: Plan) -> Option<String> {
    if !matches!(
        protocol,
        Protocol::Chat | Protocol::Responses | Protocol::Anthropic
    ) {
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    if !official_url(&parsed) || parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let mut path = parsed.path().trim_end_matches('/').to_string();
    let root = if plan == Plan::Zen {
        if path == "/zen" || path == "/zen/v1" {
            return Some("https://opencode.ai/zen".to_string());
        }
        "/inference".to_string()
    } else {
        "/inference/go".to_string()
    };
    if path == root {
        if protocol == Protocol::Anthropic {
            path.push_str("/anthropic");
        } else {
            path.push_str("/openai");
        }
    }
    let openai = format!("{root}/openai");
    let anthropic = format!("{root}/anthropic");
    if path == openai || path == format!("{openai}/v1") {
        if protocol == Protocol::Anthropic {
            return None;
        }
        return Some(format!("https://opencode.ai{openai}"));
    }
    if path == anthropic || path == format!("{anthropic}/v1") {
        if protocol != Protocol::Anthropic {
            return None;
        }
        return Some(format!("https://opencode.ai{anthropic}"));
    }
    None
}

fn valid_opaque(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && value
            .chars()
            .all(|character| character > ' ' && character <= '~')
}

fn valid_text(value: &str, limit: usize) -> bool {
    value.len() <= limit
        && !value.chars().any(|character| {
            character.is_control() || character == '\u{2028}' || character == '\u{2029}'
        })
}

fn official_url(parsed: &Url) -> bool {
    parsed.scheme() == "https"
        && parsed
            .host_str()
            .map(|host| host.eq_ignore_ascii_case("opencode.ai"))
            .unwrap_or(false)
        && matches!(parsed.port(), None | Some(443))
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

pub fn connection_from_credential(
    credential: Credential,
    routes: HashMap<String, Route>,
    proxy: String,
) -> Connection {
    Connection {
        credential,
        routes,
        proxy,
        needs_login: false,
    }
}

pub fn connection_error(code: &str) -> anyhow::Error {
    anyhow::Error::new(OAuthError::new(code))
}

impl Default for Credential {
    fn default() -> Self {
        Self {
            access_token: String::new(),
            refresh_token: String::new(),
            expires_at: OffsetDateTime::UNIX_EPOCH,
            account_id: String::new(),
            email: String::new(),
            organization_id: String::new(),
            organization_name: String::new(),
        }
    }
}

impl Default for Device {
    fn default() -> Self {
        Self {
            device_code: String::new(),
            user_code: String::new(),
            verification_uri: String::new(),
            expires_at: OffsetDateTime::UNIX_EPOCH,
            interval: Duration::ZERO,
        }
    }
}

impl Default for Token {
    fn default() -> Self {
        Self {
            access_token: String::new(),
            refresh_token: String::new(),
            expires_at: OffsetDateTime::UNIX_EPOCH,
            organization_id: String::new(),
        }
    }
}
