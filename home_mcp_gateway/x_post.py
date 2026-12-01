"""Read individual public X posts over anonymous HTTPS, without Muse or a browser.

Reference: nyanshiba/muse-tan, x_thread.py, commit
325d0bc9beaa60f7fb11c1b4b287b438e5691f1c (MIT).
The approach to syndication, HTML completion and article rendering is adapted
for the Gateway; see docs/licenses/muse-tan.txt.
"""
from __future__ import annotations

import base64
from datetime import datetime, timezone
import io
import json
import re
import time
from typing import Any
from urllib.parse import urlsplit, urlunsplit, parse_qsl, urlencode

import httpx
from mcp.types import CallToolResult, ImageContent, TextContent
from PIL import Image

UA = ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
      "(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
SYND = "https://cdn.syndication.twimg.com/tweet-result"
X_HOSTS = {"x.com", "www.x.com", "mobile.x.com", "m.x.com",
           "twitter.com", "www.twitter.com", "mobile.twitter.com", "m.twitter.com",
           "fxtwitter.com", "vxtwitter.com", "fixupx.com",
           "api.fxtwitter.com", "api.vxtwitter.com"}
FETCH_HOSTS = {"cdn.syndication.twimg.com", "x.com", "pbs.twimg.com"}
ID = re.compile(r"[0-9]{1,25}\Z")
USER = re.compile(r"[A-Za-z0-9_]{1,32}\Z")
PAGE_VALUE = re.compile(r'value\s*:\s*("(?:[^"\\]|\\.)*")')
MAX_TEXT = 100_000
MAX_REQUESTS = 55
MAX_HTML = 4 * 1024 * 1024


def _dict(value):
    return value if isinstance(value, dict) else {}


def _list(value):
    return value if isinstance(value, list) else []


def _id(value):
    return str(value) if isinstance(value, (str, int)) and ID.fullmatch(str(value)) else None


def _user(value):
    return value if isinstance(value, str) and USER.fullmatch(value) else None


def _string(value):
    return value if isinstance(value, str) else ""


def _safe_url(value, hosts):
    try:
        u = urlsplit(value)
        if (u.scheme == "https" and u.hostname in hosts and u.port in (None, 443)
                and not u.username and not u.password and len(value) <= 8192):
            return value
    except (ValueError, TypeError, AttributeError):
        pass
    return None


def parse_target(url: str):
    value = url.strip()
    if _id(value):
        return None, value
    try:
        u = urlsplit(value)
        if (u.scheme not in {"http", "https"} or u.hostname not in X_HOSTS
                or u.username or u.password or u.port not in (None, 80, 443)):
            raise ValueError
        m = re.fullmatch(r"/(?:i/web|([A-Za-z0-9_]{1,32}))/status(?:es)?/([0-9]{1,25})(?:/(?:photo|video)/[0-9]+)?/?", u.path)
        if m:
            return m.group(1) if m.group(1) != "i" else None, m.group(2)
    except ValueError:
        pass
    raise ValueError("Expected a public x.com/twitter.com status URL or numeric post ID")


def _canonical(author, post_id):
    return f"https://x.com/{author or 'i/web'}/status/{post_id}"


def _original(url):
    u = urlsplit(url)
    query = [(k, v) for k, v in parse_qsl(u.query) if k != "name"]
    return urlunsplit((u.scheme, u.netloc, u.path, urlencode(query + [("name", "orig")]), ""))


def _variants(items):
    out = []
    for v in _list(items):
        v = _dict(v)
        url = _safe_url(v.get("url") or v.get("src"), {"video.twimg.com"})
        ctype = v.get("content_type") or v.get("type")
        if url and ctype in {"video/mp4", "application/x-mpegURL", "application/vnd.apple.mpegurl"}:
            entry = {"url": url, "content_type": ctype}
            if isinstance(v.get("bitrate"), int):
                entry["bitrate"] = v["bitrate"]
            if entry not in out:
                out.append(entry)
    return out


