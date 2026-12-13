//! 通常起動は stdio。HTTP は認証方式ごとに独立したプロセスで動かす。
mod android;
mod bearer;
mod commands;
mod fastsh;
mod files;
mod gateway;
mod gemini;
mod git;
mod jobs;
mod network;
mod plan;
mod processes;
mod search;
mod telemetry;
mod worker;
mod x_post;

use anyhow::{Context, Result, bail, ensure};
use rmcp::{
    RoleServer, ServiceExt,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, RwLock},
};

static ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.ancestors()
        .find(|p| p.join("home_mcp_gateway/native_worker.py").is_file())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
});
fn root() -> &'static Path {
    &ROOT
}
fn python() -> PathBuf {
    if let Some(interpreter) = std::env::var_os("LOCAL_CHECK_PYTHON").map(PathBuf::from)
        && interpreter.is_absolute()
        && interpreter.is_file()
    {
        return interpreter;
    }
    root().join(if cfg!(windows) {
        ".venv/Scripts/python.exe"
    } else {
        ".venv/bin/python"
    })
}

type Changes = HashMap<String, Option<String>>;
static CHANGES: LazyLock<RwLock<Changes>> = LazyLock::new(Default::default);
fn changes() -> Changes {
    CHANGES.read().unwrap_or_else(|e| e.into_inner()).clone()
}
fn environment() -> HashMap<String, String> {
    let mut env: HashMap<_, _> = std::env::vars()
        .map(|(key, v)| {
            (
                if cfg!(windows) {
                    key.to_uppercase()
                } else {
                    key
                },
                v,
            )
        })
        .collect();
    for (key, value) in changes() {
        env.remove(&key);
        if let Some(v) = value {
            env.insert(key, v);
        }
    }
    env
}

fn environment_tool(name: &str, args: &Value) -> Result<Value> {
    let key = args["name"].as_str().unwrap_or_default();
    let var = if cfg!(windows) {
        key.to_uppercase()
    } else {
        key.to_owned()
    };
    ensure!(!var.contains(['=', '\0']), "Invalid name");
    if name == "get_environment" {
        return Ok(if key.is_empty() {
            json!({"environment":environment()})
        } else {
            json!({"name":key,"value":environment().get(&var)})
        });
    }
    ensure!(!key.is_empty(), "Invalid name");
    let value = args["value"].as_str();
    ensure!(value.is_none_or(|v| !v.contains('\0')), "Invalid value");
    let mut map = CHANGES.write().unwrap_or_else(|e| e.into_inner());
    let old = map
        .insert(var.clone(), value.map(str::to_owned))
        .unwrap_or_else(|| std::env::var(&var).ok());
    Ok(if let Some(v) = value {
        json!({"name":key,"value":v,"old_value":old})
    } else {
        json!({"name":key,"removed":true,"old_value":old})
    })
}

fn main() -> Result<()> {
    ensure!(
        std::env::var_os("HOME_MCP_PROFILE").is_none_or(|v| v.is_empty()),
        "スコープ付き接続は専用ランチャーが必要です"
    );
    // SAFETY: Tokio とワーカーの起動前の単一スレッドで一度だけ除外する。
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if matches!(name.as_str(), "CONTROL_PLANE_API_KEY" | "OPENAI_ADMIN_KEY")
            || name.ends_with("_RUNTIME_API_KEY")
        {
            unsafe {
                std::env::remove_var(key);
            }
        }
    }
    std::env::set_current_dir(root())?;
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?
        .block_on(async {
            let result = run().await;
            tokio::join!(worker::shutdown(), fastsh::close_all());
            result
        })
}
async fn run() -> Result<()> {
    let mut params = std::env::args().skip(1);
    let mode = params.next().unwrap_or_else(|| "stdio".to_owned());
    let args = params.collect::<Vec<_>>();
    let audit = match mode.as_str() {
        "stdio" if args.is_empty() => {
            let (input, output) = stdio();
            let transport =
                rmcp::transport::async_rw::AsyncRwTransport::<RoleServer, _, _>::new(input, output)
                    .with_max_line_length(128 * 1024 * 1024);
            gateway::Gateway::load(None)?
                .serve(transport)
                .await?
                .waiting()
                .await?;
            return Ok(());
        }
        "http" => bearer::audit_path(&args)?,
        "gemini" => gemini::audit_path(&args)?,
        _ => bail!("起動方法: home-mcp-gateway [stdio|http|gemini]"),
    };
    let gateway = gateway::Gateway::load(Some(audit))?;
    // 外部トンネルの Host は保持される。ループバック限定かつ各経路の認証後だけ
    // SDK に渡す。セッション ID を発行せず、独立した JSON 応答を返す。
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .disable_allowed_hosts()
        .with_max_request_body_bytes(128 * 1024 * 1024);
    let service = StreamableHttpService::new(
        move || Ok(gateway.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let mcp = axum::Router::new().route_service("/", service);
    let (addr, router) = if mode == "http" {
        bearer::router(&args, mcp)?
    } else {
        gemini::router(&args, mcp)?
    };
    ensure!(
        addr.ip().is_loopback(),
        "ループバック以外には接続できません"
    );
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .context("待受開始に失敗しました")?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
