//! Gemini 専用の OAuth と MCP。同意済みの資格情報を他の経路では受け付けない。

mod authorization;
mod store;
#[cfg(test)]
mod tests;
mod token;

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Form, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tower_http::cors::{Any, CorsLayer};
use url::Url;

use store::{init, lookup, transaction};

const MCP: &str = "/gemini-mcp/mcp";
const PRM: &str = "/.well-known/oauth-protected-resource/gemini-mcp/mcp";
const OAUTH: &str = "/gemini-mcp/oauth";
const SCOPES: [&str; 3] = ["mcp", "ACCESS_VIEW_MANAGE_MCP_CONTENT", "offline_access"];
const GRANTS: [&str; 2] = ["authorization_code", "refresh_token"];
const METHODS: [&str; 2] = ["client_secret_post", "client_secret_basic"];
type Params = HashMap<String, String>;
type Provider = Arc<Config>;

struct Config {
    db: PathBuf,
    approval_digest: String,
    origin: String,
    resource: String,
    issuer: String,
}

struct Args {
    root: PathBuf,
    origin: Option<String>,
    port: u16,
    revoke_all: bool,
}

fn parse(args: &[String]) -> Result<Args> {
    let mut root = None;
    let mut origin = None;
    let mut port = 8767;
    let mut revoke_all = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let mut value = || {
            inline
                .or_else(|| args.next())
                .context("Gemini 引数の値がありません")
        };
        match key {
            "--state-root" => root = Some(PathBuf::from(value()?)),
            "--public-origin" => origin = Some(value()?.to_owned()),
            "--port" => port = value()?.parse::<u16>()?,
            "--revoke-all" if inline.is_none() => revoke_all = true,
            _ => bail!("Gemini の起動引数が不正です"),
        }
    }
    let root = root.context("--state-root が必要です")?;
    ensure!(
        root.is_absolute() && port != 0,
        "Gemini の状態ディレクトリまたはポートが不正です"
    );
    Ok(Args {
        root,
        origin,
        port,
        revoke_all,
    })
}

pub fn audit_path(args: &[String]) -> Result<PathBuf> {
    Ok(parse(args)?.root.join("gemini-audit.jsonl"))
}

fn setting(name: &str) -> Option<String> {
    // プロセス全体に .env の資格情報を展開しない。
    std::env::var(name)
        .ok()
        .or_else(|| {
            dotenvy::from_path_iter(".env")
                .ok()?
                .filter_map(Result::ok)
                .filter_map(|(key, value)| (key == name).then_some(value))
                .last()
        })
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn normalize_origin(input: &str) -> Result<String> {
    let input = input.trim();
    let value = input.strip_suffix('/').unwrap_or(input);
    let authority = value
        .strip_prefix("https://")
        .context("公開 HTTPS origin が必要です")?;
    ensure!(
        authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b)),
        "公開 origin が不正です"
    );
    let url = Url::parse(value)?;
    ensure!(
        url.host_str().is_some() && url.port() != Some(0),
        "公開 origin が不正です"
    );
    Ok(url.origin().ascii_serialization())
}

fn public_origin(explicit: Option<String>) -> Result<String> {
    let origin = explicit
        .or_else(|| setting("HOME_MCP_PUBLIC_ORIGIN"))
        .or_else(|| {
            setting("HOME_MCP_DDNS_HOST").map(|s| {
                if s.contains("://") {
                    s
                } else {
                    format!("https://{s}")
                }
            })
        })
        .context("Gemini の公開 HTTPS origin が未設定です")?;
    normalize_origin(&origin)
}

fn validate_db(path: &Path) -> Result<()> {
    let meta = match path.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    ensure!(meta.is_file(), "OAuth DB のパスが不正です");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "OAuth DB のリンクは使えません"
        );
    }
    Ok(())
}

pub fn router(args: &[String], mcp: Router) -> Result<(SocketAddr, Router)> {
    let args = parse(args)?;
    let dir = args.root.join("secrets");
    let approval = crate::bearer::read_secret_file(&dir.join("approval.secret"), true)?;
    let db = dir.join("oauth.sqlite3");
    validate_db(&db)?;
    if args.revoke_all {
        init(&db, true)?;
        std::process::exit(0);
    }
    let origin = public_origin(args.origin)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(args.root.join("gemini-audit.jsonl"))
        .context("Gemini の監査先に書き込めません")?;
    let app = build(db, &approval, origin, mcp)?;
    Ok((SocketAddr::from(([127, 0, 0, 1], args.port)), app))
}

fn build(db: PathBuf, approval: &str, origin: String, mcp: Router) -> Result<Router> {
    init(&db, false)?;
    let config = Arc::new(Config {
        db,
        approval_digest: digest(approval),
        resource: format!("{origin}{MCP}"),
        issuer: format!("{origin}{OAUTH}"),
        origin,
    });
    let cors = |method| {
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods([method, Method::OPTIONS])
            .allow_headers([
                header::CONTENT_TYPE,
                header::HeaderName::from_static("mcp-protocol-version"),
            ])
    };
    let oauth = Router::new()
        .route("/gemini-mcp/oauth/register", post(register))
        .route("/gemini-mcp/oauth/token", post(exchange))
        .route("/gemini-mcp/oauth/revoke", post(revoke))
        .layer(cors(Method::POST))
        .merge(
            Router::new()
                .route(
                    "/.well-known/oauth-authorization-server/gemini-mcp/oauth",
                    get(metadata),
                )
                .route(
                    "/gemini-mcp/oauth/.well-known/oauth-authorization-server",
                    get(metadata),
                )
                .layer(cors(Method::GET)),
        )
        .route(
            "/gemini-mcp/oauth/authorize",
            get(authorize).post(authorize),
        )
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .route(
            "/gemini-mcp/oauth/consent",
            get(consent)
                .post(approve)
                .layer(DefaultBodyLimit::max(4096)),
        )
        .route(PRM, get(resource))
        .route(
            "/gemini-mcp/mcp/.well-known/oauth-protected-resource",
            get(resource),
        )
        .route(
            "/gemini-mcp/.well-known/oauth-protected-resource",
            get(resource),
        )
        .with_state(config.clone());
    let protected = mcp.layer(middleware::from_fn_with_state(config, authenticate));
    Ok(oauth
        .nest(MCP, protected)
        .layer(middleware::from_fn(no_store)))
}

