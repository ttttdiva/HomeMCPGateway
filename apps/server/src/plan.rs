//! 検証済みの読み取り操作だけを順番に実行する。失敗時には完了部分を返す。

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tokio::{
    fs,
    io::AsyncReadExt,
    time::{Instant, timeout_at},
};

mod output;
#[cfg(test)]
mod tests;
mod validate;

struct Plan {
    steps: Vec<Step>,
    total: Duration,
    per_step: Duration,
    cap: usize,
}

struct Step {
    operation: &'static str,
    args: Value,
}

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    if name != "local_read_plan" {
        return None;
    }
    let plan = match validate::parse(a) {
        Ok(plan) => plan,
        Err(error) => return Some(Err(error)),
    };
    // Python 固有の文字コード・ユーザー名展開では既存の制限付き読み取りを利用する。
    // 委譲の可否は先頭ステップの実行より前に確定する。
    if plan.steps.iter().any(|step| {
        step.operation == "read_text"
            && (step.args["path"]
                .as_str()
                .is_some_and(|s| s.starts_with('~'))
                || !matches!(
                    step.args["encoding"]
                        .as_str()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .as_str(),
                    "utf-8" | "utf8" | "utf_8" | "utf-8-sig"
                ))
    }) {
        return None;
    }
    Some(Ok(execute(plan).await))
}

// 通常のファイルだけを対象に、最長 UTF-8 文字幅と BOM を含む読み取り上限を設定する。
async fn read_text(args: &Value) -> Result<Value> {
    let raw = args["path"].as_str().unwrap_or_default();
    let path: PathBuf = Path::new(raw)
        .components()
        .filter(|part| *part != Component::CurDir)
        .collect();
    let max = args["max_chars"].as_u64().unwrap_or(0);
    ensure!(
        (1..=65_536).contains(&max) && fs::metadata(&path).await.is_ok_and(|m| m.is_file()),
        "regular_file_required"
    );
    let file = fs::File::open(&path).await?;
    ensure!(file.metadata().await?.is_file(), "regular_file_required");
    let mut bytes = Vec::new();
    file.take(4 * (max + 1) + 3).read_to_end(&mut bytes).await?;
    let data = if args["encoding"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("utf-8-sig"))
    {
        bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)
    } else {
        &bytes
    };
    let mut text = String::from_utf8_lossy(data)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let end = text.char_indices().nth(max as usize);
    if let Some((index, _)) = end {
        text.truncate(index);
    }
    Ok(json!({"path":path,"text":text,"truncated":end.is_some()}))
}

async fn invoke(mut step: Step, budget: Duration) -> Result<Value> {
    match step.operation {
        "read_text" => return read_text(&step.args).await,
        "search_text" | "glob_paths" => {
            let native = step.args["timeout_sec"].as_f64().unwrap_or(5.0);
            step.args["timeout_sec"] = json!(native.min(budget.as_secs_f64()));
        }
        "path_info" | "get_environment" => {}
        _ => anyhow::bail!("local_read_plan_invalid"),
    }
    crate::gateway::read_step(step.operation, &step.args).await
}

fn fail(payload: &mut Value, index: usize, status: &str, reason: &str) {
    payload["ok"] = json!(false);
    payload["status"] = json!(status);
    payload["failed_step"] = json!(index);
    payload["reason"] = json!(reason);
}

async fn execute(plan: Plan) -> Value {
    let start = Instant::now();
    let deadline = start + plan.total;
    let mut payload = json!({
        "ok":true, "status":"completed", "steps_total":plan.steps.len(),
        "steps_completed":0, "steps":[], "output_truncated":false
    });
    for (offset, step) in plan.steps.into_iter().enumerate() {
        let index = offset + 1;
        let started = Instant::now();
        let remaining = deadline.saturating_duration_since(started);
        if remaining.is_zero() {
            fail(&mut payload, index, "timed_out", "total_timeout");
            break;
        }
        let budget = plan.per_step.min(remaining);
        let end = started + budget;
        let mut entry = json!({"index":index,"operation":step.operation,"status":"completed"});
        let outcome = timeout_at(end, invoke(step, budget)).await;
        entry["duration_ms"] = json!(started.elapsed().as_micros() as f64 / 1000.);
        let mut timed_out = false;
        match outcome {
            Err(_) => timed_out = true,
            Ok(Err(error)) => {
                fail(&mut payload, index, "failed", "step_failed");
                entry["status"] = json!("failed");
                entry["error"] = json!("step_failed");
                entry["error_type"] = json!(match error
                    .downcast_ref::<std::io::Error>()
                    .map(|e| e.kind())
                {
                    Some(std::io::ErrorKind::NotFound) => "FileNotFoundError",
                    Some(std::io::ErrorKind::PermissionDenied) => "PermissionError",
                    Some(_) => "OSError",
                    None => "ValueError",
                });
            }
            Ok(Ok(value)) => {
                if value["timed_out"] == true || Instant::now() >= end {
                    timed_out = true;
                } else {
                    let (bounded, cut) = output::bounded(&value, plan.cap, 0);
                    if Instant::now() >= end {
                        timed_out = true;
                    } else {
                        entry["result"] = bounded;
                        if cut {
                            entry["result_truncated"] = json!(true);
                        }
                    }
                }
            }
        }
        if timed_out {
            let reason = if remaining < plan.per_step && Instant::now() >= deadline {
                "total_timeout"
            } else {
                "step_timeout"
            };
            fail(&mut payload, index, "timed_out", reason);
            entry["status"] = json!("timed_out");
            entry["error"] = json!(reason);
        }
        if let Some(steps) = payload["steps"].as_array_mut() {
            steps.push(entry);
        }
        output::fit(&mut payload, plan.cap, false);
        if payload["ok"] != true {
            break;
        }
    }
    payload["duration_sec"] = json!(start.elapsed().as_micros() as f64 / 1_000_000.);
    output::fit(&mut payload, plan.cap, true);
    payload
}
