use serde_json::Value;
use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const SESSION_COOKIES: &[&str] = &["opencode2api_session", "opencode2api_rust_session"];
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: Option<u16>,
    pub message: String,
}

impl ApiError {
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            status: None,
            message: message.into(),
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status == Some(401)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn is_chunked(&self) -> bool {
        self.header("transfer-encoding")
            .map(|value| value.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false)
    }

    fn session_cookie(&self) -> Option<String> {
        for (name, value) in &self.headers {
            if name != "set-cookie" {
                continue;
            }
            let pair = value.split(';').next().unwrap_or("").trim();
            if pair.contains('\r') || pair.contains('\n') {
                continue;
            }
            for cookie in SESSION_COOKIES {
                if let Some(rest) = pair.strip_prefix(&format!("{cookie}=")) {
                    if !rest.is_empty() {
                        return Some(pair.to_string());
                    }
                }
            }
        }
        None
    }
}

#[derive(Clone, Debug)]
pub struct ApiClient {
    pub base: String,
    cookie: String,
    csrf: String,
}

#[derive(Debug)]
struct Target {
    host: String,
    port: u16,
    authority: String,
    prefix: String,
}

impl ApiClient {
    pub fn new(
        base: impl Into<String>,
        cookie: impl Into<String>,
        csrf: impl Into<String>,
    ) -> Self {
        Self {
            base: base.into(),
            cookie: cookie.into(),
            csrf: csrf.into(),
        }
    }

    fn target(&self) -> Result<Target, ApiError> {
        parse_target(&self.base)
    }

    pub fn login(&self, username: &str, password: &str) -> Result<(String, String), ApiError> {
        let body = serde_json::json!({
            "username": username,
            "password": password,
        });
        let response = self.request_raw("POST", "/api/auth/login", Some(&body), &[])?;
        if !(200..300).contains(&response.status) {
            return Err(api_error_from_response(&response));
        }
        let cookie = response
            .session_cookie()
            .ok_or_else(|| ApiError::message("登录响应没有设置会话 Cookie"))?;
        let data: Value = serde_json::from_slice(&response.body)
            .map_err(|_| ApiError::message("登录响应不是有效 JSON"))?;
        let csrf = data
            .get("csrf_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if csrf.is_empty() {
            return Err(ApiError::message("登录响应缺少 CSRF 令牌"));
        }
        Ok((cookie, csrf))
    }

    pub fn get(&self, path: &str) -> Result<Value, ApiError> {
        self.request_json("GET", path, None)
    }

    pub fn post(&self, path: &str, body: &Value) -> Result<Value, ApiError> {
        self.request_json("POST", path, Some(body))
    }

    pub fn put(&self, path: &str, body: &Value) -> Result<Value, ApiError> {
        self.request_json("PUT", path, Some(body))
    }

    pub fn patch(&self, path: &str, body: &Value) -> Result<Value, ApiError> {
        self.request_json("PATCH", path, Some(body))
    }

    pub fn delete(&self, path: &str, body: &Value) -> Result<Value, ApiError> {
        self.request_json("DELETE", path, Some(body))
    }

    fn request_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ApiError> {
        let response = self.request_raw(method, path, body, &[])?;
        if !(200..300).contains(&response.status) {
            return Err(api_error_from_response(&response));
        }
        if response.body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&response.body).map_err(|_| ApiError {
            status: Some(response.status),
            message: "响应不是有效 JSON".to_string(),
        })
    }

    fn request_raw(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        extra_headers: &[(&str, &str)],
    ) -> Result<HttpResponse, ApiError> {
        if !path.starts_with('/') {
            return Err(ApiError::message("请求路径必须以 / 开头"));
        }
        let target = self.target()?;
        let full_path = format!("{}{}", target.prefix, path);
        let payload = match body {
            Some(value) => Some(
                serde_json::to_vec(value)
                    .map_err(|error| ApiError::message(format!("请求序列化失败: {error}")))?,
            ),
            None => None,
        };

        let mut request = format!(
            "{method} {full_path} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n",
            target.authority
        );
        if !self.cookie.is_empty() {
            request.push_str(&format!("Cookie: {}\r\n", self.cookie));
        }
        let needs_csrf = !matches!(method, "GET" | "HEAD");
        if needs_csrf && !self.csrf.is_empty() {
            request.push_str(&format!("X-CSRF-Token: {}\r\n", self.csrf));
        }
        if let Some(bytes) = &payload {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
        } else {
            request.push_str("Content-Length: 0\r\n");
        }
        for (key, value) in extra_headers {
            request.push_str(&format!("{key}: {value}\r\n"));
        }
        request.push_str("\r\n");

        let addresses: Vec<_> = (target.host.as_str(), target.port)
            .to_socket_addrs()
            .map_err(|error| ApiError::message(format!("无法解析管理地址: {error}")))?
            .collect();
        if addresses.is_empty() {
            return Err(ApiError::message("管理地址没有可用 IP"));
        }

        let mut stream = None;
        let mut last_error = None;
        for address in addresses {
            match TcpStream::connect_timeout(&address, Duration::from_secs(6)) {
                Ok(connected) => {
                    stream = Some(connected);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let mut stream = stream.ok_or_else(|| {
            ApiError::message(format!(
                "无法连接管理服务: {}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "未知错误".to_string())
            ))
        })?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(45)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
        stream
            .write_all(request.as_bytes())
            .map_err(|error| ApiError::message(format!("发送请求失败: {error}")))?;
        if let Some(bytes) = &payload {
            stream
                .write_all(bytes)
                .map_err(|error| ApiError::message(format!("发送请求失败: {error}")))?;
        }
        stream
            .flush()
            .map_err(|error| ApiError::message(format!("发送请求失败: {error}")))?;

        let mut data = Vec::new();
        let mut reader = stream.take((MAX_RESPONSE_BYTES + 1) as u64);
        reader
            .read_to_end(&mut data)
            .map_err(|error| ApiError::message(format!("读取响应失败: {error}")))?;
        if data.len() > MAX_RESPONSE_BYTES {
            return Err(ApiError::message("管理服务响应过大"));
        }
        parse_response(data)
    }
}

pub fn normalize_base(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok("http://127.0.0.1:18081".to_string());
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("管理地址不能包含空白或控制字符".to_string());
    }
    let normalized = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let (scheme, rest) = normalized
        .split_once("://")
        .ok_or_else(|| "管理地址格式无效".to_string())?;
    if scheme.eq_ignore_ascii_case("https") {
        return Err("当前只支持本机 http:// 管理地址".to_string());
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return Err(format!("不支持的协议: {scheme}"));
    }
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return Err("管理地址缺少主机".to_string());
    }
    let (authority, prefix) = match rest.split_once('/') {
        Some((authority, tail)) => {
            let tail = tail.trim_end_matches('/');
            (authority, format!("/{tail}"))
        }
        None => (rest, String::new()),
    };
    parse_authority(authority)?;
    if prefix.contains('?') || prefix.contains('#') {
        return Err("管理地址不能包含查询参数或片段".to_string());
    }
    Ok(format!("http://{authority}{prefix}"))
}

