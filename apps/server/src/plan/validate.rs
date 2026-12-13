//! 実行に先立って全ステップを正規化する。検証中に外部 I/O は行わない。

use super::{Plan, Step};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::time::Duration;

const INVALID: &str = "local_read_plan_invalid";

fn allowed(raw: &Value, names: &[&str]) -> Result<()> {
    ensure!(
        raw.as_object()
            .is_some_and(|object| object.keys().all(|name| names.contains(&name.as_str()))),
        INVALID
    );
    Ok(())
}

fn alias<'a>(raw: &'a Value, key: &str, other: &str) -> Result<&'a Value> {
    let (a, b) = (&raw[key], &raw[other]);
    if a.is_null() {
        return Ok(b);
    }
    ensure!(b.is_null() || a == b, INVALID);
    Ok(a)
}

fn integer(v: &Value, default: usize, max: usize) -> Result<usize> {
    let value = if v.is_null() {
        default as u64
    } else {
        v.as_u64().context(INVALID)?
    };
    ensure!((1..=max as u64).contains(&value), INVALID);
    Ok(value as usize)
}

fn seconds(v: &Value, default: f64, max: f64) -> Result<f64> {
    let value = if v.is_null() {
        default
    } else {
        v.as_f64().context(INVALID)?
    };
    ensure!(value > 0.0 && value <= max, INVALID);
    Ok(value)
}

fn text(v: &Value, max: usize) -> Result<&str> {
    let s = v.as_str().context(INVALID)?;
    ensure!(!s.is_empty() && s.chars().nth(max).is_none(), INVALID);
    Ok(s)
}

fn flag(v: &Value, default: bool) -> Result<bool> {
    if v.is_null() {
        Ok(default)
    } else {
        v.as_bool().context(INVALID)
    }
}

fn step(raw: &Value) -> Result<Step> {
    allowed(raw, &["operation", "tool", "args", "arguments"])?;
    let name = alias(raw, "operation", "tool")?.as_str().context(INVALID)?;
    let a = alias(raw, "args", "arguments")?;
    // 戻り値の操作名はこの表の定数のみ。要求から任意の関数名を転送しない。
    let (operation, args) = match name {
        "path_info" => {
            allowed(a, &["path"])?;
            ("path_info", json!({"path":text(&a["path"],4096)?}))
        }
        "read_text" => {
            allowed(a, &["path", "encoding", "max_chars"])?;
            let encoding = a
                .get("encoding")
                .map(|v| text(v, 128))
                .transpose()?
                .unwrap_or("utf-8");
            (
                "read_text",
                json!({
                    "path":text(&a["path"],4096)?, "encoding":encoding,
                    "max_chars":integer(&a["max_chars"],0,65_536)?
                }),
            )
        }
        "search_text" => {
            allowed(
                a,
                &[
                    "root",
                    "query",
                    "file_glob",
                    "case_sensitive",
                    "max_results",
                    "timeout_sec",
                    "max_files",
                ],
            )?;
            let glob = a
                .get("file_glob")
                .map(|v| v.as_str().context(INVALID))
                .transpose()?
                .unwrap_or("*");
            ensure!(glob.chars().nth(4096).is_none(), INVALID);
            (
                "search_text",
                json!({
                    "root":text(&a["root"],4096)?, "query":text(&a["query"],4096)?,
                    "file_glob":glob, "case_sensitive":flag(&a["case_sensitive"],false)?,
                    "max_files":integer(&a["max_files"],10_000,10_000)?,
                    "max_results":integer(&a["max_results"],1,2000)?,
                    "timeout_sec":seconds(&a["timeout_sec"],5.0,15.0)?
                }),
            )
        }
        "glob_paths" => {
            allowed(a, &["pattern", "recursive", "max_results", "timeout_sec"])?;
            (
                "glob_paths",
                json!({
                    "pattern":text(&a["pattern"],4096)?, "recursive":flag(&a["recursive"],true)?,
                    "max_results":integer(&a["max_results"],1,2000)?,
                    "timeout_sec":seconds(&a["timeout_sec"],5.0,15.0)?
                }),
            )
        }
        "get_environment" => {
            allowed(a, &["name"])?;
            ("get_environment", json!({"name":text(&a["name"],256)?}))
        }
        _ => bail!(INVALID),
    };
    Ok(Step { operation, args })
}

pub(super) fn parse(raw: &Value) -> Result<Plan> {
    let total = seconds(&raw["total_timeout_sec"], 30.0, 120.0)?;
    let per_step = seconds(&raw["step_timeout_sec"], 5.0, 15.0)?;
    let cap = integer(&raw["max_result_bytes"], 65_536, 262_144)?;
    let limit = integer(&raw["max_steps"], 8, 16)?;
    let steps = raw["steps"].as_array().context(INVALID)?;
    ensure!(cap >= 512 && (1..=limit).contains(&steps.len()), INVALID);
    Ok(Plan {
        steps: steps.iter().map(step).collect::<Result<_>>()?,
        total: Duration::from_secs_f64(total),
        per_step: Duration::from_secs_f64(per_step),
        cap,
    })
}
