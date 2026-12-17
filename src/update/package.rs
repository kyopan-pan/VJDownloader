use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ed25519_dalek::{Signature, VerifyingKey};
use reqwest::blocking::{Client, RequestBuilder, Response};
use semver::Version;
use serde_json::Value;
use zip::ZipArchive;

use crate::platform::update as platform;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const API: &str = "https://api.github.com/repos/kyopan-pan/VJDownloader/releases/latest";
const ASSETS: &str = "https://github.com/kyopan-pan/VJDownloader/releases/download/";
const MAX_METADATA: u64 = 1024 * 1024;
pub const MAX_ZIP: u64 = 256 * 1024 * 1024;
const MAX_EXTRACTED: u64 = 768 * 1024 * 1024;
const MAX_ENTRIES: usize = 2048;
const SIGNATURE_SIZE: u64 = 64;
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone, Debug)]
pub struct Release {
    pub version: Version,
    pub size: u64,
    zip_url: String,
    sig_url: String,
}

pub fn available() -> Result<VerifyingKey, String> {
    if !platform::SUPPORTED {
        return Err("このアーキテクチャにはアプリ内更新用の配布物がありません。".into());
    }
    let Some(raw) = option_env!("VJDOWNLOADER_UPDATE_PUBLIC_KEY") else {
        return Err(
            "このビルドには更新用の公開鍵がありません。公式の配布物から手動で更新してください。"
                .into(),
        );
    };
    let bytes = <[u8; 32]>::try_from(
        (0..raw.len())
            .step_by(2)
            .map(|start| u8::from_str_radix(raw.get(start..start + 2).unwrap_or(""), 16))
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_default(),
    )
    .map_err(|_| "更新用の公開鍵が無効です。")?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| "更新用の公開鍵が無効です。".into())
}

fn client() -> Result<Client, String> {
    Client::builder()
        .user_agent(concat!("VJDownloader/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() >= 5 {
                attempt.error("リダイレクト回数が上限を超えました")
            } else if url.scheme() == "https"
                && matches!(
                    url.host_str(),
                    Some(
                        "github.com"
                            | "api.github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                )
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
            {
                attempt.follow()
            } else {
                attempt.error("更新の取得先が許可されていません")
            }
        }))
        .build()
        .map_err(|err| err.to_string())
}

fn request(request: RequestBuilder) -> Result<Response, String> {
    let response = request.send().map_err(|err| {
        format!("GitHub に接続できませんでした（{err}）。接続を確認して再試行してください。")
    })?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || (status == reqwest::StatusCode::FORBIDDEN
            && response
                .headers()
                .get("x-ratelimit-remaining")
                .is_some_and(|v| v == "0"))
    {
        return Err("GitHub API の利用制限に達しました。時間をおいて再試行してください。".into());
    }
    response.error_for_status().map_err(|err| {
        format!("GitHub から取得できませんでした（{err}）。時間をおいて再試行してください。")
    })
}

pub fn check() -> Result<Option<Release>, String> {
    available()?;
    let mut bytes = Vec::new();
    let request_builder = client()?
        .get(API)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .timeout(Duration::from_secs(20));
    request(request_builder)?
        .take(MAX_METADATA + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("リリース情報の受信に失敗しました（{err}）。"))?;
    if bytes.len() as u64 > MAX_METADATA {
        return Err("リリース情報が容量上限を超えています。".into());
    }
    let data: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "GitHub のリリース情報を読み取れませんでした。")?;
    select_release(&data, CURRENT, platform::ASSET_SUFFIX)
}

pub fn archive_name(version: &Version, platform: &str) -> String {
    format!("VJDownloader-{version}-{platform}.zip")
}

fn newer(version: &Version, current: &str) -> bool {
    version.pre.is_empty()
        && Version::parse(current).is_ok_and(|current| version.cmp_precedence(&current).is_gt())
}