fn parse_authority(authority: &str) -> Result<(String, u16), String> {
    if authority.is_empty() {
        return Err("管理地址缺少主机".to_string());
    }
    if authority.contains('@') {
        return Err("管理地址不能包含用户名或密码".to_string());
    }
    if authority.contains('/') || authority.contains('\\') || authority.contains('#') {
        return Err("管理地址格式无效".to_string());
    }
    if let Some(stripped) = authority.strip_prefix('[') {
        let (host, rest) = stripped
            .split_once(']')
            .ok_or_else(|| "IPv6 地址缺少 ]".to_string())?;
        if host.is_empty() {
            return Err("IPv6 地址为空".to_string());
        }
        let port = if rest.is_empty() {
            80
        } else {
            let value = rest
                .strip_prefix(':')
                .ok_or_else(|| "IPv6 地址格式无效".to_string())?;
            parse_port(value)?
        };
        return Ok((host.to_string(), port));
    }
    if authority.matches(':').count() > 1 {
        return Err("IPv6 地址请使用 [::1]:端口 格式".to_string());
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => {
            if host.is_empty() {
                return Err("管理地址缺少主机".to_string());
            }
            Ok((host.to_string(), parse_port(port)?))
        }
        None => Ok((authority.to_string(), 80)),
    }
}

fn parse_port(value: &str) -> Result<u16, String> {
    if value.is_empty() {
        return Err("端口为空".to_string());
    }
    let port = value
        .parse::<u16>()
        .map_err(|_| format!("端口无效: {value}"))?;
    if port == 0 {
        return Err("端口不能为 0".to_string());
    }
    Ok(port)
}

fn parse_target(base: &str) -> Result<Target, ApiError> {
    let rest = base
        .strip_prefix("http://")
        .ok_or_else(|| ApiError::message("只支持 http:// 管理地址"))?;
    let (authority, prefix) = match rest.split_once('/') {
        Some((authority, tail)) => (authority, format!("/{}", tail.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    let (host, port) = parse_authority(authority)
        .map_err(|error| ApiError::message(format!("管理地址无效: {error}")))?;
    Ok(Target {
        host,
        port,
        authority: authority.to_string(),
        prefix,
    })
}

fn parse_response(data: Vec<u8>) -> Result<HttpResponse, ApiError> {
    let split = data
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| ApiError::message("管理服务响应格式无效"))?;
    let head = String::from_utf8_lossy(&data[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| ApiError::message("管理服务响应缺少状态码"))?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    let raw_body = &data[split + 4..];
    let response = HttpResponse {
        status,
        headers,
        body: Vec::new(),
    };
    let chunked = response.is_chunked();
    let body = if chunked {
        decode_chunked(raw_body)?
    } else {
        raw_body.to_vec()
    };
    Ok(HttpResponse {
        status,
        headers: response.headers,
        body,
    })
}

fn decode_chunked(mut rest: &[u8]) -> Result<Vec<u8>, ApiError> {
    let mut output = Vec::new();
    loop {
        let line_end = rest
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| ApiError::message("分块响应格式无效"))?;
        let size_line = std::str::from_utf8(&rest[..line_end])
            .map_err(|_| ApiError::message("分块响应格式无效"))?;
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| ApiError::message("分块响应长度无效"))?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size + 2 {
            return Err(ApiError::message("分块响应不完整"));
        }
        output.extend_from_slice(&rest[..size]);
        rest = &rest[size..];
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        } else {
            return Err(ApiError::message("分块响应缺少分隔符"));
        }
    }
    Ok(output)
}

fn api_error_from_response(response: &HttpResponse) -> ApiError {
    let message = extract_error(&response.body)
        .unwrap_or_else(|| format!("管理服务返回 HTTP {}", response.status));
    ApiError {
        status: Some(response.status),
        message,
    }
}

fn extract_error(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    match value.get("error") {
        Some(Value::String(message)) if !message.is_empty() => Some(message.clone()),
        Some(Value::Object(object)) => object
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|message| !message.is_empty()),
        _ => value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|message| !message.is_empty()),
    }
}

pub fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}
