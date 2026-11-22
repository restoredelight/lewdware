use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Local, Utc};
use futures_channel::oneshot;
use futures_lite::FutureExt;
use futures_lite::io::BufReader;
use shared::ipc::control::{
    ExitClassification, ExitInfo, Request, Response, ScheduleStatus, SessionKind, SessionState,
    SessionSummary, StatusInfo,
};
use shared::ipc::engine::EngineToSupervisor;
use shared::ipc::{RecvHalf, SendHalf};
use shared::sync::watch;
use uuid::Uuid;

use crate::schedule::{StartRequest, StopReason};
use crate::session::{self, SessionCommand, SessionExit};
use crate::state::LastStop;
use crate::tray::{TrayAction, TrayContents, TrayItem, TrayUpdater, TrayView};
use crate::{backoff, engine, schedule, wallpaper};
use shared::schedule::SessionOverrides;

/// Lead time for the grace notification before a scheduled start (`design/scheduling.md`: "a few
/// seconds' desktop notification ... with a cancel action").
///
/// Under the rate model this is the *whole* warning: a firing does not exist until the tick it
/// happens in, so there is no earlier boundary to count back from the way v1 did. That is the
/// feature working as intended -- a deliberate leak at the moment of firing, which costs no
/// surprise, rather than an advance announcement, which would cost all of it.
const GRACE_LEAD: Duration = Duration::from_secs(10);

/// How long to stay resident with no active episode before self-terminating (scheduling.md:
/// "with no schedule enabled, the supervisor self-terminates when its last session ends" -- with
/// no schedule concept built yet, that's unconditionally true).
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

pub enum ControlMessage {
    Request {
        req: Request,
        respond_to: oneshot::Sender<Response>,
    },
    StopKeyPressed,
    StopShortcutChanged(shared::ipc::control::StopShortcutStatus),
    /// A tray menu item was clicked. One variant for every item, rather than v1's single
    /// "the menu was clicked" -- see `tray.rs` on why the id lookup matters.
    TrayAction {
        action: TrayAction,
    },
    SessionExited {
        seq: u64,
        exit: SessionExit,
    },
    EngineConnected {
        seq: u64,
        /// The reader the handshake used, buffered bytes and all: the engine may already have
        /// sent more after its `Hello`.
        reader: BufReader<RecvHalf>,
        send: SendHalf,
    },
    EngineReported {
        seq: u64,
        report: EngineToSupervisor,
    },
    BackoffElapsed {
        seq: u64,
    },
    IdleTimeout {
        seq: Option<u64>,
    },
    /// The schedule engine asked to be woken: a range edge, a quiet-hours edge, the end of a
    /// cooldown, or simply the next tick while a range is open. `generation` guards against a
    /// stale wakeup from a timer since superseded by a fresher evaluation (a config reload, ...).
    ScheduleWake {
        generation: u64,
    },
    /// The grace-notification lead time elapsed without an explicit Cancel: start the session the
    /// firing tick already decided on.
    GraceElapsed {
        generation: u64,
    },
    /// The grace notification's Cancel action was clicked -- drop this one firing.
    GraceCancelled {
        generation: u64,
    },
    /// We are being stopped from outside -- a logout, a shutdown, or somebody pressing Ctrl-C.
    /// `shutdown.rs` says which, and the whole point of routing it through here is to get it
    /// written down before the process leaves.
    Stopping {
        stop: LastStop,
    },
    /// A status subscriber (an open config app) connected or went away. The supervisor stays
    /// while any is connected, though idle: the app shows what it reports, such as the stop
    /// shortcut's state.
    StatusSubscribed,
    StatusUnsubscribed,
    /// macOS: Input Monitoring was granted while the stop shortcut waited for it. It only applies
    /// to a new process, so this one restarts once idle. See `stop_key.rs`.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    InputMonitoringGranted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    /// Nothing has asked this episode to stop -- an exit right now would be a real crash.
    None,
    /// An explicit `StopSession`/`RestartSession` asked this episode to end.
    Stopping,
    /// The global stop shortcut asked this episode to end immediately, so it is reported as
    /// `Killed` rather than `Graceful`.
    StoppingImmediately,
}

enum Phase {
    Starting,
    Running,
    RestartPending { retry_at: Instant },
    GaveUp,
}

/// Everything one spawn needs. A struct rather than a row of positional parameters: most call
/// sites care about two of these fields and inherit the rest, which reads far better as
/// `..Default::default()` than as five `None`s in a row.
struct SpawnSpec {
    kind: SessionKind,
    mode_path: Option<PathBuf>,
    dev: bool,
    dev_stream_id: Option<Uuid>,
    attempts: u32,
    rule_id: Option<Uuid>,
    overrides: Option<SessionOverrides>,
}

impl Default for SpawnSpec {
    fn default() -> Self {
        Self {
            kind: SessionKind::Manual,
            mode_path: None,
            dev: false,
            dev_stream_id: None,
            attempts: 0,
            rule_id: None,
            overrides: None,
        }
    }
}

struct Episode {
    pack_path: Option<PathBuf>,
    seq: u64,
    kind: SessionKind,
    /// Which schedule rule opened this session, for a `Scheduled` episode. Kept so accounting and
    /// diagnostics can attribute the result to the firing that produced it.
    rule_id: Option<Uuid>,
    /// Kept so a restart after a crash comes back as the same session the rule asked for, rather
    /// than silently falling back to the global pack and mode.
    overrides: Option<SessionOverrides>,
    mode_path: Option<PathBuf>,
    dev: bool,
    pid: Option<u32>,
    phase: Phase,
    attempts: u32,
    wallpaper_snapshot: shared::wallpaper::Snapshot,
    to_session: async_channel::Sender<SessionCommand>,
    warning: Option<String>,
    last_runtime_error: Option<String>,
    last_exit: Option<ExitInfo>,
    pending_restart: Option<(Option<PathBuf>, bool, Option<Uuid>)>,
    dev_stream_id: Option<Uuid>,
    intent: Intent,
}

impl Episode {
    /// A `GaveUp` episode is kept around only so its status stays visible -- for the purposes of
    /// "is a session running or startable", it's the same as no episode at all.
    fn is_active(&self) -> bool {
        !matches!(self.phase, Phase::GaveUp)
    }

    fn summary(&self) -> SessionSummary {
        SessionSummary {
            kind: self.kind,
            mode_path: self.mode_path.clone(),
            dev: self.dev,
        }
    }

    fn last_error(&self) -> Option<String> {
        self.last_runtime_error
            .clone()
            .or_else(|| self.last_exit.as_ref().and_then(|e| e.error.clone()))
    }
}

