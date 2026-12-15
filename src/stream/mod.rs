pub mod ui;

// Syphon 出力（マスターを VDMX 等へ共有）。公式 Syphon.framework をリンクする
// `syphon` フィーチャー有効時のみ有効化される。
#[cfg(all(target_os = "macos", feature = "syphon"))]
pub mod syphon;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use url::Url;

use crate::download::{ProcessTracker, js_runtime_arg};
use crate::fs_utils::is_executable;
use crate::paths::{bin_dir, ffmpeg_path, yt_dlp_path};
use crate::platform::process::hidden_command;

// デコード解像度（固定サイズの生RGBAフレーム）。
// Syphon 出力時はマスターを高解像度で配信するため 1280x720、通常は軽量な 480x270。
#[cfg(all(target_os = "macos", feature = "syphon"))]
pub const PREVIEW_WIDTH: usize = 1280;
#[cfg(all(target_os = "macos", feature = "syphon"))]
pub const PREVIEW_HEIGHT: usize = 720;
#[cfg(not(all(target_os = "macos", feature = "syphon")))]
pub const PREVIEW_WIDTH: usize = 480;
#[cfg(not(all(target_os = "macos", feature = "syphon")))]
pub const PREVIEW_HEIGHT: usize = 270;

// プレビューは固定フレームレート(CFR)でデコードし、フレーム番号から提示時刻(PTS)を算出する。
pub const PREVIEW_FPS: f64 = 30.0;
const FRAME_BYTES: usize = PREVIEW_WIDTH * PREVIEW_HEIGHT * 4;
const YOUTUBE_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
    (KHTML, like Gecko) Chrome/144.0.0.0 Safari/537.36";
const YOUTUBE_INPUT_HEADERS: &str = "Accept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8\r\n\
Accept-Language: en-us,en;q=0.5\r\n\
Sec-Fetch-Mode: navigate\r\n";
const ANIMETHEMES_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

#[cfg(all(target_os = "macos", feature = "syphon"))]
const FORMAT_SELECTOR: &str = "bv*[height<=720]+ba/b[height<=720]/b";
#[cfg(not(all(target_os = "macos", feature = "syphon")))]
const FORMAT_SELECTOR: &str = "bv*[height<=480]+ba/b[height<=480]/b";

// ストリーム再生中に UI へ通知するイベント。run_id で再生世代を識別する。
pub enum StreamEvent {
    Resolved {
        run_id: u64,
        duration: Option<f64>,
        urls: Vec<String>,
    },
    Position {
        run_id: u64,
        secs: f64,
    },
    Finished {
        run_id: u64,
        result: Result<(), String>,
    },
    CacheFinished {
        cache_id: u64,
        result: Result<PathBuf, String>,
    },
    CacheSkipped {
        cache_id: u64,
    },
}

// プレビュー表示用にデコードした 1 フレーム（RGBA）。pts は再生開始からの絶対秒。
pub struct StreamFrame {
    pub run_id: u64,
    pub pts: f64,
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
}

// クリップボードURLを解決して再生を開始する（初回再生用）。
//
// yt-dlp で総再生時間と直リンク（映像/音声）を取得し、ffmpeg の初回再生と
// ローカルキャッシュ作成を並行して開始する。
pub fn resolve_and_run(
    url: String,
    cookie_args: Vec<String>,
    cache_path: PathBuf,
    cache_id: u64,
    cache_cancel_flag: Arc<AtomicBool>,
    cache_tracker: ProcessTracker,
    start_offset: f64,
    run_id: u64,
    tx: mpsc::Sender<StreamEvent>,
    frame_tx: mpsc::SyncSender<StreamFrame>,
    cancel_flag: Arc<AtomicBool>,
    tracker: ProcessTracker,
) {
    let (duration, urls) = match resolve_media(&url, &cookie_args, &cancel_flag, &tracker) {
        Ok(resolved) => resolved,
        Err(err) => {
            let _ = tx.send(StreamEvent::Finished {
                run_id,
                result: Err(err),
            });
            return;
        }
    };

    if is_animethemes_url(&url) {
        // yt-dlp標準出力から即時再生するため、完全取得キャッシュは作成しない。
        let _ = tx.send(StreamEvent::CacheSkipped { cache_id });
    } else if let Some(cache_job) = crate::update::Job::Stream.start() {
        // 初回再生と並行してローカルキャッシュを作る。キャッシュは再生世代とは
        // 別の tracker/cancel_flag で管理し、ループ再起動時にも継続させる。
        let cache_tx = tx.clone();
        thread::spawn(move || {
            let _job = cache_job;
            let result = cache_media(
                &url,
                &cookie_args,
                &cache_path,
                &cache_cancel_flag,
                &cache_tracker,
            )
            .map(|()| cache_path);
            let _ = cache_tx.send(StreamEvent::CacheFinished { cache_id, result });
        });
    }

    let _ = tx.send(StreamEvent::Resolved {
        run_id,
        duration,
        urls: urls.clone(),
    });

    let result = run_ffmpeg(
        &urls,
        start_offset,
        run_id,
        &tx,
        &frame_tx,
        &cancel_flag,
        &tracker,
    );
    let _ = tx.send(StreamEvent::Finished { run_id, result });
}

