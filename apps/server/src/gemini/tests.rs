use super::*;
use axum::body::{Body, to_bytes};
use base64::engine::general_purpose::STANDARD;
use tower::ServiceExt;

const ORIGIN: &str = "https://mcp.example.com";
const CALLBACK: &str = "https://oauth-redirect.googleusercontent.com/r/test-gateway";
const APPROVAL: &str = "test-only-local-owner-approval";

fn app(path: &Path) -> Result<Router> {
    build(
        path.to_owned(),
        APPROVAL,
        ORIGIN.to_owned(),
        Router::new().route(
            "/",
            post(|req: Request| async move {
                assert!(!req.headers().contains_key(header::AUTHORIZATION));
                "MCP"
            }),
        ),
    )
}

fn request(method: Method, uri: &str, body: impl Into<Body>) -> Result<Request> {
    Ok(Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body.into())?)
}

async fn text(response: Response) -> Result<String> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 65536).await?.to_vec(),
    )?)
}

async fn json_body(response: Response) -> Result<Value> {
    Ok(serde_json::from_str(&text(response).await?)?)
}

fn params(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().copied())
        .finish()
}

async fn rpc(server: &Router, token: &str, duplicate: bool) -> Result<StatusCode> {
    let mut req = request(Method::POST, MCP, "")?;
    for _ in 0..if duplicate { 2 } else { 1 } {
        req.headers_mut()
            .append(header::AUTHORIZATION, format!("Bearer {token}").parse()?);
    }
    Ok(server.clone().oneshot(req).await?.status())
}

async fn post_form(server: &Router, endpoint: &str, fields: &[(&str, &str)]) -> Result<Response> {
    Ok(server
        .clone()
        .oneshot(request(
            Method::POST,
            &format!("{OAUTH}/{endpoint}"),
            params(fields),
        )?)
        .await?)
}

#[tokio::test]
async fn discovery_and_rejection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = app(&dir.path().join("oauth.sqlite3"))?;
    for path in [
        PRM,
        "/gemini-mcp/mcp/.well-known/oauth-protected-resource",
        "/gemini-mcp/.well-known/oauth-protected-resource",
    ] {
        let result = json_body(
            server
                .clone()
                .oneshot(request(Method::GET, path, "")?)
                .await?,
        )
        .await?;
        assert_eq!(result["resource"], format!("{ORIGIN}{MCP}"));
        assert_eq!(result["scopes_supported"], json!(SCOPES));
    }
    for path in [
        "/.well-known/oauth-authorization-server/gemini-mcp/oauth",
        "/gemini-mcp/oauth/.well-known/oauth-authorization-server",
    ] {
        let result = json_body(
            server
                .clone()
                .oneshot(request(Method::GET, path, "")?)
                .await?,
        )
        .await?;
        assert_eq!(result["issuer"], format!("{ORIGIN}{OAUTH}"));
        assert_eq!(result["code_challenge_methods_supported"], json!(["S256"]));
    }
    let unauthorized = server
        .clone()
        .oneshot(request(Method::POST, MCP, "")?)
        .await?;
    assert_eq!(unauthorized.status(), 401);
    assert_eq!(
        unauthorized.headers()[header::CACHE_CONTROL],
        "no-store, no-transform"
    );
    assert!(
        unauthorized.headers()[header::WWW_AUTHENTICATE]
            .to_str()?
            .contains(PRM)
    );
    assert_eq!(rpc(&server, "wrong", false).await?, 401);
    assert_eq!(
        server
            .clone()
            .oneshot(request(Method::POST, "/muse-bearer/mcp", "")?)
            .await?
            .status(),
        404
    );
    for callback in [
        "https://oauth-redirect.googleusercontent.com.evil.example/r/test",
        "https://oauth-redirect.googleusercontent.com/r/test?%63ode=a",
        "https://oauth-redirect.googleusercontent.com@evil.example/r/test",
        "https://oauth-redirect.googleusercontent.com/r/test#state",
    ] {
        let payload = json!({"redirect_uris":[callback]});
        let result = server
            .clone()
            .oneshot(request(
                Method::POST,
                "/gemini-mcp/oauth/register",
                payload.to_string(),
            )?)
            .await?;
        assert_eq!(result.status(), 400);
    }
    for input in [
        "https://example.org/extra",
        "http://example.org",
        "https://x@y",
        "https://host:0",
    ] {
        assert!(normalize_origin(input).is_err());
    }
    assert_eq!(
        normalize_origin("https://EXAMPLE.org:443/")?,
        "https://example.org"
    );
    Ok(())
}

