use std::fs::{self, File};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::progress::{strip_ansi, LineParser, ParserKind, ProgressTracker, TaskProgress};
use crate::sources::{Source, SourceKey, container_update_command, which};

pub(crate) struct RunControl {
    pub(crate) cancel: AtomicBool,
    pub(crate) pgid: Mutex<Option<i32>>,
}

pub(crate) fn kill_group(pid: i32, signal: i32) {
    unsafe {
        libc::kill(-pid, signal);
    }
}

pub(crate) fn rooted(argv: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    if unsafe { libc::geteuid() } != 0 {
        if which("pkexec").is_some() {
            out.push("pkexec".to_string());
        } else {
            // No graphical askpass: fail at once instead of hanging.
            out.push("sudo".to_string());
            out.push("-n".to_string());
        }
    }
    out.extend(argv.iter().map(|s| s.to_string()));
    out
}

pub(crate) struct PlannedStep {
    pub(crate) argv: Vec<String>,
    pub(crate) env: Vec<(&'static str, &'static str)>,
    /// Shown in the progress card until the command reports its own phase.
    pub(crate) hint: &'static str,
    pub(crate) parser: ParserKind,
    /// True for `bootc upgrade` and `bootc switch`: progress comes as JSON.
    pub(crate) bootc: bool,
}

pub(crate) fn plan_steps(source: &Source) -> Vec<PlannedStep> {
    match source.key {
        SourceKey::Image => vec![PlannedStep {
            argv: rooted(&["bootc", "upgrade"]),
            env: Vec::new(),
            hint: "Updating the system image",
            parser: ParserKind::None,
            bootc: true,
        }],
        SourceKey::Flatpak => vec![
            PlannedStep {
                argv: rooted(&["flatpak", "update", "--system", "-y"]),
                env: Vec::new(),
                hint: "Updating system apps",
                parser: ParserKind::Flatpak,
                bootc: false,
            },
            PlannedStep {
                argv: vec![
                    "flatpak".into(),
                    "update".into(),
                    "--user".into(),
                    "-y".into(),
                ],
                env: Vec::new(),
                hint: "Updating user apps",
                parser: ParserKind::Flatpak,
                bootc: false,
            },
        ],
        SourceKey::Brew => {
            let brew = source.brew.clone().unwrap_or_else(|| "brew".to_string());
            let env = vec![
                ("HOMEBREW_NO_AUTO_UPDATE", "1"),
                ("HOMEBREW_NO_ENV_HINTS", "1"),
            ];
            vec![
                PlannedStep {
                    argv: vec![brew.clone(), "update".into()],
                    env: env.clone(),
                    hint: "Updating Homebrew",
                    parser: ParserKind::Brew,
                    bootc: false,
                },
                PlannedStep {
                    argv: vec![brew, "upgrade".into()],
                    env,
                    hint: "Upgrading packages",
                    parser: ParserKind::Brew,
                    bootc: false,
                },
            ]
        }
        SourceKey::Container(_) => {
            let container = match &source.container {
                Some(container) => container,
                None => return Vec::new(),
            };
            let command = container_update_command(&container.pm);
            vec![PlannedStep {
                argv: vec![
                    "distrobox".into(),
                    "enter".into(),
                    container.name.clone(),
                    "--".into(),
                    "sh".into(),
                    "-lc".into(),
                    command,
                ],
                env: Vec::new(),
                hint: "Updating container packages",
                parser: ParserKind::Generic,
                bootc: false,
            }]
        }
    }
}

pub(crate) enum RunEvent {
    /// A line for the details log. `replace` updates the last line, which is
    /// how progress bars written with a carriage return are shown.
    Log {
        text: String,
        replace: bool,
    },
    SourceStarted {
        key: SourceKey,
        name: String,
        desc: String,
    },
    SourceProgress {
        key: SourceKey,
        progress: TaskProgress,
    },
    SourceFinished {
        key: SourceKey,
        changed: bool,
        error: Option<String>,
    },
    Done {
        cancelled: bool,
        failed: Vec<String>,
        image_updated: bool,
    },
}

enum StepOutcome {
    Success,
    Failed(String),
    Cancelled,
}

enum LineUpdate {
    Append(String),
    Replace(String),
}

struct StepResult {
    outcome: StepOutcome,
    captured: String,
}

fn clean_text(bytes: &[u8]) -> String {
    let raw = String::from_utf8_lossy(bytes);
    strip_ansi(&raw)
        .trim_end_matches(['\r', ' '])
        .trim()
        .to_string()
}

