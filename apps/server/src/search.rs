//! search_text。列挙、全バッチ、代替検索が同じ期限を共有する。

use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    time::{Instant, timeout_at},
};

mod fallback;
#[cfg(test)]
mod tests;

const EXCLUDES: &[&str] = &[
    ".git",
    ".venv",
    "venv",
    "node_modules",
    "build",
    "dist",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".local",
];
const RECORD_BYTES: usize = 1024 * 1024;
const OUTPUT_BYTES: usize = 8 * 1024 * 1024;

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    if name != "search_text" {
        return None;
    }
    Some(search(a).await)
}

fn limit(v: &Value) -> usize {
    v.as_u64()
        .filter(|n| *n > 0)
        .unwrap_or(10_000)
        .min(1_000_000) as usize
}

fn normalized(path: &Path) -> PathBuf {
    let path: PathBuf = path
        .components()
        .filter(|part| *part != Component::CurDir)
        .collect();
    if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path
    }
}

fn expand_root(raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if let Ok(rest) = path.strip_prefix("~") {
        let env = crate::environment();
        let get = |key: &str| {
            env.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v.as_str())
        };
        let home = if cfg!(windows) {
            get("USERPROFILE").map(PathBuf::from).or_else(|| {
                get("HOMEPATH").map(|p| PathBuf::from(get("HOMEDRIVE").unwrap_or("")).join(p))
            })
        } else {
            get("HOME").map(PathBuf::from)
        };
        if let Some(home) = home {
            return normalized(&home.join(rest));
        }
    }
    normalized(path)
}

struct Search<'a> {
    root: PathBuf,
    query: &'a str,
    glob: &'a str,
    case_sensitive: bool,
    max_files: Option<usize>,
    max_results: usize,
    deadline: Instant,
}

impl<'a> Search<'a> {
    fn parse(a: &'a Value) -> Result<Self> {
        let raw = a["root"].as_str().context("root が必要です")?;
        let root = expand_root(raw);
        let now = Instant::now();
        let deadline = a["timeout_sec"]
            .as_f64()
            .filter(|n| *n > 0.)
            .and_then(|n| Duration::try_from_secs_f64(n).ok())
            .and_then(|d| now.checked_add(d))
            .unwrap_or(now + Duration::from_secs(30));
        Ok(Self {
            root,
            query: a["query"].as_str().context("query が必要です")?,
            glob: a["file_glob"].as_str().unwrap_or("*"),
            case_sensitive: a["case_sensitive"].as_bool().unwrap_or(false),
            max_files: (!a["max_files"].is_null()).then(|| limit(&a["max_files"])),
            max_results: limit(&a["max_results"]),
            deadline,
        })
    }
}

#[derive(Default)]
struct Output {
    scanned: usize,
    results: Vec<Value>,
    truncated: bool,
    partial: bool,
    timed_out: bool,
    bytes: usize,
}

impl Output {
    fn push(&mut self, q: &Search, path: &Path, line: u64, text: &str) {
        self.results
            .push(json!({"path":normalized(path), "line":line, "text":text}));
        if self.results.len() >= q.max_results {
            self.truncated = true;
        }
    }

    fn finish(self, q: &Search, backend: &str) -> Value {
        json!({
            "root": q.root,
            "scanned_files": self.scanned,
            "results": self.results,
            "truncated": self.truncated,
            "backend": backend,
            "excluded_directories": EXCLUDES,
            "timed_out": self.timed_out,
            "partial": self.partial || self.truncated || self.timed_out,
        })
    }
}

async fn search(a: &Value) -> Result<Value> {
    let q = Search::parse(a)?;
    let mut output = Output::default();
    match timeout_at(q.deadline, ripgrep(&q, &mut output)).await {
        Ok(Ok(())) => {}
        Err(_) => output.timed_out = true,
        Ok(Err(_)) => {
            // 起動失敗や rg のエラー時だけ、途中結果を破棄して再探索する。
            output = Output::default();
            if Instant::now() >= q.deadline
                || timeout_at(q.deadline, fallback::scan(&q, &mut output))
                    .await
                    .is_err()
            {
                output.timed_out = true;
            }
            return Ok(output.finish(&q, "rust"));
        }
    }
    Ok(output.finish(&q, "ripgrep"))
}

