//! Windows のパス・改行・文字数と既存ツールの応答形式を維持する。
//! ブロッキング I/O は Tokio の通信スレッドでは実行しない。

use std::{
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};
use tokio_util::sync::CancellationToken;

mod glob;
#[cfg(test)]
mod tests;

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    // Python 固有の codec、hashlib の拡張、別ボリュームへの移動などは
    // 処理開始前に判別する。部分的に書き込んだ操作は決して再実行しない。
    match name {
        "read_text" | "write_text" | "append_text" => {
            if !matches!(
                a["encoding"]
                    .as_str()
                    .unwrap_or("utf-8")
                    .to_ascii_lowercase()
                    .as_str(),
                "utf-8" | "utf8" | "utf_8" | "utf-8-sig"
            ) {
                return None;
            }
        }
        "hash_file"
            if !matches!(
                algorithm(a).as_str(),
                "sha224" | "sha256" | "sha384" | "sha512"
            ) =>
        {
            return None;
        }
        "glob_paths" if !glob::supported(a["pattern"].as_str()?) => return None,
        "move_path" if different_drives(a) => return None,
        "hash_file" | "list_directory" | "glob_paths" | "path_info" | "read_file_base64"
        | "write_file_base64" | "make_directory" | "copy_path" | "move_path" | "delete_path" => {}
        _ => return None,
    }
    if ["path", "source", "destination", "pattern"]
        .iter()
        .any(|key| a[key].as_str().is_some_and(|s| s.starts_with('~')))
    {
        // expanduser は set_environment によるワーカーのユーザー変更にも従う。
        return None;
    }
    let (name, a) = (name.to_owned(), a.clone());
    // spawn_blocking は Future を破棄しても止まらない。キュー待ち中と
    // 読み取り中は協調停止し、開始済みの書き込みを中途で打ち切らない。
    let token = CancellationToken::new();
    let _guard = token.clone().drop_guard();
    Some(
        tokio::task::spawn_blocking(move || execute(&name, &a, &token))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result),
    )
}

fn string<'a>(a: &'a Value, key: &str) -> Result<&'a str> {
    a[key]
        .as_str()
        .with_context(|| format!("{key} は文字列が必要です"))
}

fn flag(a: &Value, key: &str, default: bool) -> Result<bool> {
    match a.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_bool()
            .with_context(|| format!("{key} は真偽値が必要です")),
    }
}

fn path_arg(a: &Value, key: &str) -> Result<PathBuf> {
    let path = Path::new(string(a, key)?);
    // pathlib と同様、先頭の . と余分な区切り文字は除去し、.. は残す。
    let path: PathBuf = path
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    Ok(if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path
    })
}

fn check_running(token: &CancellationToken) -> Result<()> {
    ensure!(!token.is_cancelled(), "操作がキャンセルされました");
    Ok(())
}

fn execute(name: &str, a: &Value, token: &CancellationToken) -> Result<Value> {
    check_running(token)?;
    match name {
        "glob_paths" => return glob::expand(a, token),
        "copy_path" | "move_path" => return transfer(name, a),
        _ => {}
    }
    let path = path_arg(a, "path")?;
    let sig = a["encoding"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("utf-8-sig"));
    match name {
        "path_info" => path_info(&path),
        "list_directory" => list_directory(&path, flag(a, "recursive", false)?, token),
        "hash_file" => hash_file(&path, a, token),
        "read_file_base64" => {
            let data = read_bytes(&path, u64::MAX, token)?;
            Ok(json!({"path":path,"size":data.len(),"base64":STANDARD.encode(data)}))
        }
        "read_text" => {
            let limit = a["max_chars"].as_u64().unwrap_or(0);
            // 1 字最大 4 バイト、打ち切り判定用の 1 字と UTF-8 BOM を加える。
            let cap = if limit > 0 {
                limit.saturating_mul(4).saturating_add(7)
            } else {
                u64::MAX
            };
            let data = read_bytes(&path, cap, token)?;
            let bytes = if sig {
                data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data)
            } else {
                &data
            };
            let mut text = String::from_utf8_lossy(bytes)
                .replace("\r\n", "\n")
                .replace('\r', "\n");
            let end = if limit > 0 {
                text.char_indices().nth(limit as usize)
            } else {
                None
            };
            if let Some((index, _)) = end {
                text.truncate(index);
            }
            Ok(json!({"path":path,"text":text,"truncated":end.is_some()}))
        }
        "write_text" | "append_text" | "write_file_base64" => {
            let append = name == "append_text";
            let data = if name == "write_file_base64" {
                let mut encoded = string(a, "base64_data")?.to_owned();
                ensure!(encoded.is_ascii(), "base64_data は ASCII が必要です");
                encoded.retain(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='));
                STANDARD.decode(encoded)?
            } else {
                let text = string(a, "text")?;
                if cfg!(windows) {
                    text.replace('\n', "\r\n").into_bytes()
                } else {
                    text.as_bytes().to_owned()
                }
            };
            if flag(a, "create_parents", true)? {
                create_parent(&path)?;
            }
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(!append)
                .append(append)
                .open(&path)?;
            if sig && file.metadata()?.len() == 0 {
                file.write_all(b"\xef\xbb\xbf")?;
            }
            file.write_all(&data)?;
            let bytes = if name == "write_file_base64" {
                data.len() as u64
            } else {
                file.metadata()?.len()
            };
            Ok(json!({"path":path,"bytes":bytes}))
        }
        "make_directory" => {
            if flag(a, "parents", true)? {
                create_parent(&path)?;
            }
            let exist_ok = flag(a, "exist_ok", true)?;
            if let Err(e) = fs::create_dir(&path)
                && !(exist_ok && path.is_dir())
            {
                return Err(e.into());
            }
            Ok(json!({"path":path,"created":true}))
        }
        "delete_path" => {
            let recursive = flag(a, "recursive", true)?;
            let meta = path.symlink_metadata()?;
            if directory_link(&meta) {
                fs::remove_dir(&path)?;
            } else if !meta.is_dir() {
                fs::remove_file(&path)?;
            } else if recursive {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_dir(&path)?;
            }
            Ok(json!({"path":path,"deleted":true}))
        }
        _ => bail!("ファイル操作が不明です"),
    }
}

