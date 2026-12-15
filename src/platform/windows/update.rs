use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDiskFreeSpaceExW};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{PCWSTR, PWSTR};

pub const SUPPORTED: bool = cfg!(target_arch = "x86_64");
pub const ASSET_SUFFIX: &str = "windows-x64";
const EXE: &str = "VJDownloader.exe";
// 実行ファイルを最後に置くことで、途中のエラー時に起動可能な旧版を維持する。
const MEMBERS: [&str; 3] = ["LICENSE.txt", "THIRD_PARTY_NOTICES.md", EXE];

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // Win32 の生成 API が返した所有ハンドルだけを閉じる。
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub fn parent_exe(pid: u32) -> io::Result<PathBuf> {
    let snapshot = Handle(
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(io::Error::other)?,
    );
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe { Process32FirstW(snapshot.0, &mut entry) }.map_err(io::Error::other)?;
    while entry.th32ProcessID != std::process::id() {
        unsafe { Process32NextW(snapshot.0, &mut entry) }.map_err(io::Error::other)?;
    }
    if entry.th32ParentProcessID != pid {
        return Err(io::Error::other("更新プロセスの親が一致しません"));
    }
    let process = Handle(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .map_err(io::Error::other)?,
    );
    let mut path = vec![0u16; 32768];
    let mut size = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut size,
        )
    }
    .map_err(io::Error::other)?;
    path.truncate(size as usize);
    fs::canonicalize(OsString::from_wide(&path))
}

pub fn available_space(path: &Path) -> io::Result<u64> {
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(path.as_ptr()), Some(&mut available), None, None) }
        .map_err(io::Error::other)?;
    Ok(available)
}

pub fn archive_path(path: &Path, is_dir: bool) -> bool {
    !is_dir && MEMBERS.iter().any(|name| Path::new(name) == path)
}

pub fn archive_link(_path: &Path, _target: &str) -> bool {
    false
}

pub fn create_link(_target: &str, _path: &Path) -> io::Result<()> {
    Err(io::Error::other("Windows 版にはリンクを含められません"))
}

pub fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

pub fn validate_payload(output: &Path) -> Result<(), String> {
    if MEMBERS.iter().any(|name| !output.join(name).is_file()) {
        return Err("Windows の更新 ZIP に実行ファイルまたはライセンス文書がありません。".into());
    }
    Ok(())
}

pub fn install_target(exe: &Path) -> Result<PathBuf, String> {
    if exe.file_name() != Some(OsStr::new(EXE)) {
        return Err(
            "配布用 ZIP を書き込み可能なフォルダに展開し、VJDownloader.exe を起動してください。"
                .into(),
        );
    }
    let target = exe.parent().ok_or("インストール先を特定できません。")?;
    for name in MEMBERS {
        existing_file(&target.join(name)).map_err(|err| format!("更新先を書き換えられません（{name}: {err}）。書き込み可能なフォルダに展開してください。"))?;
    }
    Ok(target.to_path_buf())
}

fn existing_file(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.is_file()
                && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
                && !meta.permissions().readonly() =>
        {
            Ok(Some(meta))
        }
        Ok(_) => Err(io::Error::other("書き込み可能な通常のファイルが必要です")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

pub fn backup_path(staged: &Path) -> PathBuf {
    staged.join("previous")
}

pub fn prepare_backup(target: &Path, staged: &Path) -> io::Result<()> {
    let mut files = Vec::new();
    let mut bytes = 0u64;
    for name in MEMBERS {
        if let Some(metadata) = existing_file(&target.join(name))? {
            files.push(name);
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    if available_space(staged)? < bytes.saturating_add(32 * 1024 * 1024) {
        return Err(io::Error::other("旧版を退避する空き容量がありません"));
    }
    let backup = backup_path(staged);
    fs::create_dir(&backup)?;
    for name in files {
        let destination = backup.join(name);
        fs::copy(target.join(name), &destination)?;
        fs::OpenOptions::new()
            .write(true)
            .open(destination)?
            .sync_all()?;
    }
    Ok(())
}

pub fn install(target: &Path, staged: &Path) -> io::Result<()> {
    for name in MEMBERS {
        existing_file(&target.join(name))?;
        retry(|| fs::rename(staged.join(name), target.join(name)))?;
    }
    Ok(())
}

pub fn restore(target: &Path, staged: &Path) -> io::Result<()> {
    let backup = backup_path(staged);
    let mut failure = None;
    for name in MEMBERS {
        let result = (|| {
            let current = target.join(name);
            existing_file(&current)?;
            let previous = backup.join(name);
            if previous.is_file() {
                let copy = staged.join(format!("{name}.restore"));
                fs::copy(previous, &copy)?;
                retry(|| fs::rename(&copy, &current))
            } else if current.is_file() {
                retry(|| fs::remove_file(&current))
            } else {
                Ok(())
            }
        })();
        if let Err(err) = result {
            failure = Some(err);
        }
    }
    failure.map_or(Ok(()), Err)
}

fn retry(mut operation: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for _ in 0..10 {
        match operation() {
            Err(err) if matches!(err.raw_os_error(), Some(5 | 32 | 33)) => {
                thread::sleep(Duration::from_millis(200))
            }
            other => return other,
        }
    }
    operation()
}

pub const ATOMIC_INSTALL: bool = false;