// yt-dlp で動画全体を一時ファイルへ1度だけ保存する。再生・シーク・ループは
// このローカルファイルを使うため、再生開始後はネットワークへアクセスしない。
fn cache_media(
    url: &str,
    cookie_args: &[String],
    cache_path: &Path,
    cancel_flag: &Arc<AtomicBool>,
    tracker: &ProcessTracker,
) -> Result<(), String> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("キャッシュ作成がキャンセルされました。".to_string());
    }

    let yt_dlp = yt_dlp_path();
    let mut cmd = hidden_command(&yt_dlp);
    cmd.arg("--no-playlist")
        .arg("--encoding")
        .arg("utf-8")
        .args(cookie_args)
        .args([
            "--extractor-args",
            "youtube:player_client=web",
            "--extractor-args",
            "youtube:skip=translated_subs",
        ])
        .arg("--js-runtimes")
        .arg(js_runtime_arg())
        .arg("-f")
        .arg(FORMAT_SELECTOR)
        .arg("--merge-output-format")
        .arg("mp4")
        .arg("--force-overwrites")
        .arg("-o")
        .arg(cache_path)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .map_err(|err| format!("動画キャッシュの開始に失敗しました: {err}"))?;
    let pid = child.id();
    tracker.register(&child);
    if cancel_flag.load(Ordering::Relaxed) {
        tracker.terminate_all();
    }
    let wait_result = child.wait_with_output();
    tracker.unregister(pid);
    let output =
        wait_result.map_err(|err| format!("動画キャッシュの終了待ちに失敗しました: {err}"))?;
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("キャッシュ作成がキャンセルされました。".to_string());
    }
    if !output.status.success() {
        let stderr = sanitize_log_text(&String::from_utf8_lossy(&output.stderr));
        return Err(if stderr.is_empty() {
            format!("動画キャッシュに失敗しました: {}", output.status)
        } else {
            format!("動画キャッシュに失敗しました: {stderr}")
        });
    }
    if !cache_path.is_file() {
        return Err("動画キャッシュが作成されませんでした。".to_string());
    }
    Ok(())
}

// 解決済みの直リンクまたは完成済みローカルキャッシュから再生する（シーク/ループ用）。
pub fn run_from_urls(
    urls: Vec<String>,
    start_offset: f64,
    run_id: u64,
    tx: mpsc::Sender<StreamEvent>,
    frame_tx: mpsc::SyncSender<StreamFrame>,
    cancel_flag: Arc<AtomicBool>,
    tracker: ProcessTracker,
) {
    let result = run_ffmpeg(
        &urls,
        start_offset,
        run_id,
        &tx,
        &frame_tx,
        &cancel_flag,
        &tracker,
    );
    let _ = tx.send(StreamEvent::Finished { run_id, result });
}