pub struct Control {
    default_pack: Option<PathBuf>,
    episode: Option<Episode>,
    next_seq: u64,
    control_tx: async_channel::Sender<ControlMessage>,
    schedule: schedule::ScheduleEngine,
    /// Bumped on every schedule tick -- invalidates any in-flight `ScheduleWake`/`GraceElapsed`/
    /// `GraceCancelled` from a timer armed for an earlier evaluation, the same "stale message"
    /// idiom `episode_seq` uses for backoff/idle timers.
    schedule_generation: u64,
    /// A firing the schedule has already decided on, waiting out its grace notification. While
    /// this is set the schedule does not tick: the transition it would evaluate is already in
    /// flight, and re-ticking would either orphan this start or roll a second one.
    pending_start: Option<StartRequest>,
    /// Push side of `Request::Subscribe`: every handled message re-publishes the current
    /// `StatusInfo` here (deduplicated), and the IPC server streams it to subscribers.
    status_tx: watch::Sender<StatusInfo>,
    dev_log_tx: async_broadcast::Sender<(Uuid, shared::logging::LogRecord)>,
    tray: TrayUpdater,
    stop_shortcut: crate::stop_key::StopShortcut,
    shortcut_status: shared::ipc::control::StopShortcutStatus,
    /// Open status subscriptions. While any is open the supervisor doesn't exit idle.
    status_subscribers: usize,
    /// Restart as soon as no session is running, to apply Input Monitoring.
    restart_when_idle: bool,
    /// A stop signal arrived and its record is written; the process exits as soon as the session
    /// it had to end is gone. Nothing new starts meanwhile.
    exiting: bool,
    /// Replaces the crash-restart backoff delay, so tests can wait it out in real time.
    #[cfg(test)]
    backoff_override: Option<Duration>,
}

impl Control {
    pub fn new(
        control_tx: async_channel::Sender<ControlMessage>,
        initial_schedule: shared::schedule::ScheduleConfig,
        status_tx: watch::Sender<StatusInfo>,
        dev_log_tx: async_broadcast::Sender<(Uuid, shared::logging::LogRecord)>,
        tray: TrayUpdater,
        stop_shortcut: crate::stop_key::StopShortcut,
    ) -> Self {
        Self {
            default_pack: shared::user_config::load_config()
                .ok()
                .and_then(|config| config.pack_path),
            episode: None,
            next_seq: 1,
            control_tx,
            schedule: schedule::ScheduleEngine::new(initial_schedule),
            schedule_generation: 0,
            pending_start: None,
            status_tx,
            dev_log_tx,
            tray,
            stop_shortcut,
            shortcut_status: Default::default(),
            status_subscribers: 0,
            restart_when_idle: false,
            exiting: false,
            #[cfg(test)]
            backoff_override: None,
        }
    }

    pub async fn run(mut self, rx: async_channel::Receiver<ControlMessage>) {
        self.arm_idle_timer(None);
        // A schedule whose range is already open at boot (the autostart-at-login case) must be
        // ticking, not waiting for the next edge.
        self.tick_schedule().await;
        self.publish_status();

        while let Ok(msg) = rx.recv().await {
            self.handle(msg).await;
            if self.restart_when_idle && self.is_idle() {
                self.restart();
            }
            // Every message is a potential state change; `publish_status` dedupes, so
            // over-publishing here is harmless.
            self.publish_status();
        }
    }

    fn publish_status(&mut self) {
        let status = self.status_info();
        self.tray.set(self.tray_view(&status));
        self.status_tx.send_if_modified(|current| {
            if *current == status {
                false
            } else {
                *current = status;
                true
            }
        });
    }

    async fn handle(&mut self, msg: ControlMessage) {
        match msg {
            // Desktop configuration may wait for D-Bus; it must never delay an emergency stop.
            ControlMessage::Request {
                req: Request::SetupStopShortcut,
                respond_to,
            } => {
                if !matches!(
                    &self.shortcut_status,
                    shared::ipc::control::StopShortcutStatus::SetupRequired {
                        can_setup: true,
                        ..
                    }
                ) {
                    let _ = respond_to.send(Response::Error {
                        message: "Desktop shortcut setup is not available".into(),
                    });
                } else {
                    let shortcut = self.stop_shortcut.clone();
                    smol::spawn(async move {
                        let response = match shortcut.setup().await {
                            Ok(()) => Response::Ok,
                            Err(err) => Response::Error {
                                message: err.to_string(),
                            },
                        };
                        let _ = respond_to.send(response);
                    })
                    .detach();
                }
            }
            ControlMessage::Request {
                req: Request::ConfigureStopShortcut,
                respond_to,
            } => {
                if !matches!(
                    &self.shortcut_status,
                    shared::ipc::control::StopShortcutStatus::Registered {
                        can_configure: true,
                        ..
                    }
                ) {
                    let _ = respond_to.send(Response::Error {
                        message: "This desktop can't open its shortcut settings for Lewdware"
                            .into(),
                    });
                } else {
                    let shortcut = self.stop_shortcut.clone();
                    smol::spawn(async move {
                        let response = match shortcut.configure().await {
                            Ok(()) => Response::Ok,
                            Err(err) => Response::Error {
                                message: format!("{err:#}"),
                            },
                        };
                        let _ = respond_to.send(response);
                    })
                    .detach();
                }
            }
            ControlMessage::Request { req, respond_to } => {
                let response = self.handle_request(req).await;
                let _ = respond_to.send(response);
            }
            ControlMessage::StopShortcutChanged(status) => self.shortcut_status = status,
            ControlMessage::StopKeyPressed => self.stop_immediately().await,
            ControlMessage::TrayAction { action } => self.on_tray_action(action).await,
            ControlMessage::SessionExited { seq, exit } => self.on_session_exited(seq, exit).await,
            ControlMessage::EngineConnected { seq, reader, send } => {
                if let Some(episode) = self.active_episode(seq) {
                    let _ = episode
                        .to_session
                        .send(SessionCommand::AttachLink { reader, send })
                        .await;
                }
            }
            ControlMessage::EngineReported { seq, report } => self.on_engine_reported(seq, report),
            ControlMessage::BackoffElapsed { seq } => self.on_backoff_elapsed(seq).await,
            ControlMessage::IdleTimeout { seq } => self.on_idle_timeout(seq),
            ControlMessage::ScheduleWake { generation } => {
                if generation == self.schedule_generation {
                    self.tick_schedule().await;
                }
            }
            ControlMessage::GraceElapsed { generation } => {
                if generation == self.schedule_generation
                    && let Some(start) = self.pending_start.take()
                {
                    self.spawn_scheduled(start).await;
                    self.tick_schedule().await;
                }
            }
            ControlMessage::GraceCancelled { generation } => {
                if generation == self.schedule_generation && self.pending_start.take().is_some() {
                    self.schedule.note_start_cancelled(Local::now());
                    self.tick_schedule().await;
                }
            }
            ControlMessage::Stopping { stop } => self.on_stopping(stop).await,
            ControlMessage::StatusSubscribed => self.status_subscribers += 1,
            ControlMessage::StatusUnsubscribed => {
                self.status_subscribers = self.status_subscribers.saturating_sub(1);
                if self.status_subscribers == 0 {
                    self.arm_idle_timer(self.episode.as_ref().map(|episode| episode.seq));
                }
            }
            ControlMessage::InputMonitoringGranted => {
                self.restart_when_idle = true;
                if !self.is_idle() {
                    self.shortcut_status =
                        shared::ipc::control::StopShortcutStatus::PermissionRequired {
                            message: "Input Monitoring is on. The stop shortcut starts working \
                                      when this session ends."
                                .into(),
                        };
                }
            }
        }
    }

