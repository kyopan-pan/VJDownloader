use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use semver::Version;

use super::package;
use crate::paths::app_update_dir;
use crate::platform::{process::hidden_command, update as platform};

const MODE: &str = "--apply-app-update";
const WORK_PREFIX: &str = "work-";
const STAGE_PREFIX: &str = ".vjdownloader-replacement-";
const READY_ENV: &str = "VJDOWNLOADER_UPDATE_READY_DIR";
const ARMED: &str = "armed";
const ERROR: &str = "helper-error.txt";
const JOURNAL: &str = "update-log.txt";
const AWAITING_UI: &str = "awaiting-ui";
const READY: &str = "ui-ready";
const FINISHED: &str = "finished";
const LAST_SUCCESS: &str = "last-success";
const FAILURE_NOTICE: &str = "failure-notice";
const POLL: Duration = Duration::from_millis(100);
const PREFLIGHT_LIMIT: Duration = Duration::from_secs(120);
const EXIT_LIMIT: Duration = Duration::from_secs(30);
const READY_LIMIT: Duration = Duration::from_secs(60);

static SESSION: OnceLock<Result<File, String>> = OnceLock::new();

pub fn run_helper_if_requested() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(MODE)) {
        return;
    }
    if let Some((work, pid, version)) = args
        .next()
        .zip(args.next())
        .zip(args.next())
        .filter(|_| args.next().is_none())
        .map(|((a, b), c)| (a, b, c))
        && let Ok(work) = checked_work(Path::new(&work))
        && let Ok(exe) = fs::canonicalize(std::env::current_exe().unwrap_or_default())
        && exe == helper_path(&work)
    {
        let result = (|| {
            let pid = pid
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or("親プロセスの指定が無効です。")?;
            let version =
                package::update_version(version.to_str().ok_or("更新バージョンが無効です。")?)?;
            helper(&work, pid, &version)
        })();
        match result {
            Ok(()) => process::exit(0),
            Err(err) => {
                let _ = fs::write(work.join(ERROR), &err);
                eprintln!("{err}");
            }
        }
    }
    process::exit(1);
}

pub fn register_instance() {
    SESSION.get_or_init(|| {
        let dir = app_update_dir();
        fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        // 起動が入れ替えと重ならないよう、補助プロセスの交換許可を待つ。
        let admission = open_lock(&dir.join("admission.lock")).map_err(|err| err.to_string())?;
        admission.lock_shared().map_err(|err| err.to_string())?;
        let instances = open_lock(&dir.join("instances.lock")).map_err(|err| err.to_string())?;
        instances.lock_shared().map_err(|err| err.to_string())?;
        Ok(instances)
    });
}

pub fn session_available() -> Result<(), String> {
    session().map(|_| ())
}

fn session() -> Result<&'static File, String> {
    SESSION
        .get()
        .and_then(|result| result.as_ref().ok())
        .ok_or_else(|| {
            "更新の起動ロックを作成できません。設定フォルダの権限を確認してください。".into()
        })
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

pub struct Work {
    path: PathBuf,
    lease: Option<File>,
    committed: AtomicBool,
}