/// Read the merged stdout/stderr of a command. Lines end with `\n`. A `\r`
/// (used by progress bars) updates the current line in place, and a line
/// without a newline is shown after a short pause. Escape codes are removed.
fn read_stream(file: File, tx: Sender<LineUpdate>) {
    let fd = file.as_raw_fd();
    let mut buf = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    let mut visible = false;
    loop {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
        if ready > 0 {
            let n = unsafe {
                libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
            };
            if n <= 0 {
                break;
            }
            let mut start = 0usize;
            for i in 0..n as usize {
                match buf[i] {
                    b'\n' => {
                        pending.extend_from_slice(&buf[start..i]);
                        start = i + 1;
                        let text = clean_text(&pending);
                        pending.clear();
                        if text.is_empty() {
                            if !visible {
                                let _ = tx.send(LineUpdate::Append(String::new()));
                            }
                        } else {
                            let update = if visible {
                                LineUpdate::Replace(text)
                            } else {
                                LineUpdate::Append(text)
                            };
                            let _ = tx.send(update);
                        }
                        visible = false;
                    }
                    b'\r' => {
                        pending.extend_from_slice(&buf[start..i]);
                        start = i + 1;
                        let text = clean_text(&pending);
                        pending.clear();
                        if !text.is_empty() {
                            let update = if visible {
                                LineUpdate::Replace(text)
                            } else {
                                LineUpdate::Append(text)
                            };
                            let _ = tx.send(update);
                            visible = true;
                        }
                    }
                    _ => {}
                }
            }
            pending.extend_from_slice(&buf[start..n as usize]);
        } else if ready == 0 {
            // Nothing new for a moment: show a line that has no newline yet.
            if !pending.is_empty() {
                let text = clean_text(&pending);
                pending.clear();
                if !text.is_empty() {
                    let update = if visible {
                        LineUpdate::Replace(text)
                    } else {
                        LineUpdate::Append(text)
                    };
                    let _ = tx.send(update);
                    visible = true;
                }
            }
        } else {
            break;
        }
    }
    if !pending.is_empty() {
        let text = clean_text(&pending);
        if !text.is_empty() {
            let _ = tx.send(LineUpdate::Append(text));
        }
    }
}

static FIFO_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_fifo_dir() -> PathBuf {
    let id = FIFO_COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "alyss-updater-progress-{}-{}",
        std::process::id(),
        id
    ))
}

/// Create a private directory (0700, not sticky) for the FIFOs.
/// The FIFOs cannot live directly in /tmp: with `fs.protected_fifos` set, root
/// (the pkexec/sudo child) gets EACCES when its shell opens a user-owned FIFO
/// in a sticky world-writable directory with O_CREAT.
fn create_fifo_dir(dir: &PathBuf) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(format!("could not create the progress channel: {err}"));
        }
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn make_fifo(path: &PathBuf) -> Result<(), String> {
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "could not create the progress channel".to_string())?;
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    if rc != 0 {
        return Err(format!(
            "could not create the progress channel: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn fifo_open(path: &PathBuf) -> Result<RawFd, String> {
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "could not open the progress channel".to_string())?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "could not open the progress channel: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(fd)
}

fn close_fd(fd: &mut Option<RawFd>) {
    if let Some(fd) = fd.take() {
        unsafe {
            libc::close(fd);
        }
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn wrapper_prefix_len(argv: &[String]) -> usize {
    let Some(first) = argv.first() else {
        return 0;
    };
    let name = first.rsplit('/').next().unwrap_or(first);
    match name {
        "pkexec" => 1,
        "sudo" => 2,
        _ => 0,
    }
}

/// Run a command under `sh -c` with an optional progress FIFO on fd 3.
/// A watchdog reads the cancel FIFO from fd 4: when the parent closes its end,
/// the watchdog stops the command. This also stops root processes (pkexec or
/// sudo), which the unprivileged app cannot signal directly.
fn root_wrapper_argv(
    argv: &[String],
    progress_fifo: Option<&PathBuf>,
    cancel_fifo: &PathBuf,
    keep_stdin: bool,
) -> Vec<String> {
    let prefix_len = wrapper_prefix_len(argv);
    let (prefix, program) = argv.split_at(prefix_len);
    let mut script = String::new();
    script.push_str(&format!(
        "exec 4<{}\n",
        shell_quote(&cancel_fifo.to_string_lossy())
    ));
    if keep_stdin {
        script.push_str("exec 5<&0\n");
        script.push_str("export TERM=xterm-256color COLUMNS=120 LINES=40\n");
    }
    script.push_str("setsid \"$0\" \"$@\"");
    if let Some(fifo) = progress_fifo {
        script.push_str(&format!(
            " --progress-fd 3 3>{}",
            shell_quote(&fifo.to_string_lossy())
        ));
    }
    if keep_stdin {
        script.push_str(" <&5");
    } else {
        script.push_str(" </dev/null");
    }
    script.push_str(" &\n");
    script.push_str("p=$!\n");
    script.push_str(
        "( while IFS= read -r _ <&4; do :; done; \
         kill -s TERM -- \"-$p\" 2>/dev/null; \
         sleep 0.4; \
         kill -s KILL -- \"-$p\" 2>/dev/null ) &\n",
    );
    script.push_str("w=$!\n");
    script.push_str("wait \"$p\"\n");
    script.push_str("rc=$?\n");
    script.push_str("kill \"$w\" 2>/dev/null\n");
    script.push_str("exit \"$rc\"\n");
    let mut wrapped: Vec<String> = prefix.to_vec();
    wrapped.push("sh".into());
    wrapped.push("-c".into());
    wrapped.push(script);
    wrapped.extend(program.iter().cloned());
    wrapped
}

fn read_progress_fifo(fd: RawFd, stop: Arc<AtomicBool>, tx: Sender<RunEvent>, key: SourceKey) {
    let mut tracker = ProgressTracker::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                pending.extend_from_slice(&buf[..n as usize]);
            } else {
                break;
            }
        }
        loop {
            let Some(position) = pending.iter().position(|&b| b == b'\n') else {
                break;
            };
            let line: Vec<u8> = pending.drain(..=position).collect();
            let text = String::from_utf8_lossy(&line[..line.len().saturating_sub(1)]).into_owned();
            if let Some(progress) = tracker.feed_json(&text, Instant::now()) {
                let _ = tx.send(RunEvent::SourceProgress { key, progress });
            }
        }
        if stop.load(Ordering::SeqCst) {
            if !pending.is_empty() {
                let text = String::from_utf8_lossy(&pending).into_owned();
                if let Some(progress) = tracker.feed_json(&text, Instant::now()) {
                    let _ = tx.send(RunEvent::SourceProgress { key, progress });
                }
                pending.clear();
            }
            break;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 40);
        }
    }
    unsafe {
        libc::close(fd);
    }
}