    /// No session running or about to start.
    fn is_idle(&self) -> bool {
        self.pending_start.is_none()
            && self
                .episode
                .as_ref()
                .is_none_or(|episode| !episode.is_active())
    }

    /// Replaces this process with a new supervisor, for permissions that only apply to a new
    /// process. Same executable and arguments, so it runs as the same app; only called idle, so
    /// there's no session to lose.
    fn restart(&mut self) -> ! {
        tracing::info!("restarting to apply Input Monitoring permission");
        self.schedule
            .note_stopping(Local::now(), LastStop::Supervisor);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let error = std::env::current_exe().map(|exe| {
                std::process::Command::new(exe)
                    .args(std::env::args_os().skip(1))
                    .exec()
            });
            tracing::error!("couldn't restart: {error:?}");
        }
        std::process::exit(1);
    }

    fn active_episode(&mut self, seq: u64) -> Option<&mut Episode> {
        self.episode
            .as_mut()
            .filter(|episode| episode.seq == seq && episode.is_active())
    }

    async fn handle_request(&mut self, req: Request) -> Response {
        match req {
            Request::Status => Response::Status(self.status_info()),
            // Handled by the IPC server itself (it owns the connection); reaching here means a
            // buggy client sent it as a one-shot request.
            Request::SubscribeStatus => Response::Error {
                message: "Subscribe is a streaming request".to_string(),
            },
            Request::SubscribeDevLogs { .. } => Response::Error {
                message: "SubscribeDevLogs is a streaming request".to_string(),
            },
            Request::StartSession {
                mode_path,
                dev,
                dev_stream_id,
                replace,
            } => {
                if let Some(episode) = self.episode.as_mut().filter(|e| e.is_active()) {
                    if !replace {
                        return Response::Busy {
                            current: episode.summary(),
                        };
                    }
                    episode.intent = Intent::Stopping;
                    episode.pending_restart = Some((mode_path, dev, dev_stream_id));
                    let _ = episode.to_session.send(SessionCommand::Terminate).await;
                    Response::Ok
                } else {
                    let kind = if dev {
                        SessionKind::Dev
                    } else {
                        SessionKind::Manual
                    };
                    self.spawn_episode(SpawnSpec {
                        kind,
                        mode_path,
                        dev,
                        dev_stream_id,
                        ..Default::default()
                    })
                    .await
                }
            }
            Request::StopSession => {
                self.stop_episode(Intent::Stopping).await;
                Response::Ok
            }
            Request::StopImmediately => {
                self.stop_immediately().await;
                Response::Ok
            }
            Request::ResumeSchedule => {
                self.schedule.clear_cooldown();
                self.tick_schedule().await;
                Response::Ok
            }
            Request::RefreshStopShortcut => {
                self.stop_shortcut.refresh();
                Response::Ok
            }
            Request::RequestInputMonitoring => {
                if shared::input_monitoring::request() {
                    Response::Ok
                } else {
                    Response::Error {
                        message: "Input Monitoring isn't granted yet".into(),
                    }
                }
            }
            // Handled asynchronously in `handle`, keeping emergency-stop delivery responsive.
            Request::SetupStopShortcut | Request::ConfigureStopShortcut => Response::Error {
                message: "Shortcut setup requires a one-shot control request".into(),
            },
            Request::ReloadConfig => match shared::user_config::load_config() {
                Ok(cfg) => {
                    self.stop_shortcut.reload(cfg.stop_button);
                    self.default_pack = cfg.pack_path;
                    self.schedule.set_config(cfg.schedule);
                    self.tick_schedule().await;
                    Response::Ok
                }
                Err(err) => Response::Error {
                    message: err.to_string(),
                },
            },
        }
    }

    /// The global stop shortcut is the immediate counterpart to `StopSession`: it skips the
    /// graceful shutdown request but has no separate scheduling meaning. A scheduled session will
    /// start the same post-session gap when its exit is observed; with nothing running this is a
    /// no-op. During a grace notification it is the immediate equivalent of Cancel, so that
    /// already-spent firing starts the ordinary gap too.
    async fn stop_immediately(&mut self) {
        self.stop_episode(Intent::StoppingImmediately).await;
    }

    /// A backoff has no live session task to acknowledge a kill. Complete that stop here;
    /// removing the episode also invalidates any already-queued BackoffElapsed message.
    async fn stop_episode(&mut self, intent: Intent) {
        let cancelled_start = self.pending_start.take().is_some();

        if self
            .episode
            .as_ref()
            .is_some_and(|episode| matches!(episode.phase, Phase::RestartPending { .. }))
        {
            let episode = self.episode.take().unwrap();
            wallpaper::restore(&episode.wallpaper_snapshot);
            if episode.kind == SessionKind::Scheduled {
                self.schedule.note_session_ended(Local::now());
            }
            self.arm_idle_timer(None);
            if episode.kind == SessionKind::Scheduled {
                self.tick_schedule().await;
            }
            return;
        }
        if let Some(episode) = self.episode.as_mut().filter(|e| e.is_active()) {
            episode.intent = intent;
            // A later stop overrides an earlier replacement request.
            episode.pending_restart = None;
            let command = if intent == Intent::StoppingImmediately {
                SessionCommand::Kill
            } else {
                SessionCommand::Terminate
            };
            let _ = episode.to_session.send(command).await;
        } else if cancelled_start {
            self.schedule.note_start_cancelled(Local::now());
            self.tick_schedule().await;
        }
    }

    async fn spawn_episode(&mut self, spec: SpawnSpec) -> Response {
        let SpawnSpec {
            kind,
            mode_path,
            dev,
            dev_stream_id,
            attempts,
            rule_id,
            overrides,
        } = spec;
        if self.exiting {
            return Response::Error {
                message: "the supervisor is shutting down".into(),
            };
        }
        let seq = self.next_seq;
        self.next_seq += 1;

        let cmd = match engine::build_command(
            seq,
            mode_path.as_deref(),
            dev,
            dev_stream_id,
            overrides.as_ref(),
        ) {
            Ok(cmd) => cmd,
            Err(err) => {
                return Response::Error {
                    message: err.to_string(),
                };
            }
        };

        let snapshot = wallpaper::snapshot();

        // Temp files a crashed or force-killed engine left behind. Safe to sweep here: the
        // supervisor is a singleton (the daemon lock) and runs one engine at a time, spawning the
        // next only after the previous process has exited, so no engine of ours is using the
        // directory. Done after the wallpaper snapshot, which may need to look at what's in it.
        if let Err(err) = shared::utils::prepare_temp_dir() {
            tracing::warn!("Failed to prepare the engine's temp dir: {err}");
        }

        match session::spawn(seq, cmd, self.control_tx.clone()) {
            Ok((pid, to_session)) => {
                self.episode = Some(Episode {
                    pack_path: session_pack(overrides.as_ref()),
                    seq,
                    kind,
                    rule_id,
                    overrides,
                    mode_path,
                    dev,
                    pid: Some(pid),
                    phase: Phase::Starting,
                    attempts,
                    wallpaper_snapshot: snapshot,
                    to_session,
                    warning: None,
                    last_runtime_error: None,
                    last_exit: None,
                    pending_restart: None,
                    dev_stream_id,
                    intent: Intent::None,
                });
                Response::Ok
            }
            Err(err) => Response::Error {
                message: err.to_string(),
            },
        }
    }

    fn on_engine_reported(&mut self, seq: u64, report: EngineToSupervisor) {
        let Some(episode) = self.active_episode(seq) else {
            return;
        };

        match report {
            EngineToSupervisor::Hello { .. } => {}
            EngineToSupervisor::Started => episode.phase = Phase::Running,
            EngineToSupervisor::Warning { message } => episode.warning = Some(message),
            EngineToSupervisor::RuntimeError { message } => {
                episode.last_runtime_error = Some(message)
            }
            EngineToSupervisor::FailedToStart { message } => {
                episode.last_exit = Some(ExitInfo {
                    code: None,
                    classification: ExitClassification::Crashed,
                    error: Some(message),
                });
            }
            EngineToSupervisor::Log { record } => {
                if let Some(stream_id) = episode.dev_stream_id {
                    // Never blocks: a full ring drops its oldest record (see `daemon.rs`).
                    let _ = self.dev_log_tx.try_broadcast((stream_id, record));
                }
            }
        }
    }

    async fn on_session_exited(&mut self, seq: u64, exit: SessionExit) {
        if self.episode.as_ref().is_none_or(|e| e.seq != seq) {
            return;
        }
        let mut episode = self.episode.take().unwrap();

        wallpaper::restore(&episode.wallpaper_snapshot);

        // The session a stop signal was waiting on (`on_stopping`), whose record is written.
        if self.exiting {
            std::process::exit(0);
        }

        let classification = if episode.intent == Intent::StoppingImmediately {
            ExitClassification::Killed
        } else if exit.we_commanded_stop {
            ExitClassification::Graceful
        } else if exit.mode_completed() {
            ExitClassification::Completed
        } else {
            ExitClassification::Crashed
        };

        let error = if classification == ExitClassification::Crashed {
            episode.last_error()
        } else {
            None
        };

        let last_exit = Some(ExitInfo {
            code: exit.status.and_then(exit_code),
            classification,
            error,
        });

        if let Some((mode_path, dev, dev_stream_id)) = episode.pending_restart.take() {
            let kind = if dev { SessionKind::Dev } else { episode.kind };
            self.spawn_episode(SpawnSpec {
                kind,
                mode_path,
                dev,
                dev_stream_id,
                ..Default::default()
            })
            .await;
            return;
        }

        // A scheduled session ending is what starts the cooldown. A crash that will be retried is
        // not an ending: keeping the schedule's running record alive lets its length limit and
        // quiet hours cancel a pending restart. A successful replacement gets a fresh length
        // window; the record is cleared only on an intentional stop or once retry gives up.
        let was_scheduled = episode.kind == SessionKind::Scheduled;

        if episode.intent != Intent::None || classification == ExitClassification::Completed {
            if was_scheduled {
                self.schedule.note_session_ended(Local::now());
            }
            // An intentional stop -- no auto-restart, regardless of exit status.
            self.arm_idle_timer(None);
            if was_scheduled {
                self.tick_schedule().await;
            }
            return;
        }

        match backoff::next_action(episode.attempts) {
            backoff::Outcome::Retry(delay) => {
                #[cfg(test)]
                let delay = self.backoff_override.unwrap_or(delay);
                let retry_at = Instant::now() + delay;
                self.episode = Some(Episode {
                    phase: Phase::RestartPending { retry_at },
                    pid: None,
                    attempts: episode.attempts + 1,
                    last_exit,
                    ..episode
                });
                let control_tx = self.control_tx.clone();
                smol::spawn(async move {
                    smol::Timer::after(delay).await;
                    let _ = control_tx
                        .send(ControlMessage::BackoffElapsed { seq })
                        .await;
                })
                .detach();
            }
            backoff::Outcome::GiveUp => {
                if was_scheduled {
                    self.schedule.note_session_ended(Local::now());
                }
                let message = error_from(&last_exit)
                    .unwrap_or_else(|| "crashed repeatedly and was not restarted".to_string());
                notify_gave_up(&message, episode.pack_path.clone());
                self.episode = Some(Episode {
                    phase: Phase::GaveUp,
                    pid: None,
                    attempts: episode.attempts + 1,
                    last_exit,
                    ..episode
                });
                self.arm_idle_timer(Some(seq));
            }
        }
    }

    async fn on_backoff_elapsed(&mut self, seq: u64) {
        let Some(episode) = self.episode.as_ref().filter(|e| e.seq == seq) else {
            return;
        };
        if !matches!(episode.phase, Phase::RestartPending { .. }) || episode.intent != Intent::None
        {
            return;
        }

        let kind = episode.kind;
        let mode_path = episode.mode_path.clone();
        let dev = episode.dev;
        let attempts = episode.attempts;
        let dev_stream_id = episode.dev_stream_id;
        let rule_id = episode.rule_id;
        let overrides = episode.overrides.clone();
        let pack = session_pack(overrides.as_ref());

        let response = self
            .spawn_episode(SpawnSpec {
                kind,
                mode_path,
                dev,
                dev_stream_id,
                attempts,
                rule_id,
                overrides,
            })
            .await;
        match response {
            Response::Ok if kind == SessionKind::Scheduled => {
                self.schedule.note_session_restarted(Local::now());
            }
            Response::Error { message } => {
                if kind == SessionKind::Scheduled {
                    self.schedule.note_session_ended(Local::now());
                }
                notify_gave_up(&message, pack);
                if let Some(episode) = self.episode.as_mut().filter(|episode| episode.seq == seq) {
                    episode.phase = Phase::GaveUp;
                    episode.attempts += 1;
                    episode.last_exit = Some(ExitInfo {
                        code: None,
                        classification: ExitClassification::Crashed,
                        error: Some(message),
                    });
                }
                self.arm_idle_timer(Some(seq));
            }
            _ => {}
        }
    }

    fn on_idle_timeout(&mut self, seq: Option<u64>) {
        let currently_idle = match &self.episode {
            None => true,
            Some(episode) => !episode.is_active(),
        };
        let seq_matches = match (seq, &self.episode) {
            (None, None) => true,
            (Some(want), Some(episode)) => episode.seq == want,
            _ => false,
        };

        // An enabled schedule needs the supervisor to stay resident, suppressing idle
        // self-termination -- see `reevaluate_schedule`'s explicit re-arm when this stops being
        // true while idle.
        if currently_idle
            && seq_matches
            && self.status_subscribers == 0
            && !self.schedule.resident_required()
        {
            tracing::info!("no active session for {IDLE_TIMEOUT:?}, exiting");
            // Recorded as *our* stop, not the machine's: the desktop carries on without us, and
            // the hours until the next start say nothing about where the user was. Learning them
            // as absence -- which is what an unrecorded stop means -- would have the profile
            // conclude that nobody is ever at the machine, since every one of these gaps ends the
            // moment somebody uses it again.
            self.stop_now(LastStop::Supervisor);
        }
    }

    /// Writes down how this run ended and leaves. Only for stops with no session to end; a stop
    /// signal goes through `on_stopping`, which ends the session first.
    fn stop_now(&mut self, stop: LastStop) -> ! {
        self.schedule.note_stopping(Local::now(), stop);
        std::process::exit(0);
    }

    /// A stop signal (`shutdown.rs`). The record goes first, since `shutdown.rs` exits the process
    /// on its own after a few seconds; then any running session is killed, so the exit goes
    /// through `on_session_exited` and its wallpaper restore. Left running, the engine would
    /// outlive the only process that can stop it, and the pack's wallpaper would stay up until
    /// the next supervisor started. At a logout the engine may already be on its way down; the
    /// restore is still worth doing, since the desktop keeps its wallpaper setting for the next
    /// login, and a restore that fails keeps the snapshot file for the next start to retry.
    async fn on_stopping(&mut self, stop: LastStop) {
        if self.exiting {
            return;
        }
        self.exiting = true;
        self.pending_start = None;
        self.schedule.note_stopping(Local::now(), stop);

        let Some(episode) = self.episode.as_mut() else {
            std::process::exit(0);
        };
        match episode.phase {
            // Between crash restarts: no process to end, only the wallpaper to put back.
            Phase::RestartPending { .. } => {
                wallpaper::restore(&episode.wallpaper_snapshot);
                std::process::exit(0);
            }
            Phase::GaveUp => std::process::exit(0),
            _ => {
                episode.intent = Intent::StoppingImmediately;
                episode.pending_restart = None;
                let _ = episode.to_session.send(SessionCommand::Kill).await;
            }
        }
    }

    fn arm_idle_timer(&self, seq: Option<u64>) {
        let control_tx = self.control_tx.clone();
        smol::spawn(async move {
            smol::Timer::after(IDLE_TIMEOUT).await;
            let _ = control_tx.send(ControlMessage::IdleTimeout { seq }).await;
        })
        .detach();
    }

    /// The schedule engine's only action path. Ticks the engine, applies whatever it decided,
    /// and arms the next wake.
    ///
    /// v1 modelled the schedule as a *level* -- `should_be_active(now)`, with session existence
    /// tracking it -- which is why "run until stopped" could not be expressed: a level says when a
    /// session must exist, so it also says when it must stop. Here the two are separate. `start`
    /// is an edge a rule produced; `stop` is a level (quiet hours) or the session's own length
    /// running out.
    async fn tick_schedule(&mut self) {
        // A grace notification is already counting down toward a decided start. Re-ticking now
        // would bump the generation out from under it (orphaning that start) or draw a second one.
        if self.pending_start.is_some() {
            return;
        }

        let now = Local::now();
        let session_active = self.episode.as_ref().is_some_and(Episode::is_active);
        let eval = self.schedule.tick(now, session_active);

        if let Some(reason) = eval.stop {
            self.stop_scheduled_session(reason).await;
        }

        self.schedule_generation += 1;
        let generation = self.schedule_generation;

        if let Some(start) = eval.start {
            if self.schedule.config().grace_notification {
                let pack = session_pack(start.overrides.as_ref());
                self.pending_start = Some(start);
                smol::spawn(run_grace_flow(
                    self.control_tx.clone(),
                    generation,
                    GRACE_LEAD,
                    pack,
                ))
                .detach();
            } else {
                self.spawn_scheduled(start).await;
            }
        }

        // The idle timer is only ever re-armed from session-lifecycle call sites elsewhere; if the
        // schedule stops requiring residency while already idle (just disabled, with nothing
        // running), nothing else would re-check idleness without this.
        if !self.schedule.resident_required()
            && !self.episode.as_ref().is_some_and(Episode::is_active)
        {
            self.arm_idle_timer(None);
        }

        let Some(at) = eval.next_wake else { return };
        let remaining = (at - now).to_std().unwrap_or(Duration::ZERO);
        let control_tx = self.control_tx.clone();
        smol::spawn(async move {
            smol::Timer::after(remaining).await;
            let _ = control_tx
                .send(ControlMessage::ScheduleWake { generation })
                .await;
        })
        .detach();
    }

    /// Spawns a session a rule asked for, telling the engine only once the spawn succeeded --
    /// length accounting starts from a session that actually exists.
    async fn spawn_scheduled(&mut self, start: StartRequest) {
        let rule_id = start.rule_id;
        let response = self
            .spawn_episode(SpawnSpec {
                kind: SessionKind::Scheduled,
                rule_id: Some(start.rule_id),
                overrides: start.overrides.clone(),
                ..Default::default()
            })
            .await;
        match response {
            Response::Ok => self
                .schedule
                .note_session_started(start.length, Local::now()),
            Response::Error { message } => {
                self.schedule.note_start_failed(rule_id, Local::now());
                tracing::warn!("scheduled session could not start: {message}");
            }
            _ => self.schedule.note_start_failed(rule_id, Local::now()),
        }
    }

    /// Ends a schedule-owned session. A manual or dev episode is never touched: "a session belongs
    /// to whoever started it", and a user launching during their own quiet hours is the user
    /// overriding the user.
    async fn stop_scheduled_session(&mut self, reason: StopReason) {
        if self.episode.as_ref().is_some_and(|episode| {
            episode.kind == SessionKind::Scheduled
                && matches!(episode.phase, Phase::RestartPending { .. })
        }) {
            tracing::info!("cancelling scheduled restart: {reason:?}");
            self.episode = None;
            self.schedule.note_session_ended(Local::now());
            self.arm_idle_timer(None);
            return;
        }
        let Some(episode) = self
            .episode
            .as_mut()
            .filter(|e| e.is_active() && e.kind == SessionKind::Scheduled)
        else {
            return;
        };
        tracing::info!("ending scheduled session: {reason:?}");
        episode.intent = Intent::Stopping;
        let _ = episode.to_session.send(SessionCommand::Terminate).await;
    }

    /// `&self`, and the schedule query behind it is `&self` too. v1's took `&mut self` and
    /// rerolled a cache on the way past, so a config-app status poll could destroy a session that
    /// had not fired yet. Reading the status must never change what the schedule will do.
    /// The tray is visible only when it has something to act on: a session is running, or
    /// scheduling is enabled. Anything else and there is no icon at all -- which is what keeps the
    /// promise that a user who never touches scheduling never learns the supervisor exists.
    fn tray_view(&self, status: &StatusInfo) -> TrayView {
        let running = !matches!(status.session, SessionState::Idle);
        if !running && !status.schedule.enabled {
            return TrayView(None);
        }

        let snapshot = self.schedule.status(Local::now());
        let cooldown = snapshot
            .cooldown_until
            .map(|until| until.format("%H:%M").to_string());

        let tooltip = if running {
            "Running".to_string()
        } else if let Some(until) = &cooldown {
            format!("Paused until {until}")
        } else if snapshot.budget_total > 0 {
            format!(
                "{} of {} left this period",
                snapshot.budget_remaining, snapshot.budget_total
            )
        } else if let Some(at) = snapshot.next_exact_session {
            format!("Next session {}", at.format("%H:%M"))
        } else {
            "Scheduling on".to_string()
        };

        let mut items = vec![TrayItem::Status(tooltip.clone())];
        let pack_path = self
            .episode
            .as_ref()
            .filter(|episode| episode.is_active())
            .and_then(|episode| episode.pack_path.clone())
            .or_else(|| self.default_pack.clone());
        if let Some(path) = pack_path {
            items.push(TrayItem::Pack(path));
        }
        items.push(TrayItem::Separator);
        if running {
            items.push(TrayItem::Action {
                label: "Stop session".into(),
                action: TrayAction::StopSession,
            });
        } else {
            items.push(TrayItem::Action {
                label: "Start session now".into(),
                action: TrayAction::StartSession,
            });
            if cooldown.is_some() {
                items.push(TrayItem::Action {
                    label: "Resume schedule".into(),
                    action: TrayAction::ResumeSchedule,
                });
            } else {
                items.push(pause_submenu());
            }
        }
        items.push(TrayItem::Separator);
        items.push(TrayItem::Action {
            label: "Open Lewdware".into(),
            action: TrayAction::OpenConfig,
        });
        // Deliberately no "Quit": quitting while scheduling is enabled silently breaks the
        // schedule, and the supervisor already self-terminates once it has nothing left to do.

        TrayView(Some(TrayContents { tooltip, items }))
    }

    async fn on_tray_action(&mut self, action: TrayAction) {
        match action {
            TrayAction::StartSession => {
                self.handle_request(Request::StartSession {
                    mode_path: None,
                    dev: false,
                    dev_stream_id: None,
                    replace: false,
                })
                .await;
            }
            TrayAction::StopSession => {
                self.handle_request(Request::StopSession).await;
            }
            TrayAction::PauseFor { minutes } => {
                self.pending_start = None;
                self.schedule.start_cooldown(Local::now(), minutes);
                self.tick_schedule().await;
            }
            TrayAction::ResumeSchedule => {
                self.schedule.clear_cooldown();
                self.tick_schedule().await;
            }
            TrayAction::OpenConfig => open_config(),
        }
    }

    fn status_info(&self) -> StatusInfo {
        let snapshot = self.schedule.status(Local::now());
        let schedule = ScheduleStatus {
            enabled: snapshot.enabled,
            next_exact_session: snapshot.next_exact_session.map(|t| t.with_timezone(&Utc)),
            next_opportunity: snapshot.next_opportunity.map(|t| t.with_timezone(&Utc)),
            budget_remaining: snapshot.budget_remaining,
            budget_total: snapshot.budget_total,
            cooldown_until: snapshot.cooldown_until.map(|t| t.with_timezone(&Utc)),
        };

        match &self.episode {
            None => StatusInfo {
                stop_shortcut: self.shortcut_status.clone(),
                session: SessionState::Idle,
                session_kind: None,
                mode_path: None,
                warning: None,
                last_runtime_error: None,
                last_exit: None,
                schedule,
            },
            Some(episode) => StatusInfo {
                stop_shortcut: self.shortcut_status.clone(),
                session: match &episode.phase {
                    Phase::Starting => SessionState::Starting,
                    Phase::Running => SessionState::Running {
                        pid: episode.pid.expect("running episode always has a pid"),
                    },
                    Phase::RestartPending { retry_at } => SessionState::RestartPending {
                        attempt: episode.attempts,
                        max_attempts: backoff::MAX_ATTEMPTS,
                        retry_in_secs: retry_at.saturating_duration_since(Instant::now()).as_secs(),
                        last_error: episode.last_error(),
                    },
                    Phase::GaveUp => SessionState::GaveUp {
                        attempts: episode.attempts,
                        last_error: episode.last_error(),
                    },
                },
                session_kind: Some(episode.kind),
                mode_path: episode.mode_path.clone(),
                warning: episode.warning.clone(),
                last_runtime_error: episode.last_runtime_error.clone(),
                last_exit: episode.last_exit.clone(),
                schedule,
            },
        }
    }
}

