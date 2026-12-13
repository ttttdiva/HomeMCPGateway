//! 1 エントリーごとに期限を確認する。全件の列挙・ソートはしない。
use std::{
    fs,
    path::{Component, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
use globset::GlobBuilder;
use serde_json::{Value, json};

use super::{CancellationToken, check_running, child_path, directory_link, flag, path_arg};

pub(super) fn supported(pattern: &str) -> bool {
    // globset の ? と文字クラスはバイト単位であり、fnmatch とは異なる。
    !pattern.contains(['?', '[', '{', '}'])
}

pub(super) fn expand(a: &Value, token: &CancellationToken) -> Result<Value> {
    let recursive = flag(a, "recursive", true)?;
    let limit = a["max_results"]
        .as_u64()
        .filter(|&n| n > 0)
        .unwrap_or(1000)
        .min(1_000_000) as usize;
    let budget = a["timeout_sec"]
        .as_f64()
        .filter(|&s| s > 0.)
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .unwrap_or(Duration::from_secs(10));
    let start = Instant::now();
    let pattern = path_arg(a, "pattern")?;
    let mut base = PathBuf::new();
    let mut parts = Vec::new();
    for component in pattern.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => base.push(component.as_os_str()),
            Component::CurDir => (),
            _ => {
                let segment = component.as_os_str().to_string_lossy();
                let matcher = if segment.contains('*') && !(recursive && segment == "**") {
                    Some(
                        GlobBuilder::new(&segment)
                            .case_insensitive(cfg!(windows))
                            .build()?
                            .compile_matcher(),
                    )
                } else {
                    None
                };
                parts.push((segment, matcher));
            }
        }
    }
    if base.as_os_str().is_empty() {
        base.push(".");
    }
    let mut matches = Vec::new();
    let mut pending = vec![(base, 0)];
    let mut timed_out = false;
    'scan: while let Some((dir, i)) = pending.pop() {
        check_running(token)?;
        if start.elapsed() >= budget {
            timed_out = true;
            break;
        }
        let Some((part, matcher)) = parts.get(i) else {
            matches.push(dir);
            if matches.len() >= limit {
                break;
            }
            continue;
        };
        let last = i + 1 == parts.len();
        let deep = recursive && part == "**";
        if deep {
            if last {
                matches.push(dir.clone());
                if matches.len() >= limit {
                    break;
                }
            } else {
                pending.push((dir.clone(), i + 1));
            }
        } else if matcher.is_none() {
            let child = child_path(&dir, part.as_ref().as_ref());
            if last && child.symlink_metadata().is_ok() {
                matches.push(child);
                if matches.len() >= limit {
                    break;
                }
            } else if !last && child.is_dir() {
                pending.push((child, i + 1));
            }
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            check_running(token)?;
            if start.elapsed() >= budget {
                timed_out = true;
                break 'scan;
            }
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') && !part.starts_with('.') {
                continue;
            }
            if matcher.as_ref().is_some_and(|m| !m.is_match(&name)) {
                continue;
            }
            let child = child_path(&dir, &name);
            let descend = (deep || !last)
                && entry
                    .metadata()
                    .is_ok_and(|meta| meta.is_dir() && !directory_link(&meta));
            if descend {
                pending.push((child, if deep { i } else { i + 1 }));
            } else if last {
                matches.push(child);
                if matches.len() >= limit {
                    break 'scan;
                }
            }
        }
    }
    let truncated = matches.len() == limit;
    Ok(
        json!({"pattern":a["pattern"], "matches":matches, "truncated":truncated, "timed_out":timed_out,
        "partial":timed_out || truncated}),
    )
}
