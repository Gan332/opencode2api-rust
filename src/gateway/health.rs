//! Readiness reporting for the gateway.

use super::*;

pub fn health_payload(gateway: &Gateway) -> (StatusCode, Value) {
    let cfg = &gateway.cfg;
    let has_zen = !cfg.zen_keys.is_empty() || cfg.zen_oauth.is_some();
    let has_go = !cfg.go_keys.is_empty() || cfg.go_oauth.is_some();
    let (routes, snapshot) = gateway
        .catalog
        .available_models(has_zen, has_go, cfg.anonymous);
    let zen_keys = if cfg.zen_oauth.is_some() {
        1
    } else {
        cfg.zen_keys.len()
    };
    let go_keys = if cfg.go_oauth.is_some() {
        1
    } else {
        cfg.go_keys.len()
    };
    let (proxy_total, proxy_healthy) = gateway.transports.health_counts();
    let stale_after = (cfg.models.refresh_seconds.max(1) * 2).max(60);
    let now = OffsetDateTime::now_utc();
    let mut issues: Vec<String> = Vec::new();
    if cfg
        .go_oauth
        .as_ref()
        .map(|c| c.needs_login)
        .unwrap_or(false)
    {
        issues.push("go_oauth_authorization_required".into());
    }
    if cfg
        .zen_oauth
        .as_ref()
        .map(|c| c.needs_login)
        .unwrap_or(false)
    {
        issues.push("zen_oauth_authorization_required".into());
    }
    let mut model_status = "ready".to_string();
    let mut last_refresh: Option<String> = None;
    match snapshot.updated_at {
        None => {
            model_status = "pending".into();
            issues.push("model_catalog_pending".into());
        }
        Some(updated) => {
            last_refresh = updated
                .format(&time::format_description::well_known::Rfc3339)
                .ok();
            if snapshot.exposed == 0 {
                model_status = "empty".into();
                issues.push("model_catalog_empty".into());
            } else if snapshot.stale || (now - updated).whole_seconds() > stale_after {
                model_status = "stale".into();
                issues.push("model_catalog_stale".into());
            }
        }
    }
    if zen_keys + go_keys == 0 && !cfg.anonymous {
        issues.push("no_upstream_keys".into());
    }
    let warp_snapshot = gateway.warp.as_ref().map(|pool| pool.snapshot());
    let warp_active = warp_snapshot
        .as_ref()
        .map(|value| value.active)
        .unwrap_or(0);
    let warp_blocking = cfg.warp.enabled && warp_active == 0;
    if warp_blocking {
        issues.push("warp_unavailable".into());
    }
    let proxy_blocking =
        proxy_healthy == 0 && (!cfg.warp.enabled || go_keys > 0 || cfg.zen_oauth.is_some());
    if proxy_healthy == 0 {
        issues.push("no_healthy_proxies".into());
    }
    let mut status = if issues.is_empty() { "ok" } else { "degraded" };
    let blocking =
        model_status == "pending" || model_status == "empty" || warp_blocking || proxy_blocking;
    let mut code = StatusCode::OK;
    if blocking {
        code = StatusCode::SERVICE_UNAVAILABLE;
        if model_status == "pending" {
            status = "starting";
        }
    }
    let warp = if cfg.warp.enabled {
        json!({
            "status": if warp_active > 0 { "ready" } else { "unavailable" },
            "stack": cfg.warp.stack,
            "size": warp_snapshot.as_ref().map(|value| value.size).unwrap_or(cfg.warp.pool_size.max(1) as usize),
            "preload": warp_snapshot.as_ref().map(|value| value.preload).unwrap_or(1),
            "active": warp_active,
            "standby": warp_snapshot.as_ref().map(|value| value.standby).unwrap_or(0),
            "cooling": warp_snapshot.as_ref().map(|value| value.cooling).unwrap_or(0),
        })
    } else {
        Value::Null
    };
    let mut body = json!({
        "status": status,
        "ready": !blocking,
        "version": crate::buildinfo::VERSION,
        "models": {
            "status": model_status,
            "total": snapshot.total,
            "exposed": snapshot.exposed,
            "zen": snapshot.zen,
            "go": snapshot.go,
            "stale_after_seconds": stale_after,
            "cache_source": snapshot.cache_source,
            "stale": snapshot.stale,
        },
        "keys": {
            "zen": zen_keys,
            "go": go_keys,
            "total": zen_keys + go_keys,
            "anonymous": cfg.anonymous,
        },
        "proxies": {
            "total": proxy_total,
            "healthy": proxy_healthy,
            "unhealthy": proxy_total.saturating_sub(proxy_healthy),
        },
        "issues": issues,
    });
    if let Some(value) = last_refresh {
        if let Some(models) = body.get_mut("models").and_then(Value::as_object_mut) {
            models.insert("last_refresh".into(), Value::String(value));
        }
    }
    if cfg.warp.enabled {
        if let Some(object) = body.as_object_mut() {
            object.insert("warp".into(), warp);
        }
    }
    let exposed = routes.len();
    let _ = exposed;
    (code, body)
}

