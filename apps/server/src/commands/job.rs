//! 起動直後の子が先に孫を生成する競合を避け、シェルの終了後もパイプの所有者を追う。
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr::null,
};

use anyhow::{Context, Result, bail, ensure};
use tokio::process::{Child, Command};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, GetProcessIdOfThread,
            OpenThread, ResumeThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
        },
    },
};

// 呼び出し側から受け取るのは、自分で生成して所有権を移すハンドルのみ。
unsafe fn owned(handle: RawHandle) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: 有効な新規ハンドルであり、以降の CloseHandle は OwnedHandle のみが行う。
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

/// タイムアウト、要求のキャンセル、サーバー終了時はハンドルの解放で一括停止する。
pub(crate) struct Job(OwnedHandle);

impl Job {
    fn set_kill_on_close(&self, enabled: bool) -> io::Result<()> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        if enabled {
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        // SAFETY: 参照先とバッファ長は指定した情報クラスに対応し、呼び出し中有効。
        let ok = unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// 正常な待機完了時に限り、標準入出力を閉じたバックグラウンドプロセスを残す。
    pub(crate) fn disarm(&mut self) -> Result<()> {
        self.set_kill_on_close(false)
            .context("子プロセスの終了監視を解除できません")
    }
}

fn resume(pid: u32) -> Result<()> {
    // Tokio は主スレッドのハンドルを公開しない。CREATE_SUSPENDED で起動した
    // 自分の子の初期スレッドだけを再開する。PID の保持中も TID の再利用を検査する。
    // SAFETY: snapshot/thread は新規ハンドル。entry はサイズを指定した書き込み可能領域。
    unsafe {
        let snapshot = owned(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0))?;
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = owned(OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    0,
                    entry.th32ThreadID,
                ))?;
                ensure!(
                    GetProcessIdOfThread(thread.as_raw_handle()) == pid,
                    "子スレッドの所有者が変わりました"
                );
                let count = ResumeThread(thread.as_raw_handle());
                if count == u32::MAX {
                    return Err(io::Error::last_os_error().into());
                }
                ensure!(count == 1, "子スレッドの停止状態が変わりました");
                return Ok(());
            }
            found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
    }
    bail!("子プロセスの主スレッドが見つかりません")
}

pub(crate) fn spawn(command: &mut Command) -> Result<(Child, Job)> {
    // SAFETY: 無名かつ継承不可の Job であり、返却ハンドルを単独で所有する。
    let job = Job(unsafe { owned(CreateJobObjectW(null(), null())) }?);
    job.set_kill_on_close(true)?;
    let child = command
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED)
        .kill_on_drop(true)
        .spawn()?;
    let handle = child
        .raw_handle()
        .context("子プロセスのハンドルがありません")?;
    // SAFETY: 自分で起動した直後の child と Job を両方保持している。
    if unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), handle) } == 0 {
        return Err(io::Error::last_os_error()).context("子プロセスを Job に割り当てられません");
    }
    resume(child.id().context("子プロセスの PID がありません")?)?;
    Ok((child, job))
}