// AnimeThemesは専用API/HTML解析、それ以外はyt-dlpで直リンクを取得する。
fn resolve_media(
    url: &str,
    cookie_args: &[String],
    cancel_flag: &Arc<AtomicBool>,
    tracker: &ProcessTracker,
) -> Result<(Option<f64>, Vec<String>), String> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("URL解決がキャンセルされました。".to_string());
    }
    if is_animethemes_url(url) {
        crate::log_debug!(Stream, "AnimeThemesのURL解決を開始します: {url}");
        let direct_url = crate::download::animethemes::resolve_direct_webm(url)?
            .ok_or_else(|| "AnimeThemesの再生用直リンクを取得できませんでした。".to_string())?;
        crate::log_debug!(
            Stream,
            "AnimeThemesのURLを解決しました: {}",
            summarize_media_url(&direct_url)
        );
        if cancel_flag.load(Ordering::Relaxed) {
            return Err("URL解決がキャンセルされました。".to_string());
        }
        return Ok((None, vec![direct_url]));
    }

    let yt_dlp = yt_dlp_path();
    if !yt_dlp.exists() || !is_executable(&yt_dlp) {
        return Err("yt-dlpが見つかりません。".to_string());
    }

    crate::log_debug!(Stream, "yt-dlpでURL解決を開始します: {url}");
    let mut cmd = hidden_command(&yt_dlp);
    cmd.arg("--no-playlist").arg("--encoding").arg("utf-8");
    cmd.args(cookie_args);
    cmd.args([
        "--extractor-args",
        "youtube:player_client=web",
        "--extractor-args",
        "youtube:skip=translated_subs",
    ]);
    cmd.arg("--js-runtimes").arg(js_runtime_arg());
    cmd.arg("-f").arg(FORMAT_SELECTOR);
    cmd.arg("--print").arg("DURATION:%(duration)s");
    cmd.arg("-g");
    cmd.arg(url);
    apply_bin_path(&mut cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .map_err(|err| format!("yt-dlpの起動に失敗しました: {err}"))?;
    let pid = child.id();
    tracker.register(&child);
    if cancel_flag.load(Ordering::Relaxed) {
        tracker.terminate_all();
    }
    let wait_result = child.wait_with_output();
    tracker.unregister(pid);
    let output = wait_result.map_err(|err| format!("yt-dlpの終了待ちに失敗しました: {err}"))?;
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("URL解決がキャンセルされました。".to_string());
    }
    crate::log_debug!(Stream, "yt-dlpが終了しました: {}", output.status);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !stderr.is_empty() {
            crate::log_warn!(
                Stream,
                "yt-dlpの標準エラー出力: {}",
                sanitize_log_text(&stderr)
            );
        }
        let detail = if stderr.is_empty() {
            output.status.to_string()
        } else {
            sanitize_log_text(&stderr)
        };
        return Err(format!("URL解決に失敗しました: {detail}"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut duration = None;
    let mut urls = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("DURATION:") {
            duration = parse_duration(rest);
        } else if line.starts_with("http://") || line.starts_with("https://") {
            urls.push(line.to_string());
        }
    }

    if urls.is_empty() {
        return Err("再生用URLを取得できませんでした。".to_string());
    }
    crate::log_debug!(
        Stream,
        "yt-dlpのURL解決が完了しました: 再生時間={duration:?}, ストリーム数={}",
        urls.len()
    );
    for (index, url) in urls.iter().enumerate() {
        crate::log_debug!(Stream, "ストリーム{index}: {}", summarize_media_url(url));
    }
    Ok((duration, urls))
}

fn is_animethemes_url(url: &str) -> bool {
    Url::parse(url).ok().is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("animethemes.moe") || host.ends_with(".animethemes.moe")
        })
    })
}

fn parse_duration(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "NA" || trimmed == "None" {
        return None;
    }
    trimmed.parse::<f64>().ok().filter(|value| *value > 0.0)
}