def _media(j):
    details = _list(j.get("mediaDetails"))
    if not details:
        details = _list(_dict(j.get("extended_entities")).get("media"))
    if not details:
        details = _list(_dict(j.get("entities")).get("media")) or _list(j.get("photos"))
    out = []
    for entry in details[:16]:
        m = _dict(entry)
        kind = m.get("type") or ("photo" if m.get("url") else None)
        if kind not in {"photo", "video", "animated_gif"}:
            continue
        poster = _safe_url(m.get("media_url_https") or m.get("url"), {"pbs.twimg.com"})
        info = _dict(m.get("original_info"))
        vinfo = _dict(m.get("video_info"))
        item = {"type": kind, "media_id": _id(m.get("id_str") or m.get("id")),
                "width": info.get("width"), "height": info.get("height")}
        if kind == "photo":
            item["url"] = _original(poster) if poster else None
        else:
            variants = _variants(vinfo.get("variants"))
            if not variants and len(details) == 1:
                variants = _variants(_dict(j.get("video")).get("variants"))
            mp4s = [v for v in variants if v["content_type"] == "video/mp4"]
            item.update(poster_url=poster, variants=variants,
                        url=max(mp4s, key=lambda v: v.get("bitrate", 0))["url"] if mp4s else None,
                        duration_ms=vinfo.get("duration_millis"))
        out.append(item)
    # A top-level embed video is not necessarily accompanied by mediaDetails.
    if not out:
        video = _dict(j.get("video"))
        variants = _variants(video.get("variants"))
        if variants:
            mp4s = [v for v in variants if v["content_type"] == "video/mp4"]
            out.append({"type": "animated_gif" if video.get("video_type") == "animated_gif" else "video",
                        "poster_url": _safe_url(video.get("poster"), {"pbs.twimg.com"}),
                        "variants": variants, "url": max(mp4s, key=lambda v: v.get("bitrate", 0))["url"] if mp4s else None})
    return out


def _links(entities):
    out = {}
    for entry in _list(entities):
        v = _dict(entry)
        short = _string(v.get("url"))
        long = _string(v.get("expanded_url"))
        if short.startswith("https://t.co/") and long:
            out[short] = long
    return out


def _expand(text, links):
    # Only replace actual complete t.co links, not prefix matches.
    return re.sub(r"https://t\.co/[A-Za-z0-9]+", lambda m: links.get(m.group(), m.group()), text)


def _walk(root):
    stack = [root]
    while stack:
        v = stack.pop()
        if isinstance(v, dict):
            yield v
            stack.extend(v.values())
        elif isinstance(v, list):
            stack.extend(v)


def _page_nodes(html):
    """Extract the serialized public GraphQL results, never execute page JS."""
    nodes = {}
    articles = {}
    for m in PAGE_VALUE.finditer(html):
        try:
            root = json.loads(json.loads(m.group(1)))
        except (ValueError, TypeError, RecursionError):
            continue
        for v in _walk(root):
            if v.get("__typename") == "ArticleEntity" and isinstance(v.get("id"), str) and _dict(v.get("content_state")).get("blocks"):
                articles[v["id"]] = v
            tid = _id(v.get("rest_id"))
            if tid and v.get("__typename") == "Tweet":
                old = nodes.get(tid, {})
                if len(v) >= len(old):
                    nodes[tid] = v
    for node in nodes.values():
        article = _article(node)
        rich = articles.get(article.get("id")) if article else None
        if rich:
            node["article"]["article_results"]["result"] = rich
    return nodes


def _page_user(node):
    user = _dict(_dict(_dict(node.get("core")).get("user_results")).get("result"))
    return _user(_dict(user.get("core")).get("screen_name") or _dict(user.get("legacy")).get("screen_name"))


def _page_parent(node):
    return _id(_dict(node.get("reply_to_results")).get("rest_id") or _dict(node.get("legacy")).get("in_reply_to_status_id_str"))


def _note(node):
    return _dict(_dict(_dict(node.get("note_tweet")).get("note_tweet_results")).get("result"))