impl Work {
    pub fn new() -> Result<Self, String> {
        let root = app_update_dir();
        fs::create_dir_all(&root).map_err(io_error)?;
        let admission = open_lock(&root.join("admission.lock")).map_err(io_error)?;
        admission.try_lock_shared().map_err(io_error)?;
        let dir = tempfile::Builder::new()
            .prefix(WORK_PREFIX)
            .tempdir_in(root)
            .map_err(io_error)?;
        let lease = open_lock(&dir.path().join("download.lock")).map_err(io_error)?;
        lease.lock().map_err(io_error)?;
        Ok(Self {
            path: dir.keep(),
            lease: Some(lease),
            committed: AtomicBool::new(false),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn discard(&self) {
        if !self.committed.load(Ordering::Acquire) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        drop(self.lease.take());
        self.discard();
    }
}

fn checked_work(path: &Path) -> io::Result<PathBuf> {
    let resolved = fs::canonicalize(path)?;
    if resolved.parent() != Some(fs::canonicalize(app_update_dir())?.as_path())
        || !work_name(&resolved)
    {
        return Err(io::Error::other("更新用の作業パスが無効です"));
    }
    Ok(resolved)
}

fn work_name(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with(WORK_PREFIX))
}

fn helper_path(work: &Path) -> PathBuf {
    work.join(crate::paths::executable_name("update-helper"))
}

struct HelperChild(Option<Child>);

impl Drop for HelperChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            child.stdin.take();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                thread::sleep(POLL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub struct Prepared {
    child: HelperChild,
    work: Arc<Work>,
    exclusive: bool,
}

impl Prepared {
    pub fn commit(mut self) -> Result<(), String> {
        // 事前検証の完了とユーザーによる適用の確定を区別する。通常終了は EOF で伝わる。
        let committed = self
            .child
            .0
            .as_mut()
            .and_then(|child| child.stdin.take())
            .ok_or("更新プロセスに接続できません。")
            .and_then(|mut pipe| {
                pipe.write_all(b"Y")
                    .map_err(|_| "更新プロセスに適用を通知できません。")
            });
        committed?;
        self.work.committed.store(true, Ordering::Release);
        self.child.0.take();
        // 本体終了まで排他ロックを保持してから、更新プロセスに引き継ぐ。
        self.exclusive = false;
        Ok(())
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if self.exclusive
            && let Ok(lock) = session()
        {
            // 補助プロセスが入場ロックを保持している間に共有に戻す。
            let _ = lock.unlock();
            let _ = lock.lock_shared();
        }
    }
}

pub fn prepare(work: Arc<Work>, version: &Version) -> Result<Prepared, String> {
    let lock = session()?;
    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(io_error)?;
    platform::install_target(&exe)?;
    for marker in [ARMED, ERROR] {
        match fs::remove_file(work.path().join(marker)) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_error(err)),
        }
    }
    let helper = helper_path(work.path());
    let _ = fs::remove_file(&helper);
    fs::copy(&exe, &helper).map_err(io_error)?;
    let mut child = HelperChild(Some(
        hidden_command(&helper)
            .arg(MODE)
            .arg(work.path())
            .arg(process::id().to_string())
            .arg(version.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("更新プロセスを起動できません（{err}）。"))?,
    ));
    let deadline = Instant::now() + PREFLIGHT_LIMIT;
    loop {
        if child
            .0
            .as_mut()
            .expect("起動済み")
            .try_wait()
            .map_err(io_error)?
            .is_some()
        {
            return Err(fs::read_to_string(work.path().join(ERROR))
                .unwrap_or_else(|_| "更新プロセスが途中で終了しました。".into()));
        }
        if work.path().join(ARMED).is_file() && !work.path().join(ERROR).is_file() {
            break;
        }
        if Instant::now() >= deadline {
            return Err("更新の事前確認が時間内に完了しませんでした。再試行してください。".into());
        }
        thread::sleep(POLL);
    }
    // 入場ロックは helper が保持しているため、この間に別のインスタンスが入れない。
    lock.unlock().map_err(io_error)?;
    if let Err(err) = lock.try_lock() {
        lock.lock_shared().map_err(io_error)?;
        return Err(match err {
            fs::TryLockError::WouldBlock => {
                "別の VJDownloader が起動中です。すべて閉じて再試行してください。".into()
            }
            fs::TryLockError::Error(err) => io_error(err),
        });
    }
    Ok(Prepared {
        child,
        work,
        exclusive: true,
    })
}

fn helper(work: &Path, pid: u32, version: &Version) -> Result<(), String> {
    let parent_exe = platform::parent_exe(pid).map_err(io_error)?;
    let target = platform::install_target(&parent_exe)?;
    let install_dir = if platform::ATOMIC_INSTALL {
        target.parent().ok_or("アプリの親フォルダが不明です。")?
    } else {
        &target
    };
    let admission = open_lock(&app_update_dir().join("admission.lock")).map_err(io_error)?;
    let instances = open_lock(&app_update_dir().join("instances.lock")).map_err(io_error)?;
    let _lease = open_lock(&work.join("helper.lock")).map_err(io_error)?;
    _lease.try_lock().map_err(io_error)?;

    // 検証したバイト列そのものを展開し、ダウンロード先と同じボリュームには依存しない。
    let key = package::available()?;
    let (zip, offset) = package::verify(version, work, &key)?;
    let staged = tempfile::Builder::new()
        .prefix(STAGE_PREFIX)
        .tempdir_in(install_dir)
        .map_err(|err| {
            format!(
                "更新先のフォルダに書き込めません（{err}）。書き込み可能な場所へ移動してください。"
            )
        })?;
    package::extract(&zip[offset..], staged.path())?;
    drop(zip);
    platform::prepare_backup(&target, staged.path()).map_err(io_error)?;

    admission
        .try_lock()
        .map_err(|err| format!("ほかの起動または更新を待って再試行してください（{err}）。"))?;
    write_record(&work.join(ARMED), "準備完了")?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut commit = [0];
        let approved = io::stdin().read_exact(&mut commit).is_ok() && commit == *b"Y";
        let _ = tx.send(approved);
    });
    if rx.recv_timeout(EXIT_LIMIT) != Ok(true) {
        return Ok(());
    }
    wait_for_exclusive(&instances).map_err(|err| {
        let msg = format!("旧版の終了を確認できませんでした（{err}）。更新は適用されていません。");
        let _ = append_log(work, &msg);
        msg
    })?;

    let backup = platform::backup_path(staged.path());
    append_log(
        work,
        &format!(
            "更新先 {}
旧版の退避場所 {}
更新バージョン {version}
交換を開始します",
            target.display(),
            backup.display(),
        ),
    )?;
    let staged = staged.keep();
    if let Err(err) = platform::install(&target, &staged) {
        let message = format!("新版への交換に失敗しました（{err}）。");
        if platform::ATOMIC_INSTALL {
            finish_failure(work, &staged, &message);
            admission.unlock().map_err(io_error)?;
            instances.unlock().map_err(io_error)?;
            launch(&parent_exe, None).map_err(io_error)?;
            return Ok(());
        }
        return rollback(
            work,
            &parent_exe,
            &target,
            &staged,
            &admission,
            &instances,
            &message,
        );
    }

    let launch_result = (|| {
        append_log(work, "新版を起動します")?;
        write_record(&work.join(AWAITING_UI), &version.to_string())?;
        instances.unlock().map_err(io_error)?;
        admission.unlock().map_err(io_error)?;
        launch(&parent_exe, Some(work)).map_err(io_error)
    })();
    let failure = match launch_result {
        Ok(mut new_app) => match wait_for_ui(work, &mut new_app) {
            Ok(true) => {
                fs::remove_dir_all(&staged).map_err(io_error)?;
                append_log(work, "新版の初回描画を確認しました")?;
                write_record(&work.join(FINISHED), "完了")?;
                let _ = fs::write(app_update_dir().join(LAST_SUCCESS), version.to_string());
                return Ok(());
            }
            Ok(false) => "新版が初回描画の前に終了しました。".to_owned(),
            Err(err) => {
                let message = format!(
                    "新版の準備完了を確認できませんでした（{err}）。新版を終了してから退避物を使って復旧してください。"
                );
                append_log(work, &message)?;
                return Err(message);
            }
        },
        Err(err) => format!("新版を起動できませんでした（{err}）。"),
    };
    // 起動試行の経路によっては、まだ排他状態の可能性がある。
    let _ = instances.unlock();
    let _ = admission.unlock();
    if let Err(err) = admission
        .try_lock()
        .map_err(io_error)
        .and_then(|()| wait_for_exclusive(&instances).map_err(io_error))
    {
        let message =
            format!("{failure} 別のプロセスが起動中のため退避物を保持しました（{err}）。");
        let _ = append_log(work, &message);
        return Err(message);
    }
    rollback(
        work,
        &parent_exe,
        &target,
        &staged,
        &admission,
        &instances,
        &failure,
    )
}

