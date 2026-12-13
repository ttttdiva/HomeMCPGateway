use super::*;

struct Fixtures {
    posts: Value,
    html: Value,
    page_code: u16,
}

impl Source for Fixtures {
    async fn fetch(&self, url: Url, _: &str, _: usize) -> Fetch<Reply> {
        match url.host_str() {
            Some("cdn.syndication.twimg.com") => {
                let tid = url
                    .query_pairs()
                    .find(|(key, _)| key == "id")
                    .ok_or("id")?
                    .1;
                let post = &self.posts[tid.as_ref()];
                Ok(Reply {
                    status: if post.is_null() { 404 } else { 200 },
                    mime: "application/json".into(),
                    body: post.to_string().into_bytes(),
                })
            }
            Some("x.com") => Ok(Reply {
                status: self.page_code,
                mime: "text/html".into(),
                body: format!("<script>value: {}</script>", json!(self.html.to_string()))
                    .into_bytes(),
            }),
            Some("pbs.twimg.com") => {
                let mut data = std::io::Cursor::new(Vec::new());
                image::DynamicImage::new_rgb8(20, 10)
                    .write_to(&mut data, image::ImageFormat::Png)
                    .map_err(|e| e.to_string())?;
                Ok(Reply {
                    status: if url.path().contains("redirect") {
                        302
                    } else {
                        200
                    },
                    mime: "image/png".into(),
                    body: data.into_inner(),
                })
            }
            _ => panic!("外部通信は禁止"),
        }
    }
}

fn post(tid: &str, user: &str) -> Value {
    json!({"id_str":tid,"text":"hello","user":{"screen_name":user,"id_str":"42"}})
}

fn node(tid: &str, user: &str, parent: &str) -> Value {
    json!({"__typename":"Tweet","rest_id":tid,"core":{"user_results":{"result":{"core":{"screen_name":user}}}},"reply_to_results":{"rest_id":parent}})
}

fn fixtures(post: Value) -> Fixtures {
    Fixtures {
        posts: json!({"100":post}),
        html: Value::Null,
        page_code: 200,
    }
}

#[test]
fn strict_targets() {
    for url in [
        "100",
        "https://x.com/a/status/100?s=1",
        "https://twitter.com/a/status/100/photo/1",
        "https://x.com/i/web/status/100",
        "https://fxtwitter.com/a/status/100",
    ] {
        assert_eq!(target(url).as_deref(), Some("100"));
    }
    for url in [
        "https://x.com@other.test/a/status/100",
        "https://x.com:8443/a/status/100",
        "file:///a",
        "https://x.com/a/status/100/../1",
        "https://x.com.evil.test/a/status/100",
        "https://example.org/?x=https://x.com/a/status/100",
    ] {
        assert_eq!(target(url), None);
    }
}

#[tokio::test]
async fn requested_post_owns_longform_text_and_links() {
    let mut p = post("100", "a");
    p["note_tweet"] = json!({});
    let mut source = fixtures(p);
    let mut n = node("100", "a", "");
    n["note_tweet"] = json!({"note_tweet_results":{"result":{"text":"本文 https://t.co/abc https://t.co/abcd","entity_set":{"urls":[{"url":"https://t.co/abc","expanded_url":"https://example.org/link"}]}}}});
    let mut wrong = n.clone();
    wrong["rest_id"] = json!("101");
    wrong["note_tweet"]["note_tweet_results"]["result"]["text"] = json!("wrong".repeat(500));
    source.html = json!([n, wrong]);
    let wire = fetch(&json!({"url":"100"}), source).await;
    let result = &wire["structuredContent"];
    assert_eq!(result["status"], "ok");
    assert_eq!(
        result["post"]["text"],
        "本文 https://example.org/link https://t.co/abcd"
    );
    assert_eq!(result["post"]["text_complete"], true);
    assert_eq!(result["requests"], 2);
    assert_eq!(wire["content"][0]["text"], result.to_string());
}

#[tokio::test]
async fn article_uses_matching_entity_and_renders_code() {
    let mut p = post("100", "a");
    p["article"] = json!({"title":"title","preview_text":"preview"});
    let mut source = fixtures(p);
    let mut n = node("100", "a", "");
    n["article"] = json!({"article_results":{"result":{"id":"A"}}});
    let article = json!({"__typename":"ArticleEntity","id":"A","content_state":{
        "blocks":[{"type":"header-two","text":"heading"},{"type":"atomic","entity_ranges":[{"key":1}]}],
        "entity_map":[{"key":1,"value":{"type":"CODE_BLOCK","data":{"code":"print(1)"}}}]}});
    let wrong = json!({"__typename":"ArticleEntity","id":"B","content_state":{"blocks":[{"text":"wrong"}]}});
    source.html = json!([n, article, wrong]);
    let wire = fetch(&json!({"url":"100"}), source).await;
    let result = &wire["structuredContent"];
    assert_eq!(
        result["post"]["text"],
        "## heading\n\n\x60\x60\x60\nprint(1)\n\x60\x60\x60"
    );
    assert_eq!(result["status"], "ok");
}

