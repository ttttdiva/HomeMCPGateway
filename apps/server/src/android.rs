//! ADB クライアント。ローカルではシェルを介さず、端末側の引数だけを引用する。
mod ime;

use std::{
    collections::HashMap,
    io::Cursor,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const CAPTURE: &[&str] = &["exec-out", "screencap", "-p"];

struct Adb {
    serial: Option<String>,
    requested: String,
    executable: Option<PathBuf>,
    env: HashMap<String, String>,
}

fn decode(bytes: &[u8]) -> String {
    if let Ok(text) = str::from_utf8(bytes) {
        return text.trim_start_matches('\u{feff}').to_owned();
    }
    let (sjis, errors) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(bytes);
    if errors {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        sjis.into_owned()
    }
}

fn quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

// Python shlex.split(comments=False) と同じく、# をコメントにしない。
fn filters(spec: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut token = String::new();
    let mut quoted = None;
    let mut started = false;
    let mut chars = spec.chars();
    while let Some(c) = chars.next() {
        if quoted.is_none() && " \r\n\t".contains(c) {
            if started {
                args.push(std::mem::take(&mut token));
                started = false;
            }
            continue;
        }
        started = true;
        match c {
            '\'' | '"' if quoted.is_none() => quoted = Some(c),
            _ if quoted == Some(c) => quoted = None,
            '\\' if quoted != Some('\'') => {
                let escaped = chars.next().context("ValueError: No escaped character")?;
                if quoted == Some('"') && !matches!(escaped, '\\' | '"') {
                    token.push('\\');
                }
                token.push(escaped);
            }
            _ => token.push(c),
        }
    }
    ensure!(quoted.is_none(), "ValueError: No closing quotation");
    if started {
        args.push(token);
    }
    Ok(args)
}

fn devices(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let serial = fields.next()?;
            let state = fields.next()?;
            if serial == "List" || serial.starts_with('*') {
                return None;
            }
            Some(json!({"serial":serial,"state":state,"details":fields.collect::<Vec<_>>().join(" ")}))
        })
        .collect()
}

fn png_result(bytes: Vec<u8>, serial: Option<String>) -> Result<Value> {
    let mut reader = png::Decoder::new(Cursor::new(&bytes))
        .read_info()
        .context("ValueError: Capture did not return PNG data")?;
    let (width, height) = reader.info().size();
    // 全走査線を検証するが、再圧縮や展開画像全体の保持はしない。
    while reader.next_row()?.is_some() {}
    reader.finish()?;
    let metadata = json!({
        "serial": serial, "source": "adb exec-out screencap",
        "width": width, "height": height, "mime_type": "image/png"
    });
    Ok(json!({
        "content": [
            {"type": "text", "text": metadata.to_string()},
            {"type": "image", "data": STANDARD.encode(bytes), "mimeType": "image/png"}
        ],
        "structuredContent": metadata, "isError": false
    }))
}

fn stdout(result: &Value) -> &str {
    result["stdout"].as_str().unwrap_or_default()
}