/// Launches the config app, or focuses the one already open.
///
/// Spawning unconditionally is correct rather than lazy: the config app is single-instance
/// (`config-gpui/src/single_instance.rs`), so a second launch asks the instance already running to
/// raise and focus its window, and then exits. The supervisor needs no
/// bookkeeping of its own, and this focuses a window the *user* opened, not just one the tray did.
fn open_config() {
    // macOS: open Lewdware.app as the system does, which raises it if it's running. Spawned as
    // our child, it would count as part of the supervisor's helper app.
    #[cfg(target_os = "macos")]
    if let Some(app) = shared::binaries::find_config_binary_path()
        .as_deref()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::parent)
        .filter(|app| app.extension().is_some_and(|ext| ext == "app"))
    {
        let mut cmd = std::process::Command::new("/usr/bin/open");
        cmd.arg(app);
        if let Err(err) = spawn_detached(cmd) {
            tracing::warn!("could not open {}: {err}", app.display());
        }
        return;
    }

    match shared::binaries::find_config_binary() {
        Some(cmd) => {
            if let Err(err) = spawn_detached(cmd) {
                tracing::warn!("could not launch the config app: {err}");
            }
        }
        None => tracing::warn!("could not find the config app binary"),
    }
}

/// Starts a child nobody waits on. Through `async_process` rather than `std`: a dropped
/// `async_process::Child` is reaped in the background, where a dropped `std` one stays a zombie
/// until the supervisor exits -- one per click, since a second config launch exits at once.
fn spawn_detached(cmd: std::process::Command) -> std::io::Result<()> {
    async_process::Command::from(cmd).spawn().map(drop)
}

