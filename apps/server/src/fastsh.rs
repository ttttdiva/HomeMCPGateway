//! fastsh mcp の常駐接続。世代ごとに独立した要求キューと応答表を持ち、
//! 送達の有無が曖昧な呼び出しは新しいプロセスへ引き継がない。
use std::{
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines},
    process::Command,
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};

static RESIDENT: Mutex<Option<Resident>> = Mutex::const_new(None);

struct Resident {
    pid: u32,
    started_at: f64,
    version: Option<String>,
    requests: mpsc::Sender<Request>,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

struct Request {
    params: Value,
    deadline: Instant,
    reply: oneshot::Sender<Value>,
}

fn binary(env: &HashMap<String, String>) -> (bool, Option<PathBuf>) {
    let get = |key: &str| {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map_or("", |(_, v)| v.trim())
    };
    if matches!(
        get("HOME_MCP_FASTSH_ENABLED").to_ascii_lowercase().as_str(),
        "0" | "off" | "no" | "false"
    ) {
        return (false, None);
    }
    let configured = get("HOME_MCP_FASTSH_PATH");
    if !configured.is_empty() {
        let path = PathBuf::from(configured);
        let home = get(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        let path = match path.strip_prefix("~") {
            Ok(rest) if !home.is_empty() => PathBuf::from(home).join(rest),
            _ => path,
        };
        return (true, path.is_file().then_some(path));
    }
    let exe = which::which_in("fastsh", Some(get("PATH")), ".")
        .ok()
        .or_else(|| {
            let local = get("LOCALAPPDATA");
            let path = PathBuf::from(local).join("fastsh").join("fastsh.exe");
            (!local.is_empty() && path.is_file()).then_some(path)
        });
    (true, exe)
}

pub async fn status() -> Value {
    let (enabled, path) = binary(&crate::environment());
    let resident = RESIDENT.lock().await;
    let live = resident.as_ref().filter(|c| !c.requests.is_closed());
    json!({
        "enabled": enabled, "available": path.is_some(), "path": path,
        "running": live.is_some(), "pid": live.map(|c| c.pid),
        "server_version": live.and_then(|c| c.version.as_ref()),
        "started_at": live.map(|c| c.started_at)
    })
}

pub async fn close_all() {
    if let Some(c) = RESIDENT.lock().await.take() {
        let _ = c.shutdown.send(());
        let _ = c.task.await;
    }
}

async fn write_frame(out: &mut (impl AsyncWrite + Unpin), msg: Value) -> Result<()> {
    let mut frame = serde_json::to_vec(&msg)?;
    frame.push(b'\n');
    out.write_all(&frame).await?;
    out.flush().await?;
    Ok(())
}

async fn response(input: &mut Lines<impl AsyncBufRead + Unpin>) -> Result<(u64, Value)> {
    while let Some(line) = input.next_line().await? {
        if let Ok(msg) = serde_json::from_str::<Value>(&line)
            && let Some(id) = msg.get("id").and_then(Value::as_u64)
        {
            return Ok((id, msg));
        }
    }
    bail!("fastsh process exited unexpectedly")
}

/// 読み書きを別の future にして、巨大な要求の送出中にも他の応答を回収する。
/// 呼び出し元が待機を取り消しても、送信中の行は必ず最後まで書き込む。
/// 書き込み自体が期限を超えた場合のみ行が壊れ得るため、世代を終了する。
async fn exchange(
    mut requests: mpsc::Receiver<Request>,
    mut input: Lines<impl AsyncBufRead + Unpin>,
    mut out: impl AsyncWrite + Unpin,
) -> Result<()> {
    let pending = Mutex::new(HashMap::<u64, oneshot::Sender<Value>>::new());
    let writer = async {
        let mut id = 1_u64;
        while let Some(req) = requests.recv().await {
            if req.reply.is_closed() || req.deadline <= Instant::now() {
                continue;
            }
            id += 1;
            let frame = json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": req.params
            });
            {
                let mut table = pending.lock().await;
                table.retain(|_, reply| !reply.is_closed());
                if req.reply.is_closed() || req.deadline <= Instant::now() {
                    continue;
                }
                table.insert(id, req.reply);
            }
            timeout_at(req.deadline, write_frame(&mut out, frame))
                .await
                .context("fastsh stdin write timed out")??;
        }
        Ok(())
    };
    let reader = async {
        loop {
            let (id, msg) = response(&mut input).await?;
            if let Some(reply) = pending.lock().await.remove(&id) {
                let _ = reply.send(msg);
            }
        }
    };
    let result = tokio::select! {
        result = writer => result,
        result = reader => result,
    };
    requests.close();
    result
}