async fn resource(State(p): State<Provider>) -> Json<Value> {
    Json(
        json!({"resource":p.resource,"authorization_servers":[p.issuer],
        "bearer_methods_supported":["header"],"scopes_supported":SCOPES}),
    )
}

async fn metadata(State(p): State<Provider>) -> Json<Value> {
    let base = &p.issuer;
    Json(
        json!({"issuer":base,"authorization_endpoint":format!("{base}/authorize"),
        "token_endpoint":format!("{base}/token"), "registration_endpoint":format!("{base}/register"),
        "revocation_endpoint":format!("{base}/revoke"),"response_types_supported":["code"],
        "scopes_supported":SCOPES,"grant_types_supported":GRANTS,
        "token_endpoint_auth_methods_supported":METHODS,
        "revocation_endpoint_auth_methods_supported":METHODS,
        "code_challenge_methods_supported":["S256"]}),
    )
}

async fn no_store(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("no-referrer"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn single(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

async fn authenticate(State(p): State<Provider>, mut req: Request, next: Next) -> Response {
    let key = single(req.headers(), header::AUTHORIZATION)
        .and_then(|h| h.strip_prefix("Bearer "))
        .filter(|s| !s.is_empty())
        .map(digest);
    let valid = if let Some(key) = key {
        let state = p.clone();
        tokio::task::spawn_blocking(move || {
            transaction(&state.db, |db| {
                Ok(lookup(db, "access", &key)?.is_some_and(|(record, _)| {
                    record["resource"] == state.resource && valid_scopes(&record["scopes"])
                }))
            })
        })
        .await
    } else {
        Ok(Ok(false))
    };
    match valid {
        Ok(Ok(true)) => {
            req.headers_mut().remove(header::AUTHORIZATION);
            next.run(req).await
        }
        Ok(Ok(false)) => {
            crate::bearer::drain_rejected(req).await;
            (
                StatusCode::UNAUTHORIZED,
                [(
                    header::WWW_AUTHENTICATE,
                    format!(
                        "Bearer resource_metadata=\"{}{PRM}\", scope=\"mcp\"",
                        p.origin
                    ),
                )],
                "Unauthorized",
            )
                .into_response()
        }
        _ => failure(),
    }
}

async fn dispatch(
    p: Provider,
    operation: impl FnOnce(&Config, &Connection) -> Result<Response> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(move || transaction(&p.db, |db| operation(&p, db))).await {
        Ok(Ok(response)) => response,
        _ => failure(),
    }
}

async fn register(State(p): State<Provider>, body: Bytes) -> Response {
    dispatch(p, move |_, db| authorization::register(db, &body)).await
}
async fn authorize(State(p): State<Provider>, Form(params): Form<Params>) -> Response {
    dispatch(p, move |p, db| authorization::authorize(p, db, &params)).await
}
async fn consent(State(p): State<Provider>, Form(params): Form<Params>) -> Response {
    dispatch(p, move |_, db| authorization::consent(db, &params)).await
}
async fn approve(State(p): State<Provider>, headers: HeaderMap, body: Bytes) -> Response {
    if headers.contains_key(header::ORIGIN) && single(&headers, header::ORIGIN) != Some(&p.origin) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if std::str::from_utf8(&body).is_err() || body.split(|b| *b == b'&').count() > 4 {
        return invalid("invalid_request");
    }
    let mut params = Params::new();
    for (key, value) in url::form_urlencoded::parse(&body).into_owned() {
        if params.insert(key, value).is_some() {
            return invalid("invalid_request");
        }
    }
    dispatch(p, move |p, db| authorization::approve(p, db, &params)).await
}
async fn exchange(
    State(p): State<Provider>,
    headers: HeaderMap,
    Form(params): Form<Params>,
) -> Response {
    dispatch(p, move |p, db| {
        token::handle(p, db, &params, &headers, false)
    })
    .await
}
async fn revoke(
    State(p): State<Provider>,
    headers: HeaderMap,
    Form(params): Form<Params>,
) -> Response {
    dispatch(p, move |p, db| {
        token::handle(p, db, &params, &headers, true)
    })
    .await
}

fn failure() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error":"server_error"})),
    )
        .into_response()
}

fn invalid(code: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error":code}))).into_response()
}

fn digest(value: &str) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(value.as_bytes()) {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        hex.push(DIGITS[usize::from(byte >> 4)] as char);
        hex.push(DIGITS[usize::from(byte & 15)] as char);
    }
    hex
}

fn secret<const N: usize>() -> Result<String> {
    let mut buf = [0; N];
    getrandom::fill(&mut buf).map_err(|_| anyhow::anyhow!("乱数を取得できません"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn valid_scopes(scopes: &Value) -> bool {
    scopes.as_array().is_some_and(|list| {
        list.iter().any(|s| s == SCOPES[0] || s == SCOPES[1])
            && list
                .iter()
                .all(|s| s.as_str().is_some_and(|scope| SCOPES.contains(&scope)))
    })
}

fn matches_secret(value: &str, expected_digest: &str) -> bool {
    digest(value)
        .as_bytes()
        .ct_eq(expected_digest.as_bytes())
        .into()
}
