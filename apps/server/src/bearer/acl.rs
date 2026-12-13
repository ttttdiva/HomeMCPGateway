//! 同一ハンドルで再解析ポイント・所有者・DACL を検査してから読み取る。
use std::{
    fs::{File, OpenOptions},
    io::Read,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::null_mut,
    slice,
};

use anyhow::{Result, bail, ensure};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        ACE_HEADER, ACE_INHERITED_OBJECT_TYPE_PRESENT, ACE_OBJECT_TYPE_PRESENT,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetLengthSid, GetTokenInformation, IsValidAcl,
        IsValidSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE,
        TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, READ_CONTROL,
    },
    System::{
        SystemServices::{
            ACCESS_ALLOWED_ACE_TYPE, ACCESS_ALLOWED_OBJECT_ACE_TYPE, ACCESS_DENIED_ACE_TYPE,
            ACCESS_DENIED_OBJECT_ACE_TYPE,
        },
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

#[repr(C)]
struct UserBuffer {
    user: TOKEN_USER,
    sid: [u8; SECURITY_MAX_SID_SIZE as usize],
}

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo 成功時の記述子を一度だけ解放する。
        unsafe { LocalFree(self.0) };
    }
}

// アクセス許可の対象 SID は固定長のヘッダーとマスクの後に続く。
// OBJECT_ACE では Flags に応じて 0〜2 個の GUID が挟まる。
fn allowed_sid(ace: &[u8]) -> Result<Option<&[u8]>> {
    ensure!(ace.len() >= 8, "invalid_secret_acl");
    let offset = match u32::from(ace[0]) {
        ACCESS_DENIED_ACE_TYPE | ACCESS_DENIED_OBJECT_ACE_TYPE => return Ok(None),
        ACCESS_ALLOWED_ACE_TYPE => 8,
        ACCESS_ALLOWED_OBJECT_ACE_TYPE => {
            ensure!(ace.len() >= 12, "invalid_secret_acl");
            let flags = u32::from_le_bytes(ace[8..12].try_into()?);
            let known = ACE_OBJECT_TYPE_PRESENT | ACE_INHERITED_OBJECT_TYPE_PRESENT;
            ensure!(flags & !known == 0, "invalid_secret_acl");
            12 + 16 * flags.count_ones() as usize
        }
        _ => bail!("invalid_secret_acl"),
    };
    ensure!(ace.len() >= offset + 8, "invalid_secret_acl");
    Ok(Some(&ace[offset..]))
}

fn require_owner_only(file: &File) -> Result<()> {
    let mut handle = null_mut();
    // SAFETY: 有効な疑似ハンドルで自身のトークンを取得し、所有権を移す。
    let token = unsafe {
        ensure!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) != 0,
            "invalid_secret_acl"
        );
        OwnedHandle::from_raw_handle(handle)
    };
    let mut buffer = UserBuffer {
        user: TOKEN_USER::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let mut length = 0;
    let mut owner = null_mut();
    let mut acl = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: バッファーは TOKEN_USER に整列し、最大長の SID 領域を含む。
    // owner と acl のポインターは _descriptor が保持する領域内でのみ使う。
    unsafe {
        ensure!(
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                (&raw mut buffer).cast(),
                size_of::<UserBuffer>() as u32,
                &mut length,
            ) != 0,
            "invalid_secret_acl"
        );
        ensure!(
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            ) == 0,
            "invalid_secret_acl"
        );
        let _descriptor = Descriptor(descriptor);
        ensure!(
            !owner.is_null()
                && IsValidSid(owner) != 0
                && EqualSid(buffer.user.User.Sid, owner) != 0
                && !acl.is_null()
                && IsValidAcl(acl) != 0,
            "invalid_secret_acl"
        );
        let sid = slice::from_raw_parts(owner.cast::<u8>(), GetLengthSid(owner) as usize);
        let mut allowed = false;
        for index in 0..u32::from((*acl).AceCount) {
            let mut entry = null_mut();
            ensure!(
                GetAce(acl, index, &mut entry) != 0 && !entry.is_null(),
                "invalid_secret_acl"
            );
            // IsValidAcl で検証済みの ACE の境界を越えて SID を読まない。
            let size = (*entry.cast::<ACE_HEADER>()).AceSize;
            let bytes = slice::from_raw_parts(entry.cast::<u8>(), usize::from(size));
            if let Some(other) = allowed_sid(bytes)? {
                ensure!(sid == other, "invalid_secret_acl");
                allowed = true;
            }
        }
        ensure!(allowed, "invalid_secret_acl");
    }
    Ok(())
}

fn open(path: &Path, directory: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).share_mode(FILE_SHARE_READ);
    let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
    if directory {
        options.access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES);
        flags |= FILE_FLAG_BACKUP_SEMANTICS;
    }
    let file = options
        .custom_flags(flags)
        .open(path)
        .map_err(|_| anyhow::anyhow!("invalid_secret_file"))?;
    let meta = file
        .metadata()
        .map_err(|_| anyhow::anyhow!("invalid_secret_file"))?;
    if meta.is_dir() != directory || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        if directory {
            bail!("invalid_secret_directory");
        }
        bail!("invalid_secret_file");
    }
    require_owner_only(&file)?;
    Ok(file)
}

pub(super) fn read(path: &Path) -> Result<Vec<u8>> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid_secret_directory"))?;
    // 親のロックも読み取り完了まで保持する。共有書き込みと削除は許可しない。
    let _dir = open(parent, true)?;
    let file = open(path, false)?;
    let mut value = Vec::new();
    file.take(4097)
        .read_to_end(&mut value)
        .map_err(|_| anyhow::anyhow!("invalid_secret_file"))?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acl_types_and_guid_lengths_are_checked() -> Result<()> {
        let sid = [1_u8, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
        let mut ace = vec![0; 8];
        ace.extend_from_slice(&sid);
        assert_eq!(allowed_sid(&ace)?, Some(sid.as_slice()));
        ace[0] = ACCESS_DENIED_ACE_TYPE as u8;
        assert_eq!(allowed_sid(&ace)?, None);
        ace[0] = 9; // ACCESS_ALLOWED_CALLBACK_ACE は評価できないので拒否する
        assert!(allowed_sid(&ace).is_err());
        for flags in 0_u8..=3 {
            let mut ace = vec![0; 12 + 16 * flags.count_ones() as usize];
            ace[0] = ACCESS_ALLOWED_OBJECT_ACE_TYPE as u8;
            ace[8] = flags;
            assert!(allowed_sid(&ace).is_err());
            ace.extend_from_slice(&sid);
            assert_eq!(allowed_sid(&ace)?, Some(sid.as_slice()));
        }
        Ok(())
    }
}