/// Explicit schedule pauses. "Rest of day" is resolved to minutes here rather than carried as a
/// special case, so the action stays one shape.
fn pause_submenu() -> TrayItem {
    let until_midnight = {
        let now = Local::now();
        let midnight = (now + ChronoDuration::days(1))
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .and_then(|naive| naive.and_local_timezone(Local).single());
        midnight
            .map(|midnight| (midnight - now).num_minutes().max(1) as u32)
            .unwrap_or(8 * 60)
    };
    TrayItem::Submenu {
        label: "Pause for".into(),
        items: vec![
            TrayItem::Action {
                label: "30 minutes".into(),
                action: TrayAction::PauseFor { minutes: 30 },
            },
            TrayItem::Action {
                label: "2 hours".into(),
                action: TrayAction::PauseFor { minutes: 120 },
            },
            TrayItem::Action {
                label: "The rest of the day".into(),
                action: TrayAction::PauseFor {
                    minutes: until_midnight,
                },
            },
        ],
    }
}

/// Races a blocking desktop notification (with a "Cancel" action) against `lead`. Not a naive
/// two-way `select!`: `wait_for_action`'s closure fires on *any* resolution (explicit Cancel, OS
/// dismiss, timeout), so only an explicit Cancel should short-circuit -- any other resolution
/// falls through to keep waiting on the deadline alone (the cancel branch is fused to `None` after
/// its first resolution so it can't fire a second time).
///
/// v1 slept until `lead` before a known boundary. There is no such boundary now: the tick that
/// decided to fire is the first moment the firing exists, so the lead starts here.
async fn run_grace_flow(
    control_tx: async_channel::Sender<ControlMessage>,
    generation: u64,
    lead: Duration,
    pack: Option<PathBuf>,
) {
    let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
    let (shown_tx, shown_rx) = oneshot::channel::<u32>();
    // The blocking task is left to finish on its own; its result is not awaited. It ends when the
    // notification resolves, which `close_grace_notification` forces once the lead is up.
    blocking::unblock(move || show_grace_notification(cancel_tx, shown_tx, lead, pack)).detach();

    enum Wake {
        Elapsed,
        Cancel(Result<(), oneshot::Canceled>),
    }

    let mut sleep = smol::Timer::after(lead);
    let mut cancel_rx = Some(cancel_rx);

    loop {
        // Both branches are cancellation-safe (a timer and a oneshot receiver keep their state).
        // The cancel branch is parked once it has resolved, so it cannot fire a second time.
        let wake = async {
            (&mut sleep).await;
            Wake::Elapsed
        }
        .or(async {
            match cancel_rx.as_mut() {
                Some(rx) => Wake::Cancel(rx.await),
                None => std::future::pending().await,
            }
        })
        .await;
        match wake {
            Wake::Elapsed => {
                // Taken down before the session starts: some desktops (KDE) keep a notification
                // with actions up until it is answered, and a Cancel clicked after this point has
                // nothing left to cancel.
                close_grace_notification(shown_rx).await;
                let _ = control_tx
                    .send(ControlMessage::GraceElapsed { generation })
                    .await;
                return;
            }
            Wake::Cancel(res) => {
                cancel_rx = None;
                if res.is_ok() {
                    let _ = control_tx
                        .send(ControlMessage::GraceCancelled { generation })
                        .await;
                    return;
                }
                // Notification resolved for a non-Cancel reason (dismissed, OS timeout) -- keep
                // waiting on `sleep` alone from here (the branch above is now permanently pending).
            }
        }
    }
}

