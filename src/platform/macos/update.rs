use std::ffi::{CString, c_char, c_int, c_uint, c_void};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const SUPPORTED: bool = cfg!(target_arch = "aarch64");
pub const ASSET_SUFFIX: &str = "macos-arm64";
const APP: &str = "VJDownloader.app";
const EXECUTABLE: &str = "Contents/MacOS/VJDownloader";

unsafe extern "C" {
    fn getppid() -> c_int;
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, size: c_uint) -> c_int;
    fn access(path: *const c_char, mode: c_int) -> c_int;
    fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
}

fn path_cstr(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)
}

pub fn parent_exe(pid: u32) -> io::Result<PathBuf> {
    let pid = i32::try_from(pid).map_err(io::Error::other)?;
    // PID は引数だけで信用せず、OS が管理する親子関係と照合する。
    if unsafe { getppid() } != pid {
        return Err(io::Error::other("更新プロセスの親が一致しません"));
    }
    let mut raw = [0u8; 4096];
    let length = unsafe { proc_pidpath(pid, raw.as_mut_ptr().cast(), raw.len() as u32) };
    if length <= 0 {
        return Err(io::Error::last_os_error());
    }
    let end = raw.iter().position(|byte| *byte == 0).unwrap_or(raw.len());
    fs::canonicalize(Path::new(std::ffi::OsStr::from_bytes(&raw[..end])))
}

pub fn available_space(path: &Path) -> io::Result<u64> {
    let output = Command::new("/bin/df")
        .args(["-P", "-k"])
        .arg(path)
        .env("LC_ALL", "C")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("空き容量を取得できません"));
    }
    // ファイルシステム名とマウント先には空白が含まれ得る。容量欄の直後の使用率を基準にする。
    let text = String::from_utf8_lossy(&output.stdout);
    let fields: Vec<_> = text
        .lines()
        .last()
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    fields
        .windows(4)
        .find_map(|items| {
            items[0].parse::<u64>().ok()?;
            items[1].parse::<u64>().ok()?;
            let available = items[2].parse::<u64>().ok()?;
            items[3].strip_suffix('%')?.parse::<u64>().ok()?;
            available.checked_mul(1024)
        })
        .ok_or_else(|| io::Error::other("空き容量の形式が不明です"))
}

pub fn archive_path(path: &Path, is_dir: bool) -> bool {
    path.starts_with(Path::new(APP).join("Contents")) || (is_dir && path == Path::new(APP))
}

pub fn archive_link(path: &Path, target: &str) -> bool {
    let root = Path::new(APP).join("Contents/Frameworks/Syphon.framework");
    let Ok(path) = path.strip_prefix(root) else {
        return false;
    };
    match path.to_str() {
        Some("Versions/Current") => target == "A",
        Some("Syphon") => target == "Versions/Current/Syphon",
        Some("Resources") => target == "Versions/Current/Resources",
        Some("Headers") => target == "Versions/Current/Headers",
        Some("Modules") => target == "Versions/Current/Modules",
        _ => false,
    }
}

pub fn create_link(target: &str, path: &Path) -> io::Result<()> {
    symlink(target, path)
}

pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(
        path,
        fs::Permissions::from_mode(if mode & 0o111 != 0 { 0o755 } else { 0o644 }),
    )
}

pub fn validate_payload(output: &Path) -> Result<(), String> {
    let app = output.join(APP);
    if !app.join(EXECUTABLE).is_file()
        || !app
            .join("Contents/Frameworks/Syphon.framework/Versions/A/Syphon")
            .is_file()
        || ["LICENSE.txt", "THIRD_PARTY_NOTICES.md", "LGPL-2.1.txt"]
            .iter()
            .any(|file| !app.join("Contents/Resources").join(file).is_file())
    {
        return Err("更新 ZIP の .app に必要なファイルがありません。".into());
    }
    verify_bundle(&app)
}

fn verify_bundle(app: &Path) -> Result<(), String> {
    let output = Command::new("/usr/bin/codesign")
        .args([
            "--verify",
            "--deep",
            "--strict",
            "-R=identifier \"com.kyopan.vjdownloader\"",
        ])
        .arg(app)
        .output()
        .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "macOS のアプリ署名を確認できません（{}）。",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

pub fn install_target(exe: &Path) -> Result<PathBuf, String> {
    let bundle = exe
        .ancestors()
        .nth(3)
        .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
        .filter(|path| path.join(EXECUTABLE) == exe)
        .ok_or(
            "配布用の VJDownloader.app をアプリケーションフォルダにコピーして起動してください。",
        )?;
    verify_bundle(bundle)?;
    let path = path_cstr(bundle).map_err(|err| err.to_string())?;
    // DMG や App Translocation 上では同じボリューム上に作業領域を作成できない。
    if unsafe { access(path.as_ptr(), 2) } != 0 {
        return Err(
            "アプリケーションフォルダなど、書き込み可能な場所へ .app を移動してください。".into(),
        );
    }
    Ok(bundle.to_path_buf())
}

pub fn prepare_backup(_target: &Path, _staged: &Path) -> io::Result<()> {
    Ok(())
}

pub fn backup_path(staged: &Path) -> PathBuf {
    staged.join(APP)
}

pub fn install(target: &Path, staged: &Path) -> io::Result<()> {
    swap(target, &backup_path(staged))
}

pub fn restore(target: &Path, staged: &Path) -> io::Result<()> {
    swap(target, &backup_path(staged))
}

fn swap(target: &Path, staged: &Path) -> io::Result<()> {
    const RENAME_SWAP: c_uint = 0x0000_0002;
    let target = path_cstr(target)?;
    let staged = path_cstr(staged)?;
    // 同一ボリューム上の原子的な交換で、強制中断時にも .app のパスが消えないようにする。
    if unsafe { renamex_np(target.as_ptr(), staged.as_ptr(), RENAME_SWAP) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub const ATOMIC_INSTALL: bool = true;
