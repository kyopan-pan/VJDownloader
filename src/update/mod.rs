mod install;
mod package;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use eframe::egui;

use self::install::{Prepared, Work};
use self::package::Release;

pub use install::{register_instance, run_helper_if_requested, signal_ready};
pub const CURRENT: &str = package::CURRENT;

static ACTIVITY: Mutex<Activity> = Mutex::new(Activity {
    counts: [0; 4],
    applying: false,
});

struct Activity {
    counts: [usize; 4],
    applying: bool,
}

#[derive(Clone, Copy)]
pub enum Job {
    Download,
    Convert,
    Stream,
    Tools,
}

pub struct JobGuard(Job);

impl Drop for JobGuard {
    fn drop(&mut self) {
        ACTIVITY
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .counts[self.0 as usize] -= 1;
    }
}

impl Job {
    pub fn start(self) -> Option<JobGuard> {
        let mut activity = ACTIVITY.lock().unwrap_or_else(|err| err.into_inner());
        if activity.applying {
            return None;
        }
        activity.counts[self as usize] += 1;
        Some(JobGuard(self))
    }
}

struct ApplyGuard;

impl Drop for ApplyGuard {
    fn drop(&mut self) {
        ACTIVITY
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .applying = false;
    }
}

fn activity_reason(activity: &Activity) -> Option<&'static str> {
    [
        "動画のダウンロードが終了すると再起動できます。",
        "MP4 変換が終了すると再起動できます。",
        "ストリーム再生・送出を停止すると再起動できます。",
        "外部ツールのセットアップ・更新が終了すると再起動できます。",
    ]
    .into_iter()
    .zip(activity.counts)
    .find_map(|(reason, count)| (count > 0).then_some(reason))
}

fn lock_apply() -> Result<ApplyGuard, &'static str> {
    let mut activity = ACTIVITY.lock().unwrap_or_else(|err| err.into_inner());
    if activity.applying {
        return Err("更新の再起動を準備しています。");
    }
    if let Some(reason) = activity_reason(&activity) {
        return Err(reason);
    }
    activity.applying = true;
    Ok(ApplyGuard)
}

pub fn applying() -> bool {
    ACTIVITY
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .applying
}

#[derive(Clone, Copy)]
pub enum Action {
    Check,
    Download,
    Cancel,
    Later,
    ShowReady,
    Apply,
}

#[derive(Clone)]
pub enum View {
    Idle,
    Checking,
    Current,
    Available(Release),
    Downloading {
        size: u64,
        received: u64,
        validating: bool,
        cancelled: bool,
    },
    Ready {
        version: String,
        later: bool,
        error: Option<String>,
    },
    Applying,
    Failed(String),
    Unavailable(String),
}

struct DownloadStatus {
    received: AtomicU64,
    validating: AtomicBool,
    cancelled: AtomicBool,
    repaint_bucket: AtomicU8,
}

enum State {
    Idle,
    Checking(mpsc::Receiver<Result<Option<Release>, String>>),
    Current,
    Available(Release),
    Downloading {
        release: Release,
        work: Arc<Work>,
        status: Arc<DownloadStatus>,
        result: mpsc::Receiver<Result<(), String>>,
    },
    Ready {
        release: Release,
        work: Arc<Work>,
        later: bool,
        error: Option<String>,
    },
    Applying {
        release: Release,
        work: Arc<Work>,
        result: mpsc::Receiver<Result<Prepared, String>>,
        guard: ApplyGuard,
    },
    Closing {
        _guard: ApplyGuard,
    },
    Failed(String),
    Unavailable(String),
}

pub struct Updater {
    state: State,
    pub notice: Option<String>,
}

impl Updater {
    pub fn new(auto_check: bool, ctx: &egui::Context) -> Self {
        let availability = package::available().and_then(|_| install::session_available());
        let mut updater = Self {
            state: availability.err().map_or(State::Idle, State::Unavailable),
            notice: install::startup_notice(),
        };
        if auto_check {
            updater.request(Action::Check, None, ctx);
        }
        updater
    }

    pub fn has_update(&self) -> bool {
        matches!(self.state, State::Available(_) | State::Ready { .. })
    }