/// Blocking: shown from a `blocking::unblock` task. Sends on `cancel_tx` only if the user explicitly
/// clicks Cancel; any other resolution (dismissed, closed, OS-timed-out) leaves it unsent, which
/// the caller in `run_grace_flow` treats as "no answer," not as an elapse.
///
/// The notification's id goes out on `shown_tx` so the caller can close it. The timeout and the
/// transient hint are requests the desktop is free to ignore, so they are not the guarantee.
fn show_grace_notification(
    cancel_tx: oneshot::Sender<()>,
    shown_tx: oneshot::Sender<u32>,
    lead: Duration,
    pack: Option<PathBuf>,
) {
    // Named after the pack it's about to run, with its icon (`design/pack-icons.md`).
    let title = pack
        .as_deref()
        .and_then(|pack| shared::pack::read_metadata_at(pack).ok())
        .map(|metadata| metadata.title)
        .filter(|title| !title.trim().is_empty());
    let summary = match &title {
        Some(title) => format!("Starting {title} soon"),
        None => "Lewdware starting soon".to_string(),
    };
    let mut notification = notify_rust::Notification::new();
    with_pack_icon(&mut notification, pack.as_deref());
    notification
        .summary(&summary)
        .body("A scheduled session is about to start.")
        .action("cancel", "Cancel")
        .timeout(notify_rust::Timeout::from(lead));
    #[cfg(target_os = "linux")]
    notification.hint(notify_rust::Hint::Transient(true));

    let Ok(handle) = notification.show() else {
        return;
    };

    #[cfg(target_os = "linux")]
    let _ = shown_tx.send(handle.id());
    #[cfg(not(target_os = "linux"))]
    drop(shown_tx);

    handle.wait_for_action(|action| {
        if action == "cancel" {
            let _ = cancel_tx.send(());
        }
    });
}

