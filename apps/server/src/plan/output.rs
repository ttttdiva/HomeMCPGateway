//! 切り捨てる前の巨大な結果を JSON 全体に展開しない。

use serde_json::{Value, json};

fn size(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

pub(super) fn bounded(value: &Value, budget: usize, depth: usize) -> (Value, bool) {
    let budget = budget.max(32);
    if depth > 8 {
        return (json!({"truncated":true}), true);
    }
    let mut truncated = false;
    let mut used = 2; // [] または {}
    let result = match value {
        Value::String(s) => {
            if let Some((end, _)) = s.char_indices().nth(budget / 4) {
                return (json!(&s[..end]), true);
            }
            value.clone()
        }
        Value::Array(items) => {
            let mut output = Vec::new();
            for (index, item) in items.iter().enumerate() {
                if index >= 256 {
                    truncated = true;
                    break;
                }
                let (child, cut) = bounded(item, budget / 2, depth + 1);
                used += size(&child) + usize::from(index != 0);
                if used > budget {
                    truncated = true;
                    break;
                }
                truncated |= cut;
                output.push(child);
            }
            Value::Array(output)
        }
        Value::Object(items) => {
            let mut output = serde_json::Map::new();
            for (index, (key, item)) in items.iter().enumerate() {
                if index >= 256 {
                    truncated = true;
                    break;
                }
                let key: String = key.chars().take(256).collect();
                let (child, cut) = bounded(item, budget / 2, depth + 1);
                used += size(&json!(key)) + 1 + size(&child) + usize::from(index != 0);
                if used > budget {
                    truncated = true;
                    break;
                }
                truncated |= cut;
                output.insert(key, child);
            }
            Value::Object(output)
        }
        _ => value.clone(),
    };
    (result, truncated)
}

// 末尾が収まらなければ、結果だけの省略、ステップの省略の順に試す。
// output_bytes 自身の桁数が増えたときも、同じ制約を再適用する。
pub(super) fn fit(payload: &mut Value, cap: usize, final_size: bool) {
    if final_size {
        payload["output_bytes"] = json!(0);
    }
    loop {
        let completed = payload["steps"].as_array().map_or(0, |steps| {
            steps.iter().filter(|s| s["status"] == "completed").count()
        });
        payload["steps_completed"] = json!(completed);
        let length = size(payload);
        if length <= cap {
            if !final_size || payload["output_bytes"] == length {
                return;
            }
            payload["output_bytes"] = json!(length);
            continue;
        }
        payload["output_truncated"] = json!(true);
        let Some(steps) = payload["steps"].as_array_mut() else {
            return;
        };
        let Some(current) = steps.last_mut() else {
            // 固定部分は受理する最小値 512 バイトより小さい。
            return;
        };
        if current
            .as_object_mut()
            .and_then(|obj| obj.remove("result"))
            .is_some()
        {
            current["output_truncated"] = json!(true);
        } else {
            steps.pop();
        }
    }
}