fn merged_output_pipe() -> Result<(RawFd, RawFd, RawFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err("could not create output pipe".into());
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    let write_fd_err = unsafe { libc::dup(write_fd) };
    if write_fd_err < 0 {
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        return Err("could not create output pipe".into());
    }
    Ok((read_fd, write_fd, write_fd_err))
}

fn open_pty() -> Result<(RawFd, RawFd), String> {
    let mut master: libc::c_int = 0;
    let mut slave: libc::c_int = 0;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err("could not create a pseudo-terminal".into());
    }
    let size = libc::winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(master, libc::TIOCSWINSZ, &size);
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    Ok((master, slave))
}

fn spawn_and_wait(
    step: &PlannedStep,
    ctrl: &RunControl,
    tx: &Sender<RunEvent>,
    key: SourceKey,
) -> StepResult {
    let mut parser: Option<LineParser> = None;
    let mut progress_reader: Option<(thread::JoinHandle<()>, Arc<AtomicBool>)> = None;
    let mut cancel_fd: Option<RawFd> = None;
    let mut cleanup_dir: Option<PathBuf> = None;
    let mut uses_wrapper = step.bootc;
    let (mut child, pid, line_rx) = if step.bootc {
        let dir = unique_fifo_dir();
        let prepared = (|| -> Result<(RawFd, RawFd), String> {
            create_fifo_dir(&dir)?;
            let progress = dir.join("progress.fifo");
            let cancel = dir.join("cancel.fifo");
            make_fifo(&progress)?;
            make_fifo(&cancel)?;
            let read_fd = fifo_open(&progress)?;
            match fifo_open(&cancel) {
                Ok(cancel) => Ok((read_fd, cancel)),
                Err(err) => {
                    unsafe { libc::close(read_fd) };
                    Err(err)
                }
            }
        })();
        let (read_fd, cancel_fd_raw) = match prepared {
            Ok(value) => value,
            Err(err) => {
                let _ = fs::remove_dir_all(&dir);
                return StepResult {
                    outcome: StepOutcome::Failed(err),
                    captured: String::new(),
                };
            }
        };
        let argv = root_wrapper_argv(
            &step.argv,
            Some(&dir.join("progress.fifo")),
            &dir.join("cancel.fifo"),
            false,
        );
        let (read_pipe, write_out, write_err) = match merged_output_pipe() {
            Ok(value) => value,
            Err(err) => {
                unsafe {
                    libc::close(read_fd);
                    libc::close(cancel_fd_raw);
                }
                let _ = fs::remove_dir_all(&dir);
                return StepResult {
                    outcome: StepOutcome::Failed(err),
                    captured: String::new(),
                };
            }
        };
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .envs(step.env.iter().map(|(k, v)| (*k, *v)))
            .stdin(Stdio::null())
            .process_group(0)
            .stdout(unsafe { Stdio::from_raw_fd(write_out) })
            .stderr(unsafe { Stdio::from_raw_fd(write_err) });
        let spawned = match cmd.spawn() {
            Ok(child) => {
                drop(cmd);
                child
            }
            Err(err) => {
                drop(cmd);
                unsafe {
                    libc::close(read_fd);
                    libc::close(read_pipe);
                    libc::close(cancel_fd_raw);
                }
                let _ = fs::remove_dir_all(&dir);
                return StepResult {
                    outcome: StepOutcome::Failed(format!("could not start command: {err}")),
                    captured: String::new(),
                };
            }
        };
        let pid = spawned.id() as i32;
        let (line_tx, rx) = mpsc::channel();
        let read_file = unsafe { File::from_raw_fd(read_pipe) };
        thread::spawn(move || read_stream(read_file, line_tx));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let tx_thread = tx.clone();
        let handle = thread::spawn(move || {
            read_progress_fifo(read_fd, stop_thread, tx_thread, key);
        });
        progress_reader = Some((handle, stop));
        cancel_fd = Some(cancel_fd_raw);
        cleanup_dir = Some(dir);
        (spawned, pid, rx)
    } else {
        let mut argv = step.argv.clone();
        if wrapper_prefix_len(&step.argv) > 0 {
            uses_wrapper = true;
            let dir = unique_fifo_dir();
            let prepared = (|| -> Result<RawFd, String> {
                create_fifo_dir(&dir)?;
                let cancel = dir.join("cancel.fifo");
                make_fifo(&cancel)?;
                fifo_open(&cancel)
            })();
            let cancel_fd_raw = match prepared {
                Ok(fd) => fd,
                Err(err) => {
                    let _ = fs::remove_dir_all(&dir);
                    return StepResult {
                        outcome: StepOutcome::Failed(err),
                        captured: String::new(),
                    };
                }
            };
            argv = root_wrapper_argv(&step.argv, None, &dir.join("cancel.fifo"), true);
            cancel_fd = Some(cancel_fd_raw);
            cleanup_dir = Some(dir);
        }
        let cleanup_before = |cancel_fd: &mut Option<RawFd>,
                              cleanup_dir: &mut Option<PathBuf>| {
            close_fd(cancel_fd);
            if let Some(dir) = cleanup_dir.take() {
                let _ = fs::remove_dir_all(dir);
            }
        };
        let (master, slave) = match open_pty() {
            Ok(value) => value,
            Err(err) => {
                cleanup_before(&mut cancel_fd, &mut cleanup_dir);
                return StepResult {
                    outcome: StepOutcome::Failed(err),
                    captured: String::new(),
                };
            }
        };
        let stdin_fd = unsafe { libc::dup(slave) };
        let stderr_fd = unsafe { libc::dup(slave) };
        if stdin_fd < 0 || stderr_fd < 0 {
            unsafe {
                libc::close(master);
                libc::close(slave);
                if stdin_fd >= 0 {
                    libc::close(stdin_fd);
                }
                if stderr_fd >= 0 {
                    libc::close(stderr_fd);
                }
            }
            cleanup_before(&mut cancel_fd, &mut cleanup_dir);
            return StepResult {
                outcome: StepOutcome::Failed("could not prepare the terminal".into()),
                captured: String::new(),
            };
        }
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .envs(step.env.iter().map(|(k, v)| (*k, *v)))
            .env("TERM", "xterm-256color")
            .env("COLUMNS", "120")
            .env("LINES", "40")
            .stdin(unsafe { Stdio::from_raw_fd(stdin_fd) })
            .stdout(unsafe { Stdio::from_raw_fd(slave) })
            .stderr(unsafe { Stdio::from_raw_fd(stderr_fd) });
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let _ = libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let spawned = match cmd.spawn() {
            Ok(child) => {
                drop(cmd);
                child
            }
            Err(err) => {
                drop(cmd);
                unsafe { libc::close(master) };
                cleanup_before(&mut cancel_fd, &mut cleanup_dir);
                return StepResult {
                    outcome: StepOutcome::Failed(format!("could not start command: {err}")),
                    captured: String::new(),
                };
            }
        };
        let pid = spawned.id() as i32;
        let (line_tx, rx) = mpsc::channel();
        let master_file = unsafe { File::from_raw_fd(master) };
        thread::spawn(move || read_stream(master_file, line_tx));
        parser = Some(LineParser::new(step.parser, step.hint));
        (spawned, pid, rx)
    };

    *ctrl.pgid.lock().unwrap() = Some(pid);

    let mut captured_lines: Vec<String> = Vec::new();
    let forward = |update: LineUpdate,
                   captured_lines: &mut Vec<String>,
                   parser: &mut Option<LineParser>| {
        let (text, replace) = match update {
            LineUpdate::Append(text) => (text, false),
            LineUpdate::Replace(text) => (text, true),
        };
        if replace && text.is_empty() {
            return;
        }
        if replace {
            if let Some(last) = captured_lines.last_mut() {
                *last = text.clone();
            } else {
                captured_lines.push(text.clone());
            }
        } else {
            captured_lines.push(text.clone());
            if text.is_empty() {
                return;
            }
        }
        let _ = tx.send(RunEvent::Log {
            text: text.clone(),
            replace,
        });
        if let Some(parser) = parser.as_mut() {
            if let Some(progress) = parser.feed(&text) {
                let _ = tx.send(RunEvent::SourceProgress { key, progress });
            }
        }
    };

    let mut status: Option<ExitStatus> = None;
    let mut wait_error: Option<String> = None;
    let mut term_sent = false;
    let mut kill_sent = false;
    let mut term_time: Option<Instant> = None;

    loop {
        loop {
            match line_rx.try_recv() {
                Ok(update) => forward(update, &mut captured_lines, &mut parser),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }

        if status.is_none() && wait_error.is_none() {
            match child.try_wait() {
                Ok(Some(code)) => status = Some(code),
                Ok(None) => {}
                Err(err) => wait_error = Some(err.to_string()),
            }
        }

        if status.is_some() || wait_error.is_some() {
            // Give the readers a short moment to flush the last lines.
            let deadline = Instant::now() + Duration::from_millis(100);
            loop {
                match line_rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(update) => forward(update, &mut captured_lines, &mut parser),
                    Err(RecvTimeoutError::Timeout) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            break;
        }

        if ctrl.cancel.load(Ordering::SeqCst) {
            if !term_sent {
                if uses_wrapper {
                    // Closing the cancel FIFO stops the command through the
                    // wrapper watchdog, also when it runs as root.
                    close_fd(&mut cancel_fd);
                } else {
                    kill_group(pid, libc::SIGTERM);
                }
                term_sent = true;
                term_time = Some(Instant::now());
            } else if !kill_sent
                && term_time
                    .map(|time| {
                        time.elapsed()
                            >= if uses_wrapper {
                                Duration::from_millis(1500)
                            } else {
                                Duration::from_millis(300)
                            }
                    })
                    .unwrap_or(false)
            {
                kill_group(pid, libc::SIGKILL);
                kill_sent = true;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }

    // The reader thread ends on EOF. Do not join it: a background grandchild
    // can keep the pipe open and block the update forever.
    close_fd(&mut cancel_fd);
    if let Some((handle, stop)) = progress_reader.take() {
        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
    }
    if let Some(dir) = cleanup_dir.take() {
        let _ = fs::remove_dir_all(dir);
    }

    {
        let mut guard = ctrl.pgid.lock().unwrap();
        if *guard == Some(pid) {
            *guard = None;
        }
    }

    let outcome = if ctrl.cancel.load(Ordering::SeqCst) {
        StepOutcome::Cancelled
    } else if let Some(err) = wait_error {
        StepOutcome::Failed(format!("wait failed: {err}"))
    } else {
        match status {
            Some(code) if code.success() => StepOutcome::Success,
            Some(code) => StepOutcome::Failed(match code.code() {
                Some(code) => format!("exited with code {code}"),
                None => "was terminated by a signal".to_string(),
            }),
            None => StepOutcome::Failed("did not finish".to_string()),
        }
    };

    let captured = if captured_lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", captured_lines.join("\n"))
    };
    StepResult { outcome, captured }
}

/// Returns true only when `bootc upgrade` clearly staged a new system image.
fn image_output_shows_update(output: &str) -> bool {
    let lower = output.to_lowercase();
    let no_change = [
        "no changes in",
        "no update available",
        "image specification is unchanged",
        "staged update present, not changed",
        "update already staged",
    ];
    if no_change.iter().any(|marker| lower.contains(marker)) {
        return false;
    }
    let changed = [
        "queued for next boot",
        "update available for",
        "staged deployment will now be applied",
    ];
    changed.iter().any(|marker| lower.contains(marker))
}

fn source_changed(source: &Source, captured: &str) -> bool {
    let lower = captured.to_ascii_lowercase();
    match source.key {
        SourceKey::Image => image_output_shows_update(captured),
        SourceKey::Flatpak => {
            let unchanged = lower.contains("nothing to do")
                || lower.contains("already up to date")
                || lower.contains("no updates");
            !unchanged
        }
        SourceKey::Brew => {
            lower.contains("==> upgrading")
                || lower.contains("==> pouring")
                || lower.contains("==> downloading")
        }
        SourceKey::Container(_) => {
            let unchanged = lower.contains("nothing to do")
                || lower.contains("there is nothing to do")
                || lower.contains("no packages marked for update")
                || lower.contains("already up to date")
                || lower.contains("0 upgraded, 0 newly installed")
                || lower.contains("is up to date");
            !unchanged
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ImageCheck {
    /// A new image is already downloaded and waiting for a reboot.
    Staged,
    /// A newer image can be downloaded now.
    Available,
    /// The system image is already the latest.
    UpToDate,
}

/// Read `ostree admin status` output and tell if an image is staged.
fn staged_from_ostree_status(output: &str) -> bool {
    output.lines().any(|line| line.contains("(staged)"))
}

/// True when a new system image is downloaded but not applied yet.
fn staged_image_present() -> bool {
    if which("ostree").is_some() {
        if let Ok(out) = Command::new("ostree")
            .args(["admin", "status"])
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                return staged_from_ostree_status(&text);
            }
        }
    }
    let argv = rooted(&["bootc", "status", "--format", "json"]);
    if let Ok(out) = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                return value
                    .get("status")
                    .and_then(|s| s.get("staged"))
                    .map(|s| !s.is_null())
                    .unwrap_or(false);
            }
        }
    }
    false
}

/// Read the output of `bootc upgrade --check`.
fn classify_image_check(output: &str) -> ImageCheck {
    let lower = output.to_lowercase();
    let no_change = [
        "no changes in",
        "no update available",
        "image specification is unchanged",
        "already up to date",
    ];
    if no_change.iter().any(|marker| lower.contains(marker)) {
        return ImageCheck::UpToDate;
    }
    let changed = [
        "update available",
        "queued for next boot",
        "staged deployment will now be applied",
    ];
    if changed.iter().any(|marker| lower.contains(marker)) {
        return ImageCheck::Available;
    }
    ImageCheck::UpToDate
}

/// Check the state of the system image: staged, update available or latest.
pub(crate) fn check_image_update() -> Result<ImageCheck, String> {
    if staged_image_present() {
        return Ok(ImageCheck::Staged);
    }
    let argv = rooted(&["bootc", "upgrade", "--check"]);
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Could not check the system image: {e}"))?;
    let output = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        if matches!(out.status.code(), Some(126) | Some(127)) {
            return Err("Could not check the system image: authentication was canceled.".into());
        }
        let detail = output
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.trim().to_string())
            .unwrap_or_else(|| "unknown error".to_string());
        return Err(format!("Could not check the system image: {detail}"));
    }
    Ok(classify_image_check(&output))
}