pub fn update_version(raw: &str) -> Result<Version, String> {
    let version = Version::parse(raw).map_err(|_| "更新バージョンが無効です。")?;
    if !newer(&version, CURRENT) {
        return Err("現在のバージョンより新しい安定版が必要です。".into());
    }
    Ok(version)
}

fn select_release(data: &Value, current: &str, platform: &str) -> Result<Option<Release>, String> {
    let tag = data["tag_name"]
        .as_str()
        .ok_or("リリースタグがありません。")?;
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .map_err(|_| "リリースタグが無効です。")?;
    let draft = data["draft"]
        .as_bool()
        .ok_or("リリースの公開状態が不明です。")?;
    let prerelease = data["prerelease"]
        .as_bool()
        .ok_or("リリースの公開状態が不明です。")?;
    if draft || prerelease || !newer(&version, current) {
        return Ok(None);
    }
    let assets = data["assets"]
        .as_array()
        .ok_or("リリースに添付ファイルがありません。")?;
    let asset = |name: &str| -> Result<(String, u64), String> {
        let mut matching = assets
            .iter()
            .filter(|entry| entry["name"].as_str() == Some(name));
        let entry = matching.next().ok_or_else(|| {
            format!("更新ファイル {name} がありません。GitHub の配布物を確認してください。")
        })?;
        let url = format!("{ASSETS}{tag}/{name}");
        // SemVer の '+' をエスケープした URL も GitHub が返し得るため、デコード済みの内容で照合する。
        let escaped = url.replace('+', "%2B");
        let supplied = entry["browser_download_url"].as_str().unwrap_or_default();
        if matching.next().is_some() || (supplied != url && supplied != escaped) {
            return Err(format!("更新ファイル {name} の取得先が無効です。"));
        }
        let size = entry["size"]
            .as_u64()
            .ok_or("更新ファイルのサイズが不明です。")?;
        Ok((supplied.to_owned(), size))
    };
    let name = archive_name(&version, platform);
    let (zip_url, size) = asset(&name)?;
    let (sig_url, sig_size) = asset(&format!("{name}.sig"))?;
    if size == 0 || size > MAX_ZIP || sig_size != SIGNATURE_SIZE {
        return Err("更新ファイルのサイズが上限または形式に合いません。".into());
    }
    Ok(Some(Release {
        version,
        size,
        zip_url,
        sig_url,
    }))
}

pub fn download(
    release: &Release,
    work: &Path,
    cancel: &AtomicBool,
    progress: impl Fn(u64),
    validating: impl FnOnce(),
) -> Result<(), String> {
    let key = available()?;
    let client = client()?;
    check_space(work, release.size)?;
    let signature = transfer(&client, &release.sig_url, SIGNATURE_SIZE, cancel, |_| {})?;
    let mut output = File::create(work.join("update.zip")).map_err(io_error)?;
    let response = request(client.get(&release.zip_url).timeout(ARCHIVE_TIMEOUT))?;
    let length = response.content_length();
    copy_download(
        response,
        length,
        release.size,
        cancel,
        progress,
        &mut output,
    )?;
    output.sync_all().map_err(io_error)?;
    fs::write(work.join("update.sig"), &signature).map_err(io_error)?;
    cancelled(cancel)?;
    validating();
    let (zip, offset) = verify(&release.version, work, &key)?;
    cancelled(cancel)?;
    let probe = tempfile::tempdir_in(work).map_err(io_error)?;
    extract(&zip[offset..], probe.path())?;
    cancelled(cancel)
}

fn transfer(
    client: &Client,
    url: &str,
    size: u64,
    cancel: &AtomicBool,
    progress: impl Fn(u64),
) -> Result<Vec<u8>, String> {
    let mut result = Vec::new();
    let response = request(client.get(url))?;
    let length = response.content_length();
    copy_download(response, length, size, cancel, progress, &mut result)?;
    Ok(result)
}

