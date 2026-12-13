//! 通信方式によらず、公開カタログと同じスキーマで実行前に引数を検査する。
use serde_json::Value;
use std::collections::HashMap;

pub const CATALOG: &str = include_str!("catalog.json");

#[derive(Debug, thiserror::Error)]
pub enum ContractError {
    #[error("ツール定義が不正です")]
    Malformed,
    #[error("Unknown tool: {0}")]
    Unknown(String),
    #[error("Error executing tool {0}: invalid arguments at {1}")]
    Arguments(String, String),
}

struct Entry {
    validator: jsonschema::Validator,
    schema: Value,
}

pub struct Contracts(HashMap<String, Entry>);

impl Contracts {
    pub fn load() -> Result<Self, ContractError> {
        let raw: Value = serde_json::from_str(CATALOG).map_err(|_| ContractError::Malformed)?;
        let mut entries = HashMap::new();
        for tool in raw["tools"].as_array().ok_or(ContractError::Malformed)? {
            let name = tool["name"].as_str().ok_or(ContractError::Malformed)?;
            let schema = tool["inputSchema"].clone();
            let validator =
                jsonschema::validator_for(&schema).map_err(|_| ContractError::Malformed)?;
            if entries
                .insert(name.to_owned(), Entry { schema, validator })
                .is_some()
            {
                return Err(ContractError::Malformed);
            }
        }
        Ok(Self(entries))
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    pub fn prepare(&self, name: &str, mut args: Value) -> Result<Value, ContractError> {
        let entry = self
            .0
            .get(name)
            .ok_or_else(|| ContractError::Unknown(name.to_owned()))?;
        let props = entry.schema["properties"]
            .as_object()
            .ok_or(ContractError::Malformed)?;
        if let Some(map) = args.as_object_mut() {
            for (key, v) in map.iter_mut() {
                if let Some(schema) = props.get(key) {
                    normalize(v, schema);
                }
            }
        }
        if let Err(error) = entry.validator.validate(&args) {
            // 生の値（認証情報、コード等）は診断に含めない。
            return Err(ContractError::Arguments(
                name.to_owned(),
                error.instance_path().to_string(),
            ));
        }
        if let Some(map) = args.as_object_mut() {
            // 旧登録では未知の引数は除外。ただし strict な操作では上の検査で拒否。
            map.retain(|key, _| props.contains_key(key));
        }
        Ok(args)
    }
}

// Claude 等がオブジェクトや配列を JSON 文字列で渡す場合に合わせる。
fn normalize(value: &mut Value, schema: &Value) {
    let Some(text) = value.as_str() else { return };
    if schema["type"] == "string" {
        return;
    }
    let accepts = |ty: &str| {
        schema["type"] == ty
            || schema["anyOf"]
                .as_array()
                .is_some_and(|a| a.iter().any(|s| s["type"] == ty))
    };
    if let Ok(parsed) = serde_json::from_str::<Value>(text)
        && (parsed.is_array() || parsed.is_object() || parsed.is_null())
    {
        *value = parsed;
    } else if !accepts("string") {
        if accepts("boolean") {
            match text.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" | "t" | "y" => *value = true.into(),
                "false" | "no" | "off" | "0" | "f" | "n" => *value = false.into(),
                _ => {}
            }
        } else if accepts("integer")
            && let Ok(n) = text.parse::<i64>()
        {
            *value = n.into();
        } else if accepts("number")
            && let Ok(n) = text.parse::<f64>()
            && n.is_finite()
        {
            *value = n.into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn validate_before_dispatch() -> Result<(), ContractError> {
        let c = Contracts::load()?;
        assert!(
            c.prepare("delete_path", json!({"path":"x","recursive":"maybe"}))
                .is_err()
        );
        assert!(c.prepare("read_text", json!({})).is_err());
        assert!(c.prepare("job_steer",json!({"job_id":"x","expected_turn_id":"x","text":"x","idempotency_key":"x","runtime_dir":"x"})).is_err());
        assert_eq!(
            c.prepare(
                "run_command",
                json!({"command":"[]","env":"{\"A\":\"B\"}","extra":false})
            )?,
            json!({"command":"[]","env":{"A":"B"}})
        );
        assert_eq!(
            c.prepare("delete_path", json!({"path":"p","recursive":"false"}))?["recursive"],
            false
        );
        Ok(())
    }
}
