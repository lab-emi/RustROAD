// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Non-blocking background `rustroad` CLI passes.
//!
//! One job runs at a time on a worker thread: the child process is polled every few
//! milliseconds against a cooperative cancel flag (`Arc<AtomicBool>`), its stdout / stderr are
//! tailed into a bounded ring, and a [`JobEvent`] is posted (with an optional event-loop wake
//! callback) when it exits. A successful pass sets [`JobEvent::reload_workspace`] so the
//! workbench reloads the new HEAD revision. The UI thread never waits on a subprocess.

#![deny(unsafe_code)]

use std::collections::VecDeque;
use std::fmt;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Callback that wakes the host event loop (e.g. via `EventLoopProxy`).
pub type JobWakeFn = Arc<dyn Fn() + Send + Sync>;

/// Lines of combined stdout / stderr retained per job.
pub const JOB_TAIL_LINES: usize = 400;
/// Bytes retained per output line.
const MAX_LINE_BYTES: usize = 4096;
/// Child poll interval.
const POLL_INTERVAL: Duration = Duration::from_millis(15);

/// `rustroad` pass a job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobKind {
    /// `rustroad macro-place`.
    MacroPlace,
    /// `rustroad place`.
    Place,
    /// `rustroad clock-tree`.
    ClockTree,
    /// `rustroad resize`.
    Resize,
    /// `rustroad route`.
    Route,
    /// `rustroad close-antenna`.
    CloseAntenna,
    /// `rustroad ir-drop`.
    IrDrop,
    /// `rustroad pin-plan`.
    PinPlan,
}

impl JobKind {
    /// Every kind in flow order.
    pub const ALL: [Self; 8] = [
        Self::MacroPlace,
        Self::Place,
        Self::ClockTree,
        Self::Resize,
        Self::Route,
        Self::CloseAntenna,
        Self::IrDrop,
        Self::PinPlan,
    ];

    /// `rustroad` subcommand name.
    #[must_use]
    pub const fn subcommand(self) -> &'static str {
        match self {
            Self::MacroPlace => "macro-place",
            Self::Place => "place",
            Self::ClockTree => "clock-tree",
            Self::Resize => "resize",
            Self::Route => "route",
            Self::CloseAntenna => "close-antenna",
            Self::IrDrop => "ir-drop",
            Self::PinPlan => "pin-plan",
        }
    }

    /// Display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MacroPlace => "Macro Place",
            Self::Place => "Place",
            Self::ClockTree => "Clock Tree",
            Self::Resize => "Resize",
            Self::Route => "Route",
            Self::CloseAntenna => "Close Antenna",
            Self::IrDrop => "IR Drop",
            Self::PinPlan => "Pin Plan",
        }
    }

    /// Does this pass publish a workspace revision (and therefore take `--base-rev`)?
    #[must_use]
    pub const fn writes_revision(self) -> bool {
        matches!(
            self,
            Self::Place | Self::ClockTree | Self::Resize | Self::Route | Self::CloseAntenna
        )
    }

    /// Does this pass operate on the `-w` workspace?
    #[must_use]
    pub const fn uses_workspace(self) -> bool {
        !matches!(self, Self::MacroPlace | Self::PinPlan)
    }

    /// Placeholder of the pass-specific arguments the user must supply.
    #[must_use]
    pub const fn args_template(self) -> &'static str {
        match self {
            Self::MacroPlace => {
                "--tech-lef <tech.lef> --cell-lef <cells.lef> --netlist <top.v> --floorplan floorplan.json --out-floorplan floorplan.mp.json"
            }
            Self::Place | Self::ClockTree => "",
            Self::Resize => "--lib tt=<std.lib> --sdc <top.sdc>",
            Self::Route => "--scope all --config <route.json>",
            Self::CloseAntenna => "<close-antenna args>",
            Self::IrDrop => "--pdk <pdk> --vdd 1.2 --uniform-power-w 0.05",
            Self::PinPlan => {
                "--def <placed.def> --lef <tech.lef> --master <MASTER> --manifest <abstract.json> --out-abstract <planned.json>"
            }
        }
    }
}

/// A fully specified process to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSpec {
    /// Pass kind.
    pub kind: JobKind,
    /// Executable (normally the running `rustroad` binary).
    pub program: PathBuf,
    /// Arguments.
    pub args: Vec<String>,
}

impl JobSpec {
    /// `rustroad [-w ws] <subcommand> [--base-rev rev] <extra...>` for `kind`.
    #[must_use]
    pub fn rustroad(
        kind: JobKind,
        program: &Path,
        workspace: Option<&Path>,
        base_rev: Option<&str>,
        extra: &[String],
    ) -> Self {
        let mut args = Vec::new();
        if kind.uses_workspace()
            && let Some(ws) = workspace
        {
            args.push("-w".to_owned());
            args.push(ws.display().to_string());
        }
        args.push(kind.subcommand().to_owned());
        if kind.writes_revision()
            && let Some(rev) = base_rev
        {
            args.push("--base-rev".to_owned());
            args.push(rev.to_owned());
        }
        args.extend(extra.iter().cloned());
        Self {
            kind,
            program: program.to_path_buf(),
            args,
        }
    }

