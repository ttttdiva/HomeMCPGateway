use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    process::Child,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::task::spawn_blocking;
use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, GetProcessTimes, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        TerminateProcess, WaitForSingleObject,
    },
};

mod snapshot;
use snapshot::{details, entries, suspended};

const WINDOWS_EPOCH: u64 = 116_444_736_000_000_000;

struct Background {
    child: Mutex<Child>,
    dir: PathBuf,
}

// None は Codex 起動ポリシーを適用した外部ワーカーの管理下。
type Registry = HashMap<u32, Option<Arc<Background>>>;
static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn remember_worker(pid: u32) {
    registry().insert(pid, None);
}

pub(super) async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    if !matches!(
        name,
        "start_process" | "list_processes" | "process_status" | "kill_process"
    ) {
        return None;
    }
    if name == "start_process"
        && a["command"]
            .as_str()?
            .to_ascii_lowercase()
            .contains("codex")
    {
        return None;
    }
    let pid = a["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
    if pid.is_some_and(|p| matches!(registry().get(&p), Some(None))) {
        return None;
    }
    let (name, args) = (name.to_owned(), a.clone());
    Some(
        spawn_blocking(move || match name.as_str() {
            "start_process" => start(&args, &std::env::temp_dir()),
            "list_processes" => list(&args),
            "process_status" => status(
                pid.context("pid が不正です")?,
                args["tail_chars"].as_i64().unwrap_or(20000),
            ),
            "kill_process" => kill(
                pid.context("pid が不正です")?,
                args["recursive"] != false,
                args["force"] != false,
            ),
            _ => bail!("不明なプロセス操作です"),
        })
        .await
        .unwrap_or_else(|e| Err(e.into())),
    )
}

fn start(a: &Value, base: &Path) -> Result<Value> {
    let (cmd, raw) = crate::commands::prepare("run_command", a)?;
    let mut cmd = cmd.into_std();
    use std::os::windows::process::CommandExt;
    let dir = base.join(format!(
        "home_mcp_process_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let stdout = dir.join("stdout.log");
    let stderr = dir.join("stderr.log");
    fs::create_dir(&dir)?;
    let mut spawn = || -> io::Result<Child> {
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
            .stdout(File::create_new(&stdout)?)
            .stderr(File::create_new(&stderr)?)
            .spawn()
    };
    let child = match spawn() {
        Ok(child) => child,
        Err(e) => {
            drop(cmd);
            let _ = fs::remove_file(&stdout);
            let _ = fs::remove_file(&stderr);
            let _ = fs::remove_dir(&dir);
            return Err(e.into());
        }
    };
    let pid = child.id();
    registry().insert(
        pid,
        Some(Arc::new(Background {
            child: Mutex::new(child),
            dir,
        })),
    );
    Ok(json!({"pid":pid,"command":raw,"cwd":a["cwd"],"stdout_path":stdout,"stderr_path":stderr}))
}

fn open(pid: u32, access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: 成功時のみ、新規プロセスハンドルを OwnedHandle に移す。
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | access, 0, pid);
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(h))
    }
}

