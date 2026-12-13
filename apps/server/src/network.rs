//! HTTP は受信時にバイト上限を適用する。待機の期限には接続・本文受信も含む。

use std::{collections::HashMap, path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use encoding_rs::{Encoding, SHIFT_JIS, UTF_8};
use reqwest::{
    Client, Method, Response,
    header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
    redirect::Policy,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    fs::{self, File},
    io::AsyncWriteExt,
    net::TcpStream,
    time::{Instant, sleep, timeout},
};

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    match name {
        "http_request" | "download_url" => Some(transfer(name, a).await),
        #[cfg(not(windows))]
        "wait_tcp" | "wait_http" if a["job_id"].as_str().is_some_and(|id| !id.is_empty()) => None,
        "wait_tcp" | "wait_http" => Some(wait(name, a).await),
        _ => None,
    }
}

#[derive(Deserialize)]
struct Transfer<'a> {
    url: &'a str,
    method: Option<&'a str>,
    headers: Option<HashMap<&'a str, &'a str>>,
    body: Option<&'a str>,
    body_base64: Option<&'a str>,
    timeout_sec: Option<f64>,
    verify_tls: Option<bool>,
    max_response_bytes: Option<i64>,
    destination: Option<&'a str>,
}

fn duration(seconds: f64) -> Result<Duration> {
    let value = Duration::try_from_secs_f64(seconds)?;
    ensure!(
        Instant::now().checked_add(value).is_some(),
        "duration is too large"
    );
    Ok(value)
}

fn destination(path: &str) -> Result<PathBuf> {
    let mut parts = std::path::Path::new(path).components();
    if parts.next().is_some_and(|first| first.as_os_str() == "~") {
        let env = crate::environment();
        let home = env
            .get("USERPROFILE")
            .or_else(|| env.get("HOME"))
            .context("home not found")?;
        return Ok(PathBuf::from(home).join(parts.as_path()));
    }
    Ok(PathBuf::from(path))
}

