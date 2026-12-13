use std::{
    fs, io,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use serde_json::{Value, json};

pub(crate) fn active(value: &Value) -> bool {
    matches!(
        value["status"].as_str(),
        Some("starting" | "running" | "stopping")
    )
}

pub(super) fn log<'a>(item: &'a Value, name: &str) -> Option<&'a Path> {
    item[format!("{name}_path")]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(Path::new)
}

pub(super) fn modified(path: &Path) -> Option<f64> {
    let meta = path.metadata().ok()?;
    (meta.len() > 0).then_some(
        meta.modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64(),
    )
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn read(path: &Path) -> io::Result<Value> {
    // std::fs::read は Windows で FILE_SHARE_DELETE を有効にする。
    // ワーカーの原子的置換に伴う一過性の共有違反だけをリトライする。
    for attempt in 0.. {
        match fs::read(path) {
            Err(e)
                if attempt < 19
                    && (e.kind() == io::ErrorKind::PermissionDenied
                        || matches!(e.raw_os_error(), Some(32 | 33))) =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            result => return Ok(serde_json::from_slice(&result?)?),
        }
    }
    unreachable!()
}

#[cfg(windows)]
fn process(pid: u32) -> Result<(f64, bool), &'static str> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            WaitForSingleObject,
        },
    };
    // 同じ照会専用ハンドルから起動時刻と終了状態を取得し、PID 再利用を区別する。
    // SAFETY: OpenProcess の非 null 戻り値の所有権を直ちに OwnedHandle へ渡す。
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        return Err(
            if io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                "missing"
            } else {
                "access_denied"
            },
        );
    }
    // SAFETY: 新しい所有ハンドルであり、他に解放する側はない。
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: ハンドルの寿命内で、独立した FILETIME 出力領域を渡す。
    if unsafe {
        GetProcessTimes(
            handle.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err("access_denied");
    }
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    // SAFETY: PROCESS_SYNCHRONIZE のある生存中のハンドルを待ち時間ゼロで照会する。
    let running = match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => false,
        WAIT_TIMEOUT => true,
        _ => return Err("access_denied"),
    };
    Ok((ticks as f64 / 10_000_000. - 11_644_473_600., running))
}

fn identity(pid: &Value, timestamp: &Value) -> &'static str {
    let Some(id) = pid
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|n| *n > 0)
    else {
        return "missing";
    };
    let Some(start) = timestamp.as_f64().filter(|v| *v > 0.) else {
        return "missing";
    };
    #[cfg(windows)]
    match process(id) {
        Ok((actual, _)) if (actual - start).abs() > 0.001 => "pid_reused",
        Ok((_, true)) => "alive",
        Ok((_, false)) => "missing",
        Err(reason) => reason,
    }
    #[cfg(not(windows))]
    {
        let _ = (id, start);
        "access_denied"
    }
}

fn gone(identity: &str) -> bool {
    matches!(identity, "missing" | "pid_reused")
}

#[cfg(all(test, windows))]
#[test]
fn id_requires_matching_creation_time() -> Result<()> {
    let pid = std::process::id();
    let (created, running) = process(pid).map_err(anyhow::Error::msg)?;
    assert!(running);
    assert_eq!(identity(&json!(pid), &json!(created)), "alive");
    assert_eq!(identity(&json!(pid), &json!(created - 100.)), "pid_reused");
    assert_eq!(identity(&json!(pid), &Value::Null), "missing");
    let mut item = json!({"status":"running","transport":"codex_app_server"});
    diagnose(&mut item, "alive", "missing");
    assert_eq!(item["status"], "unknown");
    assert_eq!(item["error_code"], "control_lost");
    Ok(())
}

