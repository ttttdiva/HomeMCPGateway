//! 公開投稿だけを匿名で取得する。muse-tan 325d0bc9 の取得方式に基づく。
//! MIT ライセンスと著作権表示は docs/licenses/muse-tan.txt を参照。

mod media;
mod page;
#[cfg(test)]
mod tests;

use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Client, Url,
    header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE},
    redirect::Policy,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;

type Fetch<T> = Result<T, String>;
type Nodes = HashMap<String, page::Node>;

fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

fn number(s: &str) -> bool {
    (1..=25).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_digit())
}

fn id(v: &Value) -> Option<String> {
    if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    v.as_str().filter(|s| number(s)).map(str::to_owned)
}

fn user(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn canonical(author: &str, tid: &str) -> String {
    format!("https://x.com/{author}/status/{tid}")
}

fn target(raw: &str) -> Option<String> {
    let input = raw.trim();
    if number(input) {
        return Some(input.to_owned());
    }
    // Url は /../ 等を正規化するため、元のパスを先に制限する。
    let path = input.split(['?', '#']).next()?;
    if path
        .split_once("://")
        .is_none_or(|(_, rest)| rest.starts_with('/'))
        || path.contains(['\\', '%', '@'])
        || path.split('/').any(|s| matches!(s, "." | ".."))
    {
        return None;
    }
    let url = Url::parse(input).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !matches!(url.port(), None | Some(80 | 443))
        || !matches!(
            url.host_str()?,
            "x.com"
                | "www.x.com"
                | "mobile.x.com"
                | "m.x.com"
                | "twitter.com"
                | "www.twitter.com"
                | "mobile.twitter.com"
                | "m.twitter.com"
                | "fxtwitter.com"
                | "vxtwitter.com"
                | "fixupx.com"
                | "api.fxtwitter.com"
                | "api.vxtwitter.com"
        )
    {
        return None;
    }
    let p = url.path().strip_suffix('/').unwrap_or(url.path());
    let parts = p.split('/').collect::<Vec<_>>();
    let rest = match &parts[..] {
        ["", "i", "web", rest @ ..] => rest,
        ["", name, rest @ ..] if user(name) => rest,
        _ => return None,
    };
    match rest {
        ["status" | "statuses", tid] if number(tid) => Some((*tid).to_owned()),
        ["status" | "statuses", tid, "video" | "photo", n]
            if number(tid) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Some((*tid).to_owned())
        }
        _ => None,
    }
}

fn safe(raw: &str, hosts: &[&str]) -> Option<Url> {
    if raw.len() > 8192 || raw.contains('\\') {
        return None;
    }
    let u = Url::parse(raw).ok()?;
    (u.scheme() == "https"
        && hosts.contains(&u.host_str()?)
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none())
    .then_some(u)
}

struct Reply {
    status: u16,
    mime: String,
    body: Vec<u8>,
}

trait Source {
    async fn fetch(&self, url: Url, accept: &str, max: usize) -> Fetch<Reply>;
}

fn transport(err: reqwest::Error) -> String {
    if err.is_timeout() {
        "timeout"
    } else {
        "transport_error"
    }
    .to_owned()
}

impl Source for Client {
    async fn fetch(&self, url: Url, accept: &str, max: usize) -> Fetch<Reply> {
        let mut response = self
            .get(url)
            .header(ACCEPT, accept)
            .header(ACCEPT_LANGUAGE, "en")
            .send()
            .await
            .map_err(transport)?;
        let status = response.status().as_u16();
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut body = Vec::new();
        if status == 200 {
            while let Some(chunk) = response.chunk().await.map_err(transport)? {
                if chunk.len() > max - body.len() {
                    return Err("response_too_large".into());
                }
                body.extend_from_slice(&chunk);
            }
        }
        Ok(Reply { status, mime, body })
    }
}

struct Reader<S> {
    source: S,
    deadline: Instant,
    max_posts: usize,
    include_media: bool,
    requests: u32,
    posts: HashMap<String, Option<Value>>,
    pages: HashMap<String, Arc<Nodes>>,
    warnings: Vec<Value>,
    text_left: usize,
    rate_limited: bool,
}

impl<S: Source> Reader<S> {
    fn warn(&mut self, code: &str, tid: &str) {
        let entry = json!({"code":code,"post_id":tid});
        if self.warnings.len() < 80 && !self.warnings.contains(&entry) {
            self.warnings.push(entry)
        }
    }