pub fn models_payload(gateway: &Gateway) -> Value {
    let cfg = &gateway.cfg;
    let has_zen = !cfg.zen_keys.is_empty() || cfg.zen_oauth.is_some();
    let has_go = !cfg.go_keys.is_empty() || cfg.go_oauth.is_some();
    let (routes, _) = gateway
        .catalog
        .available_models(has_zen, has_go, cfg.anonymous);
    let created = gateway.started.unix_timestamp();
    let levels = ["minimal", "low", "medium", "high", "xhigh", "max"];
    let mut data: Vec<Value> = Vec::new();
    for route in &routes {
        let metadata = gateway.catalog.metadata_for_tier(&route.id, route.tier);
        let endpoints = if route.protocol == Protocol::SystemOne {
            json!(["/v1/systemone"])
        } else {
            json!(["/v1/chat/completions", "/v1/responses", "/v1/messages"])
        };
        let mut entry = json!({
            "id": route.id,
            "object": "model",
            "created": created,
            "owned_by": "opencode",
            "metadata": metadata,
            "native_protocol": route.protocol.as_str(),
            "supported_endpoints": endpoints,
        });
        let Some(object) = entry.as_object_mut() else {
            continue;
        };
        if metadata.context_window > 0 {
            object.insert("context_window".into(), json!(metadata.context_window));
            object.insert("context_length".into(), json!(metadata.context_window));
        }
        if metadata.max_input > 0 {
            object.insert("max_input".into(), json!(metadata.max_input));
        }
        if metadata.max_output > 0 {
            object.insert("max_output".into(), json!(metadata.max_output));
        }
        if metadata.reasoning {
            object.insert("reasoning".into(), Value::Bool(true));
            object.insert("supports_reasoning".into(), Value::Bool(true));
            object.insert("reasoning_efforts".into(), json!(levels));
            object.insert(
                "compat".into(),
                json!({
                    "supportsReasoningEffort": true,
                    "supportedReasoningEfforts": levels,
                }),
            );
            let forced = cfg.forced_effort(&route.id);
            if !forced.is_empty() && forced != "auto" && forced != "none" {
                object.insert("default_reasoning_effort".into(), Value::String(forced));
            }
        }
        if let Some(cost) = metadata.cost.as_ref() {
            let mut map = serde_json::Map::new();
            for (names, value) in [
                (&["input"][..], cost.input),
                (&["output"][..], cost.output),
                (&["cache_read", "cacheRead"][..], cost.cache_read),
                (&["cache_write", "cacheWrite"][..], cost.cache_write),
            ] {
                let Some(value) = value else {
                    continue;
                };
                for name in names {
                    map.insert((*name).to_string(), json!(value));
                }
            }
            object.insert("cost".into(), Value::Object(map));
        }
        if metadata.tool_call {
            object.insert("tool_call".into(), Value::Bool(true));
        }
        if metadata.structured_output {
            object.insert("structured_output".into(), Value::Bool(true));
        }
        data.push(entry);
    }
    if has_go {
        for group in gateway.rotation.snapshot().groups {
            let mut available = false;
            for model in &group.order {
                if let Ok(route) = gateway
                    .catalog
                    .route_for_tier(model, Tier::Go, has_zen, has_go)
                {
                    if route.protocol != Protocol::SystemOne {
                        available = true;
                        break;
                    }
                }
            }
            if !available {
                continue;
            }
            data.push(json!({
                "id": group.alias,
                "object": "model",
                "created": created,
                "owned_by": "opencode-go-rotation",
            }));
        }
    }
    json!({"object": "list", "data": data})
}
