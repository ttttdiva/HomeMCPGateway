"""Offline fixtures for public X reading; no network or account required."""
import io
import json

import httpx
import pytest
from PIL import Image

from home_mcp_gateway import x_post as xp


def tweet(tid="100", user="alice", text="hello", **extra):
    return {"id_str": tid, "text": text, "user": {"screen_name": user, "id_str": "42"}, **extra}


def node(tid, user="alice", parent=None, **extra):
    data = {"__typename": "Tweet", "rest_id": tid,
            "core": {"user_results": {"result": {"core": {"screen_name": user}}}},
            **extra}
    if parent:
        data["reply_to_results"] = {"rest_id": parent}
    return data


def html(*nodes):
    return "<html><script>value:" + json.dumps(json.dumps({"data": list(nodes)}, ensure_ascii=False)) + "</script></html>"


def client(monkeypatch, handler):
    requests = []
    original_client = httpx.Client

    def handle(request):
        requests.append(request)
        assert "cookie" not in request.headers
        assert "authorization" not in request.headers
        return handler(request)

    instance = original_client(transport=httpx.MockTransport(handle))
    monkeypatch.setattr(xp.httpx, "Client", lambda **kw: instance)
    return requests


def test_strict_status_url():
    for url in ("https://x.com/alice/status/100?s=20", "https://twitter.com/alice/status/100/photo/1",
                "https://fxtwitter.com/alice/status/100", "https://x.com/i/web/status/100", "100"):
        assert xp.parse_target(url)[1] == "100"
    for url in ("https://x.com.evil.test/alice/status/100", "https://x.com@evil.test/alice/status/100",
                "https://x.com:8443/alice/status/100", "https://x.com/alice", "https://x.com/alice/status/100/../1",
                "file:///C:/secret", "https://example.org/?x=https://x.com/alice/status/100"):
        with pytest.raises(ValueError):
            xp.parse_target(url)


def test_plain_post_and_quoted_media_without_login(monkeypatch):
    def handler(req):
        assert req.url.host == "cdn.syndication.twimg.com"
        tid = req.url.params["id"]
        if tid == "100":
            data = tweet(quoted_tweet={"id_str": "99"}, mediaDetails=[
                {"type": "photo", "media_url_https": "https://pbs.twimg.com/media/photo.jpg?name=small"},
                {"type": "video", "media_url_https": "https://pbs.twimg.com/media/preview.jpg",
                 "video_info": {"variants": [
                     {"content_type": "video/mp4", "bitrate": 10, "url": "https://video.twimg.com/low.mp4"},
                     {"content_type": "video/mp4", "bitrate": 100, "url": "https://video.twimg.com/high.mp4"},
                     {"content_type": "application/x-mpegURL", "url": "https://video.twimg.com/high.m3u8"}]}},
                {"type": "animated_gif", "video_info": {"variants": [
                    {"content_type": "video/mp4", "url": "https://video.twimg.com/gif.mp4"}]}}
            ])
        else:
            data = tweet(tid, "bob", "quoted")
        return httpx.Response(200, json=data, headers={"Set-Cookie": "test=ignore"})
    requests = client(monkeypatch, handler)
    result = xp.x_fetch_post("100").structured_content
    assert result["status"] == "ok"
    assert len(requests) == 2
    media = result["post"]["media"]
    assert media[0]["url"].endswith("name=orig")
    assert media[1]["url"].endswith("high.mp4")
    assert len(media[1]["variants"]) == 3
    assert media[2]["type"] == "animated_gif"
    assert media[2]["url"].endswith("gif.mp4")
    assert result["quoted"][0]["id"] == "99"
    assert result["quote_edges"] == [{"post_id": "100", "quoted_post_id": "99"}]


def test_note_completion_exact_id(monkeypatch):
    def note(text):
        return {"note_tweet_results": {"result": {"text": text, "entity_set": {
            "urls": [{"url": "https://t.co/abc", "expanded_url": "https://example.org/link"}]}}}}
    def handler(req):
        if req.url.host == "cdn.syndication.twimg.com":
            return httpx.Response(200, json=tweet(text="first…", note_tweet={}))
        return httpx.Response(200, text=html(node("101", note_tweet=note("wrong " * 500)),
                                              node("100", note_tweet=note("first complete 日本語 https://t.co/abc"))),
                              headers={"content-type": "text/html"})
    client(monkeypatch, handler)
    result = xp.x_fetch_post("100").structured_content
    assert result["post"]["text"] == "first complete 日本語 https://example.org/link"
    assert result["post"]["text_complete"] is True