// ffmpeg を start_offset 秒から起動し、終了まで映像フレームと再生位置を流す。
fn run_ffmpeg(
    urls: &[String],
    start_offset: f64,
    run_id: u64,
    tx: &mpsc::Sender<StreamEvent>,
    frame_tx: &mpsc::SyncSender<StreamFrame>,
    cancel_flag: &Arc<AtomicBool>,
    tracker: &ProcessTracker,
) -> Result<(), String> {
    let ffmpeg = ffmpeg_path();
    if !ffmpeg.exists() {
        return Err("ffmpegが見つかりません。".to_string());
    }
    if cancel_flag.load(Ordering::Relaxed) {
        return Ok(());
    }

    crate::log_debug!(
        Stream,
        "ffmpegを開始します: 入力数={}, 開始位置={start_offset:.3}, サイズ={}x{}, fps={}",
        urls.len(),
        PREVIEW_WIDTH,
        PREVIEW_HEIGHT,
        PREVIEW_FPS
    );
    match run_ffmpeg_attempt(
        &ffmpeg,
        urls,
        start_offset,
        run_id,
        tx,
        frame_tx,
        cancel_flag,
        tracker,
        true,
    ) {
        Err(FfmpegRunError::MissingAudioOutput) if !cancel_flag.load(Ordering::Relaxed) => {
            crate::log_warn!(
                Stream,
                "音声ストリームが見つかりません。映像のみで再試行します。"
            );
            run_ffmpeg_attempt(
                &ffmpeg,
                urls,
                start_offset,
                run_id,
                tx,
                frame_tx,
                cancel_flag,
                tracker,
                false,
            )
            .map_err(FfmpegRunError::into_message)
        }
        result => result.map_err(FfmpegRunError::into_message),
    }
}

enum FfmpegRunError {
    MissingAudioOutput,
    Other(String),
}