#[tokio::test]
async fn verify_parent_and_author_and_terminate_quote_cycle() {
    let mut source = fixtures(post("100", "a"));
    let mut nodes = vec![node("100", "a", "")];
    for (tid, user, parent, page_parent) in [
        ("101", "a", "100", "100"),
        ("102", "b", "100", "100"),
        ("103", "a", "99", "100"),
        ("104", "a", "101", "101"),
    ] {
        let mut p = post(tid, user);
        p["in_reply_to_status_id_str"] = json!(parent);
        source.posts[tid] = p;
        nodes.push(node(tid, user, page_parent));
    }
    source.posts["100"]["quoted_status_id_str"] = json!("99");
    source.posts["99"] = post("99", "c");
    source.posts["99"]["quoted_status_id_str"] = json!("100");
    source.html = json!(nodes);
    let wire = fetch(
        &json!({"url":"101","include_thread":true,"include_replies":true}),
        source,
    )
    .await;
    let result = &wire["structuredContent"];
    let ids = |key: &str| {
        list(&result[key])
            .iter()
            .map(|p| p["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("posts"), ["100", "101", "104"]);
    assert_eq!(ids("replies"), ["102"]);
    assert_eq!(ids("quoted"), ["99"]);
    assert_eq!(list(&result["quote_edges"]).len(), 2);
    assert_eq!(result["thread_complete"], false);
}

#[tokio::test]
async fn rate_limit_prevents_additional_requests() {
    let mut p = post("100", "a");
    p["note_tweet"] = json!({});
    p["quoted_status_id_str"] = json!("101");
    let mut source = fixtures(p);
    source.page_code = 429;
    let wire = fetch(&json!({"url":"100"}), source).await;
    let result = &wire["structuredContent"];
    assert_eq!(result["status"], "partial");
    assert_eq!(result["post"]["text_complete"], false);
    assert_eq!(result["requests"], 2);
    assert!(
        list(&result["warnings"])
            .iter()
            .any(|w| w["code"] == "rate_limited")
    );
}

#[tokio::test]
async fn inline_image_and_video_allowlist() {
    let mut p = post("100", "a");
    p["mediaDetails"] = json!([
        {"type":"photo","media_url_https":"https://pbs.twimg.com/media/test.png?name=small"},
        {"type":"photo","media_url_https":"https://pbs.twimg.com/media/redirect.png"},
        {"type":"photo","media_url_https":"https://example.org/bad"},
        {"type":"video","video_info":{"variants":[
            {"url":"https://video.twimg.com/low.mp4","content_type":"video/mp4","bitrate":10},
            {"url":"https://video.twimg.com/high.mp4","content_type":"video/mp4","bitrate":100},
            {"url":"https://example.org/bad.mp4","content_type":"video/mp4","bitrate":1000}
        ]}}
    ]);
    let wire = fetch(&json!({"url":"100","inline_images":true}), fixtures(p)).await;
    let result = &wire["structuredContent"];
    assert_eq!(result["status"], "partial");
    assert_eq!(result["requests"], 3);
    assert_eq!(
        result["post"]["media"][0]["url"],
        "https://pbs.twimg.com/media/test.png?name=orig"
    );
    assert_eq!(
        result["post"]["media"][3]["url"],
        "https://video.twimg.com/high.mp4"
    );
    assert_eq!(list(&result["inline_images"]).len(), 1);
    assert_eq!(wire["content"][1]["mimeType"], "image/jpeg");
    assert!(string(&wire["content"][1]["data"]).starts_with("/9j/"));
}

#[tokio::test]
async fn invalid_missing_and_mismatched_ids() {
    let wire = fetch(&json!({"url":"100","max_posts":41}), fixtures(Value::Null)).await;
    assert_eq!(wire["structuredContent"]["status"], "invalid_input");
    for (item, status) in [
        (Value::Null, "unavailable"),
        (json!({"__typename":"TweetTombstone"}), "unavailable"),
        (post("999", "a"), "error"),
    ] {
        let result = fetch(&json!({"url":"100"}), fixtures(item)).await;
        assert_eq!(result["structuredContent"]["status"], status);
        assert_eq!(result["structuredContent"]["post"], Value::Null);
        assert_eq!(result["structuredContent"]["requests"], 1);
    }
}
