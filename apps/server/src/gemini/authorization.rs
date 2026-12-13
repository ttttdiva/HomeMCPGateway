//! Google コールバックの登録と同意。認可コードを含む遷移先は同意後にのみ組み立てる。

use super::{
    Config, GRANTS, METHODS, OAUTH, Params, SCOPES, digest, invalid, matches_secret, secret,
    store::{at_limit, lookup, now, save},
    valid_scopes,
};
use anyhow::Result;
use axum::{
    Json,
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;
use uuid::Uuid;

const GOOGLE: [&str; 3] = [
    "oauth-redirect.googleusercontent.com",
    "oauth-redirect-sandbox.googleusercontent.com",
    "oauth-redirect-test.googleusercontent.com",
];

fn callback(uri: &str) -> Option<Url> {
    let rest = uri.strip_prefix("https://")?;
    let (host, _) = rest.split_once('/')?;
    let url = Url::parse(uri).ok()?;
    if !GOOGLE.contains(&host)
        || url.host_str() != Some(host)
        || url.fragment().is_some()
        || uri.chars().any(|c| c.is_control() || c == '\\')
        || url
            .query_pairs()
            .any(|(k, _)| matches!(k.as_ref(), "code" | "state" | "error"))
    {
        return None;
    }
    let path = url.path();
    let suffix = path
        .strip_prefix("/r/")
        .or_else(|| path.strip_prefix("/a/"))?;
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~%/+-".contains(&b))
    {
        return None;
    }
    Some(url)
}

fn challenge(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn compatible_scopes(scope: &str, refresh: bool) -> Option<String> {
    let fields: Vec<_> = scope.split_whitespace().collect();
    if !valid_scopes(&json!(fields)) {
        return None;
    }
    Some(if refresh || fields.contains(&"offline_access") {
        SCOPES.join(" ")
    } else {
        SCOPES[..2].join(" ")
    })
}

#[derive(Deserialize, Serialize)]
struct Registration {
    redirect_uris: Vec<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
    scope: Option<String>,
    token_endpoint_auth_method: Option<String>,
    application_type: Option<String>,
    client_name: Option<String>,
    client_uri: Option<String>,
    logo_uri: Option<String>,
    contacts: Option<Vec<String>>,
    tos_uri: Option<String>,
    policy_uri: Option<String>,
    jwks_uri: Option<String>,
    jwks: Option<Value>,
    software_id: Option<String>,
    software_version: Option<String>,
}

pub(super) fn register(db: &Connection, bytes: &[u8]) -> Result<Response> {
    let bad = || invalid("invalid_client_metadata");
    let Ok(mut reg) = serde_json::from_slice::<Registration>(bytes) else {
        return Ok(bad());
    };
    if reg.redirect_uris.is_empty() || reg.redirect_uris.iter().any(|s| callback(s).is_none()) {
        return Ok(invalid("invalid_redirect_uri"));
    }
    let grants = reg
        .grant_types
        .get_or_insert_with(|| GRANTS.map(str::to_owned).to_vec());
    let responses = reg
        .response_types
        .get_or_insert_with(|| vec!["code".into()]);
    let app = reg.application_type.get_or_insert_with(|| "native".into());
    let method = reg
        .token_endpoint_auth_method
        .get_or_insert_with(|| "client_secret_post".into());
    let confidential = method != "none";
    if (confidential && !METHODS.contains(&method.as_str()))
        || !matches!(app.as_str(), "web" | "native")
        || !grants.iter().any(|s| s == "authorization_code")
        || !grants.iter().all(|s| GRANTS.contains(&s.as_str()))
        || responses.as_slice() != ["code"]
        || at_limit(db, "client")?
    {
        return Ok(bad());
    }
    for field in [
        &reg.client_uri,
        &reg.logo_uri,
        &reg.tos_uri,
        &reg.policy_uri,
        &reg.jwks_uri,
    ]
    .into_iter()
    .flatten()
    {
        if !field.is_empty()
            && !Url::parse(field)
                .is_ok_and(|u| matches!(u.scheme(), "https" | "http") && u.has_host())
        {
            return Ok(bad());
        }
    }
    let scope = reg.scope.get_or_insert_with(|| SCOPES.join(" "));
    let Some(allowed) = compatible_scopes(scope, grants.iter().any(|s| s == "refresh_token"))
    else {
        return Ok(bad());
    };
    *scope = allowed;
    let id = Uuid::new_v4().to_string();
    let mut client = serde_json::to_value(&reg)?;
    client["client_id"] = json!(id);
    client["client_id_issued_at"] = json!(now());
    if confidential {
        client["client_secret"] = json!(secret::<32>()?);
        client["client_secret_expires_at"] = json!(0);
    }
    if let Value::Object(fields) = &mut client {
        fields.retain(|_, v| !v.is_null());
    }
    save(db, "client", &id, &client, now() + 86400, "")?;
    Ok((StatusCode::CREATED, Json(client)).into_response())
}

fn registered(client: &Value, explicit: Option<&str>) -> Option<Url> {
    let uris = client["redirect_uris"].as_array()?;
    let uri = match explicit {
        Some(s) if uris.iter().any(|v| v == s) => s,
        None if uris.len() == 1 => uris[0].as_str()?,
        _ => return None,
    };
    callback(uri)
}

fn redirect(url: &Url) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, url.as_str())]).into_response()
}