impl FfmpegRunError {
    fn into_message(self) -> String {
        match self {
            Self::MissingAudioOutput => "音声ストリームを再生できませんでした。".to_string(),
            Self::Other(message) => message,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_ffmpeg_attempt(
    ffmpeg: &Path,
    urls: &[String],
    start_offset: f64,
    run_id: u64,
    tx: &mpsc::Sender<StreamEvent>,
    frame_tx: &mpsc::SyncSender<StreamFrame>,
    cancel_flag: &Arc<AtomicBool>,
    tracker: &ProcessTracker,
    include_audio: bool,
) -> Result<(), FfmpegRunError> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Ok(());
    }

    let mut child = build_ffmpeg_command(ffmpeg, urls, start_offset, include_audio)
        .spawn()
        .map_err(|err| FfmpegRunError::Other(format!("ffmpegの起動に失敗しました: {err}")))?;
    let pid = child.id();
    tracker.register(&child);
    // spawn と tracker 登録の間に停止された場合を回収する。
    if cancel_flag.load(Ordering::Relaxed) {
        tracker.terminate_all();
        let _ = child.wait();
        tracker.unregister(pid);
        return Ok(());
    }

    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stderr_handle = if let Some(stderr) = child.stderr.take() {
        let tx = tx.clone();
        Some(thread::spawn(move || {
            read_progress(stderr, tx, stderr_tx, run_id, start_offset)
        }))
    } else {
        None
    };

    let (frame_count, receiver_closed) = match child.stdout.take() {
        Some(stdout) => read_frames(stdout, frame_tx, run_id, start_offset),
        None => (0, false),
    };

    if receiver_closed || cancel_flag.load(Ordering::Relaxed) {
        tracker.terminate_all();
        let _ = child.wait();
        tracker.unregister(pid);
        crate::log_debug!(
            Stream,
            "ffmpegを停止しました（受信終了またはキャンセル）: フレーム数={frame_count}, 受信側終了={receiver_closed}"
        );
        return Ok(());
    }

    let wait_result = child.wait();
    tracker.unregister(pid);
    let status = wait_result
        .map_err(|err| FfmpegRunError::Other(format!("ffmpegの終了待ちに失敗しました: {err}")))?;
    if let Some(handle) = stderr_handle {
        let _ = handle.join();
    }
    let stderr_tail = collect_stderr_tail(stderr_rx);
    crate::log_debug!(
        Stream,
        "ffmpegが終了しました: {status}, フレーム数={frame_count}"
    );
    if !stderr_tail.is_empty() {
        crate::log_warn!(Stream, "ffmpegの標準エラー出力（末尾）: {stderr_tail}");
    }
    if !status.success() {
        if include_audio && stderr_tail.contains("does not contain any stream") {
            return Err(FfmpegRunError::MissingAudioOutput);
        }
        let detail = if stderr_tail.is_empty() {
            status.to_string()
        } else {
            format!("{status}: {stderr_tail}")
        };
        return Err(FfmpegRunError::Other(format!(
            "ffmpegが異常終了しました: {detail}"
        )));
    }
    if frame_count == 0 {
        let detail = if stderr_tail.is_empty() {
            "詳細なし".to_string()
        } else {
            stderr_tail
        };
        return Err(FfmpegRunError::Other(format!(
            "ffmpegから映像フレームを取得できませんでした: {detail}"
        )));
    }
    Ok(())
}

// プレビュー用 ffmpeg コマンドを組み立てる。
fn build_ffmpeg_command(
    ffmpeg: &Path,
    urls: &[String],
    start_offset: f64,
    include_audio: bool,
) -> Command {
    let video_filter = format!(
        "fps=30,scale={w}:{h}:force_original_aspect_ratio=decrease,\
         pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black",
        w = PREVIEW_WIDTH,
        h = PREVIEW_HEIGHT,
    );
    let offset = format!("{start_offset:.3}");

    let mut cmd = hidden_command(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-stats")
        .arg("-stats_period")
        .arg("0.1");

    // 解決済みURLはffmpegのHTTPクライアントで直接入力する。
    for url in urls {
        // AudioToolbox が再生速度を律速しない無音再生では入力側を実時間に制限する。
        if !include_audio {
            cmd.arg("-re");
        }
        if url.starts_with("http://") || url.starts_with("https://") {
            cmd.arg("-reconnect")
                .arg("1")
                .arg("-reconnect_streamed")
                .arg("1")
                .arg("-reconnect_delay_max")
                .arg("5")
                .arg("-user_agent");
            if is_animethemes_url(url) {
                cmd.arg(ANIMETHEMES_USER_AGENT)
                    .arg("-referer")
                    .arg("https://animethemes.moe/");
            } else {
                cmd.arg(YOUTUBE_USER_AGENT)
                    .arg("-referer")
                    .arg("https://www.youtube.com/")
                    .arg("-headers")
                    .arg(YOUTUBE_INPUT_HEADERS);
            }
        }
        cmd.arg("-ss").arg(&offset).arg("-i").arg(url);
    }

    // 音声は2入力構成なら2番目（index 1）、単一入力なら index 0 から取る。
    let audio_input = if urls.len() >= 2 { "1:a?" } else { "0:a?" };

    cmd.arg("-map")
        .arg("0:v?")
        .arg("-vf")
        .arg(&video_filter)
        .arg("-pix_fmt")
        .arg("rgba")
        .arg("-f")
        .arg("rawvideo")
        .arg("pipe:1");
    if include_audio {
        cmd.arg("-map")
            .arg(audio_input)
            .arg("-f")
            .arg("audiotoolbox")
            .arg("-audio_device_index")
            .arg("-1")
            .arg("vjstream_audio");
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

// ffmpeg の標準出力から固定サイズのRGBAフレームを読み出し、PTSを付けて送出する。
fn read_frames<R: Read>(
    reader: R,
    frame_tx: &mpsc::SyncSender<StreamFrame>,
    run_id: u64,
    start_offset: f64,
) -> (u64, bool) {
    let mut reader = std::io::BufReader::new(reader);
    let mut buf = vec![0u8; FRAME_BYTES];
    let mut index: u64 = 0;
    let mut receiver_closed = false;
    while let Ok(()) = reader.read_exact(&mut buf) {
        let frame = StreamFrame {
            run_id,
            pts: start_offset + index as f64 / PREVIEW_FPS,
            size: [PREVIEW_WIDTH, PREVIEW_HEIGHT],
            rgba: buf.clone(),
        };
        match frame_tx.try_send(frame) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
            Err(mpsc::TrySendError::Disconnected(_)) => {
                receiver_closed = true;
                break;
            }
        }
        index += 1;
    }
    (index, receiver_closed)
}

// ffmpeg の stderr を解析し、再生位置(time=)を Position、その他をログへ送る。
fn read_progress<R: Read>(
    reader: R,
    tx: mpsc::Sender<StreamEvent>,
    stderr_tx: mpsc::Sender<String>,
    run_id: u64,
    start_offset: f64,
) {
    let mut reader = std::io::BufReader::new(reader);
    let mut buf = [0u8; 4096];
    let mut segment = Vec::new();
    loop {
        let read = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        for &byte in &buf[..read] {
            // ffmpeg の進捗は \r 区切りのため改行・復帰の双方で分割する。
            if byte == b'\n' || byte == b'\r' {
                flush_progress_segment(&mut segment, &tx, &stderr_tx, run_id, start_offset);
            } else {
                segment.push(byte);
            }
        }
    }
    flush_progress_segment(&mut segment, &tx, &stderr_tx, run_id, start_offset);
}

fn flush_progress_segment(
    segment: &mut Vec<u8>,
    tx: &mpsc::Sender<StreamEvent>,
    stderr_tx: &mpsc::Sender<String>,
    run_id: u64,
    start_offset: f64,
) {
    if segment.is_empty() {
        return;
    }
    let text = String::from_utf8_lossy(segment).trim().to_string();
    segment.clear();
    if text.is_empty() {
        return;
    }

    if let Some(secs) = parse_ffmpeg_time(&text) {
        let _ = tx.send(StreamEvent::Position {
            run_id,
            secs: start_offset + secs,
        });
    } else {
        let sanitized = sanitize_log_text(&text);
        crate::log_warn!(Stream, "ffmpegの標準エラー出力: {sanitized}");
        let _ = stderr_tx.send(sanitized);
    }
}

fn collect_stderr_tail(rx: mpsc::Receiver<String>) -> String {
    let mut lines = Vec::new();
    while let Ok(line) = rx.try_recv() {
        lines.push(line);
    }
    let joined = lines.join("\n");
    const MAX_LEN: usize = 1200;
    if joined.len() <= MAX_LEN {
        joined
    } else {
        let mut tail = joined
            .chars()
            .rev()
            .take(MAX_LEN)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        tail.insert_str(0, "...");
        tail
    }
}

fn summarize_media_url(raw: &str) -> String {
    let Ok(url) = Url::parse(raw) else {
        return "[media-url]".to_string();
    };
    let host = url.host_str().unwrap_or("unknown-host");
    let mut parts = Vec::new();
    for key in ["itag", "mime", "c", "dur", "clen"] {
        if let Some((_, value)) = url.query_pairs().find(|(name, _)| name == key) {
            parts.push(format!("{key}={value}"));
        }
    }
    if parts.is_empty() {
        host.to_string()
    } else {
        format!("{host}?{}", parts.join("&"))
    }
}

fn sanitize_log_text(text: &str) -> String {
    text.split_whitespace()
        .map(|token| {
            if token.starts_with("http://") || token.starts_with("https://") {
                summarize_media_url(token)
            } else {
                token.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ffmpeg stats 行から `time=HH:MM:SS.xx` を秒に変換する。
fn parse_ffmpeg_time(line: &str) -> Option<f64> {
    let idx = line.find("time=")?;
    let token = line[idx + 5..].split_whitespace().next()?;
    let mut parts = token.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

// yt-dlp が同梱 deno を見つけられるよう bin を PATH 先頭へ追加する。
fn apply_bin_path(command: &mut Command) {
    let mut paths = Vec::new();
    let bin = bin_dir();
    if bin.exists() {
        paths.push(bin.into_os_string());
    }
    if let Some(current) = std::env::var_os("PATH") {
        paths.push(current);
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        command.env("PATH", joined);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_only_command_is_realtime_and_has_no_audio_device_output() {
        let command =
            build_ffmpeg_command(Path::new("ffmpeg"), &["silent.mp4".to_string()], 0.0, false);
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(args.iter().any(|arg| arg == "-re"));
        assert!(!args.iter().any(|arg| arg == "audiotoolbox"));
        assert!(!args.iter().any(|arg| arg == "vjstream_audio"));
    }

    #[test]
    fn audio_command_keeps_audio_device_output() {
        let command = build_ffmpeg_command(
            Path::new("ffmpeg"),
            &["with-audio.mp4".to_string()],
            0.0,
            true,
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(!args.iter().any(|arg| arg == "-re"));
        assert!(args.iter().any(|arg| arg == "audiotoolbox"));
        assert!(args.iter().any(|arg| arg == "vjstream_audio"));
    }
}
