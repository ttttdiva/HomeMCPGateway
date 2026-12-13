//! 出力制限は既存の json.dumps(ensure_ascii=True) 単位。UTF-8 のバイト数
//! では日本語の長いログや補助平面の文字で省略境界が変わってしまう。

use serde_json::{Map, Value, json};

const PRIORITY: &[&str] = &[
    "job_id",
    "status",
    "pid",
    "process_create_time",
    "worker_pid",
    "worker_create_time",
    "process_identity",
    "worker_identity",
    "started_at",
    "finished_at",
    "exit_code",
    "cwd",
    "stdout_path",
    "stderr_path",
    "worker_log_path",
    "runtime_dir",
    "idempotency_key",
    "request_fingerprint",
    "dispatcher_request_fingerprint",
    "explicit_env_digest",
    "git_at_start",
];

fn string_bytes(s: &str) -> usize {
    2 + s
        .chars()
        .map(|ch| match ch {
            '"' | '\\' | '\t' | '\n' | '\r' | '\x08' | '\x0c' => 2,
            ' '..='~' => 1,
            _ => 6 * ch.len_utf16(),
        })
        .sum::<usize>()
}

pub(super) fn serialized_bytes(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => string_bytes(s),
        Value::Array(a) => {
            2 + 2 * a.len().saturating_sub(1) + a.iter().map(serialized_bytes).sum::<usize>()
        }
        Value::Object(o) => {
            2 + 2 * o.len().saturating_sub(1)
                + o.iter()
                    .map(|(k, v)| string_bytes(k) + 2 + serialized_bytes(v))
                    .sum::<usize>()
        }
    }
}

pub(super) fn public(mut raw: Value) -> Value {
    let Some(fields) = raw.as_object_mut() else {
        return Value::Null;
    };
    fields.shift_remove("_stop_targets");
    if fields.get("transport").and_then(Value::as_str) == Some("codex_app_server") {
        let runtime = fields
            .shift_remove("app_server_runtime")
            .unwrap_or_else(|| json!({}));
        if runtime.is_object() {
            fields.insert("current_turn_id".into(), runtime["current_turn_id"].clone());
        }
        if let Some(spec) = fields.get_mut("app_server").and_then(Value::as_object_mut) {
            spec.shift_remove("input_text");
        }
        for name in [
            "journal_path",
            "steer_evidence",
            "steering",
            "native_thread_id",
            "native_turn_id",
            "connection_id",
            "rpc_id",
        ] {
            fields.shift_remove(name);
        }
    }
    let mut truncated = Vec::new();
    let mut output = bounded(
        std::mem::take(fields),
        PRIORITY,
        4096,
        16384,
        &mut truncated,
    );
    if !truncated.is_empty() {
        output.insert("metadata_truncated_fields".into(), Value::Array(truncated));
    }
    Value::Object(output)
}

fn bounded(
    mut fields: Map<String, Value>,
    priority: &[&str],
    per_key: usize,
    total: usize,
    truncated: &mut Vec<Value>,
) -> Map<String, Value> {
    let first: Map<_, _> = priority
        .iter()
        .filter_map(|key| {
            fields
                .shift_remove(*key)
                .map(|value| ((*key).to_owned(), value))
        })
        .collect();
    let mut used = 0;
    let mut output = Map::new();
    for (name, mut value) in first.into_iter().chain(fields) {
        let mut size = serialized_bytes(&value);
        if size > per_key || used + size > total {
            truncated.push(Value::String(name.clone()));
            if name == "git_at_start"
                && per_key == 4096
                && let Value::Object(git) = value
            {
                value = Value::Object(bounded(
                    git,
                    &["head", "branch", "dirty", "repository_root"],
                    512,
                    2048,
                    &mut Vec::new(),
                ));
                size = serialized_bytes(&value);
            }
        }
        if size > per_key || used + size > total {
            value = json!({"truncated": true, "serialized_bytes": size});
        } else {
            used += size;
        }
        output.insert(name, value);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_app_server_fields_are_removed_before_bounding() {
        let item = public(json!({
            "transport":"codex_app_server", "_stop_targets":[42], "journal_path":"private",
            "app_server_runtime":{"current_turn_id":"turn-1", "rpc_id":"private"},
            "app_server":{"input_text":"private", "model":"test"}, "connection_id":"private",
            "git_at_start":{"head":"sha", "diff":"変".repeat(1000)}, "new_field":"😀".repeat(400)
        }));
        assert_eq!(item["current_turn_id"], "turn-1");
        assert_eq!(item["app_server"], json!({"model":"test"}));
        assert!(!item.to_string().contains("private"));
        assert!(item.get("_stop_targets").is_none());
        assert_eq!(item["git_at_start"]["head"], "sha");
        assert_eq!(item["git_at_start"]["diff"]["serialized_bytes"], 6002);
        assert_eq!(item["new_field"]["serialized_bytes"], 4802);
        assert_eq!(
            item["metadata_truncated_fields"],
            json!(["git_at_start", "new_field"])
        );
    }
}