#[tokio::test]
async fn consent_exchange_restart_refresh_revoke() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("oauth.sqlite3");
    let server = app(&path)?;
    let payload = json!({"redirect_uris":[CALLBACK],"scope":"mcp","token_endpoint_auth_method":"client_secret_post"});
    let reg = server
        .clone()
        .oneshot(request(
            Method::POST,
            "/gemini-mcp/oauth/register",
            payload.to_string(),
        )?)
        .await?;
    assert_eq!(reg.status(), 201);
    let client = json_body(reg).await?;
    let id = client["client_id"].as_str().context("client_id")?;
    let client_secret = client["client_secret"].as_str().context("secret")?;
    assert_eq!(client["scope"], SCOPES.join(" "));
    let verifier = "v".repeat(64);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let resource = format!("{ORIGIN}{MCP}");
    let authorize = |scope: &str, target: &str| {
        params(&[
            ("client_id", id),
            ("redirect_uri", CALLBACK),
            ("response_type", "code"),
            ("scope", scope),
            ("resource", target),
            ("state", "state&ok"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ])
    };
    for (scope, target, expected) in [
        ("offline_access", resource.as_str(), "invalid_scope"),
        ("mcp unknown", resource.as_str(), "invalid_scope"),
        ("mcp", "https://different.example/", "invalid_target"),
    ] {
        let result = server
            .clone()
            .oneshot(request(
                Method::GET,
                &format!("{OAUTH}/authorize?{}", authorize(scope, target)),
                "",
            )?)
            .await?;
        assert_eq!(result.status(), 302);
        assert!(
            result.headers()[header::LOCATION]
                .to_str()?
                .contains(expected)
        );
    }
    let result = server
        .clone()
        .oneshot(request(
            Method::GET,
            &format!(
                "{OAUTH}/authorize?{}",
                authorize(&SCOPES.join(" "), &resource)
            ),
            "",
        )?)
        .await?;
    let location = Url::parse(result.headers()[header::LOCATION].to_str()?)?;
    let query: Params = location.query_pairs().into_owned().collect();
    let pending = query.get("request").context("同意ID")?;
    let page = server
        .clone()
        .oneshot(request(Method::GET, location.as_str(), "")?)
        .await?;
    assert_eq!(page.headers()[header::REFERRER_POLICY], "same-origin");
    assert!(!text(page).await?.contains(APPROVAL));
    let consent = |origin: &str, approval: &str| -> Result<Request> {
        let mut req = request(
            Method::POST,
            "/gemini-mcp/oauth/consent",
            params(&[("request", pending), ("owner_secret", approval)]),
        )?;
        req.headers_mut().insert(header::ORIGIN, origin.parse()?);
        Ok(req)
    };
    for (origin, approval) in [
        ("null", APPROVAL),
        ("https://evil.example", APPROVAL),
        (ORIGIN, "incorrect"),
    ] {
        assert_eq!(
            server
                .clone()
                .oneshot(consent(origin, approval)?)
                .await?
                .status(),
            403
        );
    }
    let duplicate = post_form(
        &server,
        "consent",
        &[
            ("request", pending),
            ("request", pending),
            ("owner_secret", APPROVAL),
        ],
    )
    .await?;
    assert_eq!(duplicate.status(), 400);
    let oversized = post_form(
        &server,
        "consent",
        &[("request", pending), ("owner_secret", &"x".repeat(4096))],
    )
    .await?;
    assert_eq!(oversized.status(), 413);
    let result = server.clone().oneshot(consent(ORIGIN, APPROVAL)?).await?;
    assert_eq!(result.status(), 200);
    assert_eq!(result.headers()[header::REFERRER_POLICY], "no-referrer");
    let html = text(result).await?;
    assert!(!html.contains(APPROVAL));
    let target = html
        .split_once("href=\"")
        .context("リダイレクト")?
        .1
        .split('"')
        .next()
        .context("URL")?
        .replace("&amp;", "&");
    let response: Params = Url::parse(&target)?.query_pairs().into_owned().collect();
    assert_eq!(response["state"], "state&ok");
    let code = response.get("code").context("code")?;
    assert_eq!(
        server
            .clone()
            .oneshot(consent(ORIGIN, APPROVAL)?)
            .await?
            .status(),
        403
    );
    let exchange = |v: &str| {
        params(&[
            ("client_id", id),
            ("client_secret", client_secret),
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", CALLBACK),
            ("code_verifier", v),
        ])
    };
    let token_request = |v: &str| request(Method::POST, "/gemini-mcp/oauth/token", exchange(v));
    assert_eq!(
        server
            .clone()
            .oneshot(token_request("wrong")?)
            .await?
            .status(),
        400
    );
    let (one, two) = tokio::join!(
        server.clone().oneshot(token_request(&verifier)?),
        server.clone().oneshot(token_request(&verifier)?)
    );
    let mut responses = [one?, two?];
    responses.sort_by_key(|r| r.status());
    let [success, replay] = responses;
    assert_eq!(success.status(), 200);
    assert_eq!(replay.status(), 400);
    let tokens = json_body(success).await?;
    let access = tokens["access_token"].as_str().context("access")?;
    let refresh = tokens["refresh_token"].as_str().context("refresh")?;
    assert_eq!(rpc(&server, access, false).await?, 200);
    assert_eq!(rpc(&server, access, true).await?, 401);
    drop(server);
    let stored = std::fs::read(&path)?;
    for value in [access, refresh, code, pending] {
        assert!(!stored.windows(value.len()).any(|w| w == value.as_bytes()));
    }
    let server = app(&path)?;
    assert_eq!(rpc(&server, access, false).await?, 200);
    let update = [
        ("client_id", id),
        ("client_secret", client_secret),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh),
    ];
    let mut narrowed = update.to_vec();
    narrowed.push(("scope", "mcp"));
    let token = json_body(post_form(&server, "token", &narrowed).await?).await?;
    assert_eq!(token["refresh_token"], refresh);
    assert_eq!(token["scope"], "mcp");
    let new = token["access_token"].as_str().context("new")?;
    assert_eq!(rpc(&server, new, false).await?, 200);
    let full = json_body(post_form(&server, "token", &update).await?).await?;
    assert_eq!(full["scope"], SCOPES.join(" "));
    let revoke = [
        ("client_id", id),
        ("client_secret", client_secret),
        ("token", refresh),
        ("token_type_hint", "refresh_token"),
    ];
    assert_eq!(post_form(&server, "revoke", &revoke).await?.status(), 200);
    assert_eq!(rpc(&server, new, false).await?, 401);
    assert_eq!(rpc(&server, access, false).await?, 401);
    assert_eq!(post_form(&server, "token", &update).await?.status(), 400);
    Ok(())
}

