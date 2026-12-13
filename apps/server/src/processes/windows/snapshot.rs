//! プロセス一覧と詳細情報。保護されたプロセスでは取得できない項目を null で返す。
use super::{WINDOWS_EPOCH, birth};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
};
use windows_sys::{
    Wdk::System::{
        SystemInformation::{NtQuerySystemInformation, SystemProcessInformation},
        Threading::{NtQueryInformationProcess, ProcessCommandLineInformation},
    },
    Win32::{
        Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE, LocalFree, UNICODE_STRING},
        Security::{GetTokenInformation, LookupAccountSidW, TOKEN_QUERY, TOKEN_USER, TokenUser},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{OpenProcessToken, QueryFullProcessImageNameW},
            WindowsProgramming::{SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION},
        },
        UI::Shell::CommandLineToArgvW,
    },
};

pub(super) struct Entry {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
}

pub(super) fn entries() -> io::Result<Vec<Entry>> {
    let mut items = Vec::new();
    // SAFETY: 有効なスナップショットの所有権は OwnedHandle に移し、規定サイズの
    // PROCESSENTRY32W だけに書き込む。次項目を読む前に名前をコピーする。
    unsafe {
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(raw);
        let mut row = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snapshot.as_raw_handle(), &mut row);
        while ok != 0 {
            let end = row
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(row.szExeFile.len());
            items.push(Entry {
                pid: row.th32ProcessID,
                ppid: row.th32ParentProcessID,
                name: if row.th32ProcessID == 0 {
                    "System Idle Process".to_owned()
                } else {
                    String::from_utf16_lossy(&row.szExeFile[..end])
                },
            });
            ok = Process32NextW(snapshot.as_raw_handle(), &mut row);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
            return Err(err);
        }
    }
    Ok(items)
}

fn image(proc: &OwnedHandle) -> Option<String> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    // SAFETY: バッファ長を UTF-16 の単位で指定し、成功時の文字数を使用。
    let ok =
        unsafe { QueryFullProcessImageNameW(proc.as_raw_handle(), 0, buf.as_mut_ptr(), &mut len) };
    (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
}