fn read_bytes(path: &Path, cap: u64, token: &CancellationToken) -> Result<Vec<u8>> {
    let mut input = File::open(path)?.take(cap);
    let mut data = Vec::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        check_running(token)?;
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(data);
        }
        data.extend_from_slice(&buf[..n]);
    }
}

fn create_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn timestamp(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .map_or_else(|e| -e.duration().as_secs_f64(), |t| t.as_secs_f64())
}

#[cfg(windows)]
fn directory_link(meta: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // FILE_ATTRIBUTE_DIRECTORY と FILE_ATTRIBUTE_REPARSE_POINT。ジャンクションにも降りない。
    meta.file_attributes() & 0x410 == 0x410
}

#[cfg(not(windows))]
fn directory_link(_: &Metadata) -> bool {
    false
}

#[cfg(windows)]
fn mode(path: &Path, meta: &Metadata) -> u32 {
    let executable = path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "exe" | "com" | "bat" | "cmd"
        )
    });
    let kind = if meta.is_symlink() {
        0o120000
    } else if meta.is_dir() {
        0o040000
    } else {
        0o100000
    };
    let rw = if meta.permissions().readonly() {
        0o444
    } else {
        0o666
    };
    kind | rw
        | if meta.is_dir() || directory_link(meta) || executable {
            0o111
        } else {
            0
        }
}

#[cfg(unix)]
fn mode(_: &Path, meta: &Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    meta.mode()
}

fn path_info(path: &Path) -> Result<Value> {
    let link = path.symlink_metadata().ok();
    let meta = if link.as_ref().is_some_and(Metadata::is_symlink) {
        path.metadata().ok()
    } else {
        link.clone()
    };
    // pathlib.absolute() は親参照を解決しない。ドライブ相対パスだけ OS に任せる。
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else if matches!(path.components().next(), Some(Component::Prefix(_))) {
        std::path::absolute(path)?
    } else if path == Path::new(".") {
        std::env::current_dir()?
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut out = json!({
        "path":path,"absolute":absolute,"exists":link.is_some(),
        "is_file":meta.as_ref().is_some_and(Metadata::is_file),"is_dir":meta.as_ref().is_some_and(Metadata::is_dir),
        "is_symlink":link.as_ref().is_some_and(Metadata::is_symlink),
    });
    if let Some(link) = link {
        out["size"] = json!(link.len());
        out["mtime"] = json!(timestamp(link.modified()?));
        out["ctime"] = json!(timestamp(link.created().or_else(|_| link.modified())?));
        out["mode"] = json!(mode(path, &link));
        if link.is_symlink() {
            let target = path.read_link()?;
            #[cfg(windows)]
            let target = {
                // os.readlink は絶対パスの置換名に拡張パスの接頭辞を含める。
                use std::path::Prefix;
                let display = target.to_string_lossy();
                match target.components().next() {
                    Some(Component::Prefix(p))
                        if matches!(p.kind(), Prefix::Disk(_)) && target.is_absolute() =>
                    {
                        format!(r"\\?\{display}")
                    }
                    Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::UNC(_, _)) => {
                        format!(r"\\?\UNC\{}", display.trim_start_matches('\\'))
                    }
                    _ => display.into_owned(),
                }
            };
            out["symlink_target"] = json!(target);
        }
    }
    Ok(out)
}

fn child_path(dir: &Path, name: &OsStr) -> PathBuf {
    if dir == Path::new(".") {
        PathBuf::from(name)
    } else {
        dir.join(name)
    }
}