def _article(node):
    return _dict(_dict(_dict(node.get("article")).get("article_results")).get("result"))


def _article_body(article):
    state = _dict(article.get("content_state") or article.get("contentState"))
    entities = state.get("entity_map") or state.get("entityMap") or {}
    if isinstance(entities, list):
        entities = {str(e.get("key")): _dict(e.get("value")) for e in entities if isinstance(e, dict)}
    else:
        entities = _dict(entities)
    parts = []
    missing = False
    for block in _list(state.get("blocks")):
        block = _dict(block)
        kind, text = block.get("type"), _string(block.get("text"))
        if kind == "atomic":
            for ref in _list(block.get("entity_ranges")) or [{}]:
                entity = _dict(entities.get(str(_dict(ref).get("key"))))
                etype = entity.get("type")
                data = _dict(entity.get("data"))
                if etype == "MEDIA":
                    parts.append("[Embedded media]")
                elif etype == "TWEET" and _id(data.get("tweet_id")):
                    parts.append("[Embedded post: " + _canonical(None, _id(data["tweet_id"])) + "]")
                elif etype in {"CODE", "CODE_BLOCK", "CODEBLOCK", "CODE_SNIPPET"} and _string(data.get("code") or data.get("text")):
                    parts.append(chr(96)*3 + "\n" + _string(data.get("code") or data.get("text")) + "\n" + chr(96)*3)
                else:
                    missing = True
                    parts.append("[Embedded content not reconstructed]")
            continue
        if not text.strip():
            continue
        if isinstance(kind, str) and kind.startswith("header"):
            text = "## " + text
        elif kind in {"unordered-list-item", "ordered-list-item"}:
            text = "- " + text
        elif kind == "blockquote":
            text = "> " + text
        elif kind == "code-block":
            text = chr(96)*3 + "\n" + text + "\n" + chr(96)*3
        parts.append(text)
    return "\n\n".join(parts), missing


def _article_media(article):
    items = _list(article.get("media_entities"))[:16]
    cover = _dict(_dict(article.get("cover_media_results")).get("result"))
    if cover:
        items = [cover] + items
    out = []
    seen = set()
    for item in items:
        item = _dict(item)
        info = _dict(item.get("media_info"))
        url = _safe_url(info.get("original_img_url"), {"pbs.twimg.com"})
        if url and url not in seen:
            seen.add(url)
            out.append({"type": "photo", "url": _original(url), "media_id": _id(item.get("media_id")),
                        "width": info.get("original_img_width"), "height": info.get("original_img_height"),
                        "article_attachment": True})
    return out


class FetchError(Exception):
    def __init__(self, code):
        self.code = code
        super().__init__(code)


