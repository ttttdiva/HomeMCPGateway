//! 同期コマンドを同時に実行可能なまま待機する。入出力とプロセスの終了を一緒に監視する。
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

#[cfg(windows)]
mod job;
#[cfg(windows)]
pub(crate) use job::spawn;

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    // Codex 直接起動時の WindowsApps 判定は長時間ジョブと同じ実装を使う。
    // 一度でも spawn した要求は、成否にかかわらず再送しない。
    match name {
        "run_command"
            if a["command"]
                .as_str()
                .is_some_and(|s| s.to_lowercase().contains("codex")) =>
        {
            None
        }
        "run_command" | "run_powershell" | "run_python" => Some(run(name, a).await),
        _ => None,
    }
}

fn env_value<'a>(env: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn shell(raw: &str, env: &HashMap<String, String>) -> Result<Command> {
    #[cfg(windows)]
    {
        let exe = env_value(env, "COMSPEC")
            .map(PathBuf::from)
            .or_else(|| {
                env_value(env, "SYSTEMROOT").map(|root| Path::new(root).join(r"System32\cmd.exe"))
            })
            .context("COMSPEC と SystemRoot の両方が未設定です")?;
        // Python の shell=True と同じく、/c 以降のメタ文字と引用符は cmd が解釈する。
        let mut cmd = Command::new(exe);
        cmd.raw_arg(format!(r#"/c "{raw}""#));
        Ok(cmd)
    }
    #[cfg(not(windows))]
    {
        let _ = env;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", raw]);
        Ok(cmd)
    }
}

pub(crate) fn prepare(name: &str, a: &Value) -> Result<(Command, Value)> {
    let env = crate::environment();
    let (mut cmd, reported) = match name {
        "run_command" => {
            let raw = a["command"].as_str().context("command が必要です")?;
            (shell(raw, &env)?, json!(raw))
        }
        "run_python" => {
            let code = a["code"].as_str().context("code が必要です")?;
            let python = crate::python();
            let mut cmd = Command::new(&python);
            cmd.args(["-c", code]);
            (cmd, json!([python, "-c", code]))
        }
        "run_powershell" => {
            let script = a["script"].as_str().context("script が必要です")?;
            let path = env_value(&env, "PATH");
            let cwd = std::env::current_dir()?;
            let exe = ["pwsh", "powershell.exe", "powershell"]
                .into_iter()
                .find_map(|exe| which::which_in(exe, path, &cwd).ok())
                .context("PowerShell (pwsh or powershell.exe) was not found")?;
            let mut cmd = Command::new(&exe);
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
            (
                cmd,
                json!([exe, "-NoProfile", "-NonInteractive", "-Command", script]),
            )
        }
        _ => bail!("不明なコマンド形式です"),
    };
    if let Some(cwd) = a["cwd"].as_str().filter(|s| !s.is_empty()) {
        let cwd = Path::new(cwd);
        let expanded = cwd.strip_prefix("~").ok().and_then(|rest| {
            env_value(&env, "USERPROFILE")
                .or_else(|| env_value(&env, "HOME"))
                .map(|home| Path::new(home).join(rest))
        });
        cmd.current_dir(expanded.as_deref().unwrap_or(cwd));
    }
    cmd.env_clear().envs(env);
    if !a["env"].is_null() {
        for (name, value) in a["env"]
            .as_object()
            .context("env はオブジェクトで指定してください")?
        {
            cmd.env(
                name,
                value.as_str().context("環境変数の値には文字列が必要です")?,
            );
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok((cmd, reported))
}

// 指定文字数に対して必要な UTF-8 の最大バイト数と BOM、切り詰め判定分だけを保持する。
// 上限に達しても EOF まで読み捨てないと子が書き込み待ちになる。
async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    bytes: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<()> {
    if max == 0 {
        pipe.read_to_end(bytes).await?;
    } else {
        let limit = max.saturating_mul(4).saturating_add(7) as u64;
        (&mut pipe).take(limit).read_to_end(bytes).await?;
        tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    }
    Ok(())
}

fn system_encoding() -> &'static encoding_rs::Encoding {
    #[cfg(windows)]
    {
        // SAFETY: GetACP は引数を取らず、システムの ANSI コードページを参照するだけ。
        match unsafe { windows_sys::Win32::Globalization::GetACP() } {
            932 => encoding_rs::SHIFT_JIS,
            936 => encoding_rs::GBK,
            949 => encoding_rs::EUC_KR,
            950 => encoding_rs::BIG5,
            cp => encoding_rs::Encoding::for_label(format!("windows-{cp}").as_bytes())
                .unwrap_or(encoding_rs::UTF_8),
        }
    }
    #[cfg(not(windows))]
    encoding_rs::UTF_8
}

fn legacy_decode<'a>(
    bytes: &'a [u8],
    max: usize,
    encoding: &'static encoding_rs::Encoding,
) -> Option<std::borrow::Cow<'a, str>> {
    let decode = |data| encoding.decode_without_bom_handling_and_without_replacement(data);
    decode(bytes).or_else(|| {
        // 2 バイト文字の途中で drain の保存上限に達した場合だけ末尾を無視する。
        if max > 0 && bytes.len() == max.saturating_mul(4).saturating_add(7) {
            decode(&bytes[..bytes.len() - 1])
        } else {
            None
        }
    })
}

