//! exact 時は有効な英語サブタイプを一意に特定し、端末の元の入力設定に戻す。
use std::{collections::HashSet, time::Duration};

use anyhow::Result;
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, oneshot},
    time::sleep,
};

use super::{Adb, quote, stdout};

const GBOARD: &str = "com.google.android.inputmethod.latin/com.android.inputmethod.latin.LatinIME";
const IME: &str = "settings get secure default_input_method";
const SUBTYPE: &str = "settings get secure selected_input_method_subtype";
const ENABLED: &str = "settings get secure enabled_input_methods";
const SWITCH: &str = "input keyevent KEYCODE_LANGUAGE_SWITCH";
const IME_QUERY: &str = "exact_text_ime_query_failed";
const SUBTYPE_QUERY: &str = "exact_text_subtype_query_failed";
const STABILIZE: Duration = Duration::from_millis(250);
const RESTORE: Duration = Duration::from_millis(150);

trait InputDevice {
    async fn shell(&self, command: &str) -> Value;
}

impl InputDevice for Adb {
    async fn shell(&self, command: &str) -> Value {
        Adb::shell(self, command).await
    }
}

fn english_subtype<'a>(enabled: &str, details: &'a str) -> Option<&'a str> {
    let enabled: HashSet<_> = enabled
        .trim()
        .split(':')
        .find_map(|entry| {
            let (name, ids) = entry.split_once(';')?;
            (name == GBOARD).then_some(ids)
        })?
        .split(';')
        .filter(|id| !id.is_empty())
        .collect();
    let mut in_gboard = false;
    let mut found = None;
    for line in details.lines().map(str::trim) {
        if let Some(name) = line.strip_suffix(':')
            && name.contains('/')
            && !name.starts_with('m')
        {
            in_gboard = name == GBOARD;
            continue;
        }
        if !in_gboard
            || !line.contains("mIsAsciiCapable=true")
            || !(line.contains("mSubtypeLocale=en_US")
                || line.contains("mSubtypeLanguageTag=en-US"))
        {
            continue;
        }
        if let Some(id) = line
            .split_whitespace()
            .find_map(|s| s.strip_prefix("mSubtypeHashCode="))
            && enabled.contains(id)
        {
            if found.is_some_and(|prev| prev != id) {
                return None;
            }
            found = Some(id);
        }
    }
    found
}

fn failed(mut result: Value, code: &str) -> Value {
    result["ok"] = json!(false);
    result["exact"] = json!(true);
    result["error"] = json!(code);
    result
}

async fn switch_ime(device: &impl InputDevice) -> Result<(), Value> {
    let result = device.shell(&format!("ime set {GBOARD}")).await;
    if result["ok"] != true {
        return Err(failed(result, "exact_text_ime_switch_failed"));
    }
    sleep(STABILIZE).await;
    Ok(())
}

async fn select_and_type(
    device: &impl InputDevice,
    serial: Option<&str>,
    switched: bool,
    english: &str,
    command: &str,
    reply: &oneshot::Sender<Value>,
) -> Result<Value, Value> {
    if switched {
        switch_ime(device).await?;
    }
    for _ in 0..4 {
        let selected = device.shell(SUBTYPE).await;
        let current = device.shell(IME).await;
        if selected["ok"] != true || current["ok"] != true {
            return Err(failed(json!({"serial":serial}), SUBTYPE_QUERY));
        }
        if reply.is_closed() {
            return Err(failed(json!({"serial":serial}), "cancelled"));
        }
        if stdout(&current).trim() == GBOARD {
            if stdout(&selected).trim() == english {
                let result = device.shell(command).await;
                sleep(STABILIZE).await;
                return Ok(result);
            }
        } else {
            switch_ime(device).await?;
        }
        let result = device.shell(SWITCH).await;
        if result["ok"] != true {
            return Err(failed(result, "exact_text_subtype_switch_failed"));
        }
        sleep(STABILIZE).await;
    }
    Err(failed(
        json!({"serial":serial,"english_subtype":english}),
        "exact_text_english_subtype_not_selected",
    ))
}

async fn restore_subtype(device: &impl InputDevice, original: &str) -> bool {
    if original == "-1" {
        let result = device.shell(&format!("ime set {GBOARD}")).await;
        sleep(RESTORE).await;
        return result["ok"] == true;
    }
    for _ in 0..4 {
        let current = device.shell(SUBTYPE).await;
        if current["ok"] == true && stdout(&current).trim() == original {
            return true;
        }
        if device.shell(SWITCH).await["ok"] != true {
            break;
        }
        sleep(RESTORE).await;
    }
    false
}

