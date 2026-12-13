//! HTTP 監査は必須。計時ログは障害時にも実行を妨げず、引数や応答の本文を記録しない。
use jiff::{Timestamp, ZonedDateTime};
fn now() -> String {
    ZonedDateTime::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.6f%:z")
        .to_string()
}
use rmcp::ErrorData;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Instant,
};

static WRITE: Mutex<()> = Mutex::new(());
fn paths() -> (bool, PathBuf, PathBuf) {
    let env = crate::environment();
    let enabled = !matches!(
        env.get("HOME_MCP_TOOL_LOG")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("false" | "0" | "no" | "off")
    );
    let root = env
        .get("HOME_MCP_TOOL_LOG_DIR")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::root().join(".runtime/tool_logs"));
    let log = root
        .join(ZonedDateTime::now().date().to_string())
        .join(format!("gateway-{}.jsonl", std::process::id()));
    (enabled, root, log)
}
pub fn info() -> Value {
    let (enabled, root, path) = paths();
    json!({"enabled":enabled,"gateway_pid":std::process::id(),"current_log":path,"log_root":root,
        "exists":path.is_file(),"bytes":path.metadata().map_or(0,|m|m.len()),"format":"jsonl",
        "privacy":"argument values that may contain commands, code, text, bodies, credentials, or queries are summarized, not stored"})
}

fn append(path: &Path, record: Option<Value>) -> io::Result<()> {
    let _lock = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if let Some(value) = record {
        let mut line = serde_json::to_vec(&value)?;
        line.push(b'\n');
        file.write_all(&line)?;
    }
    file.flush()
}

fn summarize_args(args: &Value) -> Value {
    let mut summary = json!({});
    if let Some(map) = args.as_object() {
        for (key, value) in map {
            summary[key] = match value {
                Value::String(s) => json!({"type":"str","chars":s.chars().count()}),
                Value::Array(a) => json!({"type":"list","items":a.len()}),
                Value::Object(o) => json!({"type":"dict","items":o.len()}),
                _ => value.clone(),
            };
        }
    }
    summary
}

pub struct Record<'a> {
    name: &'a str,
    id: String,
    audit: Option<&'a Path>,
    received: Instant,
    received_at: String,
    started: Instant,
    started_at: String,
    finished: bool,
    args: Value,
    details: Value,
}
impl<'a> Record<'a> {
    pub fn begin(audit: Option<&'a Path>, name: &'a str, id: String) -> Result<Self, ErrorData> {
        let received = Instant::now();
        let received_at = now();
        if let Some(path) = audit {
            append(path, None)
                .map_err(|_| ErrorData::internal_error("audit_sink_unavailable", None))?;
        }
        Ok(Self {
            name,
            id,
            audit,
            received,
            received_at: received_at.clone(),
            started: received,
            started_at: received_at,
            finished: false,
            args: json!({}),
            details: json!({"error_type":"CancelledError"}),
        })
    }
    pub fn result(&mut self, result: &rmcp::model::CallToolResult) {
        if result.is_error == Some(true) {
            self.details = json!({"error_type":"ToolError"});
            if let Some(text) = result.content.first().and_then(|c| c.as_text()) {
                // 診断として既知の識別子だけを扱い、例外本文とユーザー入力は残さない。
                for code in [
                    "browser_action_failed",
                    "browser_find_url_guard_required",
                    "job_not_found",
                    "adb_not_found",
                    "invalid_arguments",
                ] {
                    if text
                        .text
                        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .any(|word| word == code)
                    {
                        self.details["error_code"] = code.into();
                        break;
                    }
                }
            }
        } else {
            let mut summary = json!({"type":"dict"});
            if let Some(data) = &result.structured_content {
                for key in [
                    "ok",
                    "returncode",
                    "timed_out",
                    "timeout_sec",
                    "duration_sec",
                    "truncated",
                    "bytes",
                    "size",
                    "pid",
                    "ready",
                ] {
                    if data[key].is_boolean() || data[key].is_number() {
                        summary[key] = data[key].clone();
                    }
                }
            }
            self.details = json!({"result":summary});
        }
    }
    pub fn start(&mut self, args: &Value) {
        self.args = summarize_args(args);
        self.started = Instant::now();
        self.started_at = now();
    }
    pub fn finish(&mut self, error: bool) -> Result<(), ErrorData> {
        self.finished = true;
        let elapsed = self.started.elapsed().as_secs_f64() * 1000.;
        let outcome = if error { "error" } else { "ok" };
        if let Some(path) = self.audit {
            append(path,Some(json!({"tool":self.name,"timestamp":format!("{:.3}",Timestamp::now()).replace('Z',"+00:00"),"result":outcome})))
                .map_err(|_|ErrorData::internal_error("audit_write_failed",None))?;
        }
        let (enabled, _, path) = paths();
        if enabled {
            let queue = (self.started - self.received).as_secs_f64() * 1000.;
            let mut event = json!({"schema":1,"tool":self.name,"gateway_pid":std::process::id(),
                "request_id":uuid::Uuid::new_v4().simple().to_string()[..16],"mcp_method":"tools/call","mcp_request_id":self.id,
                "mcp_session_id":null,"started_at":self.started_at,"tool_started_at":self.started_at,"request_received_at":self.received_at,
                "outcome":outcome,"args":self.args,"duration_ms":elapsed,"tool_duration_ms":elapsed,"queue_wait_ms":queue,"internal_duration_ms":queue+elapsed});
            if let (Some(map), Some(details)) = (event.as_object_mut(), self.details.as_object()) {
                map.extend(details.clone());
            }
            let _ = append(&path, Some(event));
        }
        Ok(())
    }
}
impl Drop for Record<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.finish(true);
        }
    }
}