pub(crate) fn decode(bytes: &[u8], max: usize) -> (String, bool) {
    let prefix = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let utf8 = match std::str::from_utf8(prefix) {
        Ok(s) => Some(s),
        Err(e)
            if e.error_len().is_none() && max > 0 && e.valid_up_to() >= max.saturating_mul(4) =>
        {
            std::str::from_utf8(&prefix[..e.valid_up_to()]).ok()
        }
        _ => None,
    };
    let text = utf8.map(std::borrow::Cow::Borrowed).unwrap_or_else(|| {
        legacy_decode(bytes, max, system_encoding())
            .or_else(|| legacy_decode(bytes, max, encoding_rs::SHIFT_JIS))
            .unwrap_or_else(|| String::from_utf8_lossy(bytes))
    });
    if max > 0
        && let Some((end, _)) = text.char_indices().nth(max)
    {
        return (text[..end].to_owned(), true);
    }
    (text.into_owned(), false)
}

async fn run(name: &str, a: &Value) -> Result<Value> {
    let start = Instant::now();
    let max = a["max_output_chars"].as_u64().unwrap_or(0) as usize;
    let seconds = a["timeout_sec"].as_f64().unwrap_or(0.);
    let limit = (seconds > 0.)
        .then(|| Duration::try_from_secs_f64(seconds))
        .transpose()?;
    let (mut cmd, reported) = prepare(name, a)?;
    #[cfg(windows)]
    let (mut child, mut job) = spawn(&mut cmd)?;
    #[cfg(not(windows))]
    let mut child = cmd.kill_on_drop(true).spawn()?;
    let stdout = child
        .stdout
        .take()
        .context("標準出力の取得に失敗しました")?;
    let stderr = child
        .stderr
        .take()
        .context("標準エラー出力の取得に失敗しました")?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut timed_out = false;
    {
        let collect = async {
            tokio::try_join!(
                child.wait(),
                drain(stdout, &mut out, max),
                drain(stderr, &mut err, max)
            )
        };
        tokio::pin!(collect);
        if let Some(limit) = limit {
            match timeout(limit, &mut collect).await {
                Ok(status) => {
                    status?;
                    #[cfg(windows)]
                    job.disarm()?;
                }
                Err(_) => {
                    timed_out = true;
                    #[cfg(windows)]
                    drop(job);
                    // タイムアウト後も既受信分を保持しつつ、残りの回収を短時間に限定する。
                    let _ = timeout(Duration::from_millis(500), collect).await;
                }
            }
        } else {
            collect.await?;
            #[cfg(windows)]
            job.disarm()?;
        }
    }
    let code = child.try_wait()?.and_then(|s| s.code()).map(|n| n as u32);
    let (stdout, out_truncated) = decode(&out, max);
    let (stderr, err_truncated) = decode(&err, max);
    let mut result = json!({
        "command": reported, "cwd": a["cwd"], "returncode": code,
        "stdout": stdout, "stderr": stderr, "stdout_truncated": out_truncated,
        "stderr_truncated": err_truncated, "duration_sec": start.elapsed().as_secs_f64(),
    });
    if timed_out {
        result["timed_out"] = json!(true);
        result["timeout_sec"] = json!(seconds);
    }
    Ok(result)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };

    #[test]
    fn handles_bom_cp932_and_scalar_counts() {
        assert_eq!(
            decode("\u{feff}🍵茶\n".as_bytes(), 2),
            ("🍵茶".into(), true)
        );
        assert_eq!(
            legacy_decode(&[0x82, 0xa0, 0x82, 0xa2], 2, encoding_rs::SHIFT_JIS).as_deref(),
            Some("あい")
        );
        assert_eq!(
            legacy_decode(
                &[
                    0x82, 0xa0, 0x82, 0xa2, 0x82, 0xa4, 0x82, 0xa6, 0x82, 0xa8, 0x82
                ],
                1,
                encoding_rs::SHIFT_JIS
            )
            .as_deref(),
            Some("あいうえお")
        );
    }

    #[tokio::test]
    async fn command_keeps_shell_syntax_cwd_and_child_only_environment() -> Result<()> {
        let args = json!({"command":"cd && echo %HOME_MCP_TEST_TOKEN%", "cwd":crate::root(),
                          "env":{"Home_Mcp_Test_Token":"test-123"}});
        let result = run("run_command", &args).await?;
        assert_eq!(result["command"], args["command"]);
        assert_eq!(result["returncode"], 0);
        assert_eq!(result["cwd"], args["cwd"]);
        assert!(
            result["stdout"]
                .as_str()
                .is_some_and(|s| s.contains("test-123"))
        );
        assert!(result.get("timed_out").is_none());
        assert!(
            call("run_command", &json!({"command":"CODEX exec"}))
                .await
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn shell_preserves_nested_quotes_and_exit_code() -> Result<()> {
        let raw = format!(
            r#""{}" -c "import sys; print('quote test', file=sys.stderr); sys.exit(7)""#,
            crate::python().display()
        );
        let args = json!({"command":raw, "cwd":crate::root(), "timeout_sec":10});
        let result = run("run_command", &args).await?;
        assert_eq!(result["returncode"], 7, "{result}");
        assert_eq!(result["stderr"].as_str().map(str::trim), Some("quote test"));
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_python_and_powershell_drain_both_pipes() -> Result<()> {
        let py = json!({"code":"import sys; print('🍵'*100000); print('X'*100000,file=sys.stderr); sys.exit(7)",
            "max_output_chars": 2, "timeout_sec": 10, "cwd": crate::root(), "env": {"PYTHONIOENCODING":"utf-8"}});
        let ps =
            json!({"script":"Write-Output 'test 123'", "cwd": crate::root(), "timeout_sec": 10});
        let (python, shell) = tokio::try_join!(run("run_python", &py), run("run_powershell", &ps))?;
        assert_eq!(python["command"][1], "-c");
        assert_eq!(python["returncode"], 7);
        assert_eq!(python["stdout"], "🍵🍵");
        assert_eq!(python["stderr"], "XX");
        assert_eq!(python["stdout_truncated"], true);
        assert_eq!(python["stderr_truncated"], true);
        assert_eq!(shell["command"][1], "-NoProfile");
        assert_eq!(shell["returncode"], 0);
        assert_eq!(shell["stdout"].as_str().map(str::trim), Some("test 123"));
        Ok(())
    }

    #[tokio::test]
    async fn timeout_preserves_output_and_kills_inherited_pipe_holder() -> Result<()> {
        let code = "import subprocess,sys; p=subprocess.Popen([sys.executable,'-c','import time; time.sleep(12)'], stdout=sys.stdout, stderr=sys.stderr, creationflags=subprocess.CREATE_NO_WINDOW); print(p.pid,flush=True); print('ready',file=sys.stderr,flush=True)";
        let args = json!({"code":code, "timeout_sec":2, "cwd":crate::root()});
        let result = run("run_python", &args).await?;
        assert_eq!(result["timed_out"], true, "{result}");
        assert_eq!(result["timeout_sec"], 2.);
        assert!(result["duration_sec"].as_f64().is_some_and(|t| t < 6.));
        assert_eq!(result["stderr"].as_str().map(str::trim), Some("ready"));
        let pid = result["stdout"]
            .as_str()
            .context("孫プロセスの PID がありません")?
            .trim()
            .parse()?;
        // SAFETY: 自分で起動したプロセスに対する待機権だけを取得して解放する。
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if !handle.is_null() {
                let process = OwnedHandle::from_raw_handle(handle);
                assert_eq!(
                    WaitForSingleObject(process.as_raw_handle(), 1500),
                    WAIT_OBJECT_0
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn dropping_request_job_terminates_even_without_timeout() -> Result<()> {
        let args = json!({"code":"import time; time.sleep(12)", "cwd":crate::root()});
        let (mut cmd, _) = prepare("run_python", &args)?;
        let (mut child, job) = spawn(&mut cmd)?;
        drop(job);
        timeout(Duration::from_secs(2), child.wait()).await??;
        Ok(())
    }
}