fn rg_text(field: &Value) -> String {
    if let Some(s) = field["text"].as_str() {
        return s.to_owned();
    }
    field["bytes"]
        .as_str()
        .and_then(|s| BASE64_STANDARD.decode(s).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn command(rg: &Path, q: &Search, enumerate: bool) -> Command {
    let mut cmd = Command::new(rg);
    cmd.current_dir(&q.root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env_clear()
        .envs(crate::environment())
        .args(["--no-config", "--hidden", "--no-ignore", "--glob", q.glob]);
    for directory in EXCLUDES {
        cmd.arg("--glob").arg(format!("!**/{directory}/**"));
    }
    if enumerate {
        cmd.args(["--files", "-0", "--", "."]);
    } else {
        cmd.args(["--json", "--fixed-strings"]);
        if !q.case_sensitive {
            cmd.arg("--ignore-case");
        }
        cmd.args(["--", q.query]);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

// 出力は区切り単位で読み、レコードが巨大でも上限を超えて蓄積しない。
async fn stream(
    mut cmd: Command,
    delimiter: u8,
    deadline: Instant,
    mut accept: impl FnMut(&[u8]) -> bool,
) -> Result<bool> {
    #[cfg(windows)]
    let (mut child, _job) = crate::commands::spawn(&mut cmd)?;
    #[cfg(not(windows))]
    let mut child = cmd.spawn()?;
    let mut reader = BufReader::new(child.stdout.take().context("rg の出力を取得できません")?);
    let mut record = Vec::new();
    loop {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        record.clear();
        if (&mut reader)
            .take(RECORD_BYTES as u64 + 2)
            .read_until(delimiter, &mut record)
            .await?
            == 0
        {
            break;
        }
        let data = record.strip_suffix(&[delimiter]).unwrap_or(&record);
        if data.len() > RECORD_BYTES || !accept(data) {
            // Windows のカレントディレクトリのロックを応答前に解放する。
            // 既に終了している場合や期限超過時の残りの処理は Job が受け持つ。
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Ok(true);
        }
    }
    ensure!(
        matches!(child.wait().await?.code(), Some(0 | 1)),
        "rg 検索失敗"
    );
    Ok(false)
}

fn find_rg() -> Result<PathBuf> {
    // 検索対象ディレクトリの同名プログラムを暗黙に実行しない。
    let env = crate::environment();
    let path = env
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
        .context("PATH が未設定です")?
        .1;
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(if cfg!(windows) { "rg.exe" } else { "rg" }))
        .find(|file| file.is_file())
        .context("rg がありません")
}

async fn ripgrep(q: &Search<'_>, output: &mut Output) -> Result<()> {
    let rg = tokio::task::spawn_blocking(find_rg).await??;
    let mut paths = Vec::new();
    if let Some(max_files) = q.max_files {
        // 一致しないファイルも含めて、検索開始前に対象集合を確定する。
        // 期限切れで future が中断された場合には未完の列挙として返す。
        output.truncated = true;
        output.truncated = stream(command(&rg, q, true), 0, q.deadline, |raw| {
            if !raw.is_empty() {
                paths.push(String::from_utf8_lossy(raw).into_owned());
                output.scanned = paths.len();
            }
            paths.len() < max_files
        })
        .await?;
        if Instant::now() >= q.deadline {
            output.timed_out = true;
            output.truncated = true;
            return Ok(());
        }
    } else {
        paths.push(".".to_owned());
    }

    let mut pending = paths.as_slice();
    while !pending.is_empty() {
        if Instant::now() >= q.deadline {
            output.timed_out = true;
            break;
        }
        // CreateProcess の引数長に引用符・区切り・検索パターン分の余裕を持たせる。
        let mut size = 0;
        let mut count = 0;
        for path in pending {
            size += path.len() + 3;
            if count > 0 && size > 24_000 {
                break;
            }
            count += 1;
        }
        let mut cmd = command(&rg, q, false);
        cmd.args(&pending[..count]);
        pending = &pending[count..];
        let mut seen = HashSet::new();
        let stopped = stream(cmd, b'\n', q.deadline, |raw| {
            output.bytes += raw.len() + 1;
            if output.bytes > OUTPUT_BYTES {
                return false;
            }
            let Ok(event) = serde_json::from_slice::<Value>(raw) else {
                return true;
            };
            let data = &event["data"];
            match event["type"].as_str() {
                Some(kind @ ("begin" | "match" | "end")) => {
                    let path = rg_text(&data["path"]);
                    if q.max_files.is_none() && !path.is_empty() {
                        seen.insert(path.clone());
                        output.scanned = seen.len();
                    }
                    if kind == "match" {
                        output.push(
                            q,
                            &q.root.join(path),
                            data["line_number"].as_u64().unwrap_or(0),
                            rg_text(&data["lines"]).trim_end_matches(['\r', '\n']),
                        );
                    }
                }
                Some("summary") if q.max_files.is_none() => {
                    output.scanned = output
                        .scanned
                        .max(data["stats"]["searches"].as_u64().unwrap_or(0) as usize);
                }
                _ => {}
            }
            output.results.len() < q.max_results
        })
        .await?;
        if Instant::now() >= q.deadline {
            output.timed_out = true;
            break;
        }
        if stopped {
            output.truncated = true;
            break;
        }
    }
    Ok(())
}