    async fn get(&mut self, url: &str, max: usize, accept: &str) -> Fetch<Reply> {
        let url = safe(
            url,
            &["cdn.syndication.twimg.com", "x.com", "pbs.twimg.com"],
        )
        .ok_or("invalid_upstream_url")?;
        if self.rate_limited {
            return Err("rate_limited".into());
        }
        if Instant::now() >= self.deadline || self.requests >= 55 {
            return Err("request_budget_exhausted".into());
        }
        self.requests += 1;
        let reply = tokio::time::timeout_at(self.deadline, self.source.fetch(url, accept, max))
            .await
            .map_err(|_| "request_budget_exhausted")??;
        if reply.status == 429 {
            self.rate_limited = true
        }
        if reply.status != 200 {
            return Err(format!("http_{}", reply.status));
        }
        Ok(reply)
    }

    async fn page(&mut self, author: &str, tid: &str) -> Arc<Nodes> {
        if let Some(nodes) = self.pages.get(tid) {
            return nodes.clone();
        }
        let result = async {
            let reply = self
                .get(&canonical(author, tid), 4 * 1024 * 1024, "text/html")
                .await?;
            if !reply.mime.contains("html") {
                return Err("unexpected_html_content_type".to_owned());
            }
            let target = tid.to_owned();
            let nodes = tokio::task::spawn_blocking(move || {
                page::nodes(&String::from_utf8_lossy(&reply.body), &target)
            })
            .await
            .map_err(|_| "invalid_html")?;
            if !nodes.contains_key(tid) {
                return Err("target_not_in_public_html".into());
            }
            Ok(nodes)
        }
        .await;
        let nodes = Arc::new(result.unwrap_or_else(|code| {
            self.warn(&code, tid);
            Nodes::new()
        }));
        self.pages.insert(tid.to_owned(), nodes.clone());
        nodes
    }

    async fn post(&mut self, tid: &str) -> Option<Value> {
        if let Some(entry) = self.posts.get(tid) {
            return entry.clone();
        }
        if self.posts.len() >= self.max_posts {
            self.warn("post_limit_reached", tid);
            return None;
        }
        let result = match self.read_post(tid).await {
            Ok(p) => Some(p),
            Err(code) => {
                self.warn(&code, tid);
                None
            }
        };
        self.posts.insert(tid.to_owned(), result.clone());
        result
    }

    async fn read_post(&mut self, tid: &str) -> Fetch<Value> {
        let url =
            format!("https://cdn.syndication.twimg.com/tweet-result?id={tid}&lang=en&token=0");
        let reply = self.get(&url, 2 * 1024 * 1024, "application/json").await?;
        let invalid = "invalid_syndication_payload";
        let j: Value = serde_json::from_slice(&reply.body).map_err(|_| invalid)?;
        if j.as_object().ok_or(invalid)?.is_empty() || j["__typename"] == "TweetTombstone" {
            return Err("post_unavailable".into());
        }
        if id(&j["id_str"]).as_deref() != Some(tid) {
            return Err("post_id_mismatch".into());
        }
        let author = &j["user"];
        let handle = string(&author["screen_name"]);
        if !user(handle) || !j["text"].is_string() {
            return Err(invalid.into());
        }
        let article = j["article"].as_object().is_some_and(|a| !a.is_empty());
        let note = j.get("note_tweet").is_some() || j["truncated"] == true;
        let kind = if article {
            "article"
        } else if note {
            "note"
        } else {
            "post"
        };
        let nodes = if article || note {
            self.page(handle, tid).await
        } else {
            Arc::default()
        };
        let node = nodes.get(tid).map(|n| &n.content).unwrap_or(&Value::Null);
        let source = if node.is_null() {
            "x_syndication"
        } else {
            "x_syndication_and_public_html"
        };
        let content = page::content(&j, node, kind, self.text_left);
        self.text_left -= content.text.chars().count();
        for warning in content.warnings {
            self.warn(warning, tid)
        }
        let mut media = Vec::new();
        if self.include_media {
            media = media::items(
                &j,
                if article {
                    page::article(node)
                } else {
                    &Value::Null
                },
            );
            if media
                .iter()
                .any(|m| m["url"].is_null() && list(&m["variants"]).is_empty())
            {
                self.warn("media_url_missing", tid)
            }
        }
        let mut stats = json!({});
        for key in [
            "favorite_count",
            "conversation_count",
            "reply_count",
            "retweet_count",
            "view_count",
        ] {
            if j[key].is_i64() || j[key].is_u64() {
                stats[key] = j[key].clone()
            }
        }
        Ok(json!({"id":tid,"url":canonical(handle,tid),"author":handle,
            "author_name":string(&author["name"]),"author_id":id(&author["id_str"]).or_else(||id(&author["id"])),
            "created_at":j["created_at"],"text":content.text,"text_complete":content.complete,
            "kind":kind,"article_title":content.title,"parent_id":id(&j["in_reply_to_status_id_str"]),
            "quoted_post_id":id(&j["quoted_tweet"]["id_str"]).or_else(||id(&j["quoted_status_id_str"])),
            "statistics":stats,"links":content.links,"media":media,"source":source}))
    }