#[tokio::test]
async fn legacy_refresh_records_support_manual_and_basic_clients() -> Result<()> {
    for method in ["none", "client_secret_basic"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("oauth.sqlite3");
        let server = app(&path)?;
        let expires = store::now() + 600;
        transaction(&path, |db| {
            let client = json!({"client_id":"manual","client_secret":(method!="none").then_some("test-secret"),
                "client_secret_expires_at":null,"redirect_uris":[CALLBACK],"grant_types":GRANTS,"response_types":["code"],
                "token_endpoint_auth_method":method,"scope":"mcp","application_type":"native"});
            let grant = json!({"token":"","client_id":"manual","scopes":["mcp"],"expires_at":expires,
                "resource":format!("{ORIGIN}{MCP}"),"subject":"family"});
            store::save(db, "client", "manual", &client, 0, "")?;
            store::save(
                db,
                "refresh",
                &digest("test-refresh"),
                &grant,
                expires,
                "family",
            )
        })?;
        let update = [
            ("client_id", "manual"),
            ("grant_type", "refresh_token"),
            ("refresh_token", "test-refresh"),
        ];
        let mut req = request(Method::POST, "/gemini-mcp/oauth/token", params(&update))?;
        if method == "client_secret_basic" {
            assert_eq!(post_form(&server, "token", &update).await?.status(), 401);
            req.headers_mut().insert(
                header::AUTHORIZATION,
                format!("Basic {}", STANDARD.encode("manual:test-secret")).parse()?,
            );
        }
        let result = server.clone().oneshot(req).await?;
        assert_eq!(result.status(), 200);
        let issued = json_body(result).await?;
        let access = issued["access_token"].as_str().context("access")?;
        assert_eq!(rpc(&server, access, false).await?, 200);
        init(&path, true)?;
        assert_eq!(rpc(&server, access, false).await?, 401);
    }
    Ok(())
}