fn wait_for_exclusive(file: &File) -> io::Result<()> {
    let deadline = Instant::now() + EXIT_LIMIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => thread::sleep(POLL),
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

fn wait_for_ui(work: &Path, child: &mut Child) -> io::Result<bool> {
    let deadline = Instant::now() + READY_LIMIT;
    loop {
        if work.join(READY).is_file() {
            return Ok(true);
        }
        if child.try_wait()?.is_some() {
            return Ok(false);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "新版のプロセスは稼働中です",
            ));
        }
        thread::sleep(POLL);
    }
}

fn launch(exe: &Path, report: Option<&Path>) -> io::Result<Child> {
    let mut command = hidden_command(exe);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(path) = report {
        command.env(READY_ENV, path);
    } else {
        command.env_remove(READY_ENV);
    }
    command.spawn()
}

fn rollback(
    work: &Path,
    exe: &Path,
    target: &Path,
    staged: &Path,
    admission: &File,
    instances: &File,
    reason: &str,
) -> Result<(), String> {
    let _ = append_log(work, reason);
    if let Err(err) = platform::restore(target, staged) {
        let msg = format!("旧版を復元できませんでした（{err}）。退避物を保持しました。");
        let _ = append_log(work, &msg);
        return Err(msg);
    }
    finish_failure(work, staged, &format!("{reason} 旧版を復元しました。"));
    instances.unlock().map_err(io_error)?;
    admission.unlock().map_err(io_error)?;
    launch(exe, None).map_err(|err| {
        format!("復元した旧版を起動できませんでした（{err}）。手動で起動してください。")
    })?;
    Ok(())
}

