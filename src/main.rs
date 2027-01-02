use anyhow::{anyhow, bail, Result};
use opencode2api::admin;
use opencode2api::config;
use opencode2api::gateway::RuntimeController;
use opencode2api::oauth;
use opencode2api::telemetry;
use std::sync::Arc;
use std::time::Duration;

struct Args {
    config: String,
    listen: String,
    web_listen: String,
    command: String,
    plan: String,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        config: "config.json".to_string(),
        listen: String::new(),
        web_listen: String::new(),
        command: "serve".to_string(),
        plan: "go".to_string(),
    };
    let mut values = std::env::args().skip(1).peekable();
    while let Some(value) = values.next() {
        match value.as_str() {
            "serve" | "login" | "logout" | "version" => args.command = value,
            "--config" | "-c" => {
                args.config = values
                    .next()
                    .ok_or_else(|| anyhow!("--config needs a path"))?;
            }
            "--listen" => {
                args.listen = values
                    .next()
                    .ok_or_else(|| anyhow!("--listen needs an address"))?;
            }
            "--web-listen" => {
                args.web_listen = values
                    .next()
                    .ok_or_else(|| anyhow!("--web-listen needs an address"))?;
            }
            "--plan" => {
                args.plan = values
                    .next()
                    .ok_or_else(|| anyhow!("--plan needs go or zen"))?;
            }
            "-h" | "--help" => {
                println!(
                    "opencode2api {}\n\nUsage: opencode2api [serve|login|logout|version] [options]\n\nOptions:\n  -c, --config <path>      configuration file (default config.json)\n      --listen <address>   override the API listener\n      --web-listen <addr>  override the WebUI listener\n      --plan <go|zen>      OAuth plan for login",
                    opencode2api::buildinfo::VERSION
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}; use --help"),
        }
    }
    Ok(args)
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("opencode2api: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let args = parse_args()?;
    match args.command.as_str() {
        "version" => {
            println!("opencode2api {}", opencode2api::buildinfo::VERSION);
            Ok(())
        }
        "login" => login(&args).await,
        "logout" => logout(&args),
        _ => serve(&args).await,
    }
}

async fn serve(args: &Args) -> Result<()> {
    let mut cfg = config::load(&args.config)?;
    if !args.listen.is_empty() {
        cfg.listen = args.listen.clone();
    }
    if !args.web_listen.is_empty() {
        cfg.webui.listen = args.web_listen.clone();
    }
    let monitor = telemetry::monitor();
    let logs = telemetry::log_hub(cfg.logging.ring_size.max(1) as usize);
    let log_file = Arc::new(telemetry::LogFile::new());
    let redactor = Arc::new(config::secret_redactor());
    redactor.replace(&cfg);
    let logging = telemetry::init_logging_with(
        &cfg.logging.level,
        redactor.clone(),
        logs.clone(),
        log_file.clone(),
    )?;
    logging.apply(&cfg, &args.config);
    let manager =
        Arc::new(RuntimeController::new(&args.config, cfg.clone(), monitor.clone()).await?);
    manager.attach_logging(logging);
    tokio::spawn({
        let manager = manager.clone();
        async move {
            let _ = manager.refresh_pricing().await;
        }
    });
    let refresh = tokio::spawn({
        let manager = manager.clone();
        let interval = Duration::from_secs(cfg.models.refresh_seconds.max(1) as u64);
        async move {
            loop {
                manager.refresh_catalog().await;
                manager.check_free_models().await;
                tokio::time::sleep(interval).await;
            }
        }
    });
    let api_listener = tokio::net::TcpListener::bind(&cfg.listen).await?;
    tracing::info!(address = %cfg.listen, "api server listening");
    let api = tokio::spawn({
        let app = manager.handler();
        async move { axum::serve(api_listener, app).await }
    });
    let web = if cfg.webui.enabled {
        let server = Arc::new(admin::Server::new(manager.clone(), monitor.clone(), logs));
        let listener = tokio::net::TcpListener::bind(&cfg.webui.listen).await?;
        tracing::info!(address = %cfg.webui.listen, "webui listening");
        Some(tokio::spawn({
            let app = server.handler();
            async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .await
            }
        }))
    } else {
        None
    };
    tokio::select! {
        result = api => {
            result??;
        }
        result = async {
            if let Some(web) = web {
                web.await.map_err(|error| anyhow!(error))??;
            } else {
                std::future::pending::<()>().await;
            }
            Ok::<(), anyhow::Error>(())
        } => {
            result?;
        }
        _ = tokio::signal::ctrl_c() => {}
    }
    refresh.abort();
    manager.shutdown();
    let _ = log_file.close();
    Ok(())
}

async fn login(args: &Args) -> Result<()> {
    let plan = match args.plan.to_ascii_lowercase().as_str() {
        "go" => oauth::Plan::Go,
        "zen" => oauth::Plan::Zen,
        other => bail!("unsupported OAuth plan {other:?}; use go or zen"),
    };
    let mut cfg = config::load(&args.config)?;
    let client = oauth::Client::new(None);
    let device = client.start().await?;
    println!(
        "Open {} and enter code {}",
        device.verification_uri, device.user_code
    );
    let deadline = time::OffsetDateTime::now_utc() + time::Duration::seconds(600);
    let token = loop {
        if time::OffsetDateTime::now_utc() > deadline {
            bail!("OpenCode authorization timed out");
        }
        tokio::time::sleep(device.interval).await;
        match client.poll(&device.device_code).await {
            Ok(token) => break token,
            Err(error) => {
                let message = error.to_string();
                if message.contains("awaiting approval") || message.contains("slow down") {
                    continue;
                }
                return Err(error);
            }
        }
    };
    let (user, _organizations) = client.identify(&token).await?;
    let credential = oauth::Credential {
        access_token: token.access_token.clone(),
        refresh_token: token.refresh_token.clone(),
        expires_at: token.expires_at,
        account_id: user.id,
        email: user.email,
        organization_id: token.organization_id,
        organization_name: String::new(),
    };
    let routes = client.discover_for_plan(&credential, plan).await?;
    let connection = oauth::connection_from_credential(credential, routes, String::new());
    match plan {
        oauth::Plan::Go => cfg.go_oauth = Some(connection),
        oauth::Plan::Zen => cfg.zen_oauth = Some(connection),
    }
    config::save_atomic(&args.config, &cfg)?;
    println!("saved OpenCode {} OAuth connection", plan.as_str());
    let _ = Duration::ZERO;
    Ok(())
}

fn logout(args: &Args) -> Result<()> {
    let mut cfg = config::load(&args.config)?;
    cfg.go_oauth = None;
    cfg.zen_oauth = None;
    config::save_atomic(&args.config, &cfg)?;
    println!("removed saved OAuth connections");
    Ok(())
}