    /// Arbitrary process labelled as `kind` (tests, custom scripts).
    #[must_use]
    pub fn custom(kind: JobKind, program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            kind,
            program: program.into(),
            args,
        }
    }

    /// Shell-quoted command line (for the CLI replay console).
    #[must_use]
    pub fn command_line(&self) -> String {
        let program = self.program.file_name().map_or_else(
            || self.program.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        std::iter::once(program)
            .chain(self.args.iter().cloned())
            .map(|a| crate::editor::shell_quote(&a))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Status of the background job slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStatus {
    /// Nothing ran yet.
    Idle,
    /// A job is running.
    Running(JobKind),
    /// Last job exited 0.
    Succeeded(JobKind),
    /// Last job failed.
    Failed {
        /// Pass kind.
        kind: JobKind,
        /// Exit code (`None` when killed by a signal or never started).
        code: Option<i32>,
        /// Failure summary.
        message: String,
    },
    /// Last job was cancelled.
    Cancelled(JobKind),
}

impl JobStatus {
    /// Short label for status badges.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Idle => "idle".to_owned(),
            Self::Running(k) => format!("running {}", k.subcommand()),
            Self::Succeeded(k) => format!("{} ok", k.subcommand()),
            Self::Failed { kind, code, .. } => match code {
                Some(c) => format!("{} failed (exit {c})", kind.subcommand()),
                None => format!("{} failed", kind.subcommand()),
            },
            Self::Cancelled(k) => format!("{} cancelled", k.subcommand()),
        }
    }

    /// Is a job running?
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self, Self::Running(_))
    }
}

/// Completion event of one job, consumed on the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobEvent {
    /// Final status.
    pub status: JobStatus,
    /// Wall time.
    pub elapsed: Duration,
    /// `true` when the pass exited 0 and wrote a revision: reload the workspace.
    pub reload_workspace: bool,
    /// Command line that ran.
    pub command_line: String,
}

type Tail = Arc<Mutex<VecDeque<String>>>;

struct RunningJob {
    kind: JobKind,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<JobEvent>,
    started: Instant,
}

/// Single-slot background job runner.
pub struct BackgroundJobs {
    running: Option<RunningJob>,
    status: JobStatus,
    tail: Tail,
    wake: Option<JobWakeFn>,
    history: Vec<JobEvent>,
}

impl fmt::Debug for BackgroundJobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundJobs")
            .field("status", &self.status)
            .field("history", &self.history.len())
            .finish_non_exhaustive()
    }
}

impl Default for BackgroundJobs {
    fn default() -> Self {
        Self {
            running: None,
            status: JobStatus::Idle,
            tail: Arc::new(Mutex::new(VecDeque::new())),
            wake: None,
            history: Vec::new(),
        }
    }
}

fn push_line(tail: &Tail, line: String) {
    let mut guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.len() >= JOB_TAIL_LINES {
        guard.pop_front();
    }
    guard.push_back(line);
}

fn spawn_reader<R: Read + Send + 'static>(
    stream: R,
    tail: Tail,
    prefix: &'static str,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("rustroad-job-tail".to_owned())
        .spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        buf.truncate(MAX_LINE_BYTES);
                        let text = String::from_utf8_lossy(&buf);
                        push_line(&tail, format!("{prefix}{}", text.trim_end()));
                    }
                }
            }
        })
        .ok()
}

/// Give the output readers a bounded grace period to drain (a killed shell's grandchild may
/// keep a pipe open; never wait on it indefinitely).
fn drain_readers(readers: Vec<thread::JoinHandle<()>>) {
    let deadline = Instant::now() + Duration::from_millis(750);
    for r in readers {
        while !r.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if r.is_finished() {
            let _ = r.join();
        }
    }
}

fn supervise(mut child: Child, cancel: &AtomicBool, kind: JobKind) -> JobStatus {
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return JobStatus::Cancelled(kind);
        }
        match child.try_wait() {
            Ok(Some(exit)) => {
                return if exit.success() {
                    JobStatus::Succeeded(kind)
                } else {
                    JobStatus::Failed {
                        kind,
                        code: exit.code(),
                        message: format!("{} exited with {exit}", kind.subcommand()),
                    }
                };
            }
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(e) => {
                let _ = child.kill();
                return JobStatus::Failed {
                    kind,
                    code: None,
                    message: format!("wait failed: {e}"),
                };
            }
        }
    }
}

impl BackgroundJobs {
    /// Runner with an event-loop wake callback.
    #[must_use]
    pub fn with_wake(wake: JobWakeFn) -> Self {
        Self {
            wake: Some(wake),
            ..Self::default()
        }
    }

    /// Install / replace the wake callback.
    pub fn set_wake(&mut self, wake: Option<JobWakeFn>) {
        self.wake = wake;
    }

    /// Current status.
    #[must_use]
    pub fn status(&self) -> &JobStatus {
        &self.status
    }

    /// Is a job running?
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Elapsed time of the running job.
    #[must_use]
    pub fn elapsed(&self) -> Option<Duration> {
        self.running.as_ref().map(|r| r.started.elapsed())
    }