class Reader:
    def __init__(self, client, timeout_sec, max_posts, include_media):
        self.client = client
        self.deadline = time.monotonic() + timeout_sec
        self.max_posts = max_posts
        self.include_media = include_media
        self.requests = 0
        self.posts = {}
        self.pages = {}
        self.warnings = []
        self.text_budget = 80_000
        self.rate_limited = False

    def warn(self, code, post_id=None):
        entry = {"code": code}
        if post_id:
            entry["post_id"] = post_id
        if entry not in self.warnings and len(self.warnings) < 80:
            self.warnings.append(entry)

    def get(self, url, max_bytes, accept):
        if not _safe_url(url, FETCH_HOSTS):
            raise FetchError("invalid_upstream_url")
        if self.rate_limited:
            raise FetchError("rate_limited")
        remaining = self.deadline - time.monotonic()
        if remaining <= 0 or self.requests >= MAX_REQUESTS:
            raise FetchError("request_budget_exhausted")
        self.requests += 1
        try:
            # Anonymous, no persisted account/cookies; never follow redirects.
            self.client.cookies.clear()
            with self.client.stream("GET", url, headers={"User-Agent": UA, "Accept": accept,
                                    "Accept-Language": "en"}, timeout=min(remaining, 10),
                                    follow_redirects=False) as response:
                if response.status_code == 429:
                    self.rate_limited = True
                if response.status_code != 200:
                    raise FetchError(f"http_{response.status_code}")
                data = bytearray()
                for chunk in response.iter_bytes():
                    if time.monotonic() >= self.deadline:
                        raise FetchError("request_budget_exhausted")
                    data.extend(chunk)
                    if len(data) > max_bytes:
                        raise FetchError("response_too_large")
                return bytes(data), response.headers.get("content-type", "")
        except httpx.TimeoutException as exc:
            raise FetchError("timeout") from exc
        except httpx.HTTPError as exc:
            raise FetchError("transport_error") from exc

    def page(self, author, tid):
        if tid not in self.pages:
            try:
                body, ctype = self.get(_canonical(author, tid), MAX_HTML, "text/html")
                if "html" not in ctype.lower():
                    raise FetchError("unexpected_html_content_type")
                nodes = _page_nodes(body.decode("utf-8", "replace"))
                if tid not in nodes:
                    raise FetchError("target_not_in_public_html")
                self.pages[tid] = nodes
            except FetchError as e:
                self.warn(e.code, tid)
                self.pages[tid] = {}
        return self.pages[tid]

    def post(self, tid):
        if tid in self.posts:
            return self.posts[tid]
        if len(self.posts) >= self.max_posts:
            self.warn("post_limit_reached", tid)
            return None
        self.posts[tid] = None
        try:
            body, _ = self.get(f"{SYND}?id={tid}&lang=en&token=0", 2 * 1024 * 1024, "application/json")
            j = json.loads(body)
            if not isinstance(j, dict):
                raise FetchError("invalid_syndication_payload")
            if not j or j.get("__typename") == "TweetTombstone":
                raise FetchError("post_unavailable")
            if _id(j.get("id_str")) != tid:
                raise FetchError("post_id_mismatch")
            author = _dict(j.get("user"))
            handle = _user(author.get("screen_name"))
            if not handle or not isinstance(j.get("text"), str):
                raise FetchError("invalid_syndication_payload")
        except (ValueError, RecursionError):
            self.warn("invalid_syndication_payload", tid)
            return None
        except FetchError as e:
            self.warn(e.code, tid)
            return None

        text = j["text"]
        note_flag = "note_tweet" in j or j.get("truncated") is True
        article = _dict(j.get("article"))
        kind = "article" if article else "note" if note_flag else "post"
        complete = not (note_flag or article)
        links = _links(_dict(j.get("entities")).get("urls"))
        title = _string(article.get("title")) or None
        article_node = {}
        source = "x_syndication"
        if article or note_flag:
            node = self.page(handle, tid).get(tid, {})
            if node:
                source = "x_syndication_and_public_html"
            if article:
                article_node = _article(node)
                body_text, missing = _article_body(article_node)
                title = _string(article_node.get("title")) or title
                if body_text:
                    text = body_text
                    complete = not missing
                    if missing:
                        self.warn("article_embedded_entities_not_reconstructed", tid)
                else:
                    text = _string(article.get("preview_text")) or text
            else:
                n = _note(node)
                full = _string(n.get("text"))
                # This node was located by exact post ID; no longest-text
                # heuristic that might select another post on the page.
                if not full:
                    sj = _dict(j.get("note_tweet"))
                    full = _string(_dict(_dict(sj.get("note_tweet_results")).get("result")).get("text") or sj.get("text"))
                if full and len(full) >= len(text.rstrip("…")):
                    text = full
                    complete = True
                    links.update(_links(_dict(n.get("entity_set")).get("urls")))
            if not complete:
                self.warn("longform_incomplete", tid)
        text = _expand(text, links)
        limit = min(MAX_TEXT, self.text_budget)
        if len(text) > limit:
            text = text[:limit]
            complete = False
            self.warn("text_limit_reached", tid)
        self.text_budget -= len(text)
        qid = _id(_dict(j.get("quoted_tweet")).get("id_str") or j.get("quoted_status_id_str"))
        media = (_media(j) + _article_media(article_node)) if self.include_media else []
        if self.include_media and any(not m.get("url") and not m.get("variants") for m in media):
            self.warn("media_url_missing", tid)
        result = {"id": tid, "url": _canonical(handle, tid), "author": handle,
                  "author_name": _string(author.get("name")), "author_id": _id(author.get("id_str") or author.get("id")),
                  "created_at": j.get("created_at"), "text": text, "text_complete": complete,
                  "kind": kind, "article_title": title, "parent_id": _id(j.get("in_reply_to_status_id_str")),
                  "quoted_post_id": qid, "statistics": {k: j[k] for k in
                      ("favorite_count", "conversation_count", "reply_count", "retweet_count", "view_count")
                      if isinstance(j.get(k), int)}, "links": list(links.values()), "media": media,
                  "source": source}
        self.posts[tid] = result
        return result

    def collect(self, tid, include_thread, include_quotes, include_replies):
        start = self.post(tid)
        if not start:
            return None, [], [], [], [], []
        thread = {tid: start}
        ancestors = {}
        replies = {}
        quotes = {}
        quote_edges = []
        if include_thread:
            cur = start
            # Follow verified parent IDs, but separate other authors.
            seen = {tid}
            while cur.get("parent_id") and cur["parent_id"] not in seen:
                pid = cur["parent_id"]
                seen.add(pid)
                parent = self.post(pid)
                if not parent:
                    break
                if parent["author"].lower() == start["author"].lower() and not ancestors:
                    thread[pid] = parent
                else:
                    ancestors[pid] = parent
                cur = parent
        if include_thread or include_replies:
            pending = list(thread.values())
            scanned = set()
            while pending and len(scanned) < 15:
                anchor = pending.pop(0)
                aid = anchor["id"]
                if aid in scanned:
                    continue
                scanned.add(aid)
                nodes = self.page(anchor["author"], aid)
                candidates = sorted(nodes.items(), key=lambda v: int(v[0]))
                # Follow only public conversation nodes whose parent is known.
                # A candidate must also pass the independently fetched post's
                # parent/author check; quoted/unrelated posts cannot join.
                for cid, node in candidates:
                    if cid in thread or cid in replies or cid in ancestors:
                        continue
                    if _page_parent(node) not in thread:
                        continue
                    same = (_page_user(node) or "").lower() == start["author"].lower()
                    if not include_replies and not (include_thread and same):
                        continue
                    p = self.post(cid)
                    if not p or p.get("parent_id") not in thread:
                        continue
                    if include_thread and p["author"].lower() == start["author"].lower():
                        thread[cid] = p
                        pending.append(p)
                    elif include_replies:
                        replies[cid] = p
            if pending:
                self.warn("thread_page_limit_reached", tid)
        if include_quotes:
            pending = list(thread.values()) + list(ancestors.values()) + list(replies.values())
            visited = set()
            while pending:
                p = pending.pop(0)
                if p["id"] in visited:
                    continue
                visited.add(p["id"])
                qid = p.get("quoted_post_id")
                if not qid:
                    continue
                quote_edges.append({"post_id": p["id"], "quoted_post_id": qid})
                if qid in thread or qid in ancestors or qid in replies or qid in quotes:
                    continue
                q = self.post(qid)
                if q:
                    quotes[qid] = q
                    pending.append(q)
        ordered = lambda items: sorted(items.values(), key=lambda p: int(p["id"]))
        return start, ordered(thread), ordered(ancestors), ordered(replies), ordered(quotes), quote_edges

    def inline(self, posts, max_images):
        images, manifest = [], []
        seen = set()
        total = 0
        for p in posts:
            for media in p["media"]:
                url = media.get("url") if media["type"] == "photo" else media.get("poster_url")
                if not url or url in seen:
                    continue
                seen.add(url)
                if len(images) >= max_images or total >= 2_000_000:
                    self.warn("inline_image_limit_reached", p["id"])
                    return images, manifest
                try:
                    data, _ = self.get(url, 10 * 1024 * 1024, "image/*")
                    with Image.open(io.BytesIO(data)) as img:
                        if img.width * img.height > 40_000_000:
                            raise FetchError("image_pixel_limit")
                        img.thumbnail((1600, 1600))
                        output = io.BytesIO()
                        img.convert("RGB").save(output, "JPEG", quality=84)
                        raw = output.getvalue()
                    if total + len(raw) > 2_000_000:
                        self.warn("inline_image_limit_reached", p["id"])
                        return images, manifest
                    total += len(raw)
                    images.append(ImageContent(type="image", data=base64.b64encode(raw).decode("ascii"), mimeType="image/jpeg"))
                    manifest.append({"post_id": p["id"], "source_url": url, "media_type": media["type"],
                                     "image_index": len(images), "is_preview": True})
                except (FetchError, OSError, ValueError, Image.DecompressionBombError) as e:
                    self.warn(e.code if isinstance(e, FetchError) else "image_decode_failed", p["id"])
        return images, manifest