    async fn collect(
        &mut self,
        tid: &str,
        thread: bool,
        replies: bool,
        quotes: bool,
    ) -> Collection {
        let mut all = Collection::default();
        let Some(start) = self.post(tid).await else {
            return all;
        };
        let author = string(&start["author"]);
        all.thread.push(start.clone());
        let mut seen = HashSet::from([tid.to_owned()]);
        if thread {
            let mut cur = &start;
            while let Some(pid) = cur["parent_id"].as_str() {
                if !seen.insert(pid.to_owned()) {
                    break;
                }
                let Some(parent) = self.post(pid).await else {
                    break;
                };
                let target = if all.ancestors.is_empty()
                    && string(&parent["author"]).eq_ignore_ascii_case(author)
                {
                    &mut all.thread
                } else {
                    &mut all.ancestors
                };
                target.push(parent);
                cur = &target[target.len() - 1];
            }
        }
        if thread || replies {
            let mut scanned = 0;
            let mut members: HashSet<_> = all
                .thread
                .iter()
                .map(|p| string(&p["id"]).to_owned())
                .collect();
            while scanned < 15 && scanned < all.thread.len() {
                let anchor = &all.thread[scanned];
                let nodes = self
                    .page(string(&anchor["author"]), string(&anchor["id"]))
                    .await;
                scanned += 1;
                let mut candidates: Vec<_> = nodes.iter().collect();
                candidates.sort_by_key(|(id, _)| order(id));
                for (cid, node) in candidates {
                    if seen.contains(cid)
                        || !node.parent.as_ref().is_some_and(|id| members.contains(id))
                    {
                        continue;
                    }
                    if !(replies || thread && node.author.eq_ignore_ascii_case(author)) {
                        continue;
                    }
                    let Some(p) = self.post(cid).await else {
                        continue;
                    };
                    if !members.contains(string(&p["parent_id"])) {
                        continue;
                    }
                    if thread && string(&p["author"]).eq_ignore_ascii_case(author) {
                        members.insert(cid.clone());
                        all.thread.push(p);
                    } else if replies {
                        all.replies.push(p)
                    } else {
                        continue;
                    }
                    seen.insert(cid.clone());
                }
            }
            if scanned < all.thread.len() {
                self.warn("thread_page_limit_reached", tid)
            }
        }
        if quotes {
            let edge = |p: &Value| {
                p["quoted_post_id"]
                    .as_str()
                    .map(|qid| (string(&p["id"]).to_owned(), qid.to_owned()))
            };
            let mut pending: VecDeque<_> = all.posts().filter_map(edge).collect();
            while let Some((from, qid)) = pending.pop_front() {
                all.edges.push(json!({"post_id":from,"quoted_post_id":qid}));
                if seen.insert(qid.clone())
                    && let Some(q) = self.post(&qid).await
                {
                    pending.extend(edge(&q));
                    all.quoted.push(q);
                }
            }
        }
        all.start = start;
        for entries in [
            &mut all.thread,
            &mut all.ancestors,
            &mut all.replies,
            &mut all.quoted,
        ] {
            entries.sort_by_key(|p| order(string(&p["id"])));
        }
        all
    }

    async fn inline(
        &mut self,
        all: &Collection,
        max_images: usize,
        images: &mut Vec<Value>,
    ) -> Vec<Value> {
        let mut manifest = Vec::new();
        let mut seen = HashSet::new();
        let mut total = 0;
        for p in all.posts() {
            let tid = string(&p["id"]);
            for m in list(&p["media"]) {
                let key = if m["type"] == "photo" {
                    "url"
                } else {
                    "poster_url"
                };
                let Some(url) = m[key].as_str() else { continue };
                if !seen.insert(url) {
                    continue;
                }
                if images.len() >= max_images || total >= 2_000_000 {
                    self.warn("inline_image_limit_reached", tid);
                    return manifest;
                }
                let image = async {
                    let reply = self.get(url, 10 * 1024 * 1024, "image/*").await?;
                    tokio::task::spawn_blocking(move || media::preview(reply.body))
                        .await
                        .map_err(|_| "image_decode_failed")?
                }
                .await;
                let raw = match image {
                    Ok(bytes) => bytes,
                    Err(code) => {
                        self.warn(&code, tid);
                        continue;
                    }
                };
                total += raw.len();
                if total > 2_000_000 {
                    self.warn("inline_image_limit_reached", tid);
                    return manifest;
                }
                images.push(
                    json!({"type":"image","data":STANDARD.encode(raw),"mimeType":"image/jpeg"}),
                );
                manifest.push(json!({"post_id":tid,"source_url":url,"media_type":m["type"],"image_index":images.len(),"is_preview":true}));
            }
        }
        manifest
    }
}