fn birth(handle: &OwnedHandle) -> io::Result<u64> {
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: 所有中のプロセスと独立した4個の書き込み先。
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
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn list(a: &Value) -> Result<Value> {
    let detailed = a["include_details"]
        .as_bool()
        .or_else(|| a["detailed"].as_bool())
        .unwrap_or(false);
    let needle = a["name_contains"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    let states = detailed.then(suspended).unwrap_or_default();
    let mut processes = Vec::new();
    for row in entries()? {
        let proc = open(row.pid, 0).ok();
        let mut out = details(&row, proc.as_ref(), detailed);
        if !needle.is_empty() {
            let cmd = out["cmdline"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            let text = format!(
                "{} {} {cmd}",
                row.name,
                out["exe"].as_str().unwrap_or_default()
            );
            if !text.to_lowercase().contains(&needle) {
                continue;
            }
        }
        out["username"] = json!(proc.as_ref().and_then(snapshot::username));
        if detailed {
            out["ppid"] = json!(row.ppid);
            out["status"] = json!(if states.contains(&row.pid) {
                "stopped"
            } else {
                "running"
            });
        }
        processes.push(out);
    }
    processes.sort_unstable_by_key(|p| p["pid"].as_u64());
    Ok(json!({"processes":processes}))
}

fn status(pid: u32, limit: i64) -> Result<Value> {
    let registered = registry().get(&pid).cloned().flatten();
    let mut out = json!({"pid":pid,"running":false,"process_error":format!("psutil.NoSuchProcess(pid={pid})")});
    if let Some(row) = entries()?.into_iter().find(|e| e.pid == pid) {
        match open(pid, 0) {
            Ok(handle) => {
                out = details(&row, Some(&handle), true);
                out["running"] = json!(true);
                out["status"] = json!(if suspended().contains(&pid) {
                    "stopped"
                } else {
                    "running"
                });
            }
            Err(e) => out["process_error"] = json!(e.to_string()),
        }
    }
    if let Some(reg) = registered {
        let exit = reg
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_wait()?;
        out["returncode"] = json!(exit.and_then(|s| s.code()).map(|n| n as u32));
        for key in ["stdout", "stderr"] {
            let path = reg.dir.join(format!("{key}.log"));
            match tail(&path, limit) {
                Ok(text) => {
                    out[key] = json!(text);
                    out[format!("{key}_path")] = json!(path);
                }
                Err(e) => out[format!("{key}_error")] = json!(e.to_string()),
            }
        }
    }
    Ok(out)
}

fn tail(path: &Path, limit: i64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let max = if limit > 0 {
        (limit as u64).saturating_mul(4).saturating_add(8)
    } else {
        len
    };
    let offset = len.saturating_sub(max);
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(len - offset).read_to_end(&mut bytes)?;
    // 末尾の読み取り範囲が UTF-8 の途中から始まった場合に補正する。
    let skip = if offset > 0 {
        bytes
            .iter()
            .take(3)
            .take_while(|b| **b & 0xc0 == 0x80)
            .count()
    } else {
        0
    };
    let (mut text, _) = crate::commands::decode(&bytes[skip..], 0);
    if limit > 0
        && let Some((index, _)) = text.char_indices().rev().nth(limit as usize - 1)
    {
        text.drain(..index);
    }
    Ok(text)
}

fn kill(pid: u32, recursive: bool, force: bool) -> Result<Value> {
    // PID の再利用による誤停止を防ぐ。親の作成時刻以前と一覧取得後の PID を除外し、
    // 停止操作と待機では検証時と同じハンドルだけを使う。
    let access = PROCESS_SYNCHRONIZE | PROCESS_TERMINATE;
    let parent = open(pid, access)?;
    // SAFETY: レジストリに残る終了済みプロセスの子孫を後から停止しない。
    ensure!(
        unsafe { WaitForSingleObject(parent.as_raw_handle(), 0) } == WAIT_TIMEOUT,
        "NoSuchProcess: process no longer exists (pid={pid})"
    );
    let since = birth(&parent)?;
    let mut targets = vec![(pid, parent, since)];
    if recursive {
        let cutoff = WINDOWS_EPOCH
            + (SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_nanos()
                / 100) as u64;
        let mut children = HashMap::<u32, Vec<u32>>::new();
        for row in entries()? {
            if row.pid != pid && row.pid != 0 {
                children.entry(row.ppid).or_default().push(row.pid);
            }
        }
        let mut index = 0;
        while index < targets.len() {
            let (parent, _, born) = targets[index];
            for child in children.remove(&parent).into_iter().flatten() {
                let process = match open(child, access) {
                    Ok(p) => p,
                    Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => continue,
                    Err(e) => return Err(e.into()),
                };
                let when = birth(&process)?;
                if (born..=cutoff).contains(&when) {
                    targets.push((child, process, when));
                }
            }
            index += 1;
        }
    }
    let mut acted = Vec::new();
    for (id, process, _) in &targets {
        // SAFETY: 待機・終了権付きで取得したハンドルを保持中。
        // Windows の psutil では terminate と kill は同じ操作。
        unsafe {
            let handle = process.as_raw_handle();
            if WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 {
                continue;
            }
            if TerminateProcess(handle, 1) == 0 {
                let e = io::Error::last_os_error();
                if WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 {
                    continue;
                }
                return Err(e.into());
            }
            acted.push(*id);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    for (_, process, _) in &targets {
        let millis = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        // SAFETY: 上の検証済みハンドルを待つ。
        let code = unsafe { WaitForSingleObject(process.as_raw_handle(), millis) };
        ensure!(
            matches!(code, WAIT_TIMEOUT | WAIT_OBJECT_0),
            "停止待機に失敗しました"
        );
    }
    registry().remove(&pid);
    Ok(json!({"pid":pid,"affected_pids":acted,"force":force}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> Result<tempfile::TempDir> {
        let checkout = dunce::canonicalize(crate::root())?;
        let base = checkout.join(".local/tmp");
        fs::create_dir_all(&base)?;
        let base = dunce::canonicalize(base)?;
        ensure!(base.starts_with(checkout), "検証領域がリポジトリ外です");
        let temp = dunce::canonicalize(std::env::temp_dir())?;
        let target = if temp.starts_with(&base) { temp } else { base };
        Ok(tempfile::Builder::new()
            .prefix("gateway-process-")
            .tempdir_in(target)?)
    }

    struct TestProcess(u32);
    impl Drop for TestProcess {
        fn drop(&mut self) {
            if registry().get(&self.0).is_some_and(Option::is_some) {
                let _ = kill(self.0, true, true);
                registry().remove(&self.0);
            }
        }
    }

    #[tokio::test]
    async fn live_metadata_and_filters() -> Result<()> {
        let pid = std::process::id();
        let info = call("process_status", &json!({"pid":pid}))
            .await
            .context("process_status")??;
        assert_eq!(info["running"], true);
        assert_eq!(info["status"], "running");
        assert!(info["cmdline"].as_array().is_some_and(|a| !a.is_empty()));
        assert!(info["create_time"].as_f64().is_some_and(|v| v > 0.0));
        for detailed in [false, true] {
            let args = json!({"name_contains":info["name"],"include_details":detailed,"detailed":!detailed});
            let result = call("list_processes", &args)
                .await
                .context("list_processes")??;
            let row = result["processes"]
                .as_array()
                .and_then(|rows| rows.iter().find(|r| r["pid"] == pid))
                .context("自プロセスがありません")?;
            assert_eq!(row["name"], info["name"]);
            assert_eq!(row["cmdline"], info["cmdline"]);
            assert!(row["username"].is_string());
            for key in ["ppid", "status", "create_time"] {
                assert_eq!(row.get(key).is_some(), detailed);
            }
        }
        assert!(
            call("start_process", &json!({"command":"codex"}))
                .await
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn suspended_process_detection() -> Result<()> {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
        let (cmd, _) = crate::commands::prepare(
            "run_command",
            &json!({"command":"exit /b 0","cwd":crate::root()}),
        )?;
        let mut child = cmd
            .into_std()
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        let state = status(child.id(), 0);
        child.kill()?;
        child.wait()?;
        assert_eq!(state?["status"], "stopped");
        Ok(())
    }

    #[test]
    fn completed_child_and_unicode_tails() -> Result<()> {
        let base = scratch()?;
        let out = start(
            &json!({
                "cwd":crate::root(),
                "command":"echo %GATEWAY_TEST_PROCESS% & echo problem 1>&2 & exit /b 7",
                "env":{"GATEWAY_TEST_PROCESS":"message"}
            }),
            base.path(),
        )?;
        let child = TestProcess(out["pid"].as_u64().context("pid")? as u32);
        let proc = open(child.0, PROCESS_SYNCHRONIZE)?;
        // SAFETY: 自分で起動したコマンドを待機。
        assert_eq!(
            unsafe { WaitForSingleObject(proc.as_raw_handle(), 5000) },
            WAIT_OBJECT_0
        );
        let result = status(child.0, 0)?;
        assert_eq!(result["running"], false);
        assert_eq!(result["returncode"], 7);
        assert!(kill(child.0, true, true).is_err());
        assert_eq!(result["stdout"].as_str().map(str::trim), Some("message"));
        assert_eq!(result["stderr"].as_str().map(str::trim), Some("problem"));
        assert_eq!(result["stdout_path"], out["stdout_path"]);
        let path = base.path().join("unicode.txt");
        fs::write(&path, "文字列".repeat(100) + "🍵茶")?;
        assert_eq!(tail(&path, 2)?, "🍵茶");
        registry().remove(&child.0);
        Ok(())
    }

    #[tokio::test]
    async fn stop_own_child_and_descendant() -> Result<()> {
        let base = scratch()?;
        let out = start(
            &json!({"command":"ping.exe -n 10 127.0.0.1", "cwd":crate::root()}),
            base.path(),
        )?;
        let child = TestProcess(out["pid"].as_u64().context("pid")? as u32);
        let deadline = Instant::now() + Duration::from_secs(5);
        let descendant = loop {
            if let Some(row) = entries()?
                .into_iter()
                .find(|r| r.ppid == child.0 && r.name.eq_ignore_ascii_case("ping.exe"))
            {
                break row.pid;
            }
            ensure!(Instant::now() < deadline, "子プロセス未検出");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let handle = open(descendant, PROCESS_SYNCHRONIZE)?;
        let result = call("kill_process", &json!({"pid":child.0,"force":false}))
            .await
            .context("kill_process")??;
        let affected = result["affected_pids"]
            .as_array()
            .context("affected_pids")?;
        assert!(affected.contains(&json!(child.0)));
        assert!(affected.contains(&json!(descendant)));
        assert_eq!(result["force"], false);
        // SAFETY: 事前に取得した、自分の子孫プロセスのハンドル。
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 2000) },
            WAIT_OBJECT_0
        );
        assert!(!registry().contains_key(&child.0));
        Ok(())
    }
}