fn copy_download(
    mut source: impl Read,
    length: Option<u64>,
    expected: u64,
    cancel: &AtomicBool,
    progress: impl Fn(u64),
    output: &mut impl Write,
) -> Result<(), String> {
    if length.is_some_and(|actual| actual != expected) {
        return Err("更新ファイルの受信予定サイズが一致しません。再確認してください。".into());
    }
    let deadline = Instant::now() + ARCHIVE_TIMEOUT;
    let mut received = 0;
    let mut buffer = [0; 64 * 1024];
    loop {
        cancelled(cancel)?;
        if Instant::now() >= deadline {
            return Err(
                "更新ファイルの受信がタイムアウトしました。接続を確認して再試行してください。"
                    .into(),
            );
        }
        let count = source.read(&mut buffer).map_err(|err| {
            format!("更新ファイルの受信が中断されました（{err}）。再試行してください。")
        })?;
        if count == 0 {
            break;
        }
        received += count as u64;
        if received > expected {
            return Err("更新ファイルが予定サイズを超えています。".into());
        }
        output.write_all(&buffer[..count]).map_err(io_error)?;
        progress(received);
    }
    if received != expected {
        return Err("更新ファイルの受信が途中で終了しました。再試行してください。".into());
    }
    Ok(())
}

fn cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("更新のダウンロードを中止しました。".into());
    }
    Ok(())
}

pub fn verify(
    version: &Version,
    work: &Path,
    key: &VerifyingKey,
) -> Result<(Vec<u8>, usize), String> {
    let name = archive_name(version, platform::ASSET_SUFFIX);
    let mut signed = name.into_bytes();
    signed.push(0);
    let offset = signed.len();
    File::open(work.join("update.zip"))
        .map_err(io_error)?
        .take(MAX_ZIP + 1)
        .read_to_end(&mut signed)
        .map_err(io_error)?;
    if (signed.len() - offset) as u64 > MAX_ZIP {
        return Err("更新ファイルが容量上限を超えています。".into());
    }
    let mut bytes = Vec::new();
    File::open(work.join("update.sig"))
        .map_err(io_error)?
        .take(SIGNATURE_SIZE + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    verify_message(key, &signed, &bytes)?;
    Ok((signed, offset))
}

fn verify_message(key: &VerifyingKey, signed: &[u8], bytes: &[u8]) -> Result<(), String> {
    let signature =
        Signature::from_slice(bytes).map_err(|_| "更新ファイルの署名形式が無効です。")?;
    key.verify_strict(signed, &signature)
        .map_err(|_| "更新ファイルの署名が一致しません。公式の配布物を確認してください。".into())
}

pub fn check_space(path: &Path, needed: u64) -> Result<(), String> {
    const MARGIN: u64 = 32 * 1024 * 1024;
    if platform::available_space(path).map_err(io_error)? < needed.saturating_add(MARGIN) {
        return Err("更新に必要な空き容量がありません。領域を確保して再試行してください。".into());
    }
    Ok(())
}

pub fn extract(bytes: &[u8], output: &Path) -> Result<(), String> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|err| format!("ZIP を開けません（{err}）。"))?;
    if archive.len() > MAX_ENTRIES {
        return Err("ZIP 内のファイル数が上限を超えています。".into());
    }
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    let mut total = 0u64;
    let mut links = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(io_error)?;
        let name = entry.name().map_err(io_error)?.into_owned();
        let raw = name.strip_suffix('/').unwrap_or(&name);
        let path = safe_path(raw)?;
        if !seen.insert(raw.to_ascii_lowercase()) || !platform::archive_path(&path, entry.is_dir())
        {
            return Err(format!("ZIP に想定外の項目があります（{raw}）。"));
        }
        let mode = entry.unix_mode().unwrap_or_default();
        let kind = mode & 0o170000;
        let size = entry.size();
        total = total.saturating_add(size);
        if total > MAX_EXTRACTED {
            return Err("ZIP の展開サイズが上限を超えています。".into());
        }
        match (kind, entry.is_dir()) {
            (0 | 0o040000, true) if size == 0 => {}
            (0 | 0o100000, false) => {}
            (0o120000, false) if size <= 256 => {
                let mut target = String::new();
                (&mut entry)
                    .take(size + 1)
                    .read_to_string(&mut target)
                    .map_err(io_error)?;
                if target.len() as u64 != size || !platform::archive_link(&path, &target) {
                    return Err("ZIP に許可されていないリンクがあります。".into());
                }
                links.push((path, target));
                continue;
            }
            _ => return Err("ZIP に許可されていないファイル形式があります。".into()),
        }
        entries.push((index, path, entry.is_dir(), size, mode));
    }
    check_space(output, total)?;
    // 実ファイルを先に展開することで、リンクを経由した書き出しを防ぐ。
    for (index, path, directory, size, mode) in entries {
        let path = output.join(path);
        if directory {
            fs::create_dir_all(path).map_err(io_error)?;
            continue;
        }
        fs::create_dir_all(path.parent().expect("展開先に親が必要")).map_err(io_error)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(io_error)?;
        let entry = archive.by_index(index).map_err(io_error)?;
        let copied = io::copy(&mut entry.take(size + 1), &mut file).map_err(io_error)?;
        if copied != size {
            return Err("ZIP の展開サイズが宣言値と一致しません。".into());
        }
        platform::set_mode(&path, mode).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
    }
    for (path, target) in links {
        platform::create_link(&target, &output.join(path)).map_err(io_error)?;
    }
    platform::validate_payload(output)
}

