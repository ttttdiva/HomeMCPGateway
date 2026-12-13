//! PKCE の確認と一回限りのコード交換。Google の persistent linking は同じ
//! refresh token を返し、狭いスコープで更新しても元の許可範囲を維持する。

use super::{
    Config, Params, digest, invalid, matches_secret, secret, single,
    store::{lookup, now, prune, save},
    valid_scopes,
};
use anyhow::Result;
use axum::{
    Json,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn basic(headers: &HeaderMap, id: &str) -> Option<String> {
    let raw = single(headers, header::AUTHORIZATION)?.strip_prefix("Basic ")?;
    let bytes = STANDARD.decode(raw).ok()?;
    let (username, password) = std::str::from_utf8(&bytes).ok()?.split_once(':')?;
    // 発行する ID と secret は URL セーフな ASCII のみ。
    let decode = |s: &str| {
        url::form_urlencoded::parse(s.as_bytes())
            .next()
            .map(|(key, _)| key.into_owned())
    };
    if username.contains(['&', '=']) || password.contains(['&', '=']) || decode(username)? != id {
        return None;
    }
    decode(password)
}

fn authenticated(client: &Value, id: &str, params: &Params, headers: &HeaderMap) -> bool {
    if client["client_id"] != id
        || client["client_secret_expires_at"]
            .as_i64()
            .is_some_and(|v| v > 0 && v <= now())
    {
        return false;
    }
    let provided = match client["token_endpoint_auth_method"].as_str() {
        Some("none") => return client["client_secret"].is_null(),
        Some("client_secret_post") => params.get("client_secret").cloned(),
        Some("client_secret_basic") => basic(headers, id),
        _ => return false,
    };
    match (provided, client["client_secret"].as_str()) {
        (Some(provided), Some(expected)) if !expected.is_empty() => {
            matches_secret(&provided, &digest(expected))
        }
        _ => false,
    }
}

pub(super) fn handle(
    p: &Config,
    db: &Connection,
    params: &Params,
    headers: &HeaderMap,
    revoke: bool,
) -> Result<Response> {
    let denied = || {
        let error = if revoke {
            "unauthorized_client"
        } else {
            "invalid_client"
        };
        (StatusCode::UNAUTHORIZED, Json(json!({"error":error}))).into_response()
    };
    let Some(id) = params.get("client_id") else {
        return Ok(denied());
    };
    let Some((client, _)) = lookup(db, "client", id)? else {
        return Ok(denied());
    };
    if !authenticated(&client, id, params, headers) {
        return Ok(denied());
    }
    if revoke {
        let Some(token) = params.get("token") else {
            return Ok(invalid("invalid_request"));
        };
        if params
            .get("token_type_hint")
            .is_some_and(|s| !matches!(s.as_str(), "access_token" | "refresh_token"))
        {
            return Ok(invalid("invalid_request"));
        }
        let key = digest(token);
        for kind in ["access", "refresh"] {
            if let Some((grant, family)) = lookup(db, kind, &key)?
                && grant["resource"] == p.resource
                && grant["client_id"] == *id
                && !family.is_empty()
            {
                db.execute("DELETE FROM oauth WHERE family=?", [family])?;
                break;
            }
        }
        return Ok(StatusCode::OK.into_response());
    }
    if params.get("resource").is_some_and(|s| s != &p.resource) {
        return Ok(invalid("invalid_target"));
    }
    let Some(grant_type) = params.get("grant_type") else {
        return Ok(invalid("invalid_request"));
    };
    if !client["grant_types"]
        .as_array()
        .is_some_and(|gs| gs.iter().any(|g| g == grant_type))
    {
        return Ok(invalid("unsupported_grant_type"));
    }
    let (kind, field) = match grant_type.as_str() {
        "authorization_code" => ("code", "code"),
        "refresh_token" => ("refresh", "refresh_token"),
        _ => return Ok(invalid("unsupported_grant_type")),
    };
    let Some(input) = params.get(field) else {
        return Ok(invalid("invalid_request"));
    };
    let key = digest(input);
    let Some((record, family)) = lookup(db, kind, &key)? else {
        return Ok(invalid("invalid_grant"));
    };
    if record["client_id"] != *id
        || record["resource"] != p.resource
        || family.is_empty()
        || !valid_scopes(&record["scopes"])
    {
        return Ok(invalid("invalid_grant"));
    }
    let mut scopes = record["scopes"].clone();
    let refresh = if kind == "code" {
        let redirect = match record["redirect_uri_provided_explicitly"].as_bool() {
            Some(true) => record["redirect_uri"].as_str(),
            Some(false) => None,
            None => return Ok(invalid("invalid_grant")),
        };
        if redirect != params.get("redirect_uri").map(String::as_str) {
            return Ok(invalid("invalid_request"));
        }
        let Some(verifier) = params.get("code_verifier") else {
            return Ok(invalid("invalid_request"));
        };
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        if record["code_challenge"] != challenge {
            return Ok(invalid("invalid_grant"));
        }
        db.execute("DELETE FROM oauth WHERE kind='code' AND key=?", [key])?;
        secret::<48>()?
    } else {
        if let Some(scope) = params.get("scope").filter(|s| !s.is_empty()) {
            let requested: Vec<_> = scope.split(' ').collect();
            let original = record["scopes"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if !valid_scopes(&json!(requested))
                || requested.iter().any(|s| !original.iter().any(|v| v == *s))
            {
                return Ok(invalid("invalid_scope"));
            }
            scopes = json!(requested);
        }
        input.clone()
    };
    let access = secret::<48>()?;
    let expiry = now() + 3600;
    let refresh_expiry = now() + 30 * 86400;
    let access_record = json!({"token":"","client_id":id,"resource":p.resource,
        "scopes":scopes,"expires_at":expiry,"subject":family});
    let mut refresh_record = if kind == "refresh" {
        record
    } else {
        access_record.clone()
    };
    refresh_record["expires_at"] = json!(refresh_expiry);
    prune(db)?;
    save(
        db,
        "access",
        &digest(&access),
        &access_record,
        expiry,
        &family,
    )?;
    save(
        db,
        "refresh",
        &digest(&refresh),
        &refresh_record,
        refresh_expiry,
        &family,
    )?;
    let scope = serde_json::from_value::<Vec<String>>(scopes)?.join(" ");
    Ok((
        [(header::PRAGMA, "no-cache")],
        Json(json!({"access_token":access,"token_type":"Bearer",
        "expires_in":3600,"refresh_token":refresh,"scope":scope})),
    )
        .into_response())
}