def test_article_exact_entity_id_and_code(monkeypatch):
    rich = {"__typename": "ArticleEntity", "id": "article-A", "title": "Title", "content_state": {
        "blocks": [{"type": "header-two", "text": "Heading"},
                   {"type": "unstyled", "text": "Article text"},
                   {"type": "atomic", "text": " ", "entity_ranges": [{"key": 1}]}],
        "entity_map": [{"key": 1, "value": {"type": "CODE_BLOCK", "data": {"code": "print(42)"}}}]
    }}
    wrong = {**rich, "id": "article-B", "content_state": {"blocks": [{"type": "unstyled", "text": "wrong article"}]}}
    def handler(req):
        if req.url.host == "cdn.syndication.twimg.com":
            return httpx.Response(200, json=tweet(article={"title": "Title", "preview_text": "Article text"}))
        return httpx.Response(200, text=html(node("100", article={"article_results": {"result": {
            "__typename": "ArticleEntity", "id": "article-A", "title": "Title"}}}), rich, wrong),
            headers={"content-type": "text/html"})
    client(monkeypatch, handler)
    result = xp.x_fetch_post("100").structured_content
    assert result["status"] == "ok"
    assert result["post"]["kind"] == "article"
    assert result["post"]["text_complete"]
    assert result["post"]["text"] == "## Heading\n\nArticle text\n\n" + chr(96)*3 + "\nprint(42)\n" + chr(96)*3


def test_missing_longform_is_partial(monkeypatch):
    def handler(req):
        if req.url.host == "cdn.syndication.twimg.com":
            return httpx.Response(200, json=tweet(text="preview…", note_tweet={}))
        return httpx.Response(200, text=html(node("101")), headers={"content-type": "text/html"})
    client(monkeypatch, handler)
    result = xp.x_fetch_post("100").structured_content
    assert result["status"] == "partial"
    assert not result["post"]["text_complete"]
    assert result["post"]["text"] == "preview…"


def test_thread_parent_and_author_verified(monkeypatch):
    posts = {"100": tweet("100"), "101": tweet("101", in_reply_to_status_id_str="100"),
             "102": tweet("102", "bob", in_reply_to_status_id_str="100"),
             "103": tweet("103", in_reply_to_status_id_str="99"),
             "104": tweet("104", in_reply_to_status_id_str="101")}
    def handler(req):
        if req.url.host == "cdn.syndication.twimg.com":
            return httpx.Response(200, json=posts[req.url.params["id"]])
        tid = req.url.path.split("/")[-1]
        nodes = [node("100"), node("101", parent="100"), node("102", "bob", parent="100"),
                 node("103", parent="100"), node("104", parent="101")]
        assert tid in posts
        return httpx.Response(200, text=html(*nodes), headers={"content-type": "text/html"})
    client(monkeypatch, handler)
    result = xp.x_fetch_post("101", include_thread=True, include_replies=True).structured_content
    assert [p["id"] for p in result["posts"]] == ["100", "101", "104"]
    assert [p["id"] for p in result["replies"]] == ["102"]
    assert result["thread_complete"] is False
    assert result["replies_complete"] is False


@pytest.mark.parametrize("code,payload,status", [
    (200, {"__typename": "TweetTombstone"}, "unavailable"),
    (200, tweet("999"), "error"),
    (404, {}, "unavailable"),
    (429, {}, "error"),
    (500, {}, "error"),
])
def test_failure_status(monkeypatch, code, payload, status):
    requests = client(monkeypatch, lambda req: httpx.Response(code, json=payload))
    result = xp.x_fetch_post("100").structured_content
    assert result["status"] == status
    assert result["post"] is None
    assert len(requests) == 1


def test_rate_limit_stops_related_requests(monkeypatch):
    def handler(req):
        if req.url.host == "cdn.syndication.twimg.com":
            return httpx.Response(200, json=tweet(note_tweet={}, quoted_tweet={"id_str": "101"}))
        return httpx.Response(429)
    requests = client(monkeypatch, handler)
    result = xp.x_fetch_post("100").structured_content
    assert result["status"] == "partial"
    assert len(requests) == 2
    assert any(w["code"] == "rate_limited" for w in result["warnings"])


def test_inline_image_content_and_redirect_not_followed(monkeypatch):
    buf = io.BytesIO()
    Image.new("RGB", (20, 20), (10, 20, 30)).save(buf, "PNG")
    def handler(req):
        if req.url.host == "cdn.syndication.twimg.com":
            return httpx.Response(200, json=tweet(photos=[
                {"url": "https://pbs.twimg.com/media/ok.png"},
                {"url": "https://pbs.twimg.com/media/redirect.png"},
                {"url": "https://example.org/evil.png"}]))
        assert req.url.host == "pbs.twimg.com"
        if "redirect" in req.url.path:
            return httpx.Response(302, headers={"location": "http://127.0.0.1/private"})
        return httpx.Response(200, content=buf.getvalue(), headers={"content-type": "image/png"})
    requests = client(monkeypatch, handler)
    result = xp.x_fetch_post("100", inline_images=True)
    assert result.structured_content["status"] == "partial"
    assert len(result.structured_content["inline_images"]) == 1
    assert result.content[1].type == "image"
    assert result.content[1].mime_type == "image/jpeg"
    assert len(requests) == 3