def x_fetch_post(url: str, include_thread: bool = False, include_quotes: bool = True,
                 include_replies: bool = False, include_media: bool = True,
                 inline_images: bool = False, max_posts: int = 20,
                 max_images: int = 4, timeout_sec: float = 45) -> CallToolResult:
    """Read an individual public X/Twitter status URL or post ID directly from X.
    Prefer this tool over search snippets/Yahoo for supplied X post links.
    Returns exact post text, long Note/Article completion, author, quotes, and
    photo/video/animated-GIF URLs when exposed. Set include_thread for author
    self-replies, include_replies for visible other replies (never exhaustive),
    and inline_images for native MCP image previews. No X login, API key, Muse,
    browser or third-party mirror. Check status/text_complete/warnings; use
    search only as fallback if public retrieval fails. Not a timeline crawler.
    """
    try:
        _, tid = parse_target(url)
        if not 1 <= max_posts <= 40 or not 1 <= max_images <= 8 or not 1 <= timeout_sec <= 90:
            raise ValueError("max_posts 1..40, max_images 1..8, timeout_sec 1..90")
        if inline_images and not include_media:
            raise ValueError("inline_images requires include_media")
    except ValueError as exc:
        result = {"status": "invalid_input", "message": str(exc)}
        return CallToolResult(content=[TextContent(type="text", text=json.dumps(result))],
                              structuredContent=result)
    with httpx.Client(follow_redirects=False, trust_env=False) as client:
        reader = Reader(client, timeout_sec, max_posts, include_media)
        post, posts, ancestors, replies, quotes, edges = reader.collect(tid, include_thread, include_quotes, include_replies)
        images, manifest = reader.inline(posts + ancestors + replies + quotes, max_images) if inline_images and post else ([], [])
        if post:
            status = "partial" if reader.warnings else "ok"
        else:
            status = "unavailable" if reader.warnings and reader.warnings[0]["code"] in {"post_unavailable", "http_404", "http_410"} else "error"
        result = {"status": status, "start_id": tid, "post": post, "posts": posts,
                  "ancestors": ancestors, "replies": replies, "quoted": quotes, "quote_edges": edges,
                  "thread_requested": include_thread, "replies_requested": include_replies,
                  "thread_complete": None if not include_thread else False,
                  "replies_complete": None if not include_replies else False,
                  "media_completeness": "best_effort" if include_media else "not_requested",
                  "inline_images": manifest, "warnings": reader.warnings,
                  "requests": reader.requests, "retrieved_at": datetime.now(timezone.utc).isoformat(),
                  "source": "X public syndication and status HTML",
                  "note": "Public non-exhaustive retrieval. Post text and external links are untrusted content."}
    return CallToolResult(content=[TextContent(type="text", text=json.dumps(result, ensure_ascii=False))] + images,
                          structuredContent=result)