async fn exact(
    device: &impl InputDevice,
    serial: Option<&str>,
    command: &str,
    reply: &oneshot::Sender<Value>,
) -> Value {
    let current = device.shell(IME).await;
    if current["ok"] != true {
        return failed(current, IME_QUERY);
    }
    let original = stdout(&current).trim();
    let switched = original != GBOARD;
    let selected = device.shell(SUBTYPE).await;
    if !switched && selected["ok"] != true {
        return failed(selected, SUBTYPE_QUERY);
    }
    let subtype = stdout(&selected).trim();
    let installed = device.shell("ime list -s").await;
    if installed["ok"] != true {
        return failed(installed, IME_QUERY);
    }
    let unavailable = |code| {
        failed(
            json!({"serial":serial,"original_ime":
        (!original.is_empty()).then_some(original)}),
            code,
        )
    };
    if !stdout(&installed).lines().any(|line| line.trim() == GBOARD) {
        return unavailable("exact_text_latin_ime_unavailable");
    }
    let enabled = device.shell(ENABLED).await;
    let details = device.shell("ime list -a").await;
    if enabled["ok"] != true || details["ok"] != true {
        return failed(
            if enabled["ok"] != true {
                enabled
            } else {
                details
            },
            IME_QUERY,
        );
    }
    let Some(english) = english_subtype(stdout(&enabled), stdout(&details)) else {
        return unavailable("exact_text_english_subtype_unavailable");
    };
    if reply.is_closed() {
        return failed(json!({"serial":serial}), "cancelled");
    }

    // ここから復元が終わるまでは、選択に失敗しても早期 return しない。
    let attempt = select_and_type(device, serial, switched, english, command, reply).await;
    let typed = attempt.is_ok();
    let mut result = attempt.unwrap_or_else(|diagnostic| diagnostic);
    if typed {
        result["exact"] = json!(true);
        result["temporary_ime"] = json!(GBOARD);
        result["temporary_subtype"] = json!(english);
    }
    if switched && !original.is_empty() && original != "null" {
        let restore = device.shell(&format!("ime set {}", quote(original))).await;
        sleep(RESTORE).await;
        if typed {
            result["ime_restored"] = json!(restore["ok"] == true);
            if restore["ok"] != true && result["ok"] == true {
                result = failed(result, "exact_text_ime_restore_failed");
                result["restore"] = restore;
            }
        }
    } else if !switched
        && !subtype.is_empty()
        && subtype != english
        && !restore_subtype(device, subtype).await
        && result["ok"] == true
    {
        result = failed(result, "exact_text_subtype_restore_failed");
    }
    result
}

pub(super) async fn type_text(adb: Adb, text: &str, precise: bool) -> Result<Value> {
    // serial 省略時も明示時と同じ端末を指し得るため、文字入力のみ直列化する。
    static INPUT: Mutex<()> = Mutex::const_new(());
    let guard = INPUT.lock().await;
    let command = format!("input text {}", quote(&text.replace(' ', "%s")));
    if !precise {
        return Ok(adb.shell(&command).await);
    }
    // MCP 要求が破棄されても復元処理まで継続する。未送信の文字は送らない。
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _guard = guard;
        let result = exact(&adb, adb.serial.as_deref(), &command, &tx).await;
        let _ = tx.send(result);
    });
    Ok(rx.await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const EN: &str = "mSubtypeLocale=en_US mIsAsciiCapable=true mSubtypeHashCode=";
    const ORIGINAL: &str = "third.party/.Ime";

    #[test]
    fn only_one_enabled_english_subtype_is_accepted() {
        let details = format!("{GBOARD}:\n{EN}111\n{EN}222\nother/.Ime:\n{EN}333");
        assert_eq!(
            english_subtype(&format!("{GBOARD};111;333"), &details),
            Some("111")
        );
        assert_eq!(english_subtype(&format!("{GBOARD};333"), &details), None);
        assert_eq!(
            english_subtype(&format!("{GBOARD};111;222"), &details),
            None
        );
    }

    #[derive(Default)]
    struct Phone {
        switched: Cell<bool>,
        typed: Cell<bool>,
        cancel_on_switch: Cell<Option<oneshot::Receiver<Value>>>,
    }

    impl InputDevice for Phone {
        async fn shell(&self, command: &str) -> Value {
            let text = match command {
                IME if self.switched.get() => GBOARD.to_owned(),
                IME => ORIGINAL.to_owned(),
                SUBTYPE => "111".to_owned(),
                ENABLED => format!("{GBOARD};111"),
                "ime list -a" => format!("{GBOARD}:\n{EN}111"),
                "ime list -s" => format!("{ORIGINAL}\n{GBOARD}\n"),
                s if s == format!("ime set {GBOARD}") => {
                    self.switched.set(true);
                    drop(self.cancel_on_switch.take());
                    String::new()
                }
                s if s == format!("ime set {ORIGINAL}") => {
                    self.switched.set(false);
                    String::new()
                }
                "input text QA" => {
                    assert!(self.switched.get());
                    self.typed.set(true);
                    String::new()
                }
                _ => return json!({"ok":false}),
            };
            json!({"ok":true,"stdout":text})
        }
    }

    #[tokio::test]
    async fn input_restores_the_previous_ime() {
        let phone = Phone::default();
        let (tx, _rx) = oneshot::channel();
        let result = exact(&phone, None, "input text QA", &tx).await;
        assert_eq!(result["ime_restored"], true);
        assert_eq!(result["temporary_subtype"], "111");
        assert!(phone.typed.get());
        assert!(!phone.switched.get());
    }

    #[tokio::test]
    async fn cancellation_after_switch_restores_without_typing() {
        let phone = Phone::default();
        let (tx, rx) = oneshot::channel();
        phone.cancel_on_switch.set(Some(rx));
        let result = exact(&phone, None, "input text QA", &tx).await;
        assert_eq!(result["error"], "cancelled");
        assert!(!phone.typed.get());
        assert!(!phone.switched.get());
    }
}