pub(super) fn username(proc: &OwnedHandle) -> Option<String> {
    // SAFETY: TokenUser 用の領域をポインター幅にアライン。SID は token_info が
    // スコープ内にある間だけ利用する。各出力バッファは渡した文字数分を確保。
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(proc.as_raw_handle(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut token_info = [0usize; 64];
        let mut len = 0;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            token_info.as_mut_ptr().cast(),
            size_of_val(&token_info) as u32,
            &mut len,
        ) == 0
        {
            return None;
        }
        let sid = (*token_info.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut name = [0u16; 512];
        let mut domain = [0u16; 512];
        let (mut n, mut d, mut kind) = (name.len() as u32, domain.len() as u32, 0);
        if LookupAccountSidW(
            null(),
            sid,
            name.as_mut_ptr(),
            &mut n,
            domain.as_mut_ptr(),
            &mut d,
            &mut kind,
        ) == 0
        {
            return None;
        }
        let user = String::from_utf16_lossy(&name[..n as usize]);
        let prefix = String::from_utf16_lossy(&domain[..d as usize]);
        Some(if prefix.is_empty() {
            user
        } else {
            format!("{prefix}\\{user}")
        })
    }
}

fn cmdline(proc: &OwnedHandle) -> Option<Vec<String>> {
    let mut data = vec![0usize; 256];
    let mut size = 0;
    loop {
        let capacity = size_of_val(&*data);
        // SAFETY: UNICODE_STRING とその内容の格納先を確保。必要容量を満たすまで再照会。
        let status = unsafe {
            NtQueryInformationProcess(
                proc.as_raw_handle(),
                ProcessCommandLineInformation,
                data.as_mut_ptr().cast(),
                capacity as u32,
                &mut size,
            )
        };
        if status >= 0 {
            break;
        }
        if size as usize <= capacity || size > 131072 {
            return None;
        }
        data.resize((size as usize).div_ceil(size_of::<usize>()), 0);
    }
    // SAFETY: ヘッダはポインター幅にアラインされている。可変長部分については
    // API が返したアドレスとバイト長を照合し、バッファを越えて読まない。
    unsafe {
        let header = &*data.as_ptr().cast::<UNICODE_STRING>();
        if header.Length == 0 {
            return Some(Vec::new());
        }
        let offset = header.Buffer.addr().checked_sub(data.as_ptr().addr())?;
        let len = header.Length as usize;
        if offset.checked_add(len)? > size_of_val(&*data)
            || !offset.is_multiple_of(2)
            || !len.is_multiple_of(2)
        {
            return None;
        }
        let raw = data.as_ptr().cast::<u8>().add(offset).cast::<u16>();
        let mut text = std::slice::from_raw_parts(raw, len / 2).to_vec();
        text.push(0);
        let mut count = 0;
        let argv = CommandLineToArgvW(text.as_ptr(), &mut count);
        if argv.is_null() {
            return None;
        }
        // CommandLineToArgvW は引数ごとに NUL 終端した配列を一括確保する。
        let mut args = Vec::new();
        for &s in std::slice::from_raw_parts(argv, count as usize) {
            let mut n = 0;
            while *s.add(n) != 0 {
                n += 1;
            }
            args.push(String::from_utf16_lossy(std::slice::from_raw_parts(s, n)));
        }
        LocalFree(argv.cast());
        Some(args)
    }
}

pub(super) fn details(row: &Entry, proc: Option<&OwnedHandle>, detailed: bool) -> Value {
    let mut out = json!({
        "pid":row.pid,"name":row.name,
        "exe":proc.and_then(image),"cmdline":proc.and_then(cmdline),
    });
    if detailed {
        out["create_time"] = json!(
            proc.and_then(|p| birth(p).ok())
                .map(|t| t.saturating_sub(WINDOWS_EPOCH) as f64 / 10_000_000.0)
        );
    }
    out
}

// Windows での psutil と同様、全スレッドが Suspended を待機理由とする場合だけ停止中。
pub(super) fn suspended() -> HashSet<u32> {
    let mut result = HashSet::new();
    let mut bytes = vec![0u8; 1024 * 1024];
    let mut len = 0;
    loop {
        // SAFETY: 照会先は所有する可変バッファ。可変個数の項目は成功時のみ解釈する。
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                bytes.as_mut_ptr().cast(),
                bytes.len() as u32,
                &mut len,
            )
        };
        if status >= 0 {
            break;
        }
        if len as usize <= bytes.len() || len > 128 * 1024 * 1024 {
            return result;
        }
        bytes.resize(len as usize + 65536, 0);
    }
    bytes.truncate(len as usize);
    let mut rest = bytes.as_slice();
    let header_size = size_of::<SYSTEM_PROCESS_INFORMATION>();
    while rest.len() >= header_size {
        // SAFETY: 規定サイズを確認して非アライン読み取り。ポインターは数値の PID としてのみ参照。
        let info = unsafe {
            rest.as_ptr()
                .cast::<SYSTEM_PROCESS_INFORMATION>()
                .read_unaligned()
        };
        let next = info.NextEntryOffset as usize;
        let extent = if next == 0 { rest.len() } else { next };
        let Some(entry) = rest.get(header_size..extent) else {
            break;
        };
        let (threads, _) = entry.as_chunks::<{ size_of::<SYSTEM_THREAD_INFORMATION>() }>();
        let n = info.NumberOfThreads as usize;
        if n > 0
            && n <= threads.len()
            && threads.iter().take(n).all(|part| {
                // SAFETY: as_chunks により構造体のサイズは確保済み。
                let thread = unsafe {
                    part.as_ptr()
                        .cast::<SYSTEM_THREAD_INFORMATION>()
                        .read_unaligned()
                };
                thread.ThreadState == 5 && thread.WaitReason == 5
            })
        {
            result.insert(info.UniqueProcessId as usize as u32);
        }
        if next == 0 {
            break;
        }
        rest = &rest[next..];
    }
    result
}
