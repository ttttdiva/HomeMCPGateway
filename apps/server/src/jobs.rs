//! 独立ワーカーが発行するジョブの読取専用ビュー。切断や待機の取消で
//! ジョブを終了させず、起動・停止・追加指示は引き続き正本の所有者に渡す。

mod projection;
mod snapshot;
#[cfg(test)]
mod tests;

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use projection::public;
pub(crate) use snapshot::active;
use snapshot::{inspect, log, modified};

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    if !cfg!(windows) || !matches!(name, "job_status" | "job_tail" | "job_wait" | "job_list") {
        return None;
    }
    Some(query(name, a).await)
}

fn jobs_root(runtime_dir: Option<&str>) -> PathBuf {
    let env = crate::environment();
    let variable = |name: &str| {
        env.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.is_empty())
    };
    let Some(runtime) = runtime_dir
        .filter(|s| !s.is_empty())
        .or_else(|| variable("HOME_MCP_RUNTIME_DIR"))
    else {
        return crate::root().join(".runtime/jobs");
    };
    let mut components = Path::new(runtime).components();
    let dir = if components
        .next()
        .is_some_and(|part| part.as_os_str() == "~")
        && let Some(home) = variable("USERPROFILE").or_else(|| variable("HOME"))
    {
        PathBuf::from(home).join(components.as_path())
    } else {
        PathBuf::from(runtime)
    };
    let absolute = dunce::canonicalize(&dir)
        .or_else(|_| std::path::absolute(&dir))
        .unwrap_or(dir);
    absolute.join("jobs")
}

fn canonical_id(job_id: &str) -> Result<String> {
    Ok(Uuid::parse_str(job_id)
        .context("ValueError: badly formed hexadecimal UUID string")?
        .to_string())
}

pub async fn status(job_id: &str, runtime_dir: Option<&str>) -> Result<Value> {
    let id = canonical_id(job_id)?;
    let runtime_dir = runtime_dir.map(str::to_owned);
    spawn_blocking(move || {
        let directory = jobs_root(runtime_dir.as_deref()).join(&id);
        inspect(&directory, &id, false)?
            .map(public)
            .context("job status missing")
    })
    .await?
}

async fn query(name: &str, a: &Value) -> Result<Value> {
    let runtime_dir = a["runtime_dir"].as_str();
    if name == "job_list" {
        let active_only = a["active_only"].as_bool().unwrap_or(false);
        let runtime_dir = runtime_dir.map(str::to_owned);
        return spawn_blocking(move || list(&jobs_root(runtime_dir.as_deref()), active_only))
            .await?;
    }
    let id = a["job_id"].as_str().context("job_id is required")?;
    match name {
        "job_tail" => {
            let limit = match a.get("max_bytes") {
                None => 20_000,
                Some(value) => value
                    .as_u64()
                    .or_else(|| {
                        value
                            .as_f64()
                            .filter(|n| *n >= 0. && n.fract() == 0.)
                            .map(|n| n as u64)
                    })
                    .context("ValueError: max_bytes must be nonnegative")?,
            };
            let mut result = status(id, runtime_dir).await?;
            spawn_blocking(move || {
                for name in ["stdout", "stderr"] {
                    let (contents, truncated) = match log(&result, name) {
                        Some(path) => tail(path, limit)?,
                        None => (String::new(), false),
                    };
                    result[name] = Value::String(contents);
                    result[format!("{name}_truncated")] = Value::Bool(truncated);
                }
                Ok(result)
            })
            .await?
        }
        "job_wait" => {
            let seconds = a["timeout_sec"].as_f64().unwrap_or(30.);
            ensure!(seconds >= 0., "ValueError: timeout_sec must be nonnegative");
            let start = Instant::now();
            let timeout = Duration::try_from_secs_f64(seconds)?;
            loop {
                let mut result = status(id, runtime_dir).await?;
                let waiting = active(&result);
                let remaining = timeout.saturating_sub(start.elapsed());
                if !waiting || remaining.is_zero() {
                    result["timed_out"] = Value::Bool(waiting);
                    if waiting {
                        return Ok(spawn_blocking(move || {
                            result["last_output"] = Value::String(last_output(&result));
                            result
                        })
                        .await?);
                    }
                    return Ok(result);
                }
                tokio::time::sleep(remaining.min(Duration::from_millis(100))).await;
            }
        }
        _ => status(id, runtime_dir).await,
    }
}

fn list(root: &Path, active_only: bool) -> Result<Value> {
    let mut jobs = Vec::new();
    let mut errors = Vec::new();
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(json!({"jobs": [], "errors": [], "jobs_omitted": 0}));
        }
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path().join("metadata.json");
        if !path.exists() {
            continue;
        }
        let candidate = canonical_id(&entry.file_name().to_string_lossy())
            .and_then(|id| inspect(&root.join(&id), &id, active_only));
        match candidate {
            Ok(Some(item)) => jobs.push(item),
            Ok(None) => {}
            Err(err) => {
                errors.push(json!({"path": path.to_string_lossy(), "error": err.to_string()}))
            }
        }
    }
    let started = |item: &Value| item["started_at"].as_f64().unwrap_or_default();
    jobs.sort_by(|a, b| started(b).total_cmp(&started(a)));
    let total = jobs.len();
    let mut size = 0;
    let jobs: Vec<_> = jobs
        .into_iter()
        .map(public)
        .take_while(|item| {
            size += projection::serialized_bytes(item);
            size <= 512 * 1024
        })
        .collect();
    let mut result = json!({"jobs_omitted": total - jobs.len()});
    result["jobs"] = Value::Array(jobs);
    result["errors"] = Value::Array(errors);
    Ok(result)
}

fn last_output(item: &Value) -> String {
    let mut newest = None;
    for name in ["stdout", "stderr"] {
        if let Some(path) = log(item, name)
            && let Some(time) = modified(path)
            && newest.is_none_or(|(previous, _)| time > previous)
        {
            newest = Some((time, path));
        }
    }
    newest
        .and_then(|(_, path)| tail(path, 4000).ok())
        .map(|(contents, _)| contents)
        .unwrap_or_default()
}

fn tail(path: &Path, limit: u64) -> io::Result<(String, bool)> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((String::new(), false)),
        Err(e) => return Err(e),
    };
    // 追記中のファイルでも最初の seek 時点の EOF までで止める。
    let end = file.seek(SeekFrom::End(0))?;
    let count = if limit == 0 { end } else { limit.min(end) };
    file.seek(SeekFrom::Start(end - count))?;
    let mut data = Vec::new();
    file.take(count).read_to_end(&mut data)?;
    let text = match std::str::from_utf8(&data) {
        Ok(s) => s.strip_prefix('\u{feff}').unwrap_or(s).to_owned(),
        Err(_) => encoding_rs::SHIFT_JIS
            .decode_without_bom_handling_and_without_replacement(&data)
            .unwrap_or_else(|| String::from_utf8_lossy(&data))
            .into_owned(),
    };
    Ok((text, count < end))
}