pub(crate) fn run_update(
    selected: Vec<SourceKey>,
    sources: Vec<Source>,
    ctrl: std::sync::Arc<RunControl>,
    tx: Sender<RunEvent>,
) {
    let chosen: Vec<Source> = sources
        .into_iter()
        .filter(|s| s.available && selected.contains(&s.key))
        .collect();

    let mut failed: Vec<String> = Vec::new();
    let mut image_updated = false;
    let mut cancelled = false;

    for source in &chosen {
        if ctrl.cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        let _ = tx.send(RunEvent::SourceStarted {
            key: source.key,
            name: source.name.clone(),
            desc: source.desc.clone(),
        });
        let steps = plan_steps(source);
        let _ = tx.send(RunEvent::SourceProgress {
            key: source.key,
            progress: TaskProgress::preparing(
                steps
                    .first()
                    .map(|step| step.hint)
                    .unwrap_or("Updating"),
            ),
        });
        let _ = tx.send(RunEvent::Log {
            text: format!("▸ {}", source.name),
            replace: false,
        });

        let mut errors: Vec<String> = Vec::new();
        let mut captured = String::new();
        for step in &steps {
            if ctrl.cancel.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }
            let _ = tx.send(RunEvent::Log {
                text: format!("$ {}", step.argv.join(" ")),
                replace: false,
            });
            let _ = tx.send(RunEvent::SourceProgress {
                key: source.key,
                progress: TaskProgress::preparing(step.hint),
            });
            let result = spawn_and_wait(step, &ctrl, &tx, source.key);
            captured.push_str(&result.captured);
            match result.outcome {
                StepOutcome::Success => {}
                StepOutcome::Failed(msg) => {
                    let _ = tx.send(RunEvent::Log {
                        text: format!("✗ {msg}"),
                        replace: false,
                    });
                    errors.push(msg);
                }
                StepOutcome::Cancelled => {
                    cancelled = true;
                    break;
                }
            }
        }
        if cancelled || ctrl.cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        if errors.is_empty() {
            let changed = source_changed(source, &captured);
            let _ = tx.send(RunEvent::Log {
                text: format!(
                    "✓ {} {}",
                    source.name,
                    if changed {
                        "updated"
                    } else {
                        "is already up to date"
                    }
                ),
                replace: false,
            });
            if source.key == SourceKey::Image && changed {
                image_updated = true;
            }
            let _ = tx.send(RunEvent::SourceFinished {
                key: source.key,
                changed,
                error: None,
            });
        } else {
            failed.push(source.name.to_string());
            let _ = tx.send(RunEvent::Log {
                text: format!("✗ {} finished with errors", source.name),
                replace: false,
            });
            let _ = tx.send(RunEvent::SourceFinished {
                key: source.key,
                changed: false,
                error: Some(errors.join(", ")),
            });
        }
    }

    if cancelled {
        image_updated = false;
        let _ = tx.send(RunEvent::Log {
            text: "Update canceled.".into(),
            replace: false,
        });
    } else {
        if image_updated {
            let _ = tx.send(RunEvent::Log {
                text: "The new system image is ready. Reboot to use it.".into(),
                replace: false,
            });
        }
        if failed.is_empty() {
            let _ = tx.send(RunEvent::Log {
                text: "Update complete.".into(),
                replace: false,
            });
        } else {
            let _ = tx.send(RunEvent::Log {
                text: format!("Finished with errors: {}", failed.join(", ")),
                replace: false,
            });
        }
    }
    let _ = tx.send(RunEvent::Done {
        cancelled,
        failed,
        image_updated,
    });
}