async fn transfer(name: &str, args: &Value) -> Result<Value> {
    let a = Transfer::deserialize(args)?;
    let download = name == "download_url";
    let method = if download {
        Method::GET
    } else {
        Method::from_bytes(
            a.method
                .context("method is required")?
                .to_ascii_uppercase()
                .as_bytes(),
        )?
    };
    let dst = if download {
        let dst = destination(a.destination.context("destination is required")?)?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).await?;
        }
        Some(dst)
    } else {
        None
    };
    // urllib と同様、受信した圧縮データの展開・POST 等の 307/308 再送をしない。
    let redirect_method = method.clone();
    let mut builder = Client::builder()
        .http1_only()
        .user_agent(concat!("HomeMCPGateway/", env!("CARGO_PKG_VERSION")))
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .referer(false)
        .redirect(Policy::custom(move |attempt| {
            let allowed = matches!(redirect_method, Method::GET | Method::HEAD)
                || (redirect_method == Method::POST
                    && (attempt.previous().len() > 1
                        || matches!(attempt.status().as_u16(), 301..=303)));
            if allowed && attempt.previous().len() <= 10 {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .tls_danger_accept_invalid_certs(
            a.verify_tls == Some(false) && a.url.to_ascii_lowercase().starts_with("https://"),
        );
    let seconds = a.timeout_sec.unwrap_or(if download { 0.0 } else { 60.0 });
    if seconds > 0.0 {
        let limit = duration(seconds)?;
        builder = builder.connect_timeout(limit).read_timeout(limit);
    }
    let mut headers = HeaderMap::new();
    for (name, value) in a.headers.unwrap_or_default() {
        headers.try_insert(
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_str(value)?,
        )?;
    }
    let mut request = builder.build()?.request(method, a.url);
    if !download {
        let body = match a.body_base64 {
            Some(encoded) if encoded.bytes().any(|b| b.is_ascii_whitespace()) => {
                Some(STANDARD.decode(encoded.split_ascii_whitespace().collect::<String>())?)
            }
            Some(encoded) => Some(STANDARD.decode(encoded)?),
            None => a.body.map(|s| s.as_bytes().to_owned()),
        };
        if let Some(bytes) = body {
            if !headers.contains_key(CONTENT_TYPE) {
                request = request.header(CONTENT_TYPE, "application/x-www-form-urlencoded");
            }
            request = request.body(bytes);
        }
    }
    let mut response = request
        .headers(headers)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if let Some(dst) = dst {
        ensure!(
            response.status().is_success(),
            "HTTP Error {}",
            response.status()
        );
        let mut file = File::create(&dst).await?;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        return Ok(
            json!({"url": a.url, "destination": dst, "bytes": file.metadata().await?.len()}),
        );
    }
    let limit = a
        .max_response_bytes
        .filter(|n| *n > 0)
        .map(usize::try_from)
        .transpose()?;
    response_json(response, a.url, limit).await
}

async fn prefix(mut response: Response, limit: Option<usize>) -> Result<(Vec<u8>, bool)> {
    let mut raw = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if let Some(max) = limit
            && chunk.len() > max - raw.len()
        {
            raw.extend_from_slice(&chunk[..max - raw.len()]);
            return Ok((raw, true));
        }
        raw.extend_from_slice(&chunk);
    }
    Ok((raw, false))
}

// HTTP フィールド名は大文字小文字を区別しない。hyper の小文字表記を一般的な表記に戻す。
fn header_case(key: &str) -> String {
    match key {
        "etag" => "ETag".to_owned(),
        "www-authenticate" => "WWW-Authenticate".to_owned(),
        _ => {
            let mut initial = true;
            key.chars()
                .map(|c| {
                    let first = initial;
                    initial = c == '-';
                    if first { c.to_ascii_uppercase() } else { c }
                })
                .collect()
        }
    }
}

fn error_text(raw: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.strip_prefix('\u{feff}').unwrap_or(s).to_owned();
    }
    SHIFT_JIS
        .decode_without_bom_handling_and_without_replacement(raw)
        .unwrap_or_else(|| String::from_utf8_lossy(raw))
        .into_owned()
}

async fn response_json(response: Response, url: &str, limit: Option<usize>) -> Result<Value> {
    let status = response.status();
    let reason = response
        .extensions()
        .get::<hyper::ext::ReasonPhrase>()
        .map(|custom| String::from_utf8_lossy(custom.as_bytes()).into_owned())
        .unwrap_or_else(|| status.canonical_reason().unwrap_or_default().to_owned());
    let headers: HashMap<String, String> = response
        .headers()
        .iter()
        .map(|(key, value)| {
            (
                header_case(key.as_str()),
                value.as_bytes().iter().copied().map(char::from).collect(),
            )
        })
        .collect();
    if !status.is_success() {
        // HTTPError は通信失敗と区別し、従来の5項目に揃える。
        let raw = response
            .bytes()
            .await
            .map_err(reqwest::Error::without_url)?;
        return Ok(
            json!({"url": url, "status": status.as_u16(), "reason": reason,
            "headers": headers, "text": error_text(&raw)}),
        );
    }
    let media = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .and_then(|value| value.parse::<mime::Mime>().ok())
        .unwrap_or(mime::TEXT_PLAIN);
    let content_type = media.essence_str();
    let charset = media.get_param(mime::CHARSET);
    let final_url = response.url().to_string();
    let (raw, truncated) = prefix(response, limit).await?;
    let mut result = json!({"url": final_url, "status": status.as_u16(), "reason": reason,
        "headers": headers, "content_type": content_type, "bytes": raw.len(), "truncated": truncated});
    if media.type_() == mime::TEXT
        || content_type.contains("json")
        || content_type.contains("xml")
        || charset.is_some()
    {
        let encoding = match charset {
            Some(label) => {
                Encoding::for_label(label.as_str().as_bytes()).context("unknown encoding")?
            }
            None => UTF_8,
        };
        result["text"] = json!(encoding.decode_without_bom_handling(&raw).0);
    } else {
        result["base64"] = json!(STANDARD.encode(&raw));
    }
    Ok(result)
}

enum Probe<'a> {
    Tcp {
        host: &'a str,
        port: u16,
    },
    Http {
        client: Client,
        url: &'a str,
        status: i64,
        marker: &'a str,
        max: usize,
    },
}