fn list_directory(path: &Path, recursive: bool, token: &CancellationToken) -> Result<Value> {
    let mut pending = vec![path.to_owned()];
    let mut items = Vec::new();
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) if recursive => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            check_running(token)?;
            let entry = entry?;
            let name = entry.file_name();
            let child = child_path(&dir, &name);
            match child.metadata() {
                Ok(meta) => {
                    if recursive
                        && meta.is_dir()
                        && entry
                            .metadata()
                            .is_ok_and(|m| m.is_dir() && !directory_link(&m))
                    {
                        pending.push(child.clone());
                    }
                    items.push(json!({"path":child,"name":name.to_string_lossy(),"is_dir":meta.is_dir(),
                        "is_file":meta.is_file(),"size":meta.len(),"mtime":timestamp(meta.modified()?)}));
                }
                Err(e) => items.push(json!({"path":child,"error":e.to_string()})),
            }
        }
    }
    Ok(json!({"path":path,"items":items}))
}

fn algorithm(a: &Value) -> String {
    a["algorithm"]
        .as_str()
        .unwrap_or("sha256")
        .to_ascii_lowercase()
        .replacen("sha-", "sha", 1)
}

fn hash_file(path: &Path, a: &Value, token: &CancellationToken) -> Result<Value> {
    fn digest<D: Digest>(mut file: File, token: &CancellationToken) -> Result<String> {
        let mut buf = vec![0; 1024 * 1024];
        let mut state = D::new();
        loop {
            check_running(token)?;
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            state.update(&buf[..n]);
        }
        let mut hex = String::new();
        use std::fmt::Write;
        for byte in state.finalize() {
            write!(hex, "{byte:02x}")?;
        }
        Ok(hex)
    }
    let file = File::open(path)?;
    let hash = match algorithm(a).as_str() {
        "sha224" => digest::<Sha224>(file, token)?,
        "sha256" => digest::<Sha256>(file, token)?,
        "sha384" => digest::<Sha384>(file, token)?,
        "sha512" => digest::<Sha512>(file, token)?,
        _ => bail!("ハッシュ方式が不明です"),
    };
    Ok(
        json!({"path":path,"algorithm":a["algorithm"].as_str().unwrap_or("sha256"),
        "digest":hash,"size":path.metadata()?.len()}),
    )
}

fn different_drives(a: &Value) -> bool {
    let drive = |key| {
        let path = std::path::absolute(path_arg(a, key).ok()?).ok()?;
        Some(path.components().next()?.as_os_str().to_ascii_lowercase())
    };
    drive("source") != drive("destination")
}

fn transfer(name: &str, a: &Value) -> Result<Value> {
    let source = path_arg(a, "source")?;
    let mut destination = path_arg(a, "destination")?;
    create_parent(&destination)?;
    if name == "move_path" {
        if destination.is_dir() {
            destination.push(source.file_name().context("移動元の名前が必要です")?);
            ensure!(!destination.try_exists()?, "移動先が存在します");
        }
        fs::rename(&source, &destination)?;
    } else {
        ensure!(
            flag(a, "overwrite", true)? || !destination.try_exists()?,
            "コピー先が存在します"
        );
        if source.is_dir() {
            copy_tree(&source, &destination)?;
        } else if destination.is_dir() {
            copy_file(
                &source,
                &destination.join(source.file_name().context("コピー元の名前が必要です")?),
            )?;
        } else {
            copy_file(&source, &destination)?;
        }
    }
    Ok(json!({"source":source,"destination":destination}))
}

fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    // fs::copy はハードリンクを介した自己コピーで元データを失うことがある。
    ensure!(
        !dst.try_exists()? || !same_file::is_same_file(src, dst)?,
        "同一ファイルです"
    );
    fs::copy(src, dst)?;
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    let source = src.canonicalize()?;
    let destination = dst.canonicalize()?;
    ensure!(
        !destination.starts_with(&source),
        "コピー元の内部へはコピーできません"
    );
    // 同じ実体への別名は許容し、現在の祖先への循環だけを拒否する。
    let mut pending = vec![(src.to_owned(), dst.to_owned(), 0)];
    let mut ancestors = Vec::new();
    while let Some((from, to, depth)) = pending.pop() {
        ancestors.truncate(depth);
        let actual = from.canonicalize()?;
        ensure!(
            actual != destination && !ancestors.contains(&actual),
            "ディレクトリの循環参照です"
        );
        ancestors.push(actual);
        for entry in fs::read_dir(&from)? {
            let entry = entry?;
            let child = entry.path();
            let target = to.join(entry.file_name());
            if child.is_dir() {
                fs::create_dir_all(&target)?;
                pending.push((child, target, depth + 1));
            } else {
                copy_file(&child, &target)?;
            }
        }
    }
    Ok(())
}