fn safe_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty()
        || raw.contains(['\\', ':', '\0'])
        || raw.split('/').any(|part| {
            part.is_empty() || part == "." || part == ".." || part.ends_with(['.', ' '])
        })
    {
        return Err("ZIP に安全でないパスが含まれています。".into());
    }
    Ok(PathBuf::from(raw))
}

fn io_error(err: impl std::fmt::Display) -> String {
    format!("更新ファイルを処理できませんでした（{err}）。権限と空き容量を確認してください。")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    fn api_release(tag: &str, platform: &str) -> Value {
        let version = tag.strip_prefix('v').unwrap_or(tag);
        let zip = format!("VJDownloader-{version}-{platform}.zip");
        let sig = format!("{zip}.sig");
        json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "body": "リリースノートは更新判定に使用しない",
            "assets": [
                {"name": zip, "size": 123, "browser_download_url": format!("{ASSETS}{tag}/{zip}")},
                {"name": sig, "size": 64, "browser_download_url": format!("{ASSETS}{tag}/{sig}")}
            ]
        })
    }

    #[test]
    fn transfer_rejects_truncation_oversize_and_cancellation() {
        let source = &b"123"[..];
        let cancel = AtomicBool::new(false);
        for size in [2, 4] {
            let mut output = Vec::new();
            assert!(copy_download(source, None, size, &cancel, |_| {}, &mut output).is_err());
        }
        let mut output = Vec::new();
        assert!(copy_download(source, Some(4), 3, &cancel, |_| {}, &mut output).is_err());
        assert!(output.is_empty());
        copy_download(source, None, 3, &cancel, |_| {}, &mut output).unwrap();
        assert_eq!(output, source);
        output.clear();
        cancel.store(true, Ordering::Relaxed);
        assert!(copy_download(source, None, 3, &cancel, |_| {}, &mut output).is_err());
        assert!(output.is_empty());
    }

    #[test]
    fn release_selection_compares_stable_semver() {
        for tag in ["v0.10.0", "0.10.0"] {
            let release = select_release(&api_release(tag, "macos-arm64"), "0.9.0", "macos-arm64")
                .unwrap()
                .unwrap();
            assert_eq!(release.version, Version::new(0, 10, 0));
            assert_eq!(release.size, 123);
        }
        for tag in ["v0.9.0", "0.8.9", "0.9.0+other", "v1.0.0-rc.1"] {
            assert!(
                select_release(&api_release(tag, "macos-arm64"), "0.9.0", "macos-arm64")
                    .unwrap()
                    .is_none()
            );
        }
        for flag in ["draft", "prerelease"] {
            let mut data = api_release("v1.0.0", "macos-arm64");
            data[flag] = json!(true);
            assert!(
                select_release(&data, "0.9.0", "macos-arm64")
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            select_release(&api_release("vv1.0", "macos-arm64"), "0.9.0", "macos-arm64").is_err()
        );
    }

    #[test]
    fn release_selection_requires_matching_platform_signature_and_download_origin() {
        let mut data = api_release("v1.0.0", "windows-x64");
        assert!(select_release(&data, "0.9.0", "macos-arm64").is_err());
        data["assets"][1]["browser_download_url"] = json!("https://example.org/update.sig");
        assert!(select_release(&data, "0.9.0", "windows-x64").is_err());
        data["assets"].as_array_mut().unwrap().pop();
        assert!(select_release(&data, "0.9.0", "windows-x64").is_err());
    }

    #[test]
    fn signature_binds_filename_platform_and_zip() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path();
        let key = SigningKey::from_bytes(&[31; 32]);
        let version = Version::new(1, 2, 3);
        let name = archive_name(&version, platform::ASSET_SUFFIX);
        let zip = b"ZIP bytes";
        let message = [name.as_bytes(), &[0], zip].concat();
        fs::write(root.join("update.zip"), zip).unwrap();
        assert!(verify(&version, root, &key.verifying_key()).is_err());
        fs::write(root.join("update.sig"), key.sign(&message).to_bytes()).unwrap();
        let (checked, zip_offset) = verify(&version, root, &key.verifying_key()).unwrap();
        assert_eq!(&checked[zip_offset..], zip);
        assert!(verify(&Version::new(1, 2, 4), root, &key.verifying_key()).is_err());
        let foreign = if platform::ASSET_SUFFIX == "macos-arm64" {
            "windows-x64"
        } else {
            "macos-arm64"
        };
        let foreign_message = [archive_name(&version, foreign).as_bytes(), &[0], zip].concat();
        fs::write(
            root.join("update.sig"),
            key.sign(&foreign_message).to_bytes(),
        )
        .unwrap();
        assert!(verify(&version, root, &key.verifying_key()).is_err());
        fs::write(root.join("update.sig"), key.sign(&message).to_bytes()).unwrap();
        fs::write(root.join("update.zip"), b"ZIP byteS").unwrap();
        assert!(verify(&version, root, &key.verifying_key()).is_err());
    }

    #[test]
    fn extraction_rejects_absolute_parent_windows_and_unexpected_paths() {
        for raw in [
            "/outside",
            "../outside",
            "a/../outside",
            "a/./b",
            "C:/outside",
            "a\\outside",
            "a:b",
            "a.",
        ] {
            assert!(safe_path(raw).is_err(), "{raw}");
        }
        for name in ["../outside.txt", "a/../outside.txt", "unrelated.txt"] {
            let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(b"unexpected").unwrap();
            let bytes = zip.finish().unwrap().into_inner();
            let root = tempfile::tempdir().unwrap();
            assert!(extract(&bytes, root.path()).is_err());
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn extraction_rejects_links_outside_the_bundle() {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let name = if platform::ASSET_SUFFIX == "macos-arm64" {
            "VJDownloader.app/Contents/Frameworks/Syphon.framework/Versions/Current"
        } else {
            "VJDownloader.exe"
        };
        zip.add_symlink(name, "../../../../outside", SimpleFileOptions::default())
            .unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let root = tempfile::tempdir().unwrap();
        assert!(extract(&bytes, root.path()).is_err());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