pub(super) fn inspect(dir: &Path, id: &str, only_active: bool) -> Result<Option<Value>> {
    let path = dir.join("metadata.json");
    let mut item = match read(&path) {
        Ok(item) => item,
        Err(e) if e.kind() == io::ErrorKind::NotFound && dir.exists() => {
            return Ok((!only_active).then(|| {
                json!({
                    "job_id": id, "status": "unknown", "error_code": "reservation_incomplete",
                    "process_identity": "missing", "worker_identity": "missing"
                })
            }));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            anyhow::bail!(
                "FileNotFoundError: [Errno 2] No such file or directory: '{}'",
                path.display()
            );
        }
        Err(e) => return Err(e.into()),
    };
    if only_active
        && matches!(
            item["status"].as_str(),
            Some("exited" | "failed" | "stopped")
        )
    {
        return Ok(None);
    }
    // starting → running → exited が照会中にまとめて発行された場合も
    // 「ワーカー消失」と誤判定しないよう、終了観測後は最大 2 回読み直す。
    let mut retries = 2;
    let (child, worker) = loop {
        ensure!(item["status"].is_string(), "invalid job metadata");
        let child = identity(&item["pid"], &item["process_create_time"]);
        let worker = identity(&item["worker_pid"], &item["worker_create_time"]);
        if retries == 0 || !active(&item) || !gone(worker) {
            break (child, worker);
        }
        let next = read(&path)?;
        if next == item {
            break (child, worker);
        }
        retries -= 1;
        item = next;
    };
    item["process_identity"] = json!(child);
    item["worker_identity"] = json!(worker);
    if item["status"] == "starting"
        && gone(worker)
        && gone(child)
        && let Some(detail) = worker_failure(dir)
    {
        item["status"] = json!("unknown");
        item["error_code"] = json!("worker_metadata_save_failed");
        item["error_detail"] = detail;
    }
    diagnose(&mut item, child, worker);
    if only_active && !active(&item) {
        return Ok(None);
    }
    if let Some(start) = item["started_at"].as_f64() {
        let end = item["finished_at"].as_f64().unwrap_or_else(now);
        item["elapsed_sec"] = json!(((end - start).max(0.) * 1000.).round_ties_even() / 1000.);
    }
    let latest = ["stdout", "stderr"]
        .iter()
        .filter_map(|name| modified(log(&item, name)?))
        .reduce(f64::max);
    item["last_output_at"] = json!(latest);
    Ok(Some(item))
}

fn diagnose(item: &mut Value, child: &str, worker: &str) {
    if !active(item)
        || item["_stop_targets"]
            .as_object()
            .is_some_and(|targets| !targets.is_empty())
        || item["_stop_targets"]
            .as_array()
            .is_some_and(|targets| !targets.is_empty())
    {
        return;
    }
    if item["transport"] == "codex_app_server" && gone(worker) && child == "alive" {
        item["status"] = json!("unknown");
        item["error_code"] = json!("control_lost");
        item["error"] = json!("The app-server supervisor is unavailable");
    } else if gone(worker) && child == "pid_reused" {
        item["status"] = json!("lost");
        item["error"] = json!("PID was reused; the unrelated process will not be signalled");
    } else if gone(worker)
        && child == "missing"
        && (item["status"] != "starting"
            || item["started_at"].as_f64().is_some_and(|t| now() - t > 15.))
    {
        item["status"] = json!("lost");
        item["error"] = json!("Worker and job are gone; exit code cannot be recovered");
    } else if child == "access_denied" {
        item["status"] = json!("unknown");
        item["error"] = json!("Access denied when verifying process identity");
    }
}

// 失敗時の補助ファイルは非公開。コマンドや環境変数を含まない型・値だけを抽出する。
fn worker_failure(dir: &Path) -> Option<Value> {
    let raw: Value =
        serde_json::from_slice(&fs::read(dir.join("worker.failure.json")).ok()?).ok()?;
    let stage = raw["stage"].as_str()?;
    let kind = raw["exception_type"].as_str()?;
    if raw["schema"].as_u64() != Some(1)
        || !matches!(
            stage,
            "worker_pid_metadata_save"
                | "launch_fence_consumed_metadata_save"
                | "worker_error_metadata_save"
        )
        || kind.is_empty()
        || kind.len() > 80
        || !kind.bytes().enumerate().all(|(i, b)| {
            b == b'_' || b.is_ascii_alphabetic() || (i > 0 && (b == b'.' || b.is_ascii_digit()))
        })
    {
        return None;
    }
    let message = match raw["message"].as_str().unwrap_or_default() {
        s @ ("Metadata replacement hit a Windows sharing violation."
        | "Metadata replacement was denied by the operating system."
        | "Worker metadata could not be persisted before process launch."
        | "Worker error state could not be persisted."
        | "Worker operation failed; argument and environment values are omitted.") => s,
        _ => "Worker metadata update failed; detailed error text was omitted.",
    };
    let at_utc = raw["at_utc"]
        .as_str()
        .filter(|s| {
            matches!(s.len(), 20 | 22..=27)
                && s.ends_with('Z')
                && s.parse::<jiff::Timestamp>().is_ok()
        })
        .unwrap_or_default();
    Some(json!({"stage": stage, "exception_type": kind,
        "errno": raw["errno"].as_i64(), "winerror": raw["winerror"].as_i64(),
        "message": message, "at_utc": at_utc, "worker_pid": raw["worker_pid"].as_u64().filter(|pid| *pid > 0)
    }))
}