/// Closes the grace notification, if it was shown. Closing it also resolves the blocking
/// `wait_for_action`, which otherwise holds a thread and a bus connection until the user dismisses
/// it.
#[cfg(target_os = "linux")]
async fn close_grace_notification(mut shown_rx: oneshot::Receiver<u32>) {
    // Not shown (yet, or ever): nothing to close. `show` returns within the lead in practice.
    let Ok(Some(id)) = shown_rx.try_recv() else {
        return;
    };
    let result = async {
        let connection = zbus::Connection::session().await?;
        connection
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "CloseNotification",
                &(id,),
            )
            .await?;
        zbus::Result::Ok(())
    }
    .await;
    if let Err(err) = result {
        tracing::warn!("could not close the grace notification: {err}");
    }
}

#[cfg(not(target_os = "linux"))]
async fn close_grace_notification(_shown_rx: oneshot::Receiver<u32>) {}

fn exit_code(status: std::process::ExitStatus) -> Option<i32> {
    status.code()
}

fn error_from(exit: &Option<ExitInfo>) -> Option<String> {
    exit.as_ref().and_then(|e| e.error.clone())
}

/// The pack a session runs: its rule's, else the one `config.json` names.
fn session_pack(overrides: Option<&SessionOverrides>) -> Option<PathBuf> {
    overrides
        .and_then(|overrides| overrides.pack_path.clone())
        .or_else(|| shared::user_config::load_config().ok()?.pack_path)
}

/// Shows `pack`'s icon on `notification`, if it has one (`design/pack-icons.md`).
fn with_pack_icon(notification: &mut notify_rust::Notification, pack: Option<&std::path::Path>) {
    if let Some(icon) = pack.and_then(shared::pack::notification_icon)
        && let Some(icon) = icon.to_str()
    {
        notification.image_path(icon);
    }
}