impl<'a> Probe<'a> {
    fn parse(name: &str, a: &'a Value) -> Result<Self> {
        if name == "wait_tcp" {
            return Ok(Self::Tcp {
                host: a["host"].as_str().unwrap_or("127.0.0.1"),
                port: u16::try_from(a["port"].as_u64().context("port is required")?)?,
            });
        }
        let max = a["max_body_bytes"].as_i64().unwrap_or(16384);
        ensure!(max > 0, "ValueError: max_body_bytes must be positive");
        Ok(Self::Http {
            client: Client::builder()
                .no_proxy()
                .referer(false)
                .redirect(Policy::limited(20))
                .build()?,
            url: a["url"].as_str().context("url is required")?,
            status: a["expected_status"].as_i64().unwrap_or(200),
            marker: a["body_contains"].as_str().unwrap_or_default(),
            max: usize::try_from(max)?,
        })
    }

    async fn run(&self) -> Result<Value> {
        match self {
            Self::Tcp { host, port } => {
                let mut connection = TcpStream::connect((*host, *port)).await?;
                connection.shutdown().await?;
                Ok(json!({"ready": true, "host": host, "port": port}))
            }
            Self::Http {
                client,
                url,
                status,
                marker,
                max,
            } => {
                let response = client
                    .get(*url)
                    .send()
                    .await
                    .map_err(reqwest::Error::without_url)?;
                let code = response.status().as_u16();
                let final_url = response.url().to_string();
                let (raw, truncated) = prefix(response, Some(*max)).await?;
                let preview = String::from_utf8_lossy(&raw);
                Ok(
                    json!({"ready": i64::from(code) == *status && preview.contains(*marker),
                    "url": final_url, "status": code, "body_preview": preview, "body_truncated": truncated}),
                )
            }
        }
    }
}

async fn inactive_job(args: &Value) -> Result<Option<Value>> {
    let Some(id) = args["job_id"].as_str().filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let job = crate::jobs::status(id, args["runtime_dir"].as_str()).await?;
    if crate::jobs::active(&job) {
        return Ok(None);
    }
    Ok(Some(
        json!({"ready": false, "reason": "job_not_running", "job": job}),
    ))
}

async fn wait(name: &str, args: &Value) -> Result<Value> {
    let probe = Probe::parse(name, args)?;
    let seconds = args["timeout_sec"].as_f64().unwrap_or(30.0);
    let interval = args["interval_sec"].as_f64().unwrap_or(0.2);
    ensure!(
        seconds >= 0.0 && interval > 0.0,
        "ValueError: timeout_sec must be nonnegative and interval_sec must be positive"
    );
    let interval = duration(interval)?;
    let start = Instant::now();
    let deadline = start + duration(seconds)?;
    let mut last = json!({});
    let mut error = None;
    loop {
        if let Some(mut stopped) = inactive_job(args).await? {
            stopped["elapsed_sec"] = json!(start.elapsed().as_secs_f64());
            return Ok(stopped);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(
                json!({"ready": false, "reason": "timeout", "last_response": last,
                "last_error": error, "elapsed_sec": start.elapsed().as_secs_f64()}),
            );
        }
        match timeout(remaining.min(Duration::from_secs(2)), probe.run()).await {
            Ok(Ok(mut result)) if result["ready"] == true => {
                // 接続中にジョブが終了した場合、別プロセスの待ち受けを成功扱いしない。
                if let Some(stopped) = inactive_job(args).await? {
                    return Ok(stopped);
                }
                result["job_id"] = args["job_id"].clone();
                result["elapsed_sec"] = json!(start.elapsed().as_secs_f64());
                return Ok(result);
            }
            Ok(Ok(result)) => last = result,
            Ok(Err(e)) => {
                error = Some(format!(
                    "{}: {e}",
                    if name == "wait_tcp" {
                        "OSError"
                    } else {
                        "HTTPError"
                    }
                ))
            }
            Err(_) => error = Some("TimeoutError: ".to_owned()),
        }
        sleep(interval.min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

#[cfg(test)]
mod tests;