pub(super) fn authorize(p: &Config, db: &Connection, params: &Params) -> Result<Response> {
    let bad = || invalid("invalid_request");
    let Some(id) = params.get("client_id") else {
        return Ok(bad());
    };
    let Some((client, _)) = lookup(db, "client", id)? else {
        return Ok(bad());
    };
    let explicit = params.get("redirect_uri").map(String::as_str);
    let Some(target) = registered(&client, explicit) else {
        return Ok(bad());
    };
    let state = params.get("state");
    let error = |code: &str| {
        let mut url = target.clone();
        url.query_pairs_mut().append_pair("error", code);
        if let Some(state) = state {
            url.query_pairs_mut().append_pair("state", state);
        }
        redirect(&url)
    };
    if params.get("response_type").map(String::as_str) != Some("code") {
        return Ok(error("unsupported_response_type"));
    }
    if params.get("resource").is_some_and(|s| s != &p.resource) {
        return Ok(error("invalid_target"));
    }
    let refresh = client["grant_types"]
        .as_array()
        .is_some_and(|gs| gs.iter().any(|s| s == "refresh_token"));
    let scope = params.get("scope").map_or("mcp", String::as_str);
    let requested: Vec<_> = scope.split(' ').collect();
    let Some(allowed) = client["scope"]
        .as_str()
        .and_then(|s| compatible_scopes(s, refresh))
    else {
        return Ok(error("invalid_scope"));
    };
    if !valid_scopes(&json!(requested))
        || requested
            .iter()
            .any(|s| !allowed.split(' ').any(|a| a == *s))
    {
        return Ok(error("invalid_scope"));
    }
    let Some(code_challenge) = params.get("code_challenge").filter(|c| challenge(c)) else {
        return Ok(error("invalid_request"));
    };
    if params
        .get("code_challenge_method")
        .is_some_and(|s| s != "S256")
    {
        return Ok(error("invalid_request"));
    }
    if at_limit(db, "pending")? {
        return Ok(error("temporarily_unavailable"));
    }
    let pending = secret::<32>()?;
    // フォームの表示をまたいで旧版に切り戻しても承認できる JSON 形式を保つ。
    let record = json!({"client_id":id,"resource":p.resource,"scopes":requested,"params":{
        "state":state,"scopes":requested,"code_challenge":code_challenge,
        "redirect_uri":explicit.unwrap_or(target.as_str()),"redirect_uri_provided_explicitly":explicit.is_some(),
        "resource":params.get("resource")}});
    save(db, "pending", &digest(&pending), &record, now() + 600, "")?;
    let mut consent = Url::parse(&format!("{}/consent", p.issuer))?;
    consent.query_pairs_mut().append_pair("request", &pending);
    Ok(redirect(&consent))
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

pub(super) fn consent(db: &Connection, params: &Params) -> Result<Response> {
    let Some(request) = params.get("request").filter(|s| challenge(s)) else {
        return Ok(invalid("invalid_request"));
    };
    let Some((record, _)) = lookup(db, "pending", &digest(request))? else {
        return Ok(invalid("invalid_request"));
    };
    let id = escape(record["client_id"].as_str().unwrap_or_default());
    let html = format!(
        r#"<!doctype html><html lang="ja"><meta charset="utf-8">
<title>Home MCP Gateway - Gemini</title>
<h1>Gemini と自宅PCを接続</h1>
<p>この接続は Windows ユーザーのファイル・コマンド・デスクトップを操作できます。</p>
<p>Google OAuth クライアント {id}</p>
<p>自宅PCで生成された接続承認キーを入力してください。チャットには入力しないでください。</p>
<form method="post" action="{OAUTH}/consent">
<input type="hidden" name="request" value="{request}">
<label>接続承認キー <input type="password" name="owner_secret" autocomplete="off" required></label>
<button type="submit">接続を承認する</button></form></html>"#
    );
    Ok((
        [
            (header::REFERRER_POLICY, "same-origin"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
            ),
        ],
        Html(html),
    )
        .into_response())
}

pub(super) fn approve(p: &Config, db: &Connection, params: &Params) -> Result<Response> {
    let denied = || StatusCode::FORBIDDEN.into_response();
    if !params
        .get("owner_secret")
        .is_some_and(|s| matches_secret(s, &p.approval_digest))
    {
        return Ok(denied());
    }
    let Some(request) = params.get("request").filter(|s| challenge(s)) else {
        return Ok(denied());
    };
    let key = digest(request);
    let Some((row, _)) = lookup(db, "pending", &key)? else {
        return Ok(denied());
    };
    let Some(id) = row["client_id"].as_str() else {
        return Ok(denied());
    };
    let Some((client, _)) = lookup(db, "client", id)? else {
        return Ok(denied());
    };
    let auth = &row["params"];
    let Some(uri) = auth["redirect_uri"].as_str() else {
        return Ok(denied());
    };
    let Some(mut target) = registered(&client, Some(uri)) else {
        return Ok(denied());
    };
    if (!row["resource"].is_null() && row["resource"] != p.resource)
        || !valid_scopes(&row["scopes"])
        || !auth["code_challenge"].as_str().is_some_and(challenge)
    {
        return Ok(denied());
    }
    let code = secret::<32>()?;
    let family = secret::<24>()?;
    let expires = now() + 120;
    let record = json!({"code":"","client_id":id,"resource":p.resource,"subject":family,
        "scopes":row["scopes"],"expires_at":expires,"code_challenge":auth["code_challenge"],
        "redirect_uri":uri,"redirect_uri_provided_explicitly":auth["redirect_uri_provided_explicitly"]});
    db.execute("DELETE FROM oauth WHERE kind='pending' AND key=?", [key])?;
    save(db, "client", id, &client, 0, "")?;
    save(db, "code", &digest(&code), &record, expires, &family)?;
    target.query_pairs_mut().append_pair("code", &code);
    if let Some(state) = auth["state"].as_str() {
        target.query_pairs_mut().append_pair("state", state);
    }
    // 同意 POST の内容を Google に転送しない。CSP の form-action は緩めない。
    let escaped = escape(target.as_str());
    let completion = format!(
        r#"<!doctype html><html lang="ja"><meta charset="utf-8">
<title>Gemini - 接続承認完了</title>
<meta http-equiv="refresh" content="0;url={escaped}">
<h1>接続承認完了</h1><p>Geminiに戻ります。</p>
<p><a href="{escaped}" rel="noreferrer">Geminiに戻る</a></p></html>"#
    );
    Ok((
        [(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'",
        )],
        Html(completion),
    )
        .into_response())
}
