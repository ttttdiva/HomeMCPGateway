//! 公開ページの埋め込み JSON を読む。スクリプト実行・他投稿の長文流用はしない。
use super::{Nodes, Value, canonical, id, list, nonempty, string, user};
use regex::Regex;
use serde_json::Map;
use std::{collections::HashMap, sync::LazyLock};

static SERIALIZED: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r#"value\s*:\s*("(?:[^"\\]|\\.)*")"#));
static SHORT: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"https://t\.co/[A-Za-z0-9]+"));

// 他投稿は親・著者の照合だけに使う。埋め込み投稿を含む大きな木を投稿数分複製しない。
pub(super) struct Node {
    fields: usize,
    pub author: String,
    pub parent: Option<String>,
    pub content: Value,
}

pub(super) fn nodes(html: &str, target: &str) -> Nodes {
    let mut nodes = Nodes::new();
    let mut articles = HashMap::new();
    let Ok(pattern) = SERIALIZED.as_ref() else {
        return nodes;
    };
    for captures in pattern.captures_iter(html) {
        let Ok(payload) = serde_json::from_str::<String>(&captures[1]) else {
            continue;
        };
        let Ok(root) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        let mut stack = vec![&root];
        while let Some(v) = stack.pop() {
            match v {
                Value::Array(arr) => stack.extend(arr),
                Value::Object(obj) => {
                    stack.extend(obj.values());
                    if v["__typename"] == "ArticleEntity"
                        && let Some(key) = v["id"].as_str()
                        && !list(&v["content_state"]["blocks"]).is_empty()
                    {
                        articles.insert(key.to_owned(), v.clone());
                    }
                    if v["__typename"] == "Tweet"
                        && let Some(tid) = id(&v["rest_id"])
                        && nodes
                            .get(&tid)
                            .is_none_or(|entry| entry.fields <= obj.len())
                    {
                        let content = if tid == target {
                            serde_json::json!({"note_tweet": v["note_tweet"], "article": v["article"]})
                        } else {
                            Value::Null
                        };
                        nodes.insert(
                            tid,
                            Node {
                                fields: obj.len(),
                                author: author(v).to_owned(),
                                parent: parent(v),
                                content,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(node) = nodes.get_mut(target)
        && let Some(rich) = article(&node.content)["id"]
            .as_str()
            .and_then(|key| articles.remove(key))
    {
        node.content["article"]["article_results"]["result"] = rich;
    }
    nodes
}

fn parent(node: &Value) -> Option<String> {
    id(&node["reply_to_results"]["rest_id"])
        .or_else(|| id(&node["legacy"]["in_reply_to_status_id_str"]))
}

fn author(node: &Value) -> &str {
    let v = &node["core"]["user_results"]["result"];
    nonempty(&v["core"]["screen_name"])
        .or_else(|| nonempty(&v["legacy"]["screen_name"]))
        .filter(|s| user(s))
        .unwrap_or_default()
}

pub(super) fn article(node: &Value) -> &Value {
    &node["article"]["article_results"]["result"]
}

fn key(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

fn embedded(entity: &Value) -> Option<String> {
    let data = &entity["data"];
    match string(&entity["type"]) {
        "MEDIA" => Some("[Embedded media]".into()),
        "TWEET" => Some(format!(
            "[Embedded post: {}]",
            canonical("i/web", &id(&data["tweet_id"])?)
        )),
        "CODE" | "CODE_BLOCK" | "CODEBLOCK" | "CODE_SNIPPET" => Some(code(
            nonempty(&data["code"]).or_else(|| nonempty(&data["text"]))?,
        )),
        _ => None,
    }
}

fn code(text: &str) -> String {
    format!("```\n{text}\n```")
}

fn body(article: &Value) -> (String, bool) {
    let state = article
        .get("content_state")
        .unwrap_or(&article["contentState"]);
    let map = state.get("entity_map").unwrap_or(&state["entityMap"]);
    let entities: HashMap<_, _> = list(map)
        .iter()
        .map(|e| (key(&e["key"]), &e["value"]))
        .collect();
    let mut out = String::new();
    let mut missing = false;
    for block in list(&state["blocks"]) {
        if out.len() > 400_000 {
            break;
        }
        let kind = string(&block["type"]);
        let text = string(&block["text"]);
        let push = |out: &mut String, s: &str| {
            if !out.is_empty() {
                out.push_str("\n\n")
            }
            out.push_str(s);
        };
        if kind == "atomic" {
            let refs = list(&block["entity_ranges"]);
            for reference in if refs.is_empty() {
                &[Value::Null][..]
            } else {
                refs
            } {
                if out.len() > 400_000 {
                    break;
                }
                let k = key(&reference["key"]);
                let entity = entities.get(&k).copied().unwrap_or(&map[&k]);
                if let Some(text) = embedded(entity) {
                    push(&mut out, &text)
                } else {
                    missing = true;
                    push(&mut out, "[Embedded content not reconstructed]")
                }
            }
        } else if !text.trim().is_empty() {
            let part = match kind {
                kind if kind.starts_with("header") => format!("## {text}"),
                "unordered-list-item" | "ordered-list-item" => format!("- {text}"),
                "blockquote" => format!("> {text}"),
                "code-block" => code(text),
                _ => text.to_owned(),
            };
            push(&mut out, &part)
        }
    }
    (out, missing)
}

fn links(map: &mut Map<String, Value>, items: &Value) {
    for item in list(items) {
        let short = string(&item["url"]);
        if short.starts_with("https://t.co/") && nonempty(&item["expanded_url"]).is_some() {
            map.insert(short.to_owned(), item["expanded_url"].clone());
        }
    }
}

// 同じ短縮 URL が繰り返されても、展開後の全文を上限なしで確保しない。
fn expand(text: &str, links: &Map<String, Value>, limit: usize) -> (String, bool) {
    let mut out = String::new();
    let mut remaining = limit;
    let mut append = |s: &str| {
        for ch in s.chars() {
            if remaining == 0 {
                return false;
            }
            out.push(ch);
            remaining -= 1;
        }
        true
    };
    let mut pos = 0;
    if let Ok(pattern) = SHORT.as_ref() {
        for found in pattern.find_iter(text) {
            let expanded = links
                .get(found.as_str())
                .and_then(Value::as_str)
                .unwrap_or(found.as_str());
            if !append(&text[pos..found.start()]) || !append(expanded) {
                return (out, true);
            }
            pos = found.end();
        }
    }
    let truncated = !append(&text[pos..]);
    (out, truncated)
}

pub(super) struct Content {
    pub text: String,
    pub title: Option<String>,
    pub links: Vec<Value>,
    pub warnings: Vec<&'static str>,
    pub complete: bool,
}

pub(super) fn content(j: &Value, node: &Value, kind: &str, limit: usize) -> Content {
    let mut text = string(&j["text"]).to_owned();
    let mut title = nonempty(&j["article"]["title"]);
    let mut complete = kind == "post";
    let mut warnings = Vec::new();
    let mut urls = Map::new();
    links(&mut urls, &j["entities"]["urls"]);
    if kind == "article" {
        let article = article(node);
        let (body, missing) = body(article);
        title = nonempty(&article["title"]).or(title);
        if !body.is_empty() {
            text = body;
            complete = !missing;
            if missing {
                warnings.push("article_embedded_entities_not_reconstructed")
            }
        } else if let Some(preview) = nonempty(&j["article"]["preview_text"]) {
            text = preview.to_owned()
        }
    } else if kind == "note" {
        let n = &node["note_tweet"]["note_tweet_results"]["result"];
        let sj = &j["note_tweet"];
        let full = nonempty(&n["text"])
            .or_else(|| nonempty(&sj["note_tweet_results"]["result"]["text"]))
            .or_else(|| nonempty(&sj["text"]));
        if let Some(full) = full
            && full.chars().count() >= text.trim_end_matches('…').chars().count()
        {
            text = full.to_owned();
            complete = true;
            links(&mut urls, &n["entity_set"]["urls"]);
        }
    }
    if !complete {
        warnings.push("longform_incomplete")
    }
    let (text, truncated) = expand(&text, &urls, limit);
    if truncated {
        complete = false;
        warnings.push("text_limit_reached")
    }
    Content {
        text,
        title: title.map(str::to_owned),
        links: urls.into_values().collect(),
        warnings,
        complete,
    }
}