impl Adb {
    fn new(a: &Value) -> Result<Self> {
        let env = crate::environment();
        let env_value = |name: &str| {
            env.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        let requested = a["adb_path"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| env_value("ADB_PATH").filter(|s| !s.is_empty()))
            .unwrap_or("adb")
            .to_owned();
        let executable =
            which::which_in(&requested, env_value("PATH"), std::env::current_dir()?).ok();
        Ok(Self {
            serial: a["serial"].as_str().map(str::to_owned),
            requested,
            executable,
            env,
        })
    }

    async fn invoke(&self, args: &[&str], seconds: f64) -> (Value, Vec<u8>) {
        let Some(exe) = &self.executable else {
            return (
                json!({"ok":false,"error":"adb_not_found","requested_path":self.requested,
                "message":"ADB not found. Install Android SDK platform-tools, add it to PATH, or pass adb_path / set ADB_PATH."}),
                Vec::new(),
            );
        };
        let path = exe.to_string_lossy();
        let mut argv = vec![path.as_ref()];
        if let Some(serial) = self.serial.as_deref().filter(|s| !s.is_empty()) {
            argv.extend(["-s", serial]);
        }
        argv.extend_from_slice(args);
        let mut cmd = Command::new(exe);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(&self.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let run = async {
            let mut child = cmd.spawn()?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| std::io::Error::other("stdout"))?;
            let mut stderr = child
                .stderr
                .take()
                .ok_or_else(|| std::io::Error::other("stderr"))?;
            let (status, _, _) = tokio::try_join!(
                child.wait(),
                stdout.read_to_end(&mut out),
                stderr.read_to_end(&mut err)
            )?;
            Ok::<_, std::io::Error>(status)
        };
        let limit = Duration::try_from_secs_f64(seconds.max(0.)).unwrap_or(Duration::MAX);
        let result = match timeout(limit, run).await {
            Ok(Ok(status)) => json!({"ok":status.success(),"serial":self.serial,"command":argv,
                "returncode":status.code().unwrap_or(-1),"stderr":decode(&err),
                "stdout":if args == CAPTURE && status.success() { String::new() } else { decode(&out) }}),
            Ok(Err(error)) => json!({"ok":false,"error":"adb_launch_failed",
                                      "message":error.to_string(),"requested_path":self.requested}),
            Err(_) => json!({"ok":false,"error":"adb_timeout","serial":self.serial,
                "timeout_sec":seconds,"stdout":decode(&out),"stderr":decode(&err)}),
        };
        (result, out)
    }

    async fn shell(&self, command: &str) -> Value {
        self.invoke(&["shell", command], 30.).await.0
    }

    async fn start(&self, package: &str, activity: &str) -> Value {
        let component = if activity.is_empty() {
            let resolved = self
                .shell(&format!(
                    "cmd package resolve-activity --brief {}",
                    quote(package)
                ))
                .await;
            if resolved["ok"] != true {
                return resolved;
            }
            let Some(name) = stdout(&resolved).lines().rfind(|s| s.contains('/')) else {
                return json!({"ok":false,"error":"launcher_activity_not_found","resolution":resolved});
            };
            name.trim().to_owned()
        } else if activity.contains('/') {
            activity.to_owned()
        } else {
            format!("{package}/{activity}")
        };
        let mut response = self
            .shell(&format!("am start -W -n {}", quote(&component)))
            .await;
        if response["ok"] == true
            && ["stdout", "stderr"].iter().any(|&key| {
                response[key]
                    .as_str()
                    .is_some_and(|text| text.contains("Error:"))
            })
        {
            response["ok"] = json!(false);
            response["error"] = json!("activity_start_failed");
        }
        response
    }

    fn apk(&self, path: &str) -> Result<PathBuf> {
        let path = Path::new(path);
        if let Ok(tail) = path.strip_prefix("~")
            && let Some(home) = self.env.get("USERPROFILE").or_else(|| self.env.get("HOME"))
        {
            return Ok(std::path::absolute(Path::new(home).join(tail))?);
        }
        Ok(std::path::absolute(path)?)
    }
}

async fn execute(name: &str, a: &Value) -> Result<Value> {
    let adb = Adb::new(a)?;
    let text = |key: &str| a[key].as_str().with_context(|| format!("missing {key}"));
    let int = |key: &str| a[key].as_i64().with_context(|| format!("missing {key}"));
    let secs = a["timeout_sec"].as_f64();
    Ok(match name {
        "adb_devices" => {
            let mut result = adb.invoke(&["devices", "-l"], 30.).await.0;
            if result["ok"] == true {
                result["devices"] = json!(devices(stdout(&result)));
            }
            result
        }
        "adb_shell" => {
            adb.invoke(&["shell", text("command")?], secs.unwrap_or(30.))
                .await
                .0
        }
        "adb_screenshot" => {
            let (result, data) = adb.invoke(CAPTURE, 30.).await;
            if result["ok"] != true {
                json!({"isError":true,"structuredContent":result,
                    "content":[{"type":"text","text":result.to_string()}]})
            } else {
                tokio::task::spawn_blocking(move || png_result(data, adb.serial)).await??
            }
        }
        "adb_logcat" => {
            let lines = a["lines"].as_i64().unwrap_or(500);
            ensure!(lines > 0, "ValueError: lines must be positive");
            let count = lines.to_string();
            let filters = filters(a["filter_spec"].as_str().unwrap_or_default())?;
            let mut args = vec!["logcat", "-d", "-t", &count];
            args.extend(filters.iter().map(String::as_str));
            adb.invoke(&args, 30.).await.0
        }
        "adb_tap" => {
            adb.shell(&format!("input tap {} {}", int("x")?, int("y")?))
                .await
        }
        "adb_swipe" => {
            adb.shell(&format!(
                "input swipe {} {} {} {} {}",
                int("x1")?,
                int("y1")?,
                int("x2")?,
                int("y2")?,
                a["duration_ms"].as_i64().unwrap_or(300)
            ))
            .await
        }
        "adb_text" => ime::type_text(adb, text("text")?, a["exact"] == true).await?,
        "adb_keyevent" => {
            adb.shell(&format!("input keyevent {}", quote(text("keycode")?)))
                .await
        }
        "adb_install" => {
            let path = adb.apk(text("apk_path")?)?;
            let path = path.to_string_lossy();
            let mut args = vec!["install"];
            if a["replace"] != false {
                args.push("-r");
            }
            args.push(&path);
            adb.invoke(&args, secs.unwrap_or(180.)).await.0
        }
        "adb_start" => {
            adb.start(text("package")?, a["activity"].as_str().unwrap_or_default())
                .await
        }
        "adb_stop" => {
            adb.shell(&format!("am force-stop {}", quote(text("package")?)))
                .await
        }
        "adb_package_info" => {
            adb.shell(&format!("dumpsys package {}", quote(text("package")?)))
                .await
        }
        _ => anyhow::bail!("unknown ADB tool"),
    })
}

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    if !name.starts_with("adb_") {
        return None;
    }
    Some(execute(name, a).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_status_and_shell_escaping() -> Result<()> {
        let list = devices(
            "* daemon started *\r\nList of devices attached\r\na\tdevice  model:Pixel  transport_id:1\nb unauthorized\nc offline\n",
        );
        assert_eq!(list.len(), 3);
        assert_eq!(list[0]["details"], "model:Pixel transport_id:1");
        assert_eq!(list[1]["state"], "unauthorized");
        assert_eq!(list[2]["state"], "offline");
        assert_eq!(quote("hello%s&%sworld"), "'hello%s&%sworld'");
        assert_eq!(quote("a'b"), "'a'\"'\"'b'");
        assert_eq!(quote("com.example/.Main"), "com.example/.Main");
        assert_eq!(
            filters("'with space:I' *:S #tag")?,
            ["with space:I", "*:S", "#tag"]
        );
        assert!(filters("'incomplete").is_err());
        assert_eq!(decode(&[0x93, 0xfa, 0x96, 0x7b]), "日本");
        Ok(())
    }

    #[test]
    fn screenshot_decodes_and_preserves_wire_bytes() -> Result<()> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 32, 24);
        encoder.set_color(png::ColorType::Rgb);
        encoder
            .write_header()?
            .write_image_data(&[0; 32 * 24 * 3])?;
        let result = png_result(png.clone(), Some("device-2".into()))?;
        assert_eq!(result["isError"], false);
        assert_eq!(result["structuredContent"]["width"], 32);
        assert_eq!(result["structuredContent"]["height"], 24);
        assert_eq!(result["structuredContent"]["serial"], "device-2");
        assert_eq!(result["content"][1]["mimeType"], "image/png");
        assert_eq!(result["content"][1]["data"], STANDARD.encode(&png));
        png.truncate(png.len() / 2);
        assert!(png_result(png, None).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn adb_not_found_preserves_image_error_envelope() -> Result<()> {
        let a = json!({"adb_path":"./__missing_adb_2026.exe", "lines":0});
        assert!(call("other", &a).await.is_none());
        assert!(execute("adb_logcat", &a).await.is_err());
        let result = execute("adb_devices", &a).await?;
        assert_eq!(result["error"], "adb_not_found");
        let capture = execute("adb_screenshot", &a).await?;
        assert_eq!(capture["isError"], true);
        assert_eq!(capture["structuredContent"], result);
        assert_eq!(capture["content"][0]["type"], "text");
        Ok(())
    }
}