fn notify_gave_up(message: &str, pack: Option<PathBuf>) {
    let mut notification = notify_rust::Notification::new();
    notification
        .summary("Lewdware stopped restarting")
        .body(message);
    with_pack_icon(&mut notification, pack.as_deref());
    if let Err(err) = notification.show() {
        tracing::warn!("failed to show give-up notification: {err}");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn control(kind: SessionKind) -> Control {
        let (control_tx, _) = async_channel::bounded(64);
        let initial = StatusInfo {
            session: SessionState::Idle,
            session_kind: None,
            mode_path: None,
            warning: None,
            last_runtime_error: None,
            last_exit: None,
            stop_shortcut: Default::default(),
            schedule: ScheduleStatus {
                enabled: false,
                next_exact_session: None,
                next_opportunity: None,
                budget_remaining: 0,
                budget_total: 0,
                cooldown_until: None,
            },
        };
        let mut schedule = schedule::ScheduleEngine::with_parts(
            Default::default(),
            Box::new(schedule::AssumePresent),
            Box::new(schedule::SystemRng),
        );
        if kind == SessionKind::Scheduled {
            schedule
                .note_session_started(shared::schedule::SessionLength::UntilStopped, Local::now());
        }
        Control {
            default_pack: None,
            episode: Some(Episode {
                pack_path: None,
                seq: 1,
                kind,
                rule_id: None,
                overrides: None,
                mode_path: None,
                dev: false,
                pid: Some(123),
                phase: Phase::Running,
                attempts: 0,
                wallpaper_snapshot: shared::wallpaper::Snapshot::Unsupported,
                to_session: async_channel::bounded(8).0,
                warning: None,
                last_runtime_error: None,
                last_exit: None,
                pending_restart: None,
                dev_stream_id: None,
                intent: Intent::None,
            }),
            next_seq: 2,
            control_tx,
            schedule,
            schedule_generation: 0,
            pending_start: None,
            status_tx: watch::channel(initial).0,
            dev_log_tx: async_broadcast::broadcast(8).0,
            tray: TrayUpdater::for_test(),
            stop_shortcut: crate::stop_key::StopShortcut::for_test(),
            shortcut_status: Default::default(),
            status_subscribers: 0,
            restart_when_idle: false,
            exiting: false,
            backoff_override: None,
        }
    }

    fn exited(code: i32) -> SessionExit {
        SessionExit {
            status: Some(std::process::ExitStatus::from_raw(code << 8)),
            we_commanded_stop: false,
        }
    }

    #[test]
    #[ignore = "run by session::tests::desktop_and_lifecycle_regressions with isolated user directories"]
    fn isolated_regression_stop_during_backoff() {
        smol::block_on(stop_during_backoff());
    }

    async fn stop_during_backoff() {
        assert!(std::env::var_os("LEWDWARE_ISOLATED_TEST").is_some());
        for kind in [
            SessionKind::Manual,
            SessionKind::Dev,
            SessionKind::Scheduled,
        ] {
            for immediate in [false, true] {
                let mut control = control(kind);
                let (tx, rx) = async_channel::bounded(64);
                control.control_tx = tx;
                // A real, tiny backoff: smol has no paused clock to advance.
                control.backoff_override = Some(Duration::from_millis(20));
                control.on_session_exited(1, exited(101)).await;
                assert!(matches!(
                    control.episode.as_ref().unwrap().phase,
                    Phase::RestartPending { .. }
                ));
                let request = if immediate {
                    Request::StopImmediately
                } else {
                    Request::StopSession
                };
                assert_eq!(control.handle_request(request.clone()).await, Response::Ok);
                assert_eq!(control.status_info().session, SessionState::Idle);
                assert!(control.episode.is_none());
                let cooldown = control.status_info().schedule.cooldown_until;
                assert_eq!(cooldown.is_some(), kind == SessionKind::Scheduled);
                // Repeated stops must not finish or charge the scheduled session twice.
                control.handle_request(request).await;
                assert_eq!(control.status_info().schedule.cooldown_until, cooldown);
                // The timer task was spawned before the stop and outlives it; let it fire.
                smol::Timer::after(Duration::from_millis(200)).await;
                let mut timer_delivered = false;
                while let Ok(message) = rx.try_recv() {
                    if let ControlMessage::BackoffElapsed { seq } = message {
                        timer_delivered = true;
                        control.on_backoff_elapsed(seq).await;
                    }
                }
                assert!(
                    timer_delivered,
                    "exercise the queued callback after cancellation"
                );
                assert!(control.episode.is_none());
                assert_eq!(control.next_seq, 2, "no restart spawn was attempted");
                // A new episode is startable immediately; an old callback cannot replace it.
                let mut next = super::tests::control(SessionKind::Manual)
                    .episode
                    .take()
                    .unwrap();
                next.seq = 2;
                control.episode = Some(next);
                control.on_backoff_elapsed(1).await;
                assert_eq!(control.episode.as_ref().unwrap().seq, 2);
            }
        }
    }

    #[test]
    #[ignore = "run by session::tests::desktop_and_lifecycle_regressions with isolated user directories"]
    fn isolated_regression_stop_overrides_replacement() {
        smol::block_on(stop_overrides_replacement());
    }

    async fn stop_overrides_replacement() {
        assert!(std::env::var_os("LEWDWARE_ISOLATED_TEST").is_some());
        for immediate in [false, true] {
            let mut control = control(SessionKind::Manual);
            let (tx, rx) = async_channel::bounded(8);
            let episode = control.episode.as_mut().unwrap();
            episode.to_session = tx;
            episode.pending_restart = Some((Some("replacement.lwmode".into()), false, None));
            control
                .handle_request(if immediate {
                    Request::StopImmediately
                } else {
                    Request::StopSession
                })
                .await;
            assert!(control.episode.as_ref().unwrap().pending_restart.is_none());
            assert!(matches!(
                (immediate, rx.try_recv().unwrap()),
                (true, SessionCommand::Kill) | (false, SessionCommand::Terminate)
            ));
            control.on_session_exited(1, exited(0)).await;
            assert!(control.episode.is_none());
            assert_eq!(control.next_seq, 2);
        }
    }

    #[test]
    #[ignore = "run by session::tests::desktop_and_lifecycle_regressions with isolated user directories"]
    fn isolated_regression_lifecycle() {
        smol::block_on(lifecycle());
    }

    async fn lifecycle() {
        assert!(std::env::var_os("LEWDWARE_ISOLATED_TEST").is_some());
        let completed = i32::from(shared::ipc::engine::MODE_COMPLETED_EXIT_CODE);
        for kind in [
            SessionKind::Manual,
            SessionKind::Dev,
            SessionKind::Scheduled,
        ] {
            let mut control = control(kind);
            control.on_session_exited(1, exited(completed)).await;
            assert!(
                control.episode.is_none(),
                "completion must never retry: {kind:?}"
            );
            assert_eq!(control.status_info().session, SessionState::Idle);
            assert_eq!(
                control.status_info().schedule.cooldown_until.is_some(),
                kind == SessionKind::Scheduled
            );
        }
        for code in [0, 1, 101] {
            let mut control = control(SessionKind::Manual);
            control.on_session_exited(1, exited(code)).await;
            assert!(matches!(
                control.episode.as_ref().unwrap().phase,
                Phase::RestartPending { .. }
            ));
            assert_eq!(
                control
                    .episode
                    .as_ref()
                    .unwrap()
                    .last_exit
                    .as_ref()
                    .unwrap()
                    .classification,
                ExitClassification::Crashed
            );
        }
        let mut control = control(SessionKind::Manual);
        control.on_session_exited(99, exited(completed)).await;
        assert!(
            control.episode.is_some(),
            "stale exit must leave the current episode intact"
        );
        control.episode.as_mut().unwrap().intent = Intent::StoppingImmediately;
        control.on_session_exited(1, exited(101)).await;
        assert!(control.episode.is_none(), "explicit stop must never retry");
    }
}
