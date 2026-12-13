//! rg が利用できない環境でも、行全体やファイル全体はメモリに展開しない。

use super::{EXCLUDES, Instant, OUTPUT_BYTES, Output, Path, Search};
use globset::GlobBuilder;
use tokio::{fs, io::AsyncReadExt};

const CHUNK: usize = 64 * 1024;

pub(super) async fn scan(q: &Search<'_>, out: &mut Output) {
    let Ok(pattern) = GlobBuilder::new(q.glob)
        .case_insensitive(cfg!(windows))
        .build()
    else {
        return;
    };
    let matcher = pattern.compile_matcher();
    let needle = normalize(q, q.query);
    let mut pending = vec![q.root.clone()];
    let mut visited = 0;
    while let Some(dir) = pending.pop() {
        let Ok(mut entries) = fs::read_dir(dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if Instant::now() >= q.deadline {
                out.timed_out = true;
                return;
            }
            let Ok(kind) = entry.file_type().await else {
                continue;
            };
            let name = entry.file_name();
            if kind.is_dir() && !EXCLUDES.contains(&name.to_string_lossy().as_ref()) {
                pending.push(entry.path());
            } else if kind.is_file() {
                visited += 1;
                if q.max_files.is_some_and(|n| visited > n) {
                    out.partial = true;
                    return;
                }
                if matcher.is_match(name) {
                    out.scanned += 1;
                    // 列挙直後の削除やアクセス拒否は他のファイルの検索を妨げない。
                    let _ = scan_file(q, &entry.path(), &needle, out).await;
                    if out.truncated || out.timed_out {
                        return;
                    }
                }
            }
        }
    }
}

fn normalize(q: &Search<'_>, s: &str) -> String {
    if q.case_sensitive {
        s.to_owned()
    } else {
        s.to_lowercase()
    }
}

async fn scan_file(
    q: &Search<'_>,
    path: &Path,
    needle: &str,
    out: &mut Output,
) -> std::io::Result<()> {
    let mut file = fs::File::open(path).await?;
    let mut decoder = encoding_rs::UTF_8.new_decoder_without_bom_handling();
    let mut bytes = vec![0; CHUNK];
    let mut decoded = String::with_capacity(CHUNK * 3 + 12);
    let mut line = String::new();
    let mut remaining = CHUNK;
    let mut overlap = String::new();
    let mut matched = false;
    let mut number = 1;
    let mut after_cr = false;
    loop {
        let n = file.read(&mut bytes).await?;
        if Instant::now() >= q.deadline {
            out.timed_out = true;
            break;
        }
        decoded.clear();
        // 不正な UTF-8 は置換し、チャンク境界の未完文字は次の読み取りへ持ち越す。
        let (_, consumed, _) = decoder.decode_to_string(&bytes[..n], &mut decoded, n == 0);
        debug_assert_eq!(consumed, n);
        for piece in decoded
            .split_inclusive(['\n', '\r'])
            .chain((n == 0).then_some(""))
        {
            if after_cr && piece == "\n" {
                after_cr = false;
                continue;
            }
            after_cr = piece.ends_with('\r');
            let content = piece.trim_end_matches(['\n', '\r']);
            if remaining > 0 {
                let end = content
                    .char_indices()
                    .nth(remaining)
                    .map_or(content.len(), |(i, _)| i);
                line.push_str(&content[..end]);
                remaining -= content[..end].chars().count();
            }
            if !matched {
                overlap.push_str(&normalize(q, content));
                matched = overlap.contains(needle);
            }
            if n > 0 && content.len() == piece.len() {
                // 長い行は表示用の先頭と照合用の末尾だけ保持する。
                let tail = needle.len().saturating_sub(1).min(CHUNK * 4);
                let start = overlap.floor_char_boundary(overlap.len().saturating_sub(tail));
                overlap.drain(..start);
                continue;
            }
            if matched && (n > 0 || !line.is_empty()) {
                out.bytes += path.as_os_str().len() + line.len() + 64;
                if out.bytes > OUTPUT_BYTES {
                    out.truncated = true;
                    break;
                }
                out.push(q, path, number, &line);
                if out.truncated {
                    break;
                }
            }
            number += 1;
            line.clear();
            remaining = CHUNK;
            overlap.clear();
            matched = false;
        }
        if n == 0 || out.truncated {
            break;
        }
    }
    Ok(())
}
