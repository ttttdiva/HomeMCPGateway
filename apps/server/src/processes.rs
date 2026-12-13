//! 会話や HTTP セッションをまたぐバックグラウンドプロセスの管理。
//! 通常の同期コマンドと違い、MCP の接続が切れてもプロセスは生存する。
use anyhow::Result;
use serde_json::Value;

#[cfg(windows)]
mod windows;

pub fn remember_worker(pid: u32) {
    #[cfg(windows)]
    windows::remember_worker(pid);
    #[cfg(not(windows))]
    let _ = pid;
}

pub async fn call(name: &str, a: &Value) -> Option<Result<Value>> {
    #[cfg(windows)]
    return windows::call(name, a).await;
    #[cfg(not(windows))]
    {
        let _ = (name, a);
        None
    }
}