    /// Completed jobs, oldest first.
    #[must_use]
    pub fn history(&self) -> &[JobEvent] {
        &self.history
    }

    /// Snapshot of the captured output tail (`[out]` / `[err]` prefixed lines).
    #[must_use]
    pub fn output_tail(&self) -> Vec<String> {
        self.tail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Start `spec` on a worker thread.
    ///
    /// # Errors
    /// Another job is running, or the process cannot be spawned.
    pub fn spawn(&mut self, spec: JobSpec) -> Result<(), String> {
        if let Some(r) = &self.running {
            return Err(format!(
                "JOB_BUSY: {} is already running",
                r.kind.subcommand()
            ));
        }
        let command_line = spec.command_line();
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("JOB_SPAWN: {}: {e}", spec.program.display()))?;
        {
            let mut guard = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clear();
            guard.push_back(format!("$ {command_line}"));
        }
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.extend(spawn_reader(out, Arc::clone(&self.tail), ""));
        }
        if let Some(err) = child.stderr.take() {
            readers.extend(spawn_reader(err, Arc::clone(&self.tail), "[stderr] "));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let kind = spec.kind;
        let flag = Arc::clone(&cancel);
        let wake = self.wake.clone();
        let line = command_line.clone();
        let started = Instant::now();
        thread::Builder::new()
            .name(format!("rustroad-job-{}", kind.subcommand()))
            .spawn(move || {
                let status = supervise(child, &flag, kind);
                drain_readers(readers);
                let reload = matches!(status, JobStatus::Succeeded(k) if k.writes_revision());
                let event = JobEvent {
                    status,
                    elapsed: started.elapsed(),
                    reload_workspace: reload,
                    command_line: line,
                };
                if tx.send(event).is_ok()
                    && let Some(wake) = wake
                {
                    wake();
                }
            })
            .map_err(|e| format!("JOB_SPAWN: worker thread: {e}"))?;
        self.running = Some(RunningJob {
            kind,
            cancel,
            rx,
            started,
        });
        self.status = JobStatus::Running(kind);
        Ok(())
    }

    /// Request cooperative cancellation of the running job (the worker kills the child).
    /// Returns `false` when nothing is running.
    pub fn cancel(&self) -> bool {
        self.running.as_ref().is_some_and(|r| {
            r.cancel.store(true, Ordering::Relaxed);
            true
        })
    }

    fn finish(&mut self, event: JobEvent) -> JobEvent {
        self.running = None;
        self.status = event.status.clone();
        push_line(
            &self.tail,
            format!(
                "# {} in {:.2}s",
                event.status.label(),
                event.elapsed.as_secs_f64()
            ),
        );
        self.history.push(event.clone());
        if self.history.len() > 256 {
            self.history.remove(0);
        }
        event
    }

    /// Drain the finished job without blocking.
    pub fn poll(&mut self) -> Option<JobEvent> {
        let r = self.running.as_ref()?;
        let event = match r.rx.try_recv() {
            Ok(event) => event,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => JobEvent {
                status: JobStatus::Failed {
                    kind: r.kind,
                    code: None,
                    message: "job worker exited without reporting".into(),
                },
                elapsed: r.started.elapsed(),
                reload_workspace: false,
                command_line: String::new(),
            },
        };
        Some(self.finish(event))
    }

    /// Block until the running job finishes or `timeout` elapses (headless tests / CLI).
    pub fn wait(&mut self, timeout: Duration) -> Option<JobEvent> {
        let r = self.running.as_ref()?;
        let event = match r.rx.recv_timeout(timeout) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => return None,
            Err(mpsc::RecvTimeoutError::Disconnected) => JobEvent {
                status: JobStatus::Failed {
                    kind: r.kind,
                    code: None,
                    message: "job worker exited without reporting".into(),
                },
                elapsed: r.started.elapsed(),
                reload_workspace: false,
                command_line: String::new(),
            },
        };
        Some(self.finish(event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustroad_spec_builds_base_rev_args() {
        let spec = JobSpec::rustroad(
            JobKind::Place,
            Path::new("rustroad"),
            Some(Path::new("ws")),
            Some("rev3"),
            &[],
        );
        assert_eq!(spec.args, ["-w", "ws", "place", "--base-rev", "rev3"]);
        assert_eq!(spec.command_line(), "rustroad -w ws place --base-rev rev3");
        let pin = JobSpec::rustroad(
            JobKind::PinPlan,
            Path::new("rustroad"),
            Some(Path::new("ws")),
            Some("rev3"),
            &["--def".into(), "a b.def".into()],
        );
        assert_eq!(pin.command_line(), "rustroad pin-plan --def 'a b.def'");
    }

    #[test]
    fn missing_program_fails_to_spawn() {
        let mut jobs = BackgroundJobs::default();
        let err = jobs
            .spawn(JobSpec::custom(
                JobKind::Place,
                "rustroad-definitely-missing-binary",
                vec![],
            ))
            .unwrap_err();
        assert!(err.starts_with("JOB_SPAWN"), "{err}");
        assert_eq!(jobs.status(), &JobStatus::Idle);
    }
}
