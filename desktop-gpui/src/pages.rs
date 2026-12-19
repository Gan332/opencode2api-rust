use super::*;
use gpui_kit::component::input::Textarea;

fn nonempty(value: &str, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

impl DesktopApp {
    pub(super) fn overview_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let Some(data) = self.overview.as_ref() else {
            let empty = vec![
                Label::new("暂无数据，点击右上角“刷新”。")
                    .id("ov-empty-label")
                    .text_size(px(13.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            ];
            return v_flex()
                .id("page-overview")
                .w_full()
                .gap_4()
                .child(card(p, "ov-empty", "概览", None, empty))
                .into_any_element();
        };

        let version = data
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("未知");
        let uptime = i64_at(data, "metrics.uptime_seconds");
        let active_requests = i64_at(data, "metrics.active_requests");
        let active_streams = i64_at(data, "metrics.active_streams");
        let lifetime_total = u64_at(data, "metrics.lifetime.total");
        let lifetime_rate = f64_at(data, "metrics.lifetime.success_rate");
        let lifetime_p95 = u64_at(data, "metrics.lifetime.p95_ms");
        let last_total = u64_at(data, "metrics.last_hour.total");
        let last_rate = f64_at(data, "metrics.last_hour.success_rate");
        let tokens_total = u64_at(data, "usage.lifetime.tokens.total_tokens");
        let tokens_input = u64_at(data, "usage.lifetime.tokens.input_tokens");
        let tokens_output = u64_at(data, "usage.lifetime.tokens.output_tokens");
        let tokens_cached = u64_at(data, "usage.lifetime.tokens.cached_tokens");
        let tokens_reasoning = u64_at(data, "usage.lifetime.tokens.reasoning_tokens");
        let coverage = f64_at(data, "usage.lifetime.coverage");
        let usage_requests = u64_at(data, "usage.lifetime.requests");
        let hour_tokens = u64_at(data, "usage.last_hour.tokens.total_tokens");
        let upstream_total = u64_at(data, "upstream.lifetime.total");
        let upstream_rate = f64_at(data, "upstream.lifetime.success_rate");
        let hour_upstream_total = u64_at(data, "upstream.last_hour.total");

        let kpis_top = h_flex()
            .id("ov-kpis-top")
            .w_full()
            .gap_4()
            .flex_wrap()
            .children(vec![
                kpi(
                    p,
                    "ov-version",
                    "版本",
                    version,
                    &format!("运行时长 {}", format_uptime(uptime)),
                ),
                kpi(
                    p,
                    "ov-active",
                    "活跃请求 / 流式",
                    &format!("{active_requests} / {active_streams}"),
                    "当前正在处理的请求",
                ),
                kpi(
                    p,
                    "ov-hour",
                    "近 1 小时请求",
                    &format_int(last_total),
                    &format!("成功率 {}", format_rate(last_rate)),
                ),
                kpi(
                    p,
                    "ov-total",
                    "累计请求",
                    &format_int(lifetime_total),
                    &format!(
                        "成功率 {} · P95 {}",
                        format_rate(lifetime_rate),
                        format_ms(lifetime_p95 as f64)
                    ),
                ),
            ]);
        let kpis_bottom = h_flex()
            .id("ov-kpis-bottom")
            .w_full()
            .gap_4()
            .flex_wrap()
            .children(vec![
                kpi(
                    p,
                    "ov-tokens",
                    "累计 Token 用量",
                    &format_int(tokens_total),
                    &format!("近 1 小时 {}", format_int(hour_tokens)),
                ),
                kpi(
                    p,
                    "ov-coverage",
                    "Token 覆盖率",
                    &format_rate(coverage),
                    &format!("已统计 {} 个请求", format_int(usage_requests)),
                ),
                kpi(
                    p,
                    "ov-upstream",
                    "上游请求",
                    &format_int(upstream_total),
                    &format!("成功率 {}", format_rate(upstream_rate)),
                ),
                kpi(
                    p,
                    "ov-upstream-hour",
                    "近 1 小时上游",
                    &format_int(hour_upstream_total),
                    "来自已记录的上游调用",
                ),
            ]);
        let kpi_block = v_flex()
            .id("ov-kpis")
            .w_full()
            .gap_4()
            .child(kpis_top)
            .child(kpis_bottom)
            .into_any_element();

        let resources = data.get("resources");
        let catalog = resources.and_then(|r| r.get("models"));
        let zen_models = catalog
            .and_then(|c| c.get("zen"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let go_models = catalog
            .and_then(|c| c.get("go"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total_models = catalog
            .and_then(|c| c.get("total"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let exposed_models = catalog
            .and_then(|c| c.get("exposed"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let stale = catalog
            .and_then(|c| c.get("stale"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cache_source = catalog
            .and_then(|c| c.get("cache_source"))
            .and_then(Value::as_str)
            .unwrap_or("—");
        let updated_at = catalog
            .map(|c| time_at(c, "updated_at"))
            .unwrap_or_default();
        let keys = resources
            .and_then(|r| r.get("keys"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let proxies = resources
            .and_then(|r| r.get("proxies"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let anonymous = resources
            .and_then(|r| r.get("anonymous"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let warp = resources.and_then(|r| r.get("warp"));

        let mut res_children: Vec<AnyElement> = Vec::new();
        res_children.push(
            h_flex()
                .id("ov-catalog-pills")
                .w_full()
                .gap_2()
                .flex_wrap()
                .children(vec![
                    pill(p, "ov-cat-zen", &format!("Zen {zen_models}"), p.success),
                    pill(p, "ov-cat-go", &format!("Go {go_models}"), p.warning),
                    pill(p, "ov-cat-total", &format!("目录 {total_models}"), p.fg),
                    pill(
                        p,
                        "ov-cat-exposed",
                        &format!("对外 {exposed_models}"),
                        p.primary,
                    ),
                    pill(
                        p,
                        "ov-cat-state",
                        if stale {
                            "缓存目录"
                        } else {
                            "目录就绪"
                        },
                        if stale { p.warning } else { p.success },
                    ),
                ])
                .into_any_element(),
        );
        let updated_text = if updated_at.is_empty() {
            "—".to_string()
        } else {
            short_time(&updated_at)
        };
        res_children.push(
            Label::new(format!(
                "目录更新时间：{updated_text} · 来源：{cache_source}"
            ))
            .id("ov-catalog-meta")
            .text_size(px(11.))
            .text_color(p.muted_fg)
            .into_any_element(),
        );
        res_children.push(info_row(
            "ov-keys-count",
            p,
            "上游 Key",
            &format!("{} 个", keys.len()),
        ));
        for (idx, key) in keys.iter().take(12).enumerate() {
            let tier = nonempty(&text_at(key, "tier"), "—");
            let id = nonempty(&text_at(key, "id"), "—");
            let cooldown = time_at(key, "cooldown_until");
            let state = if cooldown.is_empty() {
                "可用".to_string()
            } else {
                format!("冷却至 {}", short_time(&cooldown))
            };
            res_children.push(info_row(
                &format!("ov-key-{idx}"),
                p,
                &format!("{tier} Key"),
                &format!("{id} · {state}"),
            ));
        }
        res_children.push(info_row(
            "ov-proxies-count",
            p,
            "代理节点",
            &format!(
                "{} 个 · 匿名通道{}",
                proxies.len(),
                if anonymous { "已启用" } else { "已关闭" }
            ),
        ));
        for (idx, proxy) in proxies.iter().take(8).enumerate() {
            let address = nonempty(&text_at(proxy, "address"), "—");
            let healthy = bool_at(proxy, "healthy");
            let checking = bool_at(proxy, "checking");
            let zen = u64_at(proxy, "zen_keys");
            let go = u64_at(proxy, "go_keys");
            let state = if checking {
                "检查中"
            } else if healthy {
                "健康"
            } else {
                "不可用"
            };
            res_children.push(info_row(
                &format!("ov-proxy-{idx}"),
                p,
                &format!("代理 #{idx}"),
                &format!("{address} · {state} · Zen {zen} / Go {go}"),
            ));
        }
        if let Some(warp) = warp.filter(|value| !value.is_null()) {
            let stack = nonempty(&text_at(warp, "stack"), "—");
            let size = u64_at(warp, "size");
            let active = u64_at(warp, "active");
            let standby = u64_at(warp, "standby");
            let cooling = u64_at(warp, "cooling");
            let egress = warp
                .get("egress")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            res_children.push(info_row(
                "ov-warp",
                p,
                "WARP 池",
                &format!(
                    "{stack} · 活跃 {active} / 备用 {standby} / 冷却 {cooling} / 共 {size} · 出口 {}",
                    nonempty(&egress, "—")
                ),
            ));
        }
        let resources_card = card(p, "ov-resources", "资源与模型目录", None, res_children);

        let metrics_models = value_at(data, "metrics.models")
            .or_else(|| value_at(data, "metrics.last_hour.models"))
            .and_then(Value::as_object);
        let mut model_counts: Vec<(String, u64)> = metrics_models
            .map(|map| {
                map.iter()
                    .map(|(key, value)| (key.clone(), value.as_u64().unwrap_or(0)))
                    .collect()
            })
            .unwrap_or_default();
        model_counts.sort_by(|a, b| b.1.cmp(&a.1));
        let mut model_children: Vec<AnyElement> = Vec::new();
        for (idx, (name, count)) in model_counts.iter().take(12).enumerate() {
            model_children.push(info_row(
                &format!("ov-model-{idx}"),
                p,
                name,
                &format_int(*count),
            ));
        }
        if model_children.is_empty() {
            model_children.push(
                Label::new("暂无模型调用记录")
                    .id("ov-model-empty")
                    .text_size(px(12.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            );
        }
        let models_card = card(p, "ov-models", "模型调用分布", None, model_children);

        let recent = value_at(data, "upstream.requests")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut recent_children: Vec<AnyElement> = Vec::new();
        for (idx, request) in recent.iter().rev().take(10).enumerate() {
            let model = nonempty(&text_at(request, "model"), "—");
            let time = short_time(&time_at(request, "time"));
            let channel = nonempty(&text_at(request, "channel"), "—");
            let outcome = nonempty(&text_at(request, "outcome"), "—");
            let status = u64_at(request, "status");
            let duration = u64_at(request, "duration_ms");
            let success = bool_at(request, "success");
            recent_children.push(info_row(
                &format!("ov-req-{idx}"),
                p,
                &format!("{time} · {model}"),
                &format!(
                    "HTTP {status} · {} · {channel} · {outcome} · {}",
                    format_ms(duration as f64),
                    if success { "成功" } else { "失败" }
                ),
            ));
        }
        if recent_children.is_empty() {
            recent_children.push(
                Label::new("暂无上游请求记录")
                    .id("ov-req-empty")
                    .text_size(px(12.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            );
        }
        let recent_card = card(p, "ov-recent", "最近上游请求", None, recent_children);

        let mut usage_children: Vec<AnyElement> = Vec::new();
        usage_children.push(info_row(
            "ov-usage-total",
            p,
            "累计 Token 总量",
            &format_int(tokens_total),
        ));
        usage_children.push(info_row(
            "ov-usage-split",
            p,
            "输入 / 输出",
            &format!(
                "{} / {}",
                format_int(tokens_input),
                format_int(tokens_output)
            ),
        ));
        usage_children.push(info_row(
            "ov-usage-cache",
            p,
            "缓存 / 推理",
            &format!(
                "{} / {}",
                format_int(tokens_cached),
                format_int(tokens_reasoning)
            ),
        ));
        usage_children.push(info_row(
            "ov-usage-hour",
            p,
            "近 1 小时 Token",
            &format_int(hour_tokens),
        ));
        let mut usage_models: Vec<(String, u64)> = value_at(data, "usage.last_hour.models")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .map(|(key, value)| (key.clone(), u64_at(value, "total_tokens")))
                    .collect()
            })
            .unwrap_or_default();
        usage_models.sort_by(|a, b| b.1.cmp(&a.1));
        for (idx, (name, total)) in usage_models.iter().take(10).enumerate() {
            usage_children.push(info_row(
                &format!("ov-usage-model-{idx}"),
                p,
                name,
                &format!("{} Token", format_int(*total)),
            ));
        }
        let usage_card = card(p, "ov-usage", "Token 用量", None, usage_children);

        let lists = h_flex()
            .id("ov-lists")
            .w_full()
            .gap_4()
            .items_start()
            .child(
                v_flex()
                    .id("ov-lists-left")
                    .flex_1()
                    .gap_4()
                    .child(models_card)
                    .child(recent_card),
            )
            .child(
                v_flex()
                    .id("ov-lists-right")
                    .flex_1()
                    .gap_4()
                    .child(usage_card),
            );

        v_flex()
            .id("page-overview")
            .w_full()
            .gap_4()
            .child(kpi_block)
            .child(resources_card)
            .child(lists)
            .into_any_element()
    }

    pub(super) fn diagnostics_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let mut blocks: Vec<AnyElement> = Vec::new();

        let mut route_children: Vec<AnyElement> = Vec::new();
        if let Some(data) = self.debug_data.as_ref() {
            if let Some(models) = data.get("models").and_then(Value::as_array) {
                for (idx, model) in models.iter().take(80).enumerate() {
                    let id = text_at(model, "model");
                    let native = text_at(model, "native_protocol");
                    let available_zen = bool_at(model, "available_zen");
                    let available_go = bool_at(model, "available_go");
                    let tier = text_at(model, "tier");
                    let channel = text_at(model, "channel");
                    let error = text_at(model, "route_error");
                    let status = if !error.is_empty() {
                        format!("异常：{}", truncate_text(&error, 80))
                    } else if tier.is_empty() {
                        "自动路由".to_string()
                    } else {
                        format!("Tier: {tier}")
                    };
                    let meta = if channel.is_empty() {
                        status
                    } else {
                        format!("{channel} · {status}")
                    };
                    let row = h_flex()
                        .id(format!("diag-model-{idx}"))
                        .w_full()
                        .gap_3()
                        .items_center()
                        .py(px(4.))
                        .child(
                            Label::new(truncate_text(&id, 40))
                                .id(format!("diag-model-id-{idx}"))
                                .w(px(240.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg),
                        )
                        .child(
                            Label::new(nonempty(&native, "—"))
                                .id(format!("diag-model-native-{idx}"))
                                .w(px(90.))
                                .text_size(px(11.))
                                .text_color(p.muted_fg),
                        )
                        .child(pill(
                            p,
                            &format!("diag-zen-{idx}"),
                            if available_zen { "Zen" } else { "Zen —" },
                            if available_zen { p.success } else { p.muted_fg },
                        ))
                        .child(pill(
                            p,
                            &format!("diag-go-{idx}"),
                            if available_go { "Go" } else { "Go —" },
                            if available_go { p.success } else { p.muted_fg },
                        ))
                        .child(
                            Label::new(meta)
                                .id(format!("diag-model-meta-{idx}"))
                                .flex_1()
                                .text_size(px(11.))
                                .text_color(p.muted_fg),
                        );
                    route_children.push(row.into_any_element());
                }
            }
        }
        if route_children.is_empty() {
            route_children.push(
                Label::new("暂无路由诊断数据")
                    .id("diag-models-empty")
                    .text_size(px(13.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            );
        }
        blocks.push(card(
            p,
            "diag-routes",
            "模型路由诊断",
            Some("显示每个模型的原生协议、Zen/Go 可用性与当前路由状态（最多 80 条）。"),
            route_children,
        ));

        let mut node_children: Vec<AnyElement> = Vec::new();
        if let Some(data) = self.debug_data.as_ref() {
            if let Some(keys) = data.get("keys").and_then(Value::as_object) {
                for (tier, list) in keys {
                    let items: Vec<String> = list
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .map(|item| {
                                    format!(
                                        "{} · {}",
                                        text_at(item, "id"),
                                        text_at(item, "display")
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    node_children.push(info_row(
                        &format!("diag-tier-{tier}"),
                        p,
                        &format!("Key Tier {tier} ({})", items.len()),
                        &if items.is_empty() {
                            "未配置".to_string()
                        } else {
                            items.join("；")
                        },
                    ));
                }
            }
            if let Some(relays) = data.get("relays").and_then(Value::as_array) {
                let text = relays
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" · ");
                node_children.push(info_row(
                    "diag-relays",
                    p,
                    "可用代理节点",
                    &nonempty(&text, "无"),
                ));
            }
            if let Some(catalog) = data.get("catalog") {
                node_children.push(info_row(
                    "diag-catalog",
                    p,
                    "模型目录",
                    &format!(
                        "Zen {} · Go {} · 对外 {} · 来源 {}",
                        catalog.get("zen").and_then(Value::as_u64).unwrap_or(0),
                        catalog.get("go").and_then(Value::as_u64).unwrap_or(0),
                        catalog.get("exposed").and_then(Value::as_u64).unwrap_or(0),
                        catalog
                            .get("cache_source")
                            .and_then(Value::as_str)
                            .unwrap_or("—")
                    ),
                ));
            }
            if let Some(last) = data.get("last_inference").filter(|value| !value.is_null()) {
                node_children.push(info_row(
                    "diag-last",
                    p,
                    "上次调试推理",
                    &format!(
                        "HTTP {} · {} · {}",
                        u64_at(last, "http_status"),
                        format_ms(u64_at(last, "duration_ms") as f64),
                        nonempty(&text_at(last, "request_id"), "—")
                    ),
                ));
            }
        }
        if node_children.is_empty() {
            node_children.push(
                Label::new("暂无 Key 与节点信息")
                    .id("diag-nodes-empty")
                    .text_size(px(13.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            );
        }
        blocks.push(card(
            p,
            "diag-nodes",
            "Key、代理节点与上次推理",
            None,
            node_children,
        ));

        let mut debug_children: Vec<AnyElement> = Vec::new();
        let protocols = [
            ("chat", "Chat"),
            ("responses", "Responses"),
            ("anthropic", "Anthropic"),
        ];
        let mut proto_buttons: Vec<AnyElement> = Vec::new();
        for (value, label) in protocols {
            let mut button = Button::new(format!("diag-proto-{value}"))
                .compact()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.debug_protocol = value.to_string();
                    cx.notify();
                }));
            if self.debug_protocol == value {
                button = button.primary();
            } else {
                button = button.ghost();
            }
            proto_buttons.push(button.into_any_element());
        }
        debug_children.push(
            h_flex()
                .id("diag-proto-row")
                .gap_2()
                .children(proto_buttons)
                .into_any_element(),
        );
        debug_children.push(
            Label::new("模型")
                .id("diag-model-caption")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
        );
        debug_children.push(
            Input::new(&self.debug_model_input)
                .id("diag-model-input")
                .w_full()
                .into_any_element(),
        );
        debug_children.push(
            Label::new("提示词")
                .id("diag-prompt-caption")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
        );
        debug_children.push(
            Textarea::new(&self.debug_prompt_input)
                .h(px(110.))
                .w_full()
                .into_any_element(),
        );
        debug_children.push(
            h_flex()
                .id("diag-actions")
                .gap_2()
                .child(
                    Button::new("diag-run")
                        .primary()
                        .compact()
                        .label("发送调试推理")
                        .on_click(cx.listener(|this, _, _, cx| this.run_debug(cx))),
                )
                .into_any_element(),
        );
        if let Some(result) = self.debug_result.as_ref() {
            let ok = bool_at(result, "ok");
            debug_children.push(
                h_flex()
                    .id("diag-result-head")
                    .gap_2()
                    .items_center()
                    .child(pill(
                        p,
                        "diag-result-state",
                        if ok { "成功" } else { "失败" },
                        if ok { p.success } else { p.danger },
                    ))
                    .child(
                        Label::new(format!(
                            "HTTP {} · {} · {}",
                            u64_at(result, "http_status"),
                            format_ms(u64_at(result, "duration_ms") as f64),
                            nonempty(&text_at(result, "request_id"), "—")
                        ))
                        .id("diag-result-meta")
                        .text_size(px(12.))
                        .text_color(p.muted_fg),
                    )
                    .into_any_element(),
            );
            let route = result
                .get("route")
                .map(|route| {
                    let mut parts: Vec<String> = Vec::new();
                    let tier = text_at(route, "tier");
                    if !tier.is_empty() {
                        parts.push(format!("tier {tier}"));
                    }
                    let native = text_at(route, "native_protocol");
                    if !native.is_empty() {
                        parts.push(native);
                    }
                    let channel = text_at(route, "channel");
                    if !channel.is_empty() {
                        parts.push(channel);
                    }
                    if bool_at(route, "anonymous") {
                        parts.push("匿名".to_string());
                    }
                    let key_id = text_at(route, "key_id");
                    if !key_id.is_empty() {
                        parts.push(format!("key {key_id}"));
                    }
                    let route_error = text_at(route, "route_error");
                    if !route_error.is_empty() {
                        parts.push(route_error);
                    }
                    if parts.is_empty() {
                        "—".to_string()
                    } else {
                        parts.join(" · ")
                    }
                })
                .unwrap_or_else(|| "—".to_string());
            let key_test = text_at(result, "key_test");
            let selected_key = result
                .get("selected_key")
                .map(|key| text_at(key, "display"))
                .unwrap_or_default();
            let key_text = match (key_test.is_empty(), selected_key.is_empty()) {
                (false, false) => format!("{key_test} · {selected_key}"),
                (false, true) => key_test,
                (true, false) => selected_key,
                (true, true) => "—".to_string(),
            };
            let relay_test = nonempty(&text_at(result, "relay_test"), "—");
            debug_children.push(
                Label::new(format!(
                    "路由：{route} · Key：{key_text} · Relay：{relay_test}"
                ))
                .id("diag-result-route")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
            );
            let response = result
                .get("response")
                .map(pretty)
                .unwrap_or_else(|| "null".to_string());
            debug_children.push(code_block(
                p,
                "diag-result-response",
                &truncate_text(&response, 6000),
            ));
        }
        blocks.push(card(
            p,
            "diag-inference",
            "调试推理",
            Some("调试请求会通过本地 Gateway 实际调用所选模型；流式关闭，仅用于连通性验证。"),
            debug_children,
        ));

        let mut log_children: Vec<AnyElement> = Vec::new();
        let levels = [
            ("", "全部"),
            ("info", "INFO"),
            ("warn", "WARN"),
            ("error", "ERROR"),
            ("debug", "DEBUG"),
        ];
        let mut level_buttons: Vec<AnyElement> = Vec::new();
        for (value, label) in levels {
            let id = if value.is_empty() { "all" } else { value };
            let mut button = Button::new(format!("diag-level-{id}"))
                .compact()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.log_level = value.to_string();
                    cx.notify();
                }));
            if self.log_level == value {
                button = button.primary();
            } else {
                button = button.ghost();
            }
            level_buttons.push(button.into_any_element());
        }
        log_children.push(
            h_flex()
                .id("diag-log-filters")
                .w_full()
                .gap_2()
                .items_center()
                .flex_wrap()
                .child(
                    Input::new(&self.log_search_input)
                        .id("diag-log-search")
                        .w(px(260.)),
                )
                .children(level_buttons)
                .child(
                    Button::new("diag-log-refresh")
                        .secondary()
                        .compact()
                        .label("刷新日志")
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_logs(cx))),
                )
                .into_any_element(),
        );
        let search = self.log_search_input.read(cx).value().to_lowercase();
        let mut log_rows: Vec<AnyElement> = Vec::new();
        if let Some(data) = self.logs.as_ref() {
            if let Some(events) = data.get("events").and_then(Value::as_array) {
                for (idx, event) in events.iter().rev().enumerate() {
                    let level = text_at(event, "level");
                    if !self.log_level.is_empty() && !level.eq_ignore_ascii_case(&self.log_level) {
                        continue;
                    }
                    let message = text_at(event, "message");
                    let fields_text = value_at(event, "fields")
                        .and_then(Value::as_object)
                        .map(|map| {
                            map.iter()
                                .map(|(key, value)| {
                                    format!(
                                        "{key}={}",
                                        value
                                            .as_str()
                                            .map(|text| text.to_string())
                                            .unwrap_or_else(|| value.to_string())
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_default();
                    if !search.is_empty()
                        && !message.to_lowercase().contains(&search)
                        && !fields_text.to_lowercase().contains(&search)
                    {
                        continue;
                    }
                    let time = short_time(&time_at(event, "time"));
                    let color = match level.to_ascii_lowercase().as_str() {
                        "error" => p.danger,
                        "warn" | "warning" => p.warning,
                        "info" => p.success,
                        _ => p.muted_fg,
                    };
                    let mut message_lines: Vec<AnyElement> = vec![
                        Label::new(truncate_text(&message, 400))
                            .id(format!("diag-log-msg-{idx}"))
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(p.fg)
                            .into_any_element(),
                    ];
                    if !fields_text.is_empty() {
                        message_lines.push(
                            Label::new(truncate_text(&fields_text, 240))
                                .id(format!("diag-log-fields-{idx}"))
                                .flex_1()
                                .text_size(px(11.))
                                .text_color(p.muted_fg)
                                .into_any_element(),
                        );
                    }
                    let row = h_flex()
                        .id(format!("diag-log-row-{idx}"))
                        .w_full()
                        .gap_3()
                        .items_start()
                        .py(px(4.))
                        .child(
                            Label::new(format!("#{} · {time}", u64_at(event, "seq")))
                                .id(format!("diag-log-time-{idx}"))
                                .w(px(170.))
                                .text_size(px(11.))
                                .text_color(p.muted_fg),
                        )
                        .child(pill(
                            p,
                            &format!("diag-log-level-{idx}"),
                            if level.is_empty() {
                                "log"
                            } else {
                                level.as_str()
                            },
                            color,
                        ))
                        .child(
                            v_flex()
                                .id(format!("diag-log-body-{idx}"))
                                .flex_1()
                                .gap_1()
                                .children(message_lines),
                        );
                    log_rows.push(row.into_any_element());
                    if log_rows.len() >= 120 {
                        break;
                    }
                }
            }
        }
        if log_rows.is_empty() {
            log_children.push(
                Label::new("暂无匹配的日志")
                    .id("diag-log-empty")
                    .text_size(px(13.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            );
        } else {
            log_children.extend(log_rows);
        }
        blocks.push(card(
            p,
            "diag-logs",
            "实时日志",
            Some("显示最近 120 条匹配日志；日志来自 /api/logs。"),
            log_children,
        ));

        v_flex()
            .id("page-diagnostics")
            .w_full()
            .gap_4()
            .children(blocks)
            .into_any_element()
    }

    pub(super) fn access_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let Some(config) = self.config_data.as_ref() else {
            let empty = vec![
                Label::new("加载配置后显示访问地址与调用示例。")
                    .id("access-empty-label")
                    .text_size(px(13.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            ];
            return v_flex()
                .id("page-access")
                .w_full()
                .gap_4()
                .child(card(p, "access-empty", "接入", None, empty))
                .into_any_element();
        };
        let api_listen = value_at(config, "effective.listen")
            .and_then(Value::as_str)
            .or_else(|| config.get("listen").and_then(Value::as_str))
            .unwrap_or("127.0.0.1:18080");
        let webui_listen = value_at(config, "effective.webui_listen")
            .and_then(Value::as_str)
            .or_else(|| value_at(config, "webui.listen").and_then(Value::as_str))
            .unwrap_or("127.0.0.1:18081");
        let webui_enabled = value_at(config, "effective.webui_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let anonymous = config
            .get("anonymous")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let go_oauth = value_at(config, "oauth.go")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let zen_oauth = value_at(config, "oauth.zen")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let base = public_base_url(api_listen);
        let webui_url = public_base_url(webui_listen);

        let access_children = vec![
            info_row("access-base", p, "Gateway API 地址", &base),
            info_row("access-listen", p, "Gateway 监听", api_listen),
            info_row(
                "access-webui",
                p,
                "管理控制台",
                &format!(
                    "{} · {}",
                    webui_url,
                    if webui_enabled {
                        "已启用"
                    } else {
                        "已禁用"
                    }
                ),
            ),
            info_row(
                "access-anonymous",
                p,
                "匿名访问",
                if anonymous { "已启用" } else { "已关闭" },
            ),
            info_row(
                "access-oauth",
                p,
                "OAuth 连接",
                &format!(
                    "Go {} · Zen {}",
                    if go_oauth { "已连接" } else { "未连接" },
                    if zen_oauth { "已连接" } else { "未连接" }
                ),
            ),
            Label::new("调用 Gateway 前请在“API Keys”页创建并启用本地 Key。")
                .id("access-note")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
        ];

        let chat_url = format!("{base}/v1/chat/completions");
        let responses_url = format!("{base}/v1/responses");
        let messages_url = format!("{base}/v1/messages");
        let chat_snippet = concat!(
            "curl -sS __URL__ \\\n",
            "  -H \"Authorization: Bearer YOUR_SERVER_KEY\" \\\n",
            "  -H \"Content-Type: application/json\" \\\n",
            "  -d '{\"model\":\"deepseek-v4.1-flash\",\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}'"
        )
        .replace("__URL__", &chat_url);
        let responses_snippet = concat!(
            "curl -sS __URL__ \\\n",
            "  -H \"Authorization: Bearer YOUR_SERVER_KEY\" \\\n",
            "  -H \"Content-Type: application/json\" \\\n",
            "  -d '{\"model\":\"deepseek-v4.1-flash\",\"input\":\"用一句话介绍你自己\"}'"
        )
        .replace("__URL__", &responses_url);
        let messages_snippet = concat!(
            "curl -sS __URL__ \\\n",
            "  -H \"x-api-key: YOUR_SERVER_KEY\" \\\n",
            "  -H \"anthropic-version: 2023-06-01\" \\\n",
            "  -H \"Content-Type: application/json\" \\\n",
            "  -d '{\"model\":\"deepseek-v4.1-flash\",\"max_tokens\":256,\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}'"
        )
        .replace("__URL__", &messages_url);

        v_flex()
            .id("page-access")
            .w_full()
            .gap_4()
            .child(card(
                p,
                "access-overview",
                "管理入口",
                Some("管理员通过桌面控制台访问管理 API；客户端通过 Gateway 地址调用推理接口。"),
                access_children,
            ))
            .child(self.snippet_card(
                p,
                "access-chat",
                "Chat Completions 示例",
                Some("POST /v1/chat/completions"),
                &chat_snippet,
                cx,
            ))
            .child(self.snippet_card(
                p,
                "access-responses",
                "Responses 示例",
                Some("POST /v1/responses"),
                &responses_snippet,
                cx,
            ))
            .child(self.snippet_card(
                p,
                "access-messages",
                "Anthropic Messages 示例",
                Some("POST /v1/messages"),
                &messages_snippet,
                cx,
            ))
            .into_any_element()
    }

    fn snippet_card(
        &self,
        p: Palette,
        id: &str,
        title: &str,
        subtitle: Option<&str>,
        snippet: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = snippet.to_string();
        let copy = text.clone();
        let children = vec![
            code_block(p, id, &text),
            h_flex()
                .id(format!("{id}-actions"))
                .gap_2()
                .child(
                    Button::new(format!("{id}-copy"))
                        .secondary()
                        .compact()
                        .label("复制 cURL")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                        })),
                )
                .into_any_element(),
        ];
        card(p, id, title, subtitle, children)
    }

    pub(super) fn api_keys_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let mut blocks: Vec<AnyElement> = Vec::new();

        let create_children = vec![
            Label::new("名称")
                .id("keys-name-caption")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
            Input::new(&self.key_name_input)
                .id("keys-name-input")
                .w_full()
                .into_any_element(),
            Label::new("自定义 Key（可选，16–256 位；留空自动生成）")
                .id("keys-value-caption")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
            Input::new(&self.key_value_input)
                .id("keys-value-input")
                .w_full()
                .into_any_element(),
            h_flex()
                .id("keys-create-actions")
                .gap_2()
                .child(
                    Button::new("keys-create")
                        .primary()
                        .compact()
                        .label("创建 API Key")
                        .on_click(cx.listener(|this, _, window, cx| this.create_key(window, cx))),
                )
                .into_any_element(),
        ];
        blocks.push(card(
            p,
            "keys-create",
            "创建本地 API Key",
            Some("客户端使用该 Key 访问 Gateway；创建后可在列表中启用、禁用、重命名或删除。"),
            create_children,
        ));

        if let Some(new_key) = self.new_key.as_ref() {
            let raw = new_key.clone();
            let copy = raw.clone();
            let new_children = vec![
                code_block(p, "keys-new-code", &raw),
                h_flex()
                    .id("keys-new-actions")
                    .gap_2()
                    .children(vec![
                        Button::new("keys-new-copy")
                            .secondary()
                            .compact()
                            .label("复制 Key")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                            }))
                            .into_any_element(),
                        Button::new("keys-new-dismiss")
                            .ghost()
                            .compact()
                            .label("我已保存")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.new_key = None;
                                cx.notify();
                            }))
                            .into_any_element(),
                    ])
                    .into_any_element(),
            ];
            blocks.push(card(
                p,
                "keys-new",
                "新 API Key（仅显示一次）",
                Some("请立即复制保存；关闭后无法再次查看完整 Key。"),
                new_children,
            ));
        }

        if let Some(target) = self.rename_target.as_ref() {
            let target_id = target.clone();
            let rename_children = vec![
                Label::new(format!("正在重命名：{target_id}"))
                    .id("keys-rename-caption")
                    .text_size(px(12.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
                Input::new(&self.key_rename_input)
                    .id("keys-rename-input")
                    .w_full()
                    .into_any_element(),
                h_flex()
                    .id("keys-rename-actions")
                    .gap_2()
                    .children(vec![
                        Button::new("keys-rename-save")
                            .primary()
                            .compact()
                            .label("保存名称")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.save_rename(window, cx)),
                            )
                            .into_any_element(),
                        Button::new("keys-rename-cancel")
                            .ghost()
                            .compact()
                            .label("取消")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.rename_target = None;
                                cx.notify();
                            }))
                            .into_any_element(),
                    ])
                    .into_any_element(),
            ];
            blocks.push(card(
                p,
                "keys-rename",
                "重命名 API Key",
                None,
                rename_children,
            ));
        }

        let list_children: Vec<AnyElement> = match self.keys.as_ref() {
            None => vec![
                Label::new("加载 API Keys 后显示。")
                    .id("keys-empty-label")
                    .text_size(px(13.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            ],
            Some(value) => {
                let mut rows: Vec<AnyElement> = Vec::new();
                if let Some(items) = value.get("keys").and_then(Value::as_array) {
                    for (idx, item) in items.iter().enumerate() {
                        let id = text_at(item, "id");
                        let name = text_at(item, "name");
                        let display = text_at(item, "display");
                        let enabled = bool_at(item, "enabled");
                        let created_at = short_time(&time_at(item, "created_at"));
                        let requests_hour = u64_at(item, "usage.last_hour.requests");
                        let requests_total = u64_at(item, "usage.lifetime.requests");
                        let tokens_total = u64_at(item, "usage.lifetime.total_tokens");
                        let confirming = self.confirm_delete.as_deref() == Some(id.as_str());
                        let id_toggle = id.clone();
                        let id_rename = id.clone();
                        let name_rename = name.clone();
                        let id_delete = id.clone();
                        let mut buttons: Vec<AnyElement> = Vec::new();
                        buttons.push(
                            Button::new(format!("key-toggle-{idx}"))
                                .secondary()
                                .compact()
                                .label(if enabled { "禁用" } else { "启用" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_key(&id_toggle, !enabled, cx)
                                }))
                                .into_any_element(),
                        );
                        buttons.push(
                            Button::new(format!("key-rename-btn-{idx}"))
                                .ghost()
                                .compact()
                                .label("重命名")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_rename(&id_rename, &name_rename, window, cx)
                                }))
                                .into_any_element(),
                        );
                        let mut delete_button = Button::new(format!("key-delete-{idx}"))
                            .compact()
                            .label(if confirming { "确认删除" } else { "删除" });
                        delete_button = if confirming {
                            delete_button.danger()
                        } else {
                            delete_button.ghost()
                        };
                        buttons.push(
                            delete_button
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_key_clicked(&id_delete, cx)
                                }))
                                .into_any_element(),
                        );
                        if confirming {
                            buttons.push(
                                Button::new(format!("key-cancel-del-{idx}"))
                                    .ghost()
                                    .compact()
                                    .label("取消")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_delete = None;
                                        cx.notify();
                                    }))
                                    .into_any_element(),
                            );
                        }
                        let title = if name.is_empty() {
                            format!("Key #{idx}")
                        } else {
                            name
                        };
                        rows.push(
                            v_flex()
                                .id(format!("key-card-{idx}"))
                                .w_full()
                                .gap_2()
                                .p_4()
                                .bg(p.card)
                                .border_1()
                                .border_color(p.border)
                                .rounded(px(12.))
                                .child(
                                    h_flex()
                                        .id(format!("key-head-{idx}"))
                                        .w_full()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Label::new(title)
                                                .id(format!("key-name-{idx}"))
                                                .text_size(px(15.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(p.fg),
                                        )
                                        .child(pill(
                                            p,
                                            &format!("key-state-{idx}"),
                                            if enabled { "已启用" } else { "已禁用" },
                                            if enabled { p.success } else { p.warning },
                                        ))
                                        .child(div().id(format!("key-spacer-{idx}")).flex_1())
                                        .children(buttons),
                                )
                                .child(
                                    Label::new(format!(
                                        "显示值：{} · 创建时间：{}",
                                        nonempty(&display, "—"),
                                        created_at
                                    ))
                                    .id(format!("key-meta-{idx}"))
                                    .text_size(px(11.))
                                    .text_color(p.muted_fg),
                                )
                                .child(
                                    Label::new(format!(
                                        "近 1 小时请求 {} · 累计请求 {} · 累计 Token {}",
                                        format_int(requests_hour),
                                        format_int(requests_total),
                                        format_int(tokens_total)
                                    ))
                                    .id(format!("key-usage-{idx}"))
                                    .text_size(px(12.))
                                    .text_color(p.fg),
                                )
                                .into_any_element(),
                        );
                    }
                }
                if rows.is_empty() {
                    rows.push(
                        Label::new("尚无本地 API Key，请在上方创建。")
                            .id("keys-empty-label")
                            .text_size(px(13.))
                            .text_color(p.muted_fg)
                            .into_any_element(),
                    );
                }
                rows
            }
        };
        blocks.push(card(p, "keys-list", "已有 API Keys", None, list_children));

        v_flex()
            .id("page-keys")
            .w_full()
            .gap_4()
            .children(blocks)
            .into_any_element()
    }

    pub(super) fn quotas_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let mut blocks: Vec<AnyElement> = Vec::new();

        let mut top_children: Vec<AnyElement> = Vec::new();
        if let Some(data) = self.quotas.as_ref() {
            let note = text_at(data, "note");
            let source = text_at(data, "source");
            top_children.push(
                Label::new(format!(
                    "额度来源：{} · 刷新间隔 {} 秒",
                    nonempty(&source, "—"),
                    u64_at(data, "cache_seconds")
                ))
                .id("quotas-meta")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
            );
            if !note.is_empty() {
                top_children.push(
                    Label::new(note)
                        .id("quotas-note")
                        .text_size(px(12.))
                        .text_color(p.muted_fg)
                        .into_any_element(),
                );
            }
        } else {
            top_children.push(
                Label::new("加载额度信息后显示。")
                    .id("quotas-empty")
                    .text_size(px(12.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            );
        }
        top_children.push(
            h_flex()
                .id("quotas-actions")
                .gap_2()
                .children(vec![
                    Button::new("quotas-refresh")
                        .secondary()
                        .compact()
                        .label("刷新额度")
                        .on_click(cx.listener(|this, _, _, cx| this.load_quotas(cx)))
                        .into_any_element(),
                    Button::new("quotas-probe")
                        .primary()
                        .compact()
                        .label("刷新目录 / 探测额度")
                        .on_click(cx.listener(|this, _, _, cx| this.probe_models(cx)))
                        .into_any_element(),
                ])
                .into_any_element(),
        );
        blocks.push(card(
            p,
            "quotas-top",
            "模型与额度",
            Some("Go 套餐额度与免费模型可用性状态。"),
            top_children,
        ));

        if let Some(data) = self.quotas.as_ref() {
            let accounts = data
                .get("accounts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if accounts.is_empty() {
                blocks.push(card(
                    p,
                    "quotas-accounts-empty",
                    "Go 套餐额度",
                    None,
                    vec![
                        Label::new("尚未配置 Go Key 或 Go OAuth；请在配置中心或账户页添加。")
                            .id("quotas-no-accounts")
                            .text_size(px(13.))
                            .text_color(p.muted_fg)
                            .into_any_element(),
                    ],
                ));
            } else {
                for (idx, account) in accounts.iter().enumerate() {
                    let display = text_at(account, "display");
                    let account_id = text_at(account, "id");
                    let status = text_at(account, "status");
                    let error = text_at(account, "error");
                    let checked = short_time(&time_at(account, "checked_at"));
                    let fetched = short_time(&time_at(account, "fetched_at"));
                    let status_color = match status.as_str() {
                        "ok" => p.success,
                        "error" => p.danger,
                        _ => p.warning,
                    };
                    let mut account_children: Vec<AnyElement> = Vec::new();
                    account_children.push(
                        h_flex()
                            .id(format!("quota-acc-head-{idx}"))
                            .gap_2()
                            .items_center()
                            .child(pill(
                                p,
                                &format!("quota-acc-status-{idx}"),
                                if status.is_empty() {
                                    "未知"
                                } else {
                                    status.as_str()
                                },
                                status_color,
                            ))
                            .child(
                                Label::new(format!("检查：{checked} · 获取：{fetched}"))
                                    .id(format!("quota-acc-time-{idx}"))
                                    .text_size(px(11.))
                                    .text_color(p.muted_fg),
                            )
                            .into_any_element(),
                    );
                    if !error.is_empty() {
                        account_children.push(
                            Label::new(format!("错误：{}", truncate_text(&error, 300)))
                                .id(format!("quota-acc-error-{idx}"))
                                .text_size(px(12.))
                                .text_color(p.danger)
                                .into_any_element(),
                        );
                    }
                    let windows = account.get("windows");
                    let mut any_window = false;
                    for (window_id, window_label) in [
                        ("rolling", "5 小时窗口"),
                        ("weekly", "每周窗口"),
                        ("monthly", "每月窗口"),
                    ] {
                        if let Some(window) = windows.and_then(|w| w.get(window_id)) {
                            any_window = true;
                            let remaining = number_at(window, "remaining_percent");
                            let used = number_at(window, "used_percent");
                            let resets = short_time(&time_at(window, "resets_at"));
                            let window_status = text_at(window, "status");
                            let reset_text = if resets == "—" {
                                "重置时间未知".to_string()
                            } else {
                                format!("重置于 {resets}")
                            };
                            let value = format!(
                                "剩余 {:.0}% · 已用 {:.0}% · {}{}",
                                remaining,
                                used,
                                if window_status == "rate-limited" {
                                    "已限额 · "
                                } else {
                                    ""
                                },
                                reset_text
                            );
                            account_children.push(info_row(
                                &format!("quota-acc-{idx}-{window_id}"),
                                p,
                                window_label,
                                &value,
                            ));
                        }
                    }
                    if !any_window {
                        account_children.push(
                            Label::new("当前没有可用额度窗口数据")
                                .id(format!("quota-acc-nowin-{idx}"))
                                .text_size(px(12.))
                                .text_color(p.muted_fg)
                                .into_any_element(),
                        );
                    }
                    let title = if display.is_empty() {
                        format!("Go 账号 #{idx}")
                    } else {
                        display
                    };
                    let subtitle = nonempty(&account_id, "");
                    blocks.push(card(
                        p,
                        &format!("quota-acc-{idx}"),
                        &title,
                        if subtitle.is_empty() {
                            None
                        } else {
                            Some(subtitle.as_str())
                        },
                        account_children,
                    ));
                }
            }

            let models = data
                .get("models")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut model_children: Vec<AnyElement> = Vec::new();
            if models.is_empty() {
                model_children.push(
                    Label::new("当前没有可查询额度的模型")
                        .id("quotas-models-empty")
                        .text_size(px(12.))
                        .text_color(p.muted_fg)
                        .into_any_element(),
                );
            } else {
                model_children.push(
                    Label::new(format!("共 {} 个模型（显示前 80 个）", models.len()))
                        .id("quotas-models-count")
                        .text_size(px(12.))
                        .text_color(p.muted_fg)
                        .into_any_element(),
                );
                for (idx, model) in models.iter().take(80).enumerate() {
                    model_children.push(
                        h_flex()
                            .id(format!("quotas-model-{idx}"))
                            .w_full()
                            .gap_3()
                            .items_center()
                            .child(
                                Label::new(truncate_text(&text_at(model, "id"), 48))
                                    .id(format!("quotas-model-id-{idx}"))
                                    .flex_1()
                                    .text_size(px(12.))
                                    .text_color(p.fg),
                            )
                            .child(
                                Label::new(nonempty(&text_at(model, "protocol"), "—"))
                                    .id(format!("quotas-model-proto-{idx}"))
                                    .w(px(100.))
                                    .text_size(px(11.))
                                    .text_color(p.muted_fg),
                            )
                            .into_any_element(),
                    );
                }
            }
            blocks.push(card(
                p,
                "quotas-models",
                "可查询额度的模型",
                None,
                model_children,
            ));
        }

        let mut avail_children: Vec<AnyElement> = Vec::new();
        if let Some(data) = self.availability.as_ref() {
            if let Some(catalog) = data.get("models") {
                avail_children.push(
                    Label::new(format!(
                        "目录：Zen {} · Go {} · 对外 {} · 来源 {} · {}",
                        catalog.get("zen").and_then(Value::as_u64).unwrap_or(0),
                        catalog.get("go").and_then(Value::as_u64).unwrap_or(0),
                        catalog.get("exposed").and_then(Value::as_u64).unwrap_or(0),
                        catalog
                            .get("cache_source")
                            .and_then(Value::as_str)
                            .unwrap_or("—"),
                        if catalog
                            .get("stale")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            "缓存"
                        } else {
                            "实时"
                        }
                    ))
                    .id("avail-catalog")
                    .text_size(px(12.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
                );
            }
            let items = data
                .get("availability")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                avail_children.push(
                    Label::new("暂无模型可用性记录")
                        .id("avail-empty")
                        .text_size(px(13.))
                        .text_color(p.muted_fg)
                        .into_any_element(),
                );
            } else {
                avail_children.push(
                    Label::new(format!("共 {} 条记录（显示前 120 条）", items.len()))
                        .id("avail-count")
                        .text_size(px(12.))
                        .text_color(p.muted_fg)
                        .into_any_element(),
                );
                for (idx, item) in items.iter().take(120).enumerate() {
                    let model = text_at(item, "model");
                    let disabled = bool_at(item, "disabled");
                    let manual = bool_at(item, "manual");
                    let channel = text_at(item, "channel");
                    let reason = text_at(item, "reason");
                    let effort = text_at(item, "auto_effort.effort");
                    let checked = short_time(&time_at(item, "checked_at"));
                    let next = short_time(&time_at(item, "next_check"));
                    let source = if reason.is_empty() {
                        if effort.is_empty() {
                            "自动探测".to_string()
                        } else {
                            format!("自动探测（{effort}）")
                        }
                    } else {
                        reason
                    };
                    let detail = format!(
                        "{}{source} · 检查 {checked} · 下次 {next}",
                        if channel.is_empty() {
                            String::new()
                        } else {
                            format!("{channel} · ")
                        }
                    );
                    let mut row = h_flex()
                        .id(format!("avail-row-{idx}"))
                        .w_full()
                        .gap_2()
                        .items_center()
                        .py(px(3.))
                        .child(
                            Label::new(truncate_text(&model, 40))
                                .id(format!("avail-model-{idx}"))
                                .w(px(240.))
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg),
                        )
                        .child(pill(
                            p,
                            &format!("avail-state-{idx}"),
                            if disabled { "已禁用" } else { "已启用" },
                            if disabled { p.warning } else { p.success },
                        ))
                        .child(pill(
                            p,
                            &format!("avail-mode-{idx}"),
                            if manual { "手动" } else { "自动" },
                            if manual { p.warning } else { p.muted_fg },
                        ))
                        .child(
                            Label::new(truncate_text(&detail, 120))
                                .id(format!("avail-detail-{idx}"))
                                .flex_1()
                                .text_size(px(11.))
                                .text_color(p.muted_fg),
                        );
                    if disabled {
                        let model_clone = model.clone();
                        row = row.child(
                            Button::new(format!("avail-restore-{idx}"))
                                .compact()
                                .ghost()
                                .label("恢复启用")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.restore_model(&model_clone, cx)
                                })),
                        );
                    }
                    let manual_clone = model.clone();
                    row = row.child(
                        Button::new(format!("avail-manual-{idx}"))
                            .compact()
                            .ghost()
                            .label(if manual {
                                "切回自动"
                            } else {
                                "切为手动"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_model_manual(&manual_clone, !manual, cx)
                            })),
                    );
                    avail_children.push(row.into_any_element());
                }
            }
        } else {
            avail_children.push(
                Label::new("暂无可用性数据")
                    .id("avail-empty")
                    .text_size(px(13.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            );
        }
        blocks.push(card(
            p,
            "quotas-avail",
            "免费模型可用性",
            Some("恢复启用会调用 /api/models/restore；手动/自动切换会调用 /api/models/manual。"),
            avail_children,
        ));

        v_flex()
            .id("page-quotas")
            .w_full()
            .gap_4()
            .children(blocks)
            .into_any_element()
    }

    pub(super) fn rotation_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let mut blocks: Vec<AnyElement> = Vec::new();

        if let Some(snapshot) = self.rotation.as_ref() {
            let persistence_error = text_at(snapshot, "persistence_error");
            if !persistence_error.is_empty() {
                blocks.push(card(
                    p,
                    "rotation-warning",
                    "轮转状态未持久化",
                    None,
                    vec![
                        Label::new(persistence_error)
                            .id("rotation-warning-text")
                            .text_size(px(12.))
                            .text_color(p.danger)
                            .into_any_element(),
                    ],
                ));
            }
            let groups = snapshot
                .get("groups")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for (gidx, group) in groups.iter().enumerate() {
                let group_id = text_at(group, "id");
                let alias = text_at(group, "alias");
                let current = text_at(group, "current");
                let generation = u64_at(group, "generation");
                let order = group
                    .get("order")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let available = group
                    .get("available")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let paused = group
                    .get("paused")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut children: Vec<AnyElement> = Vec::new();
                children.push(
                    Label::new(format!(
                        "当前模型：{} · generation {generation}",
                        nonempty(&current, "—")
                    ))
                    .id(format!("rotation-current-{gidx}"))
                    .text_size(px(12.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
                );
                if order.is_empty() {
                    children.push(
                        Label::new("等待 Go 模型目录；当前没有可轮转模型。")
                            .id(format!("rotation-empty-{gidx}"))
                            .text_size(px(12.))
                            .text_color(p.muted_fg)
                            .into_any_element(),
                    );
                }
                for (midx, model_value) in order.iter().enumerate() {
                    let Some(model) = model_value.as_str() else {
                        continue;
                    };
                    let is_current = model == current;
                    let unavailable = available.get(model).and_then(Value::as_bool) == Some(false);
                    let paused_until = paused.get(model).map(time_value).unwrap_or_default();
                    let state_text = if !paused_until.is_empty() {
                        format!("暂停至 {}", short_time(&paused_until))
                    } else if unavailable {
                        "暂不可用".to_string()
                    } else {
                        "可用".to_string()
                    };
                    let state_color = if !paused_until.is_empty() || unavailable {
                        p.warning
                    } else {
                        p.success
                    };
                    let mut row = h_flex()
                        .id(format!("rotation-row-{gidx}-{midx}"))
                        .w_full()
                        .gap_2()
                        .items_center()
                        .py(px(3.))
                        .child(
                            Label::new(format!("{}.", midx + 1))
                                .id(format!("rotation-index-{gidx}-{midx}"))
                                .w(px(28.))
                                .text_size(px(11.))
                                .text_color(p.muted_fg),
                        )
                        .child(
                            Label::new(model.to_string())
                                .id(format!("rotation-model-{gidx}-{midx}"))
                                .flex_1()
                                .text_size(px(12.))
                                .text_color(p.fg),
                        )
                        .child(pill(
                            p,
                            &format!("rotation-state-{gidx}-{midx}"),
                            &state_text,
                            state_color,
                        ));
                    if is_current {
                        row = row.child(pill(
                            p,
                            &format!("rotation-current-pill-{gidx}-{midx}"),
                            "当前",
                            p.primary,
                        ));
                    } else {
                        let group_arg = group_id.clone();
                        let model_arg = model.to_string();
                        row = row.child(
                            Button::new(format!("rotation-select-{gidx}-{midx}"))
                                .compact()
                                .ghost()
                                .label("设为当前")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_rotation(&group_arg, &model_arg, window, cx)
                                })),
                        );
                    }
                    children.push(row.into_any_element());
                }
                let switches = group
                    .get("switches")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for (sidx, switch) in switches.iter().rev().take(6).enumerate() {
                    children.push(info_row(
                        &format!("rotation-switch-{gidx}-{sidx}"),
                        p,
                        &short_time(&time_at(switch, "time")),
                        &format!(
                            "{} → {} · {}",
                            text_at(switch, "from"),
                            text_at(switch, "to"),
                            text_at(switch, "reason")
                        ),
                    ));
                }
                let title = if alias.is_empty() {
                    format!("模型轮转 · {group_id}")
                } else {
                    format!("模型轮转 · {group_id} ({alias})")
                };
                blocks.push(card(
                    p,
                    &format!("rotation-group-{gidx}"),
                    &title,
                    None,
                    children,
                ));
            }

            let attempts = snapshot
                .get("attempts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut attempt_children: Vec<AnyElement> = Vec::new();
            if attempts.is_empty() {
                attempt_children.push(
                    Label::new("调用分组别名后显示最近尝试记录")
                        .id("rotation-attempts-empty")
                        .text_size(px(12.))
                        .text_color(p.muted_fg)
                        .into_any_element(),
                );
            }
            for (aidx, attempt) in attempts.iter().rev().take(40).enumerate() {
                attempt_children.push(info_row(
                    &format!("rotation-attempt-{aidx}"),
                    p,
                    &format!(
                        "{} · {}",
                        short_time(&time_at(attempt, "time")),
                        text_at(attempt, "request")
                    ),
                    &format!(
                        "{} · {} · {} 次 · {}",
                        text_at(attempt, "model"),
                        text_at(attempt, "outcome"),
                        u64_at(attempt, "number"),
                        text_at(attempt, "alias")
                    ),
                ));
            }
            blocks.push(card(
                p,
                "rotation-attempts",
                "最近尝试",
                None,
                attempt_children,
            ));
        } else {
            blocks.push(card(
                p,
                "rotation-empty-card",
                "模型轮转",
                None,
                vec![
                    Label::new("加载轮转状态后显示。")
                        .id("rotation-loading")
                        .text_size(px(13.))
                        .text_color(p.muted_fg)
                        .into_any_element(),
                ],
            ));
        }

        let json_children = vec![
            Label::new(
                "直接编辑轮转配置（PUT /api/rotation 只接受 sota、sweet、first_output_seconds）。",
            )
            .id("rotation-editor-note")
            .text_size(px(12.))
            .text_color(p.muted_fg)
            .into_any_element(),
            Textarea::new(&self.rotation_text)
                .h(px(240.))
                .w_full()
                .into_any_element(),
            h_flex()
                .id("rotation-editor-actions")
                .gap_2()
                .children(vec![
                    Button::new("rotation-save")
                        .primary()
                        .compact()
                        .label("保存轮转配置")
                        .on_click(cx.listener(|this, _, window, cx| this.save_rotation(window, cx)))
                        .into_any_element(),
                    Button::new("rotation-reload")
                        .ghost()
                        .compact()
                        .label("重新载入")
                        .on_click(cx.listener(|this, _, window, cx| this.load_rotation(window, cx)))
                        .into_any_element(),
                ])
                .into_any_element(),
        ];
        blocks.push(card(
            p,
            "rotation-editor",
            "轮转配置 JSON",
            None,
            json_children,
        ));

        v_flex()
            .id("page-rotation")
            .w_full()
            .gap_4()
            .children(blocks)
            .into_any_element()
    }

    pub(super) fn config_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let mut blocks: Vec<AnyElement> = Vec::new();
        let mut children: Vec<AnyElement> = Vec::new();
        if let Some(config) = self.config_data.as_ref() {
            let listen = nonempty(&text_at(config, "effective.listen"), "—");
            let webui_listen = nonempty(&text_at(config, "effective.webui_listen"), "—");
            children.push(info_row("config-listen", p, "生效监听", &listen));
            children.push(info_row("config-webui", p, "管理监听", &webui_listen));
            if let Some(fields) = config
                .get("restart_required_fields")
                .and_then(Value::as_array)
            {
                if !fields.is_empty() {
                    let names = fields
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ");
                    children.push(info_row("config-restart", p, "需重启生效字段", &names));
                }
            }
        } else {
            children.push(
                Label::new("加载配置后显示。")
                    .id("config-loading")
                    .text_size(px(12.))
                    .text_color(p.muted_fg)
                    .into_any_element(),
            );
        }
        children.push(
            Label::new("密钥在视图中显示为掩码条目（id/display）；保存时按 id 保留原值。")
                .id("config-secret-note")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
        );
        children.push(
            Textarea::new(&self.config_text)
                .h(px(540.))
                .w_full()
                .into_any_element(),
        );
        children.push(
            h_flex()
                .id("config-actions")
                .gap_2()
                .flex_wrap()
                .children(vec![
                    Button::new("config-save")
                        .primary()
                        .compact()
                        .label("保存配置")
                        .on_click(cx.listener(|this, _, window, cx| this.save_config(window, cx)))
                        .into_any_element(),
                    Button::new("config-reload")
                        .secondary()
                        .compact()
                        .label("从磁盘重新载入")
                        .on_click(cx.listener(|this, _, window, cx| this.reload_config(window, cx)))
                        .into_any_element(),
                    Button::new("config-proxy-check")
                        .ghost()
                        .compact()
                        .label("检查代理")
                        .on_click(cx.listener(|this, _, _, cx| this.check_proxies(cx)))
                        .into_any_element(),
                ])
                .into_any_element(),
        );
        blocks.push(card(
            p,
            "config-editor",
            "配置中心",
            Some("保存后立即写入配置；标记为需重启的字段请重启网关。"),
            children,
        ));
        if let Some(result) = self.proxy_result.as_ref() {
            let text = truncate_text(&pretty(result), 6000);
            blocks.push(card(
                p,
                "config-proxy-result",
                "代理检查结果",
                None,
                vec![code_block(p, "config-proxy-result-code", &text)],
            ));
        }
        v_flex()
            .id("page-config")
            .w_full()
            .gap_4()
            .children(blocks)
            .into_any_element()
    }

    pub(super) fn account_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(Theme::global(cx));
        let mut blocks: Vec<AnyElement> = Vec::new();
        let current_user = self
            .config_data
            .as_ref()
            .map(|config| text_at(config, "webui.username"))
            .unwrap_or_default();
        let account_children = vec![
            Label::new(format!(
                "当前管理员用户名：{}",
                nonempty(&current_user, "—")
            ))
            .id("account-current")
            .text_size(px(12.))
            .text_color(p.muted_fg)
            .into_any_element(),
            Label::new("用户名（留空则不修改）")
                .id("account-user-caption")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
            Input::new(&self.account_user_input)
                .id("account-user-input")
                .w_full()
                .into_any_element(),
            Label::new("新密码（至少 10 位；留空则不修改）")
                .id("account-password-caption")
                .text_size(px(12.))
                .text_color(p.muted_fg)
                .into_any_element(),
            Input::new(&self.account_password_input)
                .id("account-password-input")
                .w_full()
                .into_any_element(),
            Button::new("account-save")
                .primary()
                .compact()
                .label("保存管理凭据")
                .on_click(cx.listener(|this, _, window, cx| this.save_account(window, cx)))
                .into_any_element(),
        ];
        blocks.push(card(
            p,
            "account-credentials",
            "管理员登录凭据",
            Some("修改后下次登录使用新的用户名或密码。"),
            account_children,
        ));
        blocks.push(self.oauth_card(
            "go",
            "Go OAuth 订阅",
            "连接 Go 订阅账号后使用官方 Go 推理路由与套餐额度。",
            cx,
        ));
        blocks.push(self.oauth_card(
            "zen",
            "Zen OAuth (PAYG)",
            "启用后走 Zen OAuth 的请求按 PAYG 消耗 credits。",
            cx,
        ));
        v_flex()
            .id("page-account")
            .w_full()
            .gap_4()
            .children(blocks)
            .into_any_element()
    }

    fn oauth_card(
        &self,
        provider: &str,
        title: &str,
        subtitle: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = palette(Theme::global(cx));
        let status = self.oauth.as_ref().and_then(|oauth| oauth.get(provider));
        let connected = status
            .and_then(|value| value.get("connected"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let email = status
            .map(|value| text_at(value, "email"))
            .unwrap_or_default();
        let account_id = status
            .map(|value| text_at(value, "account_id"))
            .unwrap_or_default();
        let organization_id = status
            .map(|value| text_at(value, "organization_id"))
            .unwrap_or_default();
        let expires_at = status
            .map(|value| time_at(value, "expires_at"))
            .unwrap_or_default();
        let routes = status
            .and_then(|value| value.get("routes"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let mut children: Vec<AnyElement> = Vec::new();
        children.push(
            h_flex()
                .id(format!("oauth-{provider}-state-row"))
                .gap_2()
                .items_center()
                .child(pill(
                    p,
                    &format!("oauth-{provider}-state"),
                    if connected { "已连接" } else { "未连接" },
                    if connected { p.success } else { p.warning },
                ))
                .child(
                    Label::new(format!("状态来源 /api/{provider}/auth"))
                        .id(format!("oauth-{provider}-source"))
                        .text_size(px(11.))
                        .text_color(p.muted_fg),
                )
                .into_any_element(),
        );
        if connected {
            if !email.is_empty() {
                children.push(info_row(
                    &format!("oauth-{provider}-email"),
                    p,
                    "账号",
                    &email,
                ));
            }
            if !account_id.is_empty() {
                children.push(info_row(
                    &format!("oauth-{provider}-account"),
                    p,
                    "Account ID",
                    &account_id,
                ));
            }
            if !organization_id.is_empty() {
                children.push(info_row(
                    &format!("oauth-{provider}-org"),
                    p,
                    "Organization ID",
                    &organization_id,
                ));
            }
            children.push(info_row(
                &format!("oauth-{provider}-routes"),
                p,
                "已发现路由",
                &format!("{routes} 个"),
            ));
            if !expires_at.is_empty() {
                children.push(info_row(
                    &format!("oauth-{provider}-expires"),
                    p,
                    "令牌过期时间",
                    &short_time(&expires_at),
                ));
            }
        }

        let pending = self
            .oauth_pending
            .as_ref()
            .filter(|pending| pending.provider == provider)
            .cloned();
        if let Some(pending) = pending {
            let expires_text = if pending.expires_at.is_empty() {
                "—".to_string()
            } else {
                short_time(&pending.expires_at)
            };
            children.push(
                div()
                    .id(format!("oauth-{provider}-pending-box"))
                    .w_full()
                    .p_3()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(p.warning)
                    .bg(p.bg)
                    .child(
                        v_flex()
                            .id(format!("oauth-{provider}-pending-col"))
                            .gap_2()
                            .child(
                                Label::new(format!(
                                    "验证码：{}",
                                    nonempty(&pending.user_code, "—")
                                ))
                                .id(format!("oauth-{provider}-code"))
                                .text_size(px(16.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.fg),
                            )
                            .child(
                                Label::new(format!(
                                    "授权地址：{}",
                                    nonempty(&pending.verification_uri, "—")
                                ))
                                .id(format!("oauth-{provider}-uri"))
                                .text_size(px(12.))
                                .text_color(p.muted_fg),
                            )
                            .child(
                                Label::new(format!("有效期至：{expires_text}"))
                                    .id(format!("oauth-{provider}-expires-at"))
                                    .text_size(px(12.))
                                    .text_color(p.muted_fg),
                            ),
                    )
                    .into_any_element(),
            );
        }

        let mut buttons: Vec<AnyElement> = Vec::new();
        let start_provider = provider.to_string();
        buttons.push(
            Button::new(format!("oauth-{provider}-start"))
                .primary()
                .compact()
                .label(if connected {
                    "重新登录"
                } else {
                    "开始 OAuth 登录"
                })
                .on_click(cx.listener(move |this, _, _, cx| this.oauth_start(&start_provider, cx)))
                .into_any_element(),
        );
        buttons.push(
            Button::new(format!("oauth-{provider}-refresh"))
                .secondary()
                .compact()
                .label("刷新状态")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.load_oauth(cx);
                }))
                .into_any_element(),
        );
        if connected {
            let confirming = self.oauth_confirm_disconnect.as_deref() == Some(provider);
            let disconnect_provider = provider.to_string();
            let mut disconnect_button = Button::new(format!("oauth-{provider}-disconnect"))
                .compact()
                .label(if confirming {
                    "确认断开"
                } else {
                    "断开连接"
                });
            disconnect_button = if confirming {
                disconnect_button.danger()
            } else {
                disconnect_button.ghost()
            };
            buttons.push(
                disconnect_button
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.oauth_disconnect_clicked(&disconnect_provider, cx)
                    }))
                    .into_any_element(),
            );
        }
        if let Some(pending) = self
            .oauth_pending
            .as_ref()
            .filter(|pending| pending.provider == provider)
        {
            if !pending.verification_uri.is_empty() {
                let open_uri = pending.verification_uri.clone();
                buttons.push(
                    Button::new(format!("oauth-{provider}-open"))
                        .secondary()
                        .compact()
                        .label("打开授权页")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !open_in_browser(&open_uri) {
                                this.set_notice("无法自动打开浏览器，请复制授权链接手动打开", true);
                                cx.notify();
                            }
                        }))
                        .into_any_element(),
                );
                let copy_uri = pending.verification_uri.clone();
                buttons.push(
                    Button::new(format!("oauth-{provider}-copy"))
                        .ghost()
                        .compact()
                        .label("复制授权链接")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_uri.clone()));
                        }))
                        .into_any_element(),
                );
            }
            let poll_provider = provider.to_string();
            buttons.push(
                Button::new(format!("oauth-{provider}-poll"))
                    .primary()
                    .compact()
                    .label("检查授权结果")
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.oauth_poll(&poll_provider, cx)),
                    )
                    .into_any_element(),
            );
            let cancel_provider = provider.to_string();
            buttons.push(
                Button::new(format!("oauth-{provider}-cancel"))
                    .ghost()
                    .compact()
                    .label("取消本次登录")
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.oauth_cancel(&cancel_provider, cx)),
                    )
                    .into_any_element(),
            );
        }
        children.push(
            h_flex()
                .id(format!("oauth-{provider}-actions"))
                .gap_2()
                .flex_wrap()
                .children(buttons)
                .into_any_element(),
        );
        card(
            p,
            &format!("oauth-{provider}-card"),
            title,
            Some(subtitle),
            children,
        )
    }

    fn refresh_logs(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        match client.get("/api/logs") {
            Ok(value) => self.logs = Some(value),
            Err(err) => self.fail(err),
        }
        cx.notify();
    }

    fn run_debug(&mut self, cx: &mut Context<Self>) {
        let model = self.debug_model_input.read(cx).value().trim().to_string();
        let prompt = self.debug_prompt_input.read(cx).value().to_string();
        if model.is_empty() {
            self.set_notice("请输入模型 ID", true);
            cx.notify();
            return;
        }
        if prompt.trim().is_empty() {
            self.set_notice("请输入提示词", true);
            cx.notify();
            return;
        }
        let protocol = self.debug_protocol.clone();
        let request = match protocol.as_str() {
            "responses" => json!({ "model": model, "input": prompt }),
            "anthropic" => json!({
                "model": model,
                "max_tokens": 512,
                "messages": [{ "role": "user", "content": prompt }]
            }),
            _ => json!({
                "model": model,
                "messages": [{ "role": "user", "content": prompt }]
            }),
        };
        let body = json!({
            "protocol": protocol,
            "request": request,
            "key": { "mode": "auto" }
        });
        let Some(client) = self.client() else {
            return;
        };
        match client.post("/api/debug/inference", &body) {
            Ok(value) => {
                let ok = bool_at(&value, "ok");
                let status = u64_at(&value, "http_status");
                if ok {
                    self.set_notice("调试推理成功", false);
                } else {
                    self.set_notice(format!("调试推理完成（HTTP {status}）"), true);
                }
                self.debug_result = Some(value);
            }
            Err(err) => self.fail(err),
        }
        cx.notify();
    }
}
