use super::*;
use tokio::{io::AsyncReadExt, net::TcpListener, task::JoinHandle};

// 本物の HTTP/1.1 応答で独自の reason・バイト境界も検証する。
async fn serve_once(response: &'static [u8]) -> Result<(String, JoinHandle<Result<Vec<u8>>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/test", listener.local_addr()?);
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let mut raw = Vec::new();
        while !raw.ends_with(b"\r\n\r\n") {
            raw.push(stream.read_u8().await?);
        }
        let length = std::str::from_utf8(&raw)?
            .to_ascii_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap_or("0")
            .parse::<usize>()?;
        let start = raw.len();
        raw.resize(start + length, 0);
        stream.read_exact(&mut raw[start..]).await?;
        stream.write_all(response).await?;
        stream.shutdown().await?;
        Ok(raw)
    });
    Ok((url, handle))
}

#[tokio::test]
async fn post_binary_overrides_text_and_decodes_shift_jis() -> Result<()> {
    let (url, sent) = serve_once(
        b"HTTP/1.1 200 Custom\r\nContent-Type: text/plain; charset=shift_jis\r\nContent-Length: 4\r\n\r\n\x82\xa0\x82\xa2",
    ).await?;
    let args = json!({"url": url, "method":"post", "body":"ignored", "body_base64":"/wA=",
        "headers":{"X-Gateway":"test"}, "max_response_bytes": 2});
    let result = call("http_request", &args)
        .await
        .context("unknown tool")??;
    let request = sent.await??;
    assert!(request.starts_with(b"POST /test HTTP/1.1\r\n"));
    assert!(
        String::from_utf8_lossy(&request)
            .to_ascii_lowercase()
            .contains("x-gateway: test")
    );
    assert!(request.ends_with(b"\r\n\r\n\xff\0"));
    assert_eq!(result["reason"], "Custom");
    assert_eq!(result["headers"]["Content-Length"], "4");
    assert_eq!(result["content_type"], "text/plain");
    assert_eq!(result["bytes"], 2);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["text"], "あ");
    Ok(())
}

const BINARY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 3\r\n\r\n\xff\0B";
const UNAVAILABLE: &[u8] = b"HTTP/1.1 503 Unavailable\r\nContent-Length: 5\r\n\r\nlater";

#[tokio::test]
async fn exact_binary_limit_and_http_error_shape() -> Result<()> {
    let (url, sent) = serve_once(BINARY).await?;
    let result = transfer(
        "http_request",
        &json!({"url": url, "method":"GET", "max_response_bytes":3}),
    )
    .await?;
    sent.await??;
    assert_eq!(result["truncated"], false);
    assert_eq!(result["base64"], "/wBC");
    assert!(result.get("text").is_none());

    let (url, sent) = serve_once(UNAVAILABLE).await?;
    let result = transfer("http_request", &json!({"url": url, "method":"GET"})).await?;
    sent.await??;
    assert_eq!(
        result,
        json!({"url":url, "status":503, "reason":"Unavailable",
        "headers":{"Content-Length":"5"}, "text":"later"})
    );
    Ok(())
}

#[tokio::test]
async fn download_streams_and_does_not_truncate_on_http_error() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("folder").join("bytes.bin");
    let (url, sent) = serve_once(BINARY).await?;
    let result = transfer("download_url", &json!({"url": url, "destination": path})).await?;
    sent.await??;
    assert_eq!(result, json!({"url": url, "destination": path, "bytes": 3}));
    let (url, sent) = serve_once(UNAVAILABLE).await?;
    assert!(
        transfer("download_url", &json!({"url": url, "destination": path}))
            .await
            .is_err()
    );
    sent.await??;
    assert_eq!(fs::read(path).await?, b"\xff\0B");
    Ok(())
}

#[tokio::test]
async fn bounded_http_wait_checks_expected_status_and_last_response() -> Result<()> {
    let (url, sent) = serve_once(UNAVAILABLE).await?;
    let result = wait(
        "wait_http",
        &json!({"url":url, "expected_status":503,
        "body_contains":"lat", "max_body_bytes":3, "timeout_sec":2}),
    )
    .await?;
    sent.await??;
    assert_eq!(result["ready"], true);
    assert_eq!(result["body_preview"], "lat");
    assert_eq!(result["body_truncated"], true);
    assert_eq!(result["job_id"], Value::Null);

    let (url, sent) = serve_once(UNAVAILABLE).await?;
    let failed = wait(
        "wait_http",
        &json!({"url":url, "timeout_sec":0.3, "interval_sec":1}),
    )
    .await?;
    sent.await??;
    assert_eq!(failed["ready"], false);
    assert_eq!(failed["reason"], "timeout");
    assert_eq!(failed["last_response"]["status"], 503);
    assert!(
        wait("wait_http", &json!({"url":url,"max_body_bytes":0}))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn tcp_wait_checks_job_before_accepting_listener() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let ready = wait("wait_tcp", &json!({"port":port})).await?;
    assert_eq!(ready["ready"], true);
    let timeout = wait("wait_tcp", &json!({"port":port,"timeout_sec":0})).await?;
    assert_eq!(timeout["last_response"], json!({}));
    let temp = tempfile::tempdir()?;
    let id = uuid::Uuid::new_v4().to_string();
    let dir = temp.path().join("jobs").join(&id);
    fs::create_dir_all(&dir).await?;
    fs::write(
        dir.join("metadata.json"),
        json!({"job_id": id, "status":"exited", "exit_code":1}).to_string(),
    )
    .await?;
    let stopped = wait(
        "wait_tcp",
        &json!({"port":port,"job_id":id,"runtime_dir":temp.path()}),
    )
    .await?;
    assert_eq!(stopped["reason"], "job_not_running");
    assert_eq!(stopped["job"]["exit_code"], 1);
    Ok(())
}

#[tokio::test]
async fn http_deadline_covers_unresponsive_peer() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    let args = json!({"url":url, "timeout_sec":0.12});
    let result = timeout(Duration::from_secs(2), wait("wait_http", &args)).await??;
    assert_eq!(result["reason"], "timeout");
    assert_eq!(result["last_error"], "TimeoutError: ");
    Ok(())
}
