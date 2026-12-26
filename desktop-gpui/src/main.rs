extern crate gpui_kit as gpui;

use std::process::Command;
use std::time::Duration;

use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState, TextareaState};
use gpui_kit::component::label::Label;
use gpui_kit::component::theme::Theme;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use serde_json::{Value, json};

mod client;
mod pages;

use client::{ApiClient, ApiError, normalize_base};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Diagnostics,
    Access,
    ApiKeys,
    Quotas,
    Rotation,
    Config,
    Account,
}

const PAGES: [Page; 8] = [
    Page::Overview,
    Page::Diagnostics,
    Page::Access,
    Page::ApiKeys,
    Page::Quotas,
    Page::Rotation,
    Page::Config,
    Page::Account,
];

impl Page {
    fn key(self) -> &'static str {
        match self {
            Page::Overview => "overview",
            Page::Diagnostics => "diagnostics",
            Page::Access => "access",
            Page::ApiKeys => "api-keys",
            Page::Quotas => "quotas",
            Page::Rotation => "rotation",
            Page::Config => "config",
            Page::Account => "account",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Page::Overview => "概览",
            Page::Diagnostics => "诊断",
            Page::Access => "接入",
            Page::ApiKeys => "API Keys",
            Page::Quotas => "模型与额度",
            Page::Rotation => "模型轮转",
            Page::Config => "配置中心",
            Page::Account => "账户与 OAuth",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Page::Overview => "运行指标、Token 用量与资源状态",
            Page::Diagnostics => "路由诊断、调试推理与实时日志",
            Page::Access => "管理入口与客户端调用示例",
            Page::ApiKeys => "创建、启停与轮换本地访问密钥",
            Page::Quotas => "Go 套餐额度与免费模型可用性",
            Page::Rotation => "sota / sweet 共享当前模型与故障切换",
            Page::Config => "直接编辑网关配置 JSON",
            Page::Account => "管理员凭据与 Go / Zen OAuth 授权",
        }
    }
}

#[derive(Clone)]
struct Notice {
    text: String,
    error: bool,
}

#[derive(Clone)]
struct OauthPending {
    provider: String,
    user_code: String,
    verification_uri: String,
    expires_at: String,
}

#[derive(Clone, Copy)]
struct Palette {
    bg: Hsla,
    card: Hsla,
    fg: Hsla,
    muted: Hsla,
    muted_fg: Hsla,
    border: Hsla,
    primary: Hsla,
    primary_fg: Hsla,
    success: Hsla,
    warning: Hsla,
    danger: Hsla,
}

fn palette(theme: &Theme) -> Palette {
    Palette {
        bg: theme.background,
        card: theme.popover,
        fg: theme.foreground,
        muted: theme.muted,
        muted_fg: theme.muted_foreground,
        border: theme.border,
        primary: theme.primary,
        primary_fg: theme.primary_foreground,
        success: theme.success,
        warning: theme.warning,
        danger: theme.danger,
    }
}

fn value_at<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    for part in path.split('.') {
        current = current.get(part)?;
    }
    Some(current)
}

fn i64_at(root: &Value, path: &str) -> i64 {
    value_at(root, path)
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_u64().map(|n| n.min(i64::MAX as u64) as i64))
                .or_else(|| v.as_f64().map(|n| n as i64))
        })
        .unwrap_or(0)
}

fn u64_at(root: &Value, path: &str) -> u64 {
    value_at(root, path)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().map(|n| n.max(0) as u64))
                .or_else(|| v.as_f64().map(|n| n.max(0.0) as u64))
        })
        .unwrap_or(0)
}

fn f64_at(root: &Value, path: &str) -> f64 {
    number_at(root, path)
}

fn number_at(root: &Value, path: &str) -> f64 {
    value_at(root, path)
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_i64().map(|n| n as f64))
                .or_else(|| v.as_u64().map(|n| n as f64))
        })
        .unwrap_or(0.0)
}