impl Resident {
    async fn launch() -> Result<Self> {
        let env = crate::environment();
        let exe = binary(&env).1.context(
            r"FastshUnavailableError: fastsh executable not found (set HOME_MCP_FASTSH_PATH or install to %LOCALAPPDATA%\fastsh\fastsh.exe)",
        )?;
        let mut command = Command::new(exe);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        let mut child = command
            .arg("mcp")
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // 応答やログに子の環境情報・実行内容を漏らさない。
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().context("fastsh pid")?;
        let started_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        let mut out = child.stdin.take().context("fastsh stdin")?;
        let mut input = BufReader::new(child.stdout.take().context("fastsh stdout")?).lines();
        let init = json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{"protocolVersion":"2024-11-05", "capabilities":{},
                      "clientInfo":{"name":"home-mcp-gateway","version":"1.0.0"}}
        });
        write_frame(&mut out, init).await?;
        let (id, msg) = response(&mut input).await?;
        if id != 1 || !msg["result"].is_object() {
            bail!("fastsh initialize failed: {}", msg["error"]);
        }
        let version = msg["result"]["serverInfo"]["version"]
            .as_str()
            .map(str::to_owned);
        write_frame(
            &mut out,
            json!({"jsonrpc":"2.0", "method":"notifications/initialized", "params":{}}),
        )
        .await?;

        let (requests, rx) = mpsc::channel(64);
        let (shutdown, stop) = oneshot::channel();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = stop => (),
                _ = child.wait() => return,
                _ = exchange(rx, input, out) => (),
            }
            let _ = child.kill().await;
        });
        Ok(Self {
            pid,
            started_at,
            version,
            requests,
            shutdown,
            task,
        })
    }
}

fn arguments(name: &str, a: &Value) -> Result<(Value, Duration)> {
    let mut args = a
        .as_object()
        .context("fastsh arguments must be an object")?
        .clone();
    args.retain(|_, value| !value.is_null());
    let (default_seconds, grace) = match name {
        "run" => (120, 15),
        "run_batch" => (180, 30),
        _ => (60, 15),
    };
    if name != "session" {
        args.entry("compact").or_insert(Value::Bool(false));
    }
    if name == "run_batch" {
        args.entry("fail_fast").or_insert(Value::Bool(false));
    }
    let limit = match args.get("timeout_ms").and_then(Value::as_u64) {
        Some(ms) if ms > 0 => Duration::from_millis(ms) + Duration::from_secs(grace),
        _ => Duration::from_secs(default_seconds),
    };
    Ok((json!({"name":name,"arguments":args}), limit))
}