fn order(s: &str) -> u128 {
    s.parse().unwrap_or_default()
}

#[derive(Default)]
struct Collection {
    start: Value,
    thread: Vec<Value>,
    ancestors: Vec<Value>,
    replies: Vec<Value>,
    quoted: Vec<Value>,
    edges: Vec<Value>,
}
impl Collection {
    fn posts(&self) -> impl Iterator<Item = &Value> {
        self.thread
            .iter()
            .chain(&self.ancestors)
            .chain(&self.replies)
            .chain(&self.quoted)
    }
}

fn wire(result: Value, mut images: Vec<Value>) -> Value {
    images.insert(0, json!({"type":"text","text":result.to_string()}));
    json!({"content":images,"structuredContent":result,"isError":false})
}

async fn fetch(a: &Value, source: impl Source) -> Value {
    let invalid = |message: &str| wire(json!({"status":"invalid_input","message":message}), vec![]);
    let Some(tid) = target(string(&a["url"])) else {
        return invalid("Expected a public x.com/twitter.com status URL or numeric post ID");
    };
    let flag = |name: &str, default: bool| a[name].as_bool().unwrap_or(default);
    let thread = flag("include_thread", false);
    let replies = flag("include_replies", false);
    let quotes = flag("include_quotes", true);
    let include_media = flag("include_media", true);
    let inline = flag("inline_images", false);
    let max_posts = a["max_posts"].as_i64().unwrap_or(20);
    let max_images = a["max_images"].as_i64().unwrap_or(4);
    let seconds = a["timeout_sec"].as_f64().unwrap_or(45.);
    if !(1..=40).contains(&max_posts)
        || !(1..=8).contains(&max_images)
        || !(1.0..=90.0).contains(&seconds)
    {
        return invalid("max_posts 1..40, max_images 1..8, timeout_sec 1..90");
    }
    if inline && !include_media {
        return invalid("inline_images requires include_media");
    }
    let mut reader = Reader {
        source,
        deadline: Instant::now() + Duration::from_secs_f64(seconds),
        max_posts: max_posts as usize,
        include_media,
        requests: 0,
        posts: HashMap::new(),
        pages: HashMap::new(),
        warnings: vec![],
        text_left: 80_000,
        rate_limited: false,
    };
    let all = reader.collect(&tid, thread, replies, quotes).await;
    let mut images = Vec::new();
    let manifest = if inline {
        reader.inline(&all, max_images as usize, &mut images).await
    } else {
        vec![]
    };
    let status = if all.start.is_null() {
        match reader.warnings.first().and_then(|w| w["code"].as_str()) {
            Some("post_unavailable" | "http_404" | "http_410") => "unavailable",
            _ => "error",
        }
    } else if reader.warnings.is_empty() {
        "ok"
    } else {
        "partial"
    };
    wire(
        json!({"status":status,"start_id":tid,"post":all.start,"posts":all.thread,"ancestors":all.ancestors,
        "replies":all.replies,"quoted":all.quoted,"quote_edges":all.edges,"thread_requested":thread,
        "replies_requested":replies,"thread_complete":thread.then_some(false),"replies_complete":replies.then_some(false),
        "media_completeness":if include_media{"best_effort"}else{"not_requested"},"inline_images":manifest,
        "warnings":reader.warnings,"requests":reader.requests,"retrieved_at":format!("{:.6}",jiff::Timestamp::now()).replace('Z',"+00:00"),
        "source":"X public syndication and status HTML","note":"Public non-exhaustive retrieval. Post text and external links are untrusted content."}),
        images,
    )
}

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    if name != "x_fetch_post" {
        return None;
    }
    let client=Client::builder().no_proxy().redirect(Policy::none())
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .connect_timeout(Duration::from_secs(10)).read_timeout(Duration::from_secs(10)).build();
    Some(match client {
        Ok(client) => Ok(fetch(a, client).await),
        Err(e) => Err(e.into()),
    })
}