fn text_at(root: &Value, path: &str) -> String {
    match value_at(root, path) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn bool_at(root: &Value, path: &str) -> bool {
    value_at(root, path)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn array_len(root: &Value, path: &str) -> usize {
    value_at(root, path)
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0)
}

fn format_int(value: u64) -> String {
    let raw = value.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    let bytes = raw.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 && (bytes.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(*byte as char);
    }
    out
}

fn format_uptime(total: i64) -> String {
    if total <= 0 {
        return "0 秒".into();
    }
    let days = total / 86400;
    let hours = (total % 86400) / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if days > 0 {
        format!("{days} 天 {hours} 小时")
    } else if hours > 0 {
        format!("{hours} 小时 {minutes} 分")
    } else if minutes > 0 {
        format!("{minutes} 分 {seconds} 秒")
    } else {
        format!("{seconds} 秒")
    }
}

fn format_rate(value: f64) -> String {
    let percent = if value <= 1.0 { value * 100.0 } else { value };
    format!("{percent:.1}%")
}

fn format_ms(value: f64) -> String {
    if value >= 1000.0 {
        format!("{:.2} 秒", value / 1000.0)
    } else {
        format!("{value:.0} ms")
    }
}

fn ordinal_month_day(year: i64, ordinal: i64) -> (i64, i64) {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let mut month_lengths = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if leap {
        month_lengths[1] = 29;
    }
    let limit = if leap { 366 } else { 365 };
    let mut remaining = ordinal.clamp(1, limit);
    for (index, length) in month_lengths.iter().enumerate() {
        if remaining <= *length {
            return (index as i64 + 1, remaining);
        }
        remaining -= *length;
    }
    (12, 31)
}

fn time_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) if items.len() >= 9 => {
            let part = |index: usize| items.get(index).and_then(Value::as_i64).unwrap_or(0);
            let year = part(0);
            let (month, day) = ordinal_month_day(year, part(1));
            format!(
                "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
                part(2),
                part(3),
                part(4)
            )
        }
        Value::Array(items) if items.len() == 6 => {
            let part = |index: usize| items.get(index).and_then(Value::as_i64).unwrap_or(0);
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                part(0),
                part(1),
                part(2),
                part(3),
                part(4),
                part(5)
            )
        }
        _ => String::new(),
    }
}

fn time_at(root: &Value, path: &str) -> String {
    value_at(root, path).map(time_value).unwrap_or_default()
}