fn finish_failure(work: &Path, staged: &Path, reason: &str) {
    let _ = fs::remove_dir_all(staged);
    let _ = write_record(&work.join(FAILURE_NOTICE), reason);
    let _ = append_log(work, reason);
}

pub fn startup_notice() -> Option<String> {
    let root = app_update_dir();
    let admission = open_lock(&root.join("admission.lock")).ok()?;
    let can_clean = admission.try_lock().is_ok();
    let latest_success = fs::metadata(root.join(LAST_SUCCESS))
        .and_then(|meta| meta.modified())
        .ok();
    let entries = fs::read_dir(root).ok()?;
    let mut recent = None;
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) || !work_name(&entry.path()) {
            continue;
        }
        let work = entry.path();
        let journal = work.join(JOURNAL);
        let failure_file = work.join(FAILURE_NOTICE);
        let finished = work.join(FINISHED).is_file();
        let can_read = if can_clean {
            if let (Ok(download), Ok(helper)) = (
                open_lock(&work.join("download.lock")),
                open_lock(&work.join("helper.lock")),
            ) {
                if download.try_lock().is_ok() && helper.try_lock().is_ok() {
                    if !journal.is_file() || finished {
                        drop(download);
                        drop(helper);
                        let _ = fs::remove_dir_all(work);
                        continue;
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if !finished && (can_read || failure_file.is_file()) && journal.is_file() {
            let updated = fs::metadata(&journal).and_then(|meta| meta.modified()).ok();
            if updated >= latest_success
                && recent
                    .as_ref()
                    .is_none_or(|(latest, _, _)| updated > *latest)
            {
                let reason = fs::read_to_string(failure_file).ok().or_else(|| {
                    fs::read_to_string(&journal)
                        .ok()
                        .and_then(|log| log.lines().last().map(str::to_owned))
                });
                recent = Some((updated, journal, reason));
            }
        }
    }
    recent.map(|(_, journal, reason)| {
        format!(
            "{} 更新ログと退避先の記録 {}。必要に応じて公式の配布物から手動で復旧してください。",
            reason
                .as_deref()
                .unwrap_or("前回の更新の結果を確認してください。"),
            journal.display(),
        )
    })
}

pub fn signal_ready() {
    let Some(work) = std::env::var_os(READY_ENV) else {
        return;
    };
    let Ok(work) = checked_work(Path::new(&work)) else {
        return;
    };
    if fs::read_to_string(work.join(AWAITING_UI)).is_ok_and(|version| version == package::CURRENT) {
        let _ = write_record(&work.join(READY), package::CURRENT);
    }
}

fn write_record(path: &Path, text: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(io_error)?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(io_error)
}

fn append_log(work: &Path, text: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(work.join(JOURNAL))
        .map_err(io_error)?;
    writeln!(file, "{text}")
        .and_then(|()| file.sync_all())
        .map_err(io_error)
}

fn io_error(err: impl std::fmt::Display) -> String {
    format!("更新を適用できません（{err}）。")
}