    pub fn blocker(&self, streaming: bool) -> Option<&'static str> {
        if streaming {
            return Some("ストリーム再生・送出を停止すると再起動できます。");
        }
        activity_reason(&ACTIVITY.lock().unwrap_or_else(|err| err.into_inner()))
    }

    pub fn view(&self) -> View {
        match &self.state {
            State::Idle => View::Idle,
            State::Checking(_) => View::Checking,
            State::Current => View::Current,
            State::Available(release) => View::Available(release.clone()),
            State::Downloading {
                release, status, ..
            } => View::Downloading {
                size: release.size,
                received: status.received.load(Ordering::Relaxed),
                validating: status.validating.load(Ordering::Relaxed),
                cancelled: status.cancelled.load(Ordering::Relaxed),
            },
            State::Ready {
                release,
                later,
                error,
                ..
            } => View::Ready {
                version: release.version.to_string(),
                later: *later,
                error: error.clone(),
            },
            State::Applying { .. } | State::Closing { .. } => View::Applying,
            State::Failed(err) => View::Failed(err.clone()),
            State::Unavailable(err) => View::Unavailable(err.clone()),
        }
    }

    pub fn request(&mut self, action: Action, blocker: Option<&str>, ctx: &egui::Context) {
        match (action, &mut self.state) {
            (
                Action::Check,
                State::Idle | State::Current | State::Failed(_) | State::Available(_),
            ) => {
                self.state = State::Checking(worker(ctx, package::check));
            }
            (Action::Download, State::Available(release)) => {
                let work = match Work::new() {
                    Ok(work) => Arc::new(work),
                    Err(err) => {
                        self.state = State::Failed(err);
                        repaint_update(ctx);
                        return;
                    }
                };
                let status = Arc::new(DownloadStatus {
                    received: AtomicU64::new(0),
                    validating: AtomicBool::new(false),
                    cancelled: AtomicBool::new(false),
                    repaint_bucket: AtomicU8::new(0),
                });
                let release = release.clone();
                let task_status = Arc::clone(&status);
                let task_release = release.clone();
                let task_work = Arc::clone(&work);
                let repaint = ctx.clone();
                let result = worker(ctx, move || {
                    package::download(
                        &task_release,
                        task_work.path(),
                        &task_status.cancelled,
                        |received| {
                            task_status.received.store(received, Ordering::Relaxed);
                            let percent = (received * 100 / task_release.size) as u8;
                            if task_status.repaint_bucket.swap(percent, Ordering::Relaxed)
                                != percent
                            {
                                repaint_update(&repaint);
                            }
                        },
                        || {
                            task_status.validating.store(true, Ordering::Relaxed);
                            repaint_update(&repaint);
                        },
                    )
                });
                self.state = State::Downloading {
                    release,
                    work,
                    status,
                    result,
                };
            }
            (Action::Cancel, State::Downloading { status, .. }) => {
                status.cancelled.store(true, Ordering::Relaxed);
            }
            (Action::Later | Action::ShowReady, State::Ready { later, .. }) => {
                *later = matches!(action, Action::Later);
            }
            (
                Action::Apply,
                State::Ready {
                    release,
                    work,
                    error,
                    later: false,
                },
            ) => {
                let permission = blocker.map_or_else(lock_apply, |_| {
                    Err("作業の終了を待ってから再起動してください。")
                });
                match permission {
                    Ok(guard) => {
                        let apply_work = Arc::clone(work);
                        let version = release.version.clone();
                        let result = worker(ctx, move || install::prepare(apply_work, &version));
                        self.state = State::Applying {
                            release: release.clone(),
                            work: Arc::clone(work),
                            result,
                            guard,
                        };
                    }
                    Err(reason) => *error = Some(blocker.unwrap_or(reason).into()),
                }
            }
            _ => {}
        }
        repaint_update(ctx);
    }

    pub fn poll(
        &mut self,
        ctx: &egui::Context,
        closing: bool,
        has_unsaved_settings: impl FnOnce() -> bool,
    ) {
        let mut should_close = false;
        let next = match &self.state {
            State::Checking(result) => receive(result).map(|result| match result {
                Ok(Some(release)) => State::Available(release),
                Ok(None) => State::Current,
                Err(err) => State::Failed(err),
            }),
            State::Downloading {
                release,
                work,
                status,
                result,
            } => receive(result).map(|result| {
                if status.cancelled.load(Ordering::Relaxed) {
                    return State::Available(release.clone());
                }
                match result {
                    Ok(()) => State::Ready {
                        release: release.clone(),
                        work: Arc::clone(work),
                        later: false,
                        error: None,
                    },
                    Err(err) => State::Failed(err),
                }
            }),
            State::Applying {
                release,
                work,
                result,
                ..
            } if !closing => {
                if let Some(result) = receive(result) {
                    let committed = result.and_then(|prepared| {
                        if has_unsaved_settings() {
                            return Err("再起動する前に設定を保存してください。".into());
                        }
                        prepared.commit()
                    });
                    match committed {
                        Ok(()) => {
                            let previous = std::mem::replace(&mut self.state, State::Idle);
                            if let State::Applying { guard, .. } = previous {
                                should_close = true;
                                Some(State::Closing { _guard: guard })
                            } else {
                                unreachable!("適用時は再起動ロックが必要");
                            }
                        }
                        Err(err) => Some(State::Ready {
                            release: release.clone(),
                            work: Arc::clone(work),
                            later: false,
                            error: Some(err),
                        }),
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(state) = next {
            self.state = state;
            repaint_update(ctx);
        }
        if closing {
            self.cancel_download();
        }
        if should_close {
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
        }
    }

    fn cancel_download(&self) {
        if let State::Downloading { status, work, .. } = &self.state {
            status.cancelled.store(true, Ordering::Relaxed);
            work.discard();
        }
    }
}

impl Drop for Updater {
    fn drop(&mut self) {
        self.cancel_download();
    }
}

fn worker<T: Send + 'static>(
    ctx: &egui::Context,
    job: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> mpsc::Receiver<Result<T, String>> {
    let ctx = ctx.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = job();
        let _ = tx.send(result);
        repaint_update(&ctx);
    });
    rx
}

fn receive<T>(result: &mpsc::Receiver<Result<T, String>>) -> Option<Result<T, String>> {
    match result.try_recv() {
        Ok(result) => Some(result),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err(
            "更新処理が途中で終了しました。再試行してください。".into(),
        )),
    }
}

fn repaint_update(ctx: &egui::Context) {
    ctx.request_repaint_of(egui::ViewportId::ROOT);
    ctx.request_repaint_of(crate::settings::ui::settings_viewport_id());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_and_application_restart_are_mutually_exclusive() {
        let jobs = [Job::Download, Job::Convert, Job::Stream, Job::Tools];
        for job in jobs {
            let activity = job.start().unwrap();
            assert!(lock_apply().is_err());
            drop(activity);
        }
        let restart = lock_apply().unwrap();
        assert!(lock_apply().is_err());
        for job in jobs {
            assert!(job.start().is_none());
        }
        drop(restart);
        assert!(Job::Download.start().is_some());
    }
}
