//! Muse / Claude の公開パスと資格情報は MCP のルーターに渡さない。
use std::{
    fs::{self, OpenOptions},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, bail, ensure};
use axum::{
    Router,
    extract::{OriginalUri, Request, State},
    http::{HeaderValue, StatusCode, Uri, header},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
};
use subtle::ConstantTimeEq;

#[cfg(windows)]
mod acl;

const MUSE: &str = "/muse-mcp";
const CLAUDE: &str = "/claude-mcp";
const ALIAS: &str = "/muse-bearer/mcp";

struct Config<'a> {
    dir: &'a Path,
    audit: PathBuf,
    prefix: &'a str,
    alias: bool,
    port: u16,
}

fn parse(args: &[String]) -> Result<Config<'_>> {
    let mut dir = None;
    let mut audit = None;
    let mut prefix = MUSE;
    let mut alias = false;
    let mut port = 8765;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--enable-muse-bearer-only" {
            alias = true;
            continue;
        }
        let (key, value) = match arg.split_once('=') {
            Some(pair) => pair,
            None => (
                arg,
                args.next()
                    .ok_or_else(|| anyhow::anyhow!("引数が不足しています"))?,
            ),
        };
        match key {
            "--secret-dir" => dir = Some(Path::new(value)),
            "--audit" => audit = Some(PathBuf::from(value)),
            "--prefix" => prefix = value,
            "--host" => ensure!(value == "127.0.0.1", "host must be 127.0.0.1"),
            "--port" => {
                port = value
                    .parse::<u16>()
                    .map_err(|_| anyhow::anyhow!("invalid port"))?
            }
            _ => bail!("不明な HTTP 起動引数です"),
        }
    }
    ensure!(port != 0, "invalid port");
    ensure!(matches!(prefix, MUSE | CLAUDE), "invalid_mcp_prefix");
    ensure!(
        !alias || prefix == MUSE,
        "muse_bearer_only_requires_muse_prefix"
    );
    let dir = dir
        .filter(|p| p.is_absolute())
        .ok_or_else(|| anyhow::anyhow!("secret directory must be an absolute path"))?;
    let audit = audit.unwrap_or_else(|| dir.join("muse-full-gateway-audit.jsonl"));
    ensure!(audit.is_absolute(), "audit path must be absolute");
    Ok(Config {
        dir,
        audit,
        prefix,
        alias,
        port,
    })
}

pub fn audit_path(args: &[String]) -> Result<PathBuf> {
    Ok(parse(args)?.audit)
}

fn decode_secret(contents: &[u8], token: bool) -> Result<String> {
    ensure!(
        contents.len() <= 4096 && contents.is_ascii(),
        "invalid_secret_file"
    );
    let value = contents.trim_ascii();
    if token {
        ensure!(
            value.len() >= 32 && value.iter().all(u8::is_ascii_graphic),
            "invalid_token"
        );
    } else {
        ensure!(
            value.len() >= 32 && value.iter().all(u8::is_ascii_hexdigit),
            "invalid_path_secret"
        );
    }
    Ok(String::from_utf8(value.to_vec())?)
}

pub(crate) fn read_secret_file(path: &Path, token: bool) -> Result<String> {
    #[cfg(windows)]
    {
        decode_secret(&acl::read(path)?, token)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, token);
        bail!("Windows ACL の検査が必要です")
    }
}

struct Credentials {
    endpoint: String,
    alias: bool,
    authorization: String,
}

// Windows ではヘッダー受信直後に未読のリクエスト本文を破棄すると、
// 401 / 404 の送信前に TCP がリセットされることがある。小さい本文だけ
// 短い期限で読み捨てる。未認証の内容はパース・実行・記録しない。
pub async fn drain_rejected(request: Request) {
    const LIMIT: usize = 64 * 1024;
    if request.headers().contains_key(header::EXPECT)
        || request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|size| size.to_str().ok()?.parse::<usize>().ok())
            .is_some_and(|n| n > LIMIT)
    {
        return;
    }
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        axum::body::to_bytes(request.into_body(), LIMIT),
    )
    .await;
}