async fn invoke(name: &str, a: &Value) -> Result<Value> {
    let (params, limit) = arguments(name, a)?;
    let (pid, requests) = {
        let mut slot = RESIDENT.lock().await;
        if slot.as_ref().is_none_or(|c| c.requests.is_closed()) {
            *slot = Some(
                timeout(Duration::from_secs(10), Resident::launch())
                    .await
                    .context("fastsh initialize timed out")??,
            );
        }
        let c = slot.as_ref().context("fastsh process is not running")?;
        (c.pid, c.requests.clone())
    };
    let start = Instant::now();
    let deadline = start
        .checked_add(limit)
        .context("fastsh timeout_ms is too large")?;
    let (reply, rx) = oneshot::channel();
    timeout_at(
        deadline,
        requests.send(Request {
            params,
            deadline,
            reply,
        }),
    )
    .await
    .context("fastsh request timed out before dispatch")?
    .map_err(|_| anyhow::anyhow!("fastsh process is not running"))?;
    let msg = timeout_at(deadline, rx)
        .await
        .with_context(|| {
            format!(
                "fastsh RPC 'tools/call' timed out after {:.1}s",
                limit.as_secs_f64()
            )
        })?
        .context("fastsh process exited unexpectedly")?;
    if let Some(error) = msg.get("error") {
        bail!("fastsh tool '{name}' RPC error: {error}");
    }
    let result = msg
        .get("result")
        .filter(|r| r.is_object())
        .context("invalid fastsh RPC result")?;
    let is_error = result["isError"].as_bool().unwrap_or(false);
    let text = result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    Ok(json!({
        "ok": !is_error, "is_error": is_error, "text": text, "pid": pid,
        "duration_sec": (start.elapsed().as_secs_f64()*1e6).round()/1e6, "backend": "fastsh"
    }))
}

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    let tool = match name {
        "fastsh_run" => "run",
        "fastsh_run_batch" => "run_batch",
        "fastsh_session" => "session",
        _ => return None,
    };
    Some(invoke(tool, a).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[test]
    fn disabled_and_invalid_config_never_fall_back_to_path() {
        let mut env = crate::environment();
        env.insert("HOME_MCP_FASTSH_ENABLED".into(), " Off ".into());
        assert_eq!(binary(&env), (false, None));
        env.insert("HOME_MCP_FASTSH_ENABLED".into(), "1".into());
        env.insert("HOME_MCP_FASTSH_PATH".into(), "./no-such-fastsh.exe".into());
        assert_eq!(binary(&env), (true, None));
    }

    #[test]
    fn preserves_arguments_and_deadlines() -> Result<()> {
        let (params, limit) = arguments("run", &json!({"cmd":"echo 1","cwd":null}))?;
        assert_eq!(
            params,
            json!({"name":"run","arguments":{"cmd":"echo 1","compact":false}})
        );
        assert_eq!(limit, Duration::from_secs(120));
        let (params, limit) = arguments("run_batch", &json!({"cmds":["echo x"],"timeout_ms":320}))?;
        assert_eq!(params["arguments"]["fail_fast"], false);
        assert_eq!(limit, Duration::from_millis(30320));
        let (params, limit) = arguments("session", &json!({"action":"read","id":"s1"}))?;
        assert_eq!(params["arguments"], json!({"action":"read","id":"s1"}));
        assert_eq!(limit, Duration::from_secs(60));
        Ok(())
    }

    fn request(tag: &str, ttl: Duration) -> (Request, oneshot::Receiver<Value>) {
        let (reply, rx) = oneshot::channel();
        (
            Request {
                params: json!({"tag":tag}),
                deadline: Instant::now() + ttl,
                reply,
            },
            rx,
        )
    }

    #[tokio::test]
    async fn routes_interleaved_replies_and_drops_abandoned_requests() -> Result<()> {
        let (tx, rx) = mpsc::channel(8);
        let (reader, mut server) = duplex(512);
        let (writer, client) = duplex(512);
        let mut records = BufReader::new(client).lines();
        let ttl = Duration::from_secs(5);
        let (abandoned, dropped) = request("abandoned", ttl);
        drop(dropped);
        let (expired, expired_rx) = request("expired", Duration::ZERO);
        let (first, a) = request("one", ttl);
        let (second, b) = request("two", ttl);
        for msg in [abandoned, expired, first, second] {
            tx.send(msg).await?;
        }
        let task = tokio::spawn(exchange(rx, BufReader::new(reader).lines(), writer));
        assert!(timeout(ttl, expired_rx).await?.is_err());
        let (id_a, req_a) = timeout(ttl, response(&mut records)).await??;
        let (id_b, req_b) = timeout(ttl, response(&mut records)).await??;
        assert_eq!(req_a["params"]["tag"], "one");
        assert_eq!(req_b["params"]["tag"], "two");
        server
            .write_all(b"note\n{\"id\":false}\n{\"method\":\"notify\"}\n")
            .await?;
        write_frame(&mut server, json!({"id":id_b,"result":"second"})).await?;
        assert_eq!(timeout(ttl, b).await??["result"], "second");
        // 送信済みで結果不明のまま切断。再送せず、この世代の待機をすべて解除。
        drop(server);
        assert!(timeout(ttl, a).await?.is_err());
        assert!(timeout(ttl, task).await??.is_err());
        assert!(tx.is_closed());
        assert!(records.next_line().await?.is_none());
        assert_ne!(id_a, id_b);
        Ok(())
    }

    #[tokio::test]
    async fn partial_write_times_out_and_retires_connection() -> Result<()> {
        let (tx, rx) = mpsc::channel(1);
        let (reader, _server) = duplex(1);
        let (writer, _client) = duplex(1);
        let (msg, response) = request("too large", Duration::from_millis(100));
        tx.send(msg).await?;
        let result = timeout(
            Duration::from_secs(5),
            exchange(rx, BufReader::new(reader).lines(), writer),
        )
        .await?;
        assert!(result.is_err_and(|e| e.to_string().contains("write timed out")));
        assert!(tx.is_closed());
        assert!(response.await.is_err());
        Ok(())
    }

    async fn live_calls() -> Result<()> {
        let one = json!({"cmd":"echo 一番"});
        let two = json!({"cmd":"echo 二番"});
        let (a, b) = tokio::join!(call("fastsh_run", &one), call("fastsh_run", &two));
        let a = a.context("fastsh_run")??;
        let b = b.context("fastsh_run")??;
        anyhow::ensure!(a["pid"] == b["pid"] && status().await["pid"] == a["pid"]);
        anyhow::ensure!(a["text"].as_str().is_some_and(|s| s.contains("一番")));
        anyhow::ensure!(b["text"].as_str().is_some_and(|s| s.contains("二番")));
        let batch = invoke(
            "run_batch",
            &json!({"jobs":[
                {"id":"a","cmd":"echo seed"},
                {"id":"b","cmd":"echo result:$OUT_a","after":["a"]}
            ]}),
        )
        .await?;
        anyhow::ensure!(batch["ok"] == true);
        anyhow::ensure!(
            batch["text"]
                .as_str()
                .is_some_and(|s| s.contains("result:seed"))
        );
        let failure = invoke("run", &json!({"cmd":"exit 7"})).await?;
        anyhow::ensure!(failure["ok"] == false && failure["is_error"] == true);
        let start = invoke("session", &json!({
                "action":"start",
                "cmd":r#"python -u -c "import sys; print('READY'); print('ECHO:' + sys.stdin.readline().strip())""#,
                "wait_for":"READY", "timeout_ms":10000
            })).await?;
        let id = start["text"]
            .as_str()
            .and_then(|s| {
                s.split_whitespace()
                    .map(|v| v.trim_matches([':', ',', '[', ']', '(', ')']))
                    .find(|v| {
                        v.strip_prefix('s')
                            .is_some_and(|n| n.parse::<u64>().is_ok())
                    })
            })
            .context("fastsh session id")?;
        // 待機中の呼び出しだけをキャンセルし、同じプロセスのセッションを再利用。
        let wait = timeout(
            Duration::from_millis(100),
            invoke(
                "session",
                &json!({
                    "action":"read","id":id,"wait_for":"never-arrives","timeout_ms":1000
                }),
            ),
        )
        .await;
        let written = invoke(
            "session",
            &json!({
                "action":"write","id":id,"input":"pong\n","wait_for":"ECHO:pong","timeout_ms":5000
            }),
        )
        .await;
        let _ = invoke("session", &json!({"action":"kill","id":id})).await?;
        anyhow::ensure!(wait.is_err());
        let written = written?;
        anyhow::ensure!(written["pid"] == a["pid"]);
        anyhow::ensure!(
            written["text"]
                .as_str()
                .is_some_and(|s| s.contains("ECHO:pong"))
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "fastsh.exe の実機検証"]
    async fn resident_fastsh_live() -> Result<()> {
        let result = live_calls().await;
        close_all().await;
        assert_eq!(status().await["running"], false);
        result
    }
}