fn short_time(value: &str) -> String {
    if value.is_empty() {
        return "—".into();
    }
    let trimmed = value.trim_end_matches('Z');
    let base = trimmed.split('.').next().unwrap_or(trimmed);
    base.replace('T', " ")
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn truncate_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

fn encode_segment(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn open_in_browser(url: &str) -> bool {
    if url.trim().is_empty() {
        return false;
    }
    let result = if cfg!(target_os = "macos") {
        Command::new("open").arg(url).spawn()
    } else if cfg!(target_os = "windows") {
        Command::new("cmd").args(["/C", "start", "", url]).spawn()
    } else {
        Command::new("xdg-open").arg(url).spawn()
    };
    result.is_ok()
}

fn public_base_url(listen: &str) -> String {
    let trimmed = listen.trim();
    if trimmed.is_empty() {
        return "http://127.0.0.1:18080".into();
    }
    let host_port = if let Some(rest) = trimmed.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("[::]:") {
        format!("127.0.0.1:{rest}")
    } else if let Some(rest) = trimmed.strip_prefix(':') {
        format!("127.0.0.1:{rest}")
    } else {
        trimmed.to_string()
    };
    if host_port.starts_with("http://") || host_port.starts_with("https://") {
        host_port
    } else {
        format!("http://{host_port}")
    }
}

fn login_error(err: &ApiError) -> String {
    match err.status {
        Some(401) | Some(403) => "用户名或密码错误".into(),
        _ => err.to_string(),
    }
}

fn rotation_group_payload(group: Option<&Value>) -> Value {
    let alias = group
        .and_then(|g| g.get("alias"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let order = group
        .and_then(|g| g.get("order"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    json!({ "alias": alias, "order": order })
}

fn rotation_payload(snapshot: &Value) -> Value {
    let groups = snapshot.get("groups").and_then(Value::as_array);
    let sota = groups.and_then(|list| {
        list.iter()
            .find(|g| g.get("id").and_then(Value::as_str) == Some("sota"))
    });
    let sweet = groups.and_then(|list| {
        list.iter()
            .find(|g| g.get("id").and_then(Value::as_str) == Some("sweet"))
    });
    json!({
        "sota": rotation_group_payload(sota),
        "sweet": rotation_group_payload(sweet),
        "first_output_seconds": snapshot
            .get("first_output_seconds")
            .and_then(Value::as_i64)
            .unwrap_or(30),
    })
}

fn card(
    p: Palette,
    id: &str,
    title: &str,
    subtitle: Option<&str>,
    children: Vec<AnyElement>,
) -> AnyElement {
    let mut inner: Vec<AnyElement> = Vec::new();
    inner.push(
        Label::new(title)
            .id(format!("{id}-title"))
            .text_size(px(17.))
            .font_weight(FontWeight::BOLD)
            .text_color(p.fg)
            .into_any_element(),
    );
    if let Some(subtitle) = subtitle {
        if !subtitle.is_empty() {
            inner.push(
                Label::new(subtitle)
                    .id(format!("{id}-subtitle"))
                    .text_size(px(12.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            );
        }
    }
    inner.extend(children);
    v_flex()
        .id(format!("{id}-card"))
        .w_full()
        .gap_3()
        .p_5()
        .bg(p.card)
        .border_1()
        .border_color(p.border)
        .rounded(px(14.))
        .children(inner)
        .into_any_element()
}

fn kpi(p: Palette, id: &str, title: &str, value: &str, hint: &str) -> AnyElement {
    v_flex()
        .id(format!("{id}-kpi"))
        .flex_1()
        .min_w(px(180.))
        .gap_1()
        .p_4()
        .bg(p.card)
        .border_1()
        .border_color(p.border)
        .rounded(px(12.))
        .child(
            Label::new(title)
                .id(format!("{id}-kpi-title"))
                .text_size(px(12.))
                .text_color(p.muted_fg),
        )
        .child(
            Label::new(value)
                .id(format!("{id}-kpi-value"))
                .text_size(px(22.))
                .font_weight(FontWeight::BOLD)
                .text_color(p.fg),
        )
        .child(
            Label::new(hint)
                .id(format!("{id}-kpi-hint"))
                .text_size(px(11.))
                .text_color(p.muted_fg),
        )
        .into_any_element()
}

fn info_row(id: &str, p: Palette, key: &str, value: &str) -> AnyElement {
    h_flex()
        .id(format!("{id}-row"))
        .w_full()
        .gap_3()
        .items_start()
        .child(
            Label::new(key.to_string())
                .id(format!("{id}-key"))
                .w(px(180.))
                .text_size(px(12.))
                .text_color(p.muted_fg),
        )
        .child(
            Label::new(value.to_string())
                .id(format!("{id}-value"))
                .flex_1()
                .text_size(px(13.))
                .text_color(p.fg),
        )
        .into_any_element()
}

fn code_block(p: Palette, id: &str, text: &str) -> AnyElement {
    div()
        .id(format!("{id}-code"))
        .w_full()
        .p_3()
        .bg(p.bg)
        .rounded(px(8.))
        .border_1()
        .border_color(p.border)
        .child(
            Label::new(text.to_string())
                .id(format!("{id}-code-label"))
                .text_size(px(12.))
                .text_color(p.fg),
        )
        .into_any_element()
}

fn pill(_p: Palette, id: &str, text: &str, color: Hsla) -> AnyElement {
    h_flex()
        .id(format!("{id}-pill"))
        .items_center()
        .px_2()
        .py(px(2.))
        .rounded(px(999.))
        .border_1()
        .border_color(color)
        .child(
            Label::new(text.to_string())
                .id(format!("{id}-pill-text"))
                .text_size(px(11.))
                .text_color(color),
        )
        .into_any_element()
}

struct DesktopApp {
    base_input: Entity<InputState>,
    username_input: Entity<InputState>,
    password_input: Entity<InputState>,
    session: Option<ApiClient>,
    page: Page,
    notice: Option<Notice>,
    overview: Option<Value>,
    config_data: Option<Value>,
    config_text: Entity<TextareaState>,
    proxy_result: Option<Value>,
    keys: Option<Value>,
    new_key: Option<String>,
    key_name_input: Entity<InputState>,
    key_value_input: Entity<InputState>,
    key_rename_input: Entity<InputState>,
    rename_target: Option<String>,
    confirm_delete: Option<String>,
    quotas: Option<Value>,
    availability: Option<Value>,
    rotation: Option<Value>,
    rotation_text: Entity<TextareaState>,
    debug_data: Option<Value>,
    debug_protocol: String,
    debug_model_input: Entity<InputState>,
    debug_prompt_input: Entity<TextareaState>,
    debug_result: Option<Value>,
    logs: Option<Value>,
    log_search_input: Entity<InputState>,
    log_level: String,
    oauth: Option<Value>,
    oauth_pending: Option<OauthPending>,
    oauth_confirm_disconnect: Option<String>,
    account_user_input: Entity<InputState>,
    account_password_input: Entity<InputState>,
    poll_started: bool,
}

impl DesktopApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let base_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("http://127.0.0.1:18081"));
        let username_input = cx.new(|cx| InputState::new(window, cx).placeholder("admin"));
        let password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("请输入密码")
                .masked(true)
        });
        let config_text = cx.new(|cx| TextareaState::new(window, cx).default_value(""));
        let rotation_text = cx.new(|cx| TextareaState::new(window, cx).default_value(""));
        let key_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("例如：桌面客户端"));
        let key_value_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("可选：16–256 位自定义 Key，留空自动生成")
        });
        let key_rename_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入新的密钥名称"));
        let debug_model_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("选择或输入模型 ID"));
        let debug_prompt_input = cx
            .new(|cx| TextareaState::new(window, cx).default_value("用一句话说明这个模型的能力。"));
        let log_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索日志内容或字段"));
        let account_user_input = cx.new(|cx| InputState::new(window, cx).placeholder("admin"));
        let account_password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("输入新密码；留空则仅更新用户名")
                .masked(true)
        });
        Self {
            base_input,
            username_input,
            password_input,
            session: None,
            page: Page::Overview,
            notice: None,
            overview: None,
            config_data: None,
            config_text,
            proxy_result: None,
            keys: None,
            new_key: None,
            key_name_input,
            key_value_input,
            key_rename_input,
            rename_target: None,
            confirm_delete: None,
            quotas: None,
            availability: None,
            rotation: None,
            rotation_text,
            debug_data: None,
            debug_protocol: "chat".into(),
            debug_model_input,
            debug_prompt_input,
            debug_result: None,
            logs: None,
            log_search_input,
            log_level: String::new(),
            oauth: None,
            oauth_pending: None,
            oauth_confirm_disconnect: None,
            account_user_input,
            account_password_input,
            poll_started: false,
        }
    }

    fn start_polling(&mut self, cx: &mut Context<Self>) {
        if self.poll_started {
            return;
        }
        self.poll_started = true;
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let Some(entity) = this.upgrade() else {
                    break;
                };
                let Some((client, page)) = entity.read_with(cx, |app, _| {
                    if app.session.is_none() {
                        return None;
                    }
                    match app.page {
                        Page::Overview | Page::Diagnostics => {
                            app.session.clone().map(|client| (client, app.page))
                        }
                        _ => None,
                    }
                }) else {
                    continue;
                };
                match page {
                    Page::Overview => {
                        let result = cx
                            .background_executor()
                            .spawn(async move { client.get("/api/monitor") })
                            .await;
                        if let Ok(value) = result {
                            let _ = entity.update(cx, |app, cx| {
                                if app.session.is_some() && app.page == Page::Overview {
                                    app.overview = Some(value);
                                    cx.notify();
                                }
                            });
                        }
                    }
                    Page::Diagnostics => {
                        let (debug_result, logs_result) = cx
                            .background_executor()
                            .spawn(async move {
                                let debug = client.get("/api/debug/models");
                                let logs = client.get("/api/logs");
                                (debug, logs)
                            })
                            .await;
                        let _ = entity.update(cx, |app, cx| {
                            if app.session.is_some() && app.page == Page::Diagnostics {
                                let mut changed = false;
                                if let Ok(value) = debug_result {
                                    app.debug_data = Some(value);
                                    changed = true;
                                }
                                if let Ok(value) = logs_result {
                                    app.logs = Some(value);
                                    changed = true;
                                }
                                if changed {
                                    cx.notify();
                                }
                            }
                        });
                    }
                    _ => {}
                }
            }
        });
        task.detach();
    }

    fn client(&self) -> Option<ApiClient> {
        self.session.clone()
    }

    fn set_notice(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some(Notice {
            text: text.into(),
            error,
        });
    }

    fn fail(&mut self, err: ApiError) {
        if err.is_unauthorized() {
            self.session = None;
            self.set_notice("会话已过期，请重新登录", true);
        } else {
            self.set_notice(err.to_string(), true);
        }
    }

    fn navigate(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.page = page;
        self.notice = None;
        self.confirm_delete = None;
        self.rename_target = None;
        self.oauth_confirm_disconnect = None;
        self.refresh(window, cx);
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.is_none() {
            cx.notify();
            return;
        }
        match self.page {
            Page::Overview => self.load_overview(cx),
            Page::Diagnostics => self.load_debug(window, cx),
            Page::Access => self.load_access(cx),
            Page::ApiKeys => self.load_keys(cx),
            Page::Quotas => self.load_quotas(cx),
            Page::Rotation => self.load_rotation(window, cx),
            Page::Config => self.load_config(window, cx),
            Page::Account => self.load_account(window, cx),
        }
        cx.notify();
    }

    fn login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let base_raw = self.base_input.read(cx).value().to_string();
        let base = match normalize_base(&base_raw) {
            Ok(value) => value,
            Err(error) => {
                self.set_notice(error, true);
                cx.notify();
                return;
            }
        };
        let username = self.username_input.read(cx).value().trim().to_string();
        let password = self.password_input.read(cx).value().to_string();
        if username.is_empty() || password.is_empty() {
            self.set_notice("请输入用户名和密码", true);
            cx.notify();
            return;
        }
        let client = ApiClient::new(base.clone(), String::new(), String::new());
        match client.login(&username, &password) {
            Ok((cookie, csrf)) => {
                self.session = Some(ApiClient::new(base, cookie, csrf));
                self.page = Page::Overview;
                self.set_notice("登录成功", false);
                self.password_input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.refresh(window, cx);
                self.start_polling(cx);
            }
            Err(err) => {
                self.set_notice(login_error(&err), true);
                cx.notify();
            }
        }
    }

    fn logout(&mut self, cx: &mut Context<Self>) {
        if let Some(client) = self.client() {
            let _ = client.post("/api/auth/logout", &json!({}));
        }
        self.session = None;
        self.page = Page::Overview;
        self.notice = None;
        self.overview = None;
        self.config_data = None;
        self.proxy_result = None;
        self.keys = None;
        self.new_key = None;
        self.rename_target = None;
        self.confirm_delete = None;
        self.quotas = None;
        self.availability = None;
        self.rotation = None;
        self.debug_data = None;
        self.debug_result = None;
        self.logs = None;
        self.oauth = None;
        self.oauth_pending = None;
        self.oauth_confirm_disconnect = None;
        cx.notify();
    }

    fn load_overview(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.get("/api/monitor") {
            Ok(value) => self.overview = Some(value),
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn load_debug(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.get("/api/debug/models") {
            Ok(value) => self.debug_data = Some(value),
            Err(err) => self.fail(err),
        }
        match client.get("/api/logs") {
            Ok(value) => self.logs = Some(value),
            Err(err) => self.fail(err),
        }
        self.prefill_debug_model(window, cx);
        cx.notify();
    }

    fn prefill_debug_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.debug_model_input.read(cx).value().trim().to_string();
        if !current.is_empty() {
            return;
        }
        let Some(data) = self.debug_data.as_ref() else {
            return;
        };
        let Some(models) = data.get("models").and_then(Value::as_array) else {
            return;
        };
        let mut fallback: Option<String> = None;
        let mut chosen: Option<String> = None;
        for model in models {
            let Some(id) = model.get("model").and_then(Value::as_str) else {
                continue;
            };
            if fallback.is_none() {
                fallback = Some(id.to_string());
            }
            if model
                .get("available_zen")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || model
                    .get("available_go")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                chosen = Some(id.to_string());
                break;
            }
        }
        if let Some(model) = chosen.or(fallback) {
            self.debug_model_input
                .update(cx, |state, cx| state.set_value(model, window, cx));
        }
    }

    fn load_access(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.get("/api/config") {
            Ok(value) => self.config_data = Some(value),
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn load_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.get("/api/config") {
            Ok(value) => {
                let text = pretty(&value);
                self.config_text
                    .update(cx, |state, cx| state.set_value(text, window, cx));
                self.config_data = Some(value);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn save_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.config_text.read(cx).value().to_string();
        let parsed: Value = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(error) => {
                self.set_notice(format!("JSON 解析失败：{error}"), true);
                cx.notify();
                return;
            }
        };
        if !parsed.is_object() {
            self.set_notice("配置必须是 JSON 对象", true);
            cx.notify();
            return;
        }
        let Some(client) = self.client() else {
            return;
        };
        match client.put("/api/config", &parsed) {
            Ok(response) => {
                if let Some(config) = response.get("config") {
                    let text = pretty(config);
                    self.config_text
                        .update(cx, |state, cx| state.set_value(text, window, cx));
                    self.config_data = Some(config.clone());
                }
                let message = match response.get("result") {
                    Some(result) if !result.is_null() => {
                        format!("配置已保存：{}", pretty(result))
                    }
                    _ => "配置已保存".to_string(),
                };
                self.set_notice(message, false);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn reload_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.post("/api/config/reload", &json!({})) {
            Ok(_) => {
                self.set_notice("已从磁盘重新载入配置", false);
                self.load_config(window, cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn check_proxies(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.post("/api/proxies/check", &json!({})) {
            Ok(value) => {
                self.proxy_result = Some(value);
                self.set_notice("代理检查完成", false);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn load_keys(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.get("/api/api-keys") {
            Ok(value) => self.keys = Some(value),
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn create_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.key_name_input.read(cx).value().trim().to_string();
        let custom = self.key_value_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.set_notice("请输入密钥名称", true);
            cx.notify();
            return;
        }
        let mut body = json!({ "name": name });
        if !custom.is_empty() {
            body["value"] = Value::String(custom);
        }
        let Some(client) = self.client() else {
            return;
        };
        match client.post("/api/api-keys", &body) {
            Ok(value) => {
                if let Some(keys) = value.get("keys") {
                    self.keys = Some(json!({ "keys": keys }));
                }
                self.new_key = value
                    .get("key")
                    .and_then(Value::as_str)
                    .map(|text| text.to_string());
                self.key_name_input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.key_value_input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.set_notice("API Key 已创建", false);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn toggle_key(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        let path = format!("/api/api-keys/{}", encode_segment(id));
        match client.patch(&path, &json!({ "enabled": enabled })) {
            Ok(value) => {
                if let Some(keys) = value.get("keys") {
                    self.keys = Some(json!({ "keys": keys }));
                }
                self.set_notice(
                    if enabled {
                        "API Key 已启用"
                    } else {
                        "API Key 已禁用"
                    },
                    false,
                );
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn begin_rename(
        &mut self,
        id: &str,
        current: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rename_target = Some(id.to_string());
        self.key_rename_input.update(cx, |state, cx| {
            state.set_value(current.to_string(), window, cx)
        });
        cx.notify();
    }

    fn save_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.rename_target.clone() else {
            return;
        };
        let name = self.key_rename_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.set_notice("名称不能为空", true);
            cx.notify();
            return;
        }
        let Some(client) = self.client() else {
            return;
        };
        let path = format!("/api/api-keys/{}", encode_segment(&id));
        match client.patch(&path, &json!({ "name": name })) {
            Ok(value) => {
                if let Some(keys) = value.get("keys") {
                    self.keys = Some(json!({ "keys": keys }));
                }
                self.rename_target = None;
                self.key_rename_input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.set_notice("密钥名称已更新", false);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn delete_key_clicked(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.confirm_delete.as_deref() == Some(id) {
            let Some(client) = self.client() else {
                return;
            };
            let path = format!("/api/api-keys/{}", encode_segment(id));
            match client.delete(&path, &json!({})) {
                Ok(value) => {
                    if let Some(keys) = value.get("keys") {
                        self.keys = Some(json!({ "keys": keys }));
                    }
                    self.confirm_delete = None;
                    self.rename_target = None;
                    self.set_notice("API Key 已删除", false);
                }
                Err(err) => self.fail(err),
            }
        } else {
            self.confirm_delete = Some(id.to_string());
            self.set_notice("再次点击删除以确认", false);
        }
        cx.notify();
    }

    fn load_quotas(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.get("/api/model-quotas") {
            Ok(value) => self.quotas = Some(value),
            Err(err) => self.fail(err),
        }
        match client.get("/api/models/availability") {
            Ok(value) => self.availability = Some(value),
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn probe_models(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.post("/api/models/probe", &json!({})) {
            Ok(_) => {
                self.set_notice("已开始刷新模型目录并探测额度", false);
                self.load_quotas(cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn restore_model(&mut self, model: &str, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.post("/api/models/restore", &json!({ "model": model })) {
            Ok(_) => {
                self.set_notice(format!("已恢复启用 {model}"), false);
                self.load_quotas(cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn set_model_manual(&mut self, model: &str, manual: bool, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.post(
            "/api/models/manual",
            &json!({ "model": model, "manual": manual }),
        ) {
            Ok(_) => {
                self.set_notice(
                    format!(
                        "已将 {model} 切换为{}",
                        if manual {
                            "手动控制"
                        } else {
                            "自动探测"
                        }
                    ),
                    false,
                );
                self.load_quotas(cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn load_rotation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.get("/api/rotation") {
            Ok(snapshot) => {
                let text = pretty(&rotation_payload(&snapshot));
                self.rotation_text
                    .update(cx, |state, cx| state.set_value(text, window, cx));
                self.rotation = Some(snapshot);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn select_rotation(
        &mut self,
        group: &str,
        model: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.client() else {
            return;
        };
        match client.post(
            "/api/rotation/current",
            &json!({ "group": group, "model": model }),
        ) {
            Ok(_) => {
                self.set_notice(format!("当前模型已切换为 {model}"), false);
                self.load_rotation(window, cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn save_rotation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.rotation_text.read(cx).value().to_string();
        let parsed: Value = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(error) => {
                self.set_notice(format!("JSON 解析失败：{error}"), true);
                cx.notify();
                return;
            }
        };
        let Some(object) = parsed.as_object() else {
            self.set_notice("轮转配置必须是 JSON 对象", true);
            cx.notify();
            return;
        };
        let valid_group = |key: &str| {
            let Some(group) = object.get(key).and_then(Value::as_object) else {
                return false;
            };
            group.get("alias").and_then(Value::as_str).is_some()
                && group.get("order").and_then(Value::as_array).is_some()
        };
        if !valid_group("sota")
            || !valid_group("sweet")
            || object
                .get("first_output_seconds")
                .and_then(Value::as_i64)
                .is_none()
        {
            self.set_notice(
                "轮转配置需要 sota、sweet（含 alias 与 order）和 first_output_seconds",
                true,
            );
            cx.notify();
            return;
        }
        let Some(client) = self.client() else {
            return;
        };
        match client.put("/api/rotation", &parsed) {
            Ok(_) => {
                self.set_notice("轮转配置已保存并生效", false);
                self.load_rotation(window, cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn load_oauth(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        let go = client.get("/api/go/auth");
        let zen = client.get("/api/zen/auth");
        match (go, zen) {
            (Ok(go), Ok(zen)) => {
                self.oauth = Some(json!({ "go": go, "zen": zen }));
                if let Some(pending) = self.oauth_pending.clone() {
                    let connected = self
                        .oauth
                        .as_ref()
                        .and_then(|oauth| oauth.get(&pending.provider))
                        .and_then(|status| status.get("connected"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if connected {
                        self.oauth_pending = None;
                    }
                }
            }
            (Err(err), _) | (_, Err(err)) => self.fail(err),
        }
        cx.notify();
    }

    fn load_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.get("/api/config") {
            Ok(value) => {
                let username = text_at(&value, "webui.username");
                let current = self.account_user_input.read(cx).value().trim().to_string();
                if current.is_empty() && !username.is_empty() {
                    self.account_user_input
                        .update(cx, |state, cx| state.set_value(username, window, cx));
                }
                self.config_data = Some(value);
            }
            Err(err) => self.fail(err),
        }
        self.load_oauth(cx);
        cx.notify();
    }

    fn save_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let username = self.account_user_input.read(cx).value().trim().to_string();
        let password = self.account_password_input.read(cx).value().to_string();
        if username.is_empty() && password.is_empty() {
            self.set_notice("请输入用户名或新密码", true);
            cx.notify();
            return;
        }
        let mut body = json!({});
        if !username.is_empty() {
            body["username"] = Value::String(username);
        }
        if !password.is_empty() {
            body["password"] = Value::String(password);
        }
        let Some(client) = self.client() else {
            return;
        };
        match client.put("/api/account", &body) {
            Ok(_) => {
                self.set_notice("管理凭据已更新", false);
                self.account_password_input
                    .update(cx, |state, cx| state.set_value("", window, cx));
                self.load_account(window, cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn oauth_start(&mut self, provider: &str, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        let body = if provider == "zen" {
            json!({ "acknowledge_payg": true })
        } else {
            json!({})
        };
        let path = format!("/api/{provider}/auth/start");
        match client.post(&path, &body) {
            Ok(value) => {
                let user_code = text_at(&value, "user_code");
                let verification_uri = text_at(&value, "verification_uri");
                let expires_at = time_at(&value, "expires_at");
                let opened = if verification_uri.is_empty() {
                    false
                } else {
                    open_in_browser(&verification_uri)
                };
                self.oauth_pending = Some(OauthPending {
                    provider: provider.to_string(),
                    user_code,
                    verification_uri,
                    expires_at,
                });
                if opened {
                    self.set_notice(
                        "已打开 OpenCode 登录页，完成授权后点击“检查授权结果”",
                        false,
                    );
                } else {
                    self.set_notice("请复制授权链接到浏览器打开并完成授权", true);
                }
                self.load_oauth(cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn oauth_poll(&mut self, provider: &str, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        let path = format!("/api/{provider}/auth/poll");
        match client.post(&path, &json!({})) {
            Ok(value) => {
                if value
                    .get("connected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    let email = text_at(&value, "email");
                    self.oauth_pending = None;
                    self.set_notice(
                        if email.is_empty() {
                            "OAuth 登录成功".to_string()
                        } else {
                            format!("OAuth 登录成功：{email}")
                        },
                        false,
                    );
                    self.load_oauth(cx);
                } else if value
                    .get("pending")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    self.set_notice("授权尚未完成，请等待几秒后再次检查", false);
                } else {
                    self.set_notice("已提交授权检查", false);
                    self.load_oauth(cx);
                }
            }
            Err(err) => {
                if err.status == Some(400) {
                    self.oauth_pending = None;
                }
                self.fail(err);
            }
        }
        cx.notify();
    }

    fn oauth_cancel(&mut self, provider: &str, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        let path = format!("/api/{provider}/auth");
        match client.delete(&path, &json!({})) {
            Ok(_) => {
                self.oauth_pending = None;
                self.set_notice("已取消本次登录", false);
                self.load_oauth(cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn oauth_disconnect_clicked(&mut self, provider: &str, cx: &mut Context<Self>) {
        if self.oauth_confirm_disconnect.as_deref() != Some(provider) {
            self.oauth_confirm_disconnect = Some(provider.to_string());
            self.set_notice("再次点击“确认断开”以移除 OAuth 连接", false);
            cx.notify();
            return;
        }
        let Some(client) = self.client() else {
            return;
        };
        let path = format!("/api/{provider}/connection");
        match client.delete(&path, &json!({})) {
            Ok(_) => {
                self.oauth_confirm_disconnect = None;
                self.oauth_pending = None;
                self.set_notice("OAuth 连接已断开", false);
                self.load_oauth(cx);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn notice_banner(&self, p: Palette) -> Option<AnyElement> {
        let notice = self.notice.as_ref()?;
        let color = if notice.error { p.danger } else { p.success };
        Some(
            div()
                .id("notice-banner")
                .w_full()
                .p_3()
                .rounded(px(10.))
                .border_1()
                .border_color(color)
                .bg(p.card)
                .child(
                    Label::new(notice.text.clone())
                        .id("notice-banner-text")
                        .text_size(px(13.))
                        .text_color(color),
                )
                .into_any_element(),
        )
    }

    fn login_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let mut card_el = v_flex()
            .id("login-card")
            .w(px(460.))
            .gap_3()
            .p_6()
            .bg(p.card)
            .border_1()
            .border_color(p.border)
            .rounded(px(18.))
            .child(
                Label::new("OpenCode2API 桌面控制台")
                    .id("login-title")
                    .text_size(px(24.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.fg),
            )
            .child(
                Label::new("使用网关管理用户名和密码登录")
                    .id("login-subtitle")
                    .text_size(px(13.))
                    .text_color(p.muted_fg),
            )
            .child(
                Label::new("管理地址")
                    .id("login-base-caption")
                    .text_size(px(12.))
                    .text_color(p.muted_fg),
            )
            .child(Input::new(&self.base_input).id("login-base").w_full())
            .child(
                Label::new("用户名")
                    .id("login-user-caption")
                    .text_size(px(12.))
                    .text_color(p.muted_fg),
            )
            .child(Input::new(&self.username_input).id("login-user").w_full())
            .child(
                Label::new("密码")
                    .id("login-password-caption")
                    .text_size(px(12.))
                    .text_color(p.muted_fg),
            )
            .child(
                Input::new(&self.password_input)
                    .id("login-password")
                    .w_full(),
            );
        if let Some(notice) = self.notice_banner(p) {
            card_el = card_el.child(notice);
        }
        card_el = card_el.child(
            Button::new("login-submit")
                .primary()
                .label("登录")
                .w_full()
                .on_click(cx.listener(|this, _, window, cx| this.login(window, cx))),
        );
        div()
            .id("login-root")
            .size_full()
            .bg(p.bg)
            .child(
                v_flex()
                    .id("login-center")
                    .size_full()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .child(card_el),
            )
            .into_any_element()
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let mut nav: Vec<AnyElement> = Vec::new();
        for page in PAGES {
            let mut button = Button::new(format!("nav-{}", page.key()))
                .compact()
                .label(page.label())
                .w_full()
                .on_click(cx.listener(move |this, _, window, cx| this.navigate(page, window, cx)));
            if self.page == page {
                button = button.primary();
            } else {
                button = button.ghost();
            }
            nav.push(button.into_any_element());
        }
        v_flex()
            .id("sidebar")
            .w(px(232.))
            .h_full()
            .p_4()
            .gap_2()
            .bg(p.card)
            .border_r_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .id("sidebar-brand")
                    .items_center()
                    .gap_2()
                    .p_1()
                    .child(
                        h_flex()
                            .id("brand-mark")
                            .w(px(34.))
                            .h(px(34.))
                            .items_center()
                            .justify_center()
                            .rounded(px(10.))
                            .bg(p.primary)
                            .child(
                                Label::new("2A")
                                    .id("brand-mark-text")
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.primary_fg),
                            ),
                    )
                    .child(
                        v_flex()
                            .id("brand-text")
                            .child(
                                Label::new("OpenCode2API")
                                    .id("brand-title")
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.fg),
                            )
                            .child(
                                Label::new("GPUI 桌面控制台")
                                    .id("brand-sub")
                                    .text_size(px(11.))
                                    .text_color(p.muted_fg),
                            ),
                    ),
            )
            .child(div().id("sidebar-nav-gap").h(px(8.)))
            .children(nav)
            .child(div().id("sidebar-flex-spacer").flex_1())
            .child(
                Label::new("GPUI Kit 1.0")
                    .id("sidebar-foot")
                    .text_size(px(11.))
                    .text_color(p.muted_fg),
            )
            .child(
                Button::new("logout-sidebar")
                    .ghost()
                    .label("退出登录")
                    .w_full()
                    .on_click(cx.listener(|this, _, _, cx| this.logout(cx))),
            )
            .into_any_element()
    }

    fn topbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        h_flex()
            .id("topbar")
            .h(px(68.))
            .px_6()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(p.border)
            .bg(p.bg)
            .child(
                v_flex()
                    .id("topbar-title-col")
                    .gap_1()
                    .child(
                        Label::new(self.page.label())
                            .id("page-title")
                            .text_size(px(20.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(p.fg),
                    )
                    .child(
                        Label::new(self.page.description())
                            .id("page-desc")
                            .text_size(px(12.))
                            .text_color(p.muted_fg),
                    ),
            )
            .child(div().id("topbar-spacer").flex_1())
            .child(
                Button::new("top-refresh")
                    .secondary()
                    .compact()
                    .label("刷新")
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
            )
            .child(
                Button::new("top-logout")
                    .ghost()
                    .compact()
                    .label("退出")
                    .on_click(cx.listener(|this, _, _, cx| this.logout(cx))),
            )
            .into_any_element()
    }

    fn shell(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let mut body: Vec<AnyElement> = Vec::new();
        if let Some(notice) = self.notice_banner(p) {
            body.push(notice);
        }
        body.push(match self.page {
            Page::Overview => self.overview_page(cx),
            Page::Diagnostics => self.diagnostics_page(cx),
            Page::Access => self.access_page(cx),
            Page::ApiKeys => self.api_keys_page(cx),
            Page::Quotas => self.quotas_page(cx),
            Page::Rotation => self.rotation_page(cx),
            Page::Config => self.config_page(cx),
            Page::Account => self.account_page(cx),
        });
        h_flex()
            .id("shell-root")
            .size_full()
            .bg(p.bg)
            .child(self.sidebar(cx))
            .child(
                v_flex()
                    .id("main-col")
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .child(self.topbar(cx))
                    .child(
                        div()
                            .id("page-scroll")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .p_6()
                            .children(body),
                    ),
            )
            .into_any_element()
    }
}

impl Render for DesktopApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(Theme::global(cx));
        div()
            .id("app-root")
            .size_full()
            .bg(p.bg)
            .text_color(p.fg)
            .child(if self.session.is_some() {
                self.shell(cx)
            } else {
                self.login_view(cx)
            })
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let bounds = Bounds {
                origin: point(px(80.), px(60.)),
                size: size(px(1440.), px(900.)),
            };
            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("OpenCode2API 桌面控制台".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| DesktopApp::new(window, cx))
            })
            .detach_and_log_err(cx);
        });
}