async fn authenticate(
    State(auth): State<Arc<Credentials>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let registered = bool::from(path.as_bytes().ct_eq(auth.endpoint.as_bytes()))
        || (auth.alias && path == ALIAS);
    let mut values = request.headers().get_all(header::AUTHORIZATION).iter();
    let mut response = if !registered {
        drain_rejected(request).await;
        (StatusCode::NOT_FOUND, "not found").into_response()
    } else if !values
        .next()
        .is_some_and(|v| bool::from(v.as_bytes().ct_eq(auth.authorization.as_bytes())))
        || values.next().is_some()
    {
        drain_rejected(request).await;
        (StatusCode::UNAUTHORIZED, "unauthorized").into_response()
    } else {
        request.headers_mut().remove(header::AUTHORIZATION);
        request.extensions_mut().remove::<OriginalUri>();
        *request.uri_mut() = Uri::from_static("/");
        next.run(request).await
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    response
}

fn protected(mcp: Router, prefix: &str, alias: bool, path: &str, token: &str) -> Router {
    let auth = Arc::new(Credentials {
        endpoint: format!("{prefix}/{path}/mcp"),
        alias,
        authorization: format!("Bearer {token}"),
    });
    Router::new()
        .fallback_service(mcp)
        .layer(from_fn_with_state(auth, authenticate))
}

pub fn router(args: &[String], mcp: Router) -> Result<(SocketAddr, Router)> {
    let config = parse(args)?;
    let path = read_secret_file(&config.dir.join("path.secret"), false)?;
    let token = read_secret_file(&config.dir.join("token.secret"), true)?;
    let parent = config
        .audit
        .parent()
        .ok_or_else(|| anyhow::anyhow!("audit_sink_unavailable"))?;
    fs::create_dir_all(parent)
        .and_then(|()| {
            OpenOptions::new()
                .append(true)
                .create(true)
                .open(&config.audit)
        })
        .map_err(|_| anyhow::anyhow!("audit_sink_unavailable"))?;
    Ok((
        SocketAddr::from((Ipv4Addr::LOCALHOST, config.port)),
        protected(mcp, config.prefix, config.alias, &path, &token),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::post};
    use tower::ServiceExt;

    #[test]
    fn invalid_config_fails_before_opening_files() -> Result<()> {
        let dir = std::env::current_dir()?.to_string_lossy().into_owned();
        let mut args = vec!["--secret-dir".into(), dir.clone()];
        assert_eq!(
            audit_path(&args)?,
            Path::new(&dir).join("muse-full-gateway-audit.jsonl")
        );
        for opt in [
            "--host=0.0.0.0",
            "--port=0",
            "--port=65536",
            "--audit=relative",
            "--prefix=/other",
        ] {
            args.push(opt.into());
            assert!(parse(&args).is_err());
            args.pop();
        }
        args.extend([
            "--prefix=/claude-mcp".into(),
            "--enable-muse-bearer-only".into(),
        ]);
        assert!(parse(&args).is_err());
        Ok(())
    }

    #[test]
    fn credentials_are_bounded_and_ascii() -> Result<()> {
        assert!(decode_secret(&[b'a'; 31], false).is_err());
        assert!(decode_secret(&[b'z'; 32], false).is_err());
        assert!(decode_secret(&[b'a'; 4097], false).is_err());
        assert!(decode_secret(&[0xff; 32], true).is_err());
        assert!(decode_secret(format!("{} xyz", "a".repeat(32)).as_bytes(), true).is_err());
        let path = "B".repeat(32);
        assert_eq!(
            decode_secret(format!("{path}\r\n").as_bytes(), false)?,
            path
        );
        Ok(())
    }

    #[tokio::test]
    async fn routes_are_isolated_and_credentials_are_stripped() -> Result<()> {
        let mcp = Router::new().route(
            "/",
            post(|req: Request| async move {
                assert!(!req.headers().contains_key(header::AUTHORIZATION));
                assert_eq!(req.uri(), "/");
                assert_eq!(
                    req.extensions().get::<OriginalUri>().map(|u| u.0.path()),
                    Some("/")
                );
                "ok"
            }),
        );
        let key = "a".repeat(48);
        let value = "b".repeat(48);
        let auth = format!("Bearer {value}");
        let muse = format!("{MUSE}/{key}/mcp");
        let claude = format!("{CLAUDE}/{key}/mcp");
        for (prefix, alias) in [(MUSE, false), (MUSE, true), (CLAUDE, false)] {
            let app = protected(mcp.clone(), prefix, alias, &key, &value);
            for (uri, registered) in [
                ("/", false),
                (ALIAS, alias),
                (&muse, prefix == MUSE),
                (&claude, prefix == CLAUDE),
            ] {
                for (headers, authorized) in [
                    (vec![], false),
                    (vec!["Bearer invalid"], false),
                    (vec![auth.as_str(), auth.as_str()], false),
                    (vec![auth.as_str()], true),
                ] {
                    let mut req = Request::post(uri);
                    for header in headers {
                        req = req.header(header::AUTHORIZATION, header);
                    }
                    let res = app.clone().oneshot(req.body(Body::empty())?).await?;
                    let expected = if !registered {
                        404
                    } else if !authorized {
                        401
                    } else {
                        200
                    };
                    assert_eq!(res.status(), expected);
                    assert_eq!(
                        res.headers()[header::CACHE_CONTROL],
                        "no-store, no-transform"
                    );
                }
            }
        }
        Ok(())
    }
}
