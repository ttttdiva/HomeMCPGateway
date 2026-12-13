use super::{Fetch, Url, Value, id, json, list, nonempty, safe, string};
use image::{DynamicImage, ImageDecoder, ImageReader, codecs::jpeg::JpegEncoder};
use std::{collections::HashSet, io::Cursor};

fn original(mut url: Url) -> String {
    let query: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, v)| k != "name" && !v.is_empty())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    url.set_fragment(None);
    url.query_pairs_mut()
        .clear()
        .extend_pairs(query)
        .append_pair("name", "orig");
    url.into()
}

fn variants(entries: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for v in list(entries) {
        let url = nonempty(&v["url"]).unwrap_or_else(|| string(&v["src"]));
        let kind = nonempty(&v["content_type"]).unwrap_or_else(|| string(&v["type"]));
        if !matches!(
            kind,
            "video/mp4" | "application/x-mpegURL" | "application/vnd.apple.mpegurl"
        ) || safe(url, &["video.twimg.com"]).is_none()
        {
            continue;
        }
        let mut item = json!({"url":url,"content_type":kind});
        if v["bitrate"].is_i64() {
            item["bitrate"] = v["bitrate"].clone()
        }
        if !out.contains(&item) {
            out.push(item)
        }
    }
    out
}

fn attach_video(item: &mut Value, poster: Option<Url>, variants: Vec<Value>) {
    item["poster_url"] = json!(poster.as_ref().map(Url::as_str));
    item["url"] = variants
        .iter()
        .rev()
        .filter(|v| v["content_type"] == "video/mp4")
        .max_by_key(|v| v["bitrate"].as_i64().unwrap_or_default())
        .map(|v| v["url"].clone())
        .unwrap_or_default();
    item["variants"] = Value::Array(variants);
}

pub(super) fn items(j: &Value, article: &Value) -> Vec<Value> {
    let details = [
        &j["mediaDetails"],
        &j["extended_entities"]["media"],
        &j["entities"]["media"],
        &j["photos"],
    ]
    .into_iter()
    .map(list)
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let mut out = Vec::new();
    let video = &j["video"];
    for m in details.iter().take(16) {
        let kind = nonempty(&m["type"]).unwrap_or_else(|| {
            if nonempty(&m["url"]).is_some() {
                "photo"
            } else {
                ""
            }
        });
        if !matches!(kind, "photo" | "video" | "animated_gif") {
            continue;
        }
        let poster = safe(
            nonempty(&m["media_url_https"]).unwrap_or_else(|| string(&m["url"])),
            &["pbs.twimg.com"],
        );
        let info = &m["original_info"];
        let mut item = json!({"type":kind,"media_id":id(&m["id_str"]).or_else(||id(&m["id"])),"width":info["width"],"height":info["height"]});
        if kind == "photo" {
            item["url"] = json!(poster.map(original));
        } else {
            let vi = &m["video_info"];
            let mut choices = variants(&vi["variants"]);
            if choices.is_empty() && details.len() == 1 {
                choices = variants(&video["variants"])
            }
            attach_video(&mut item, poster, choices);
            item["duration_ms"] = vi["duration_millis"].clone();
        }
        out.push(item);
    }
    if out.is_empty() {
        let choices = variants(&video["variants"]);
        if !choices.is_empty() {
            let mut item =
                json!({"type":if video["video_type"]=="animated_gif"{"animated_gif"}else{"video"}});
            attach_video(
                &mut item,
                safe(string(&video["poster"]), &["pbs.twimg.com"]),
                choices,
            );
            out.push(item)
        }
    }
    let mut seen = HashSet::new();
    for m in std::iter::once(&article["cover_media_results"]["result"])
        .chain(list(&article["media_entities"]).iter().take(16))
    {
        let info = &m["media_info"];
        let raw = string(&info["original_img_url"]);
        if let Some(url) = safe(raw, &["pbs.twimg.com"])
            && seen.insert(raw)
        {
            out.push(json!({"type":"photo","url":original(url),"media_id":id(&m["media_id"]),
                            "width":info["original_img_width"],"height":info["original_img_height"],"article_attachment":true}));
        }
    }
    out
}

pub(super) fn preview(data: Vec<u8>) -> Fetch<Vec<u8>> {
    let fail = "image_decode_failed";
    let reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|_| fail)?;
    let decoder = reader.into_decoder().map_err(|_| fail)?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > 40_000_000 {
        return Err("image_pixel_limit".into());
    }
    let img = DynamicImage::from_decoder(decoder).map_err(|_| fail)?;
    let rgb = if w > 1600 || h > 1600 {
        img.thumbnail(1600, 1600).into_rgb8()
    } else {
        img.into_rgb8()
    };
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 84)
        .encode_image(&rgb)
        .map_err(|_| fail)?;
    Ok(out)
}