/// Rebase the system to the stable or unstable image and stream the progress.
pub(crate) fn run_switch(
    stable: bool,
    ctrl: std::sync::Arc<RunControl>,
    tx: Sender<RunEvent>,
) {
    let argv = crate::settings::switch_command(stable);
    let target = if stable { "Stable" } else { "Unstable" };
    let step = PlannedStep {
        argv,
        env: Vec::new(),
        hint: if stable {
            "Switching to Stable"
        } else {
            "Switching to Unstable"
        },
        parser: ParserKind::None,
        bootc: true,
    };
    let _ = tx.send(RunEvent::SourceStarted {
        key: SourceKey::Image,
        name: format!("Alyss {target}"),
        desc: format!("Switching the system image to the {target} channel"),
    });
    let _ = tx.send(RunEvent::Log {
        text: format!("▸ Switch to Alyss {target}"),
        replace: false,
    });
    let _ = tx.send(RunEvent::Log {
        text: format!("$ {}", step.argv.join(" ")),
        replace: false,
    });
    let _ = tx.send(RunEvent::SourceProgress {
        key: SourceKey::Image,
        progress: TaskProgress::preparing(step.hint),
    });

    let result = spawn_and_wait(&step, &ctrl, &tx, SourceKey::Image);
    let cancelled = matches!(result.outcome, StepOutcome::Cancelled)
        || ctrl.cancel.load(Ordering::SeqCst);
    let mut failed = Vec::new();
    let mut image_updated = false;
    if cancelled {
        let _ = tx.send(RunEvent::Log {
            text: "Switch canceled.".into(),
            replace: false,
        });
    } else {
        match result.outcome {
            StepOutcome::Success => {
                image_updated = true;
                let _ = tx.send(RunEvent::Log {
                    text: "✓ Alyss switched".into(),
                    replace: false,
                });
                let _ = tx.send(RunEvent::Log {
                    text: "Reboot to boot into the new version.".into(),
                    replace: false,
                });
                let _ = tx.send(RunEvent::SourceFinished {
                    key: SourceKey::Image,
                    changed: true,
                    error: None,
                });
            }
            StepOutcome::Failed(msg) => {
                let _ = tx.send(RunEvent::Log {
                    text: format!("✗ {msg}"),
                    replace: false,
                });
                failed.push(format!("Switch to {target}"));
                let _ = tx.send(RunEvent::Log {
                    text: format!("Finished with errors: {}", failed.join(", ")),
                    replace: false,
                });
                let _ = tx.send(RunEvent::SourceFinished {
                    key: SourceKey::Image,
                    changed: false,
                    error: Some(msg),
                });
            }
            StepOutcome::Cancelled => {}
        }
    }
    let _ = tx.send(RunEvent::Done {
        cancelled,
        failed,
        image_updated,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileTypeExt;

    fn step(argv: &[&str], parser: ParserKind, bootc: bool) -> PlannedStep {
        PlannedStep {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            env: Vec::new(),
            hint: "Testing",
            parser,
            bootc,
        }
    }

    fn new_ctrl() -> Arc<RunControl> {
        Arc::new(RunControl {
            cancel: AtomicBool::new(false),
            pgid: Mutex::new(None),
        })
    }

    #[test]
    fn step_finishes_and_captures_output() {
        let ctrl = new_ctrl();
        let (tx, _rx) = mpsc::channel();
        let result = spawn_and_wait(
            &step(&["sh", "-c", "echo out; echo err >&2"], ParserKind::None, false),
            &ctrl,
            &tx,
            SourceKey::Image,
        );
        assert!(matches!(result.outcome, StepOutcome::Success));
        assert!(result.captured.contains("out"));
        assert!(result.captured.contains("err"));
    }

    #[test]
    fn cancel_stops_running_command() {
        let ctrl = new_ctrl();
        let (tx, _rx) = mpsc::channel();
        let cancel = ctrl.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            cancel.cancel.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let result = spawn_and_wait(
            &step(&["sh", "-c", "sleep 30"], ParserKind::None, false),
            &ctrl,
            &tx,
            SourceKey::Image,
        );
        handle.join().unwrap();
        assert!(matches!(result.outcome, StepOutcome::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn progress_updates_replace_current_line() {
        let ctrl = new_ctrl();
        let (tx, rx) = mpsc::channel();
        let result = spawn_and_wait(
            &step(
                &["sh", "-c", r"printf 'start\n10%%\r20%%\r30%%\ndone'"],
                ParserKind::None,
                false,
            ),
            &ctrl,
            &tx,
            SourceKey::Image,
        );
        assert!(matches!(result.outcome, StepOutcome::Success));
        let mut lines: Vec<String> = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                RunEvent::Log { text, replace } => {
                    if replace {
                        if let Some(last) = lines.last_mut() {
                            *last = text;
                        } else {
                            lines.push(text);
                        }
                    } else {
                        lines.push(text);
                    }
                }
                RunEvent::Done { .. } => {}
                _ => {}
            }
        }
        assert_eq!(lines, vec!["start", "30%", "done"]);
        assert!(result.captured.contains("30%"));
        assert!(result.captured.contains("done"));
        assert!(!result.captured.contains("10%"));
    }

    #[test]
    fn fifo_lives_in_private_directory() {
        let dir = unique_fifo_dir();
        let _ = fs::remove_dir_all(&dir);
        create_fifo_dir(&dir).unwrap();
        let fifo = dir.join("progress.fifo");
        make_fifo(&fifo).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700);
        assert_eq!(mode & 0o1000, 0, "sticky directories trigger protected_fifos");
        let file_type = fs::metadata(&fifo).unwrap().file_type();
        assert!(file_type.is_fifo());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_stops_bootc_command_at_once() {
        let dir = std::env::temp_dir().join(format!("alyss-updater-cancel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-bootc");
        fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let ctrl = new_ctrl();
        let (tx, _rx) = mpsc::channel();
        let cancel = ctrl.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            cancel.cancel.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let result = spawn_and_wait(
            &step(
                &[script.to_str().unwrap(), "upgrade"],
                ParserKind::None,
                true,
            ),
            &ctrl,
            &tx,
            SourceKey::Image,
        );
        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(matches!(result.outcome, StepOutcome::Cancelled));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "bootc command did not stop right after cancel"
        );
    }

    #[test]
    fn bootc_progress_json_is_streamed_to_the_app() {
        let dir = std::env::temp_dir().join(format!("alyss-updater-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let script = dir.join("fake-bootc");
        fs::write(
            &script,
            r#"#!/bin/sh
printf '{"type":"Start","version":"1.0"}\n' >&3
printf '{"type":"ProgressBytes","task":"pulling","description":"Pulling image","id":"test","bytesCached":0,"bytes":52428800,"bytesTotal":104857600,"stepsCached":0,"steps":2,"stepsTotal":8,"subtasks":[{"subtask":"ostree_chunk","description":"OSTree Chunk:","id":"sha256:abcdef0123456789","bytesCached":0,"bytes":26214400,"bytesTotal":26214400}]}\n' >&3
echo "Queued for next boot: test"
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let ctrl = new_ctrl();
        let (tx, rx) = mpsc::channel();
        let result = spawn_and_wait(
            &step(
                &[script.to_str().unwrap(), "upgrade"],
                ParserKind::None,
                true,
            ),
            &ctrl,
            &tx,
            SourceKey::Image,
        );
        let _ = fs::remove_dir_all(&dir);
        assert!(matches!(result.outcome, StepOutcome::Success), "fake bootc failed");
        assert!(result.captured.contains("Queued for next boot"));
        let mut last_progress: Option<TaskProgress> = None;
        while let Ok(event) = rx.try_recv() {
            if let RunEvent::SourceProgress { progress, .. } = event {
                last_progress = Some(progress);
            }
        }
        let progress = last_progress.expect("progress events were sent");
        assert_eq!(progress.title, "Pulling image");
        assert_eq!(progress.steps_total, 8);
        assert_eq!(progress.steps_done, 2);
        assert_eq!(progress.bytes_total, 104857600);
        assert!((progress.percent.unwrap() - 50.0).abs() < 0.01);
        assert_eq!(progress.layers.len(), 1);
    }

    #[test]
    fn ptty_step_reports_parser_progress() {
        // A pty is a terminal, so the command can write carriage-return
        // progress lines and the parser sees clean text.
        let ctrl = new_ctrl();
        let (tx, rx) = mpsc::channel();
        let result = spawn_and_wait(
            &step(
                &[
                    "sh",
                    "-c",
                    r"printf '\033[32mUpdating 1/3\033[0m\n'; printf 'Updating 2/3\n'",
                ],
                ParserKind::Flatpak,
                false,
            ),
            &ctrl,
            &tx,
            SourceKey::Flatpak,
        );
        assert!(matches!(result.outcome, StepOutcome::Success));
        let mut last_progress: Option<TaskProgress> = None;
        while let Ok(event) = rx.try_recv() {
            if let RunEvent::SourceProgress { progress, .. } = event {
                last_progress = Some(progress);
            }
        }
        let progress = last_progress.expect("progress events were sent");
        assert_eq!(progress.steps_done, 2);
        assert_eq!(progress.steps_total, 3);
    }

    #[test]
    fn image_check_classification() {
        assert_eq!(
            classify_image_check("No changes in: quay.io/alyss:latest"),
            ImageCheck::UpToDate
        );
        assert_eq!(
            classify_image_check("Update available for: quay.io/alyss:latest"),
            ImageCheck::Available
        );
        assert_eq!(
            classify_image_check("Queued for next boot: quay.io/alyss:latest"),
            ImageCheck::Available
        );
        assert!(staged_from_ostree_status(
            "  default abc.0 (staged)\n* default def.0"
        ));
        assert!(!staged_from_ostree_status("* default def.0"));
    }

    #[test]
    fn image_update_detection() {
        assert!(image_output_shows_update("Queued for next boot: quay.io/alyss:latest"));
        assert!(!image_output_shows_update("No changes in: quay.io/alyss:latest"));
        assert!(!image_output_shows_update("No update available."));
        assert!(!image_output_shows_update("Staged update present, not changed"));
    }
}
