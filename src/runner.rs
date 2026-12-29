use std::{
    fs,
    io::{self, Write},
    os::fd::AsRawFd,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::PathBuf,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
type TestSpawnHook = Arc<dyn Fn(&mut Command) -> std::io::Result<Child> + Send + Sync>;

use serde::Deserialize;
use tempfile::NamedTempFile;

use crate::{HashaiError, config::CodexConfig};

pub(crate) const OUTPUT_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "command": { "type": "string", "minLength": 1 },
    "risk": { "type": "string", "enum": ["safe", "review", "dangerous"] }
  },
  "required": ["command", "risk"],
  "additionalProperties": false
}"#;
const EXECUTABLE_BUSY_RETRY_WINDOW: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub struct RunRequest {
    pub executable: PathBuf,
    pub prompt: String,
    pub current_dir: PathBuf,
    pub codex: CodexConfig,
    pub timeout: Duration,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Risk {
    Safe,
    Review,
    Dangerous,
}

impl Risk {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Review => "review",
            Self::Dangerous => "dangerous",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Generation {
    pub command: String,
    pub risk: Risk,
}

#[derive(Default)]
pub struct CodexRunner {
    #[cfg(test)]
    spawn_hook: Option<TestSpawnHook>,
}

impl CodexRunner {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn with_test_spawn(spawn_hook: TestSpawnHook) -> Self {
        Self {
            spawn_hook: Some(spawn_hook),
        }
    }

    pub fn run(
        &self,
        request: RunRequest,
        cancelled: &AtomicBool,
    ) -> Result<Generation, HashaiError> {
        if request.codex.model.trim().is_empty() {
            return Err(HashaiError::ArgumentOrConfig(
                "no Codex model was selected".to_owned(),
            ));
        }
        if cancelled.load(Ordering::SeqCst) {
            return Err(HashaiError::Cancelled(
                "Codex generation was cancelled".to_owned(),
            ));
        }

        let mut schema = private_temp_file()?;
        schema.write_all(OUTPUT_SCHEMA.as_bytes())?;
        schema.flush()?;
        let output = private_temp_file()?;
        let stderr = private_temp_file()?;
        let stderr_writer = stderr.reopen()?;

        let mut command = Command::new(&request.executable);
        command
            .arg("exec")
            .arg("-")
            .args(["--ephemeral", "--ignore-user-config", "--ignore-rules"])
            .arg("--model")
            .arg(&request.codex.model)
            .arg("--config")
            .arg(format!(
                "model_reasoning_effort=\"{}\"",
                request.codex.reasoning_effort
            ))
            .args(["--config", "project_doc_max_bytes=0"])
            .args(["--config", "project_doc_fallback_filenames=[]"])
            .args(["--sandbox", "read-only"])
            .args(["--disable", "shell_tool"])
            .args(["--disable", "browser_use"])
            .args(["--disable", "computer_use"])
            .args(["--disable", "apps"])
            .arg("--skip-git-repo-check")
            .arg("--output-schema")
            .arg(schema.path())
            .arg("--output-last-message")
            .arg(output.path())
            .current_dir(&request.current_dir)
            .env_remove("HASHAI_BASH_FOREGROUND_HANDOFF")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_writer));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }

        let mut child =
            retry_executable_busy(Instant::now() + EXECUTABLE_BUSY_RETRY_WINDOW, || {
                self.spawn(&mut command)
            })
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => HashaiError::CodexNotFound(format!(
                    "Codex CLI was not found at {}; install Codex CLI and run `codex login`",
                    request.executable.display()
                )),
                _ => HashaiError::Io(std::io::Error::new(
                    error.kind(),
                    format!(
                        "failed to start Codex CLI at {}: {error}",
                        request.executable.display()
                    ),
                )),
            })?;
        // Spawn retries are outside the deadline; prompt transfer and execution share it.
        let started = Instant::now();
        let status = match supervise(&mut child, &request, cancelled, started) {
            Ok(status) => status,
            Err(error) => {
                terminate_process_group(&mut child)?;
                return Err(error);
            }
        };

        if !status.success() {
            let stderr = fs::read(stderr.path()).unwrap_or_default();
            let output = fs::read(output.path()).unwrap_or_default();
            return Err(classify_stderr(&stderr, &status, output.len()));
        }
        parse_generation(&fs::read_to_string(output.path())?)
    }

    fn spawn(&self, command: &mut Command) -> std::io::Result<Child> {
        #[cfg(test)]
        if let Some(spawn_hook) = &self.spawn_hook {
            return spawn_hook(command);
        }
        command.spawn()
    }
}

fn supervise(
    child: &mut Child,
    request: &RunRequest,
    cancelled: &AtomicBool,
    started: Instant,
) -> Result<ExitStatus, HashaiError> {
    let monitor_interval = || {
        if cancelled.load(Ordering::SeqCst) {
            return Err(HashaiError::Cancelled(
                "Codex generation was cancelled".to_owned(),
            ));
        }
        let remaining = request.timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(HashaiError::Timeout(format!(
                "Codex generation exceeded the {} second timeout",
                request.timeout.as_secs_f64()
            )));
        }
        Ok(remaining.min(Duration::from_millis(10)))
    };

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing Codex stdin pipe"))?;
    set_nonblocking(&stdin)?;
    let mut pending = request.prompt.as_bytes();
    while !pending.is_empty() {
        let interval = monitor_interval()?;
        // A helper may still consume stdin after the leader exits. Let the pipe
        // report an actual disconnect; classify the leader only after full delivery.
        match stdin.write(pending) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
            Ok(n) => pending = &pending[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait_for_writable(&stdin, interval)?,
            Err(e) => return Err(e.into()),
        }
    }
    drop(stdin); // Deliver EOF before waiting for output.
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        thread::sleep(monitor_interval()?);
    }
}

pub(crate) fn set_nonblocking(stdin: &impl AsRawFd) -> io::Result<()> {
    let fd = stdin.as_raw_fd();
    // SAFETY: stdin owns a live pipe descriptor; F_GETFL takes no additional argument.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_SETFL takes an integer flag set. Change only the parent's write end.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn wait_for_writable(stdin: &ChildStdin, interval: Duration) -> io::Result<()> {
    let mut fd = libc::pollfd {
        fd: stdin.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // poll has millisecond resolution. Avoid spinning for the last fraction of a tick.
    let millis = interval.as_millis().max(1) as libc::c_int;
    // SAFETY: fd is one live pollfd; interval is bounded by the 10 ms monitor tick.
    if unsafe { libc::poll(&mut fd, 1, millis) } == -1 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    // On timeout, interruption, or readiness, recheck controls before writing again.
    Ok(())
}

fn private_temp_file() -> Result<NamedTempFile, HashaiError> {
    let file = NamedTempFile::new()?;
    fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn retry_executable_busy<T>(
    deadline: Instant,
    mut operation: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    loop {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error)
                if error.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn terminate_process_group(child: &mut std::process::Child) -> Result<(), HashaiError> {
    let group = child.id() as i32;
    let mut leader_reaped = false;

    signal_process_group(group, libc::SIGTERM)?;
    if !wait_for_process_group_exit(
        child,
        group,
        Instant::now() + Duration::from_millis(200),
        &mut leader_reaped,
    )? {
        signal_process_group(group, libc::SIGKILL)?;
        // SIGKILL has been sent to every member of the process group. Do not
        // wait for `kill(-group, 0)` to become ESRCH here: an orphaned child
        // can remain a zombie until init reaps it, and zombies are already
        // dead even though kill(2) still reports them as existing.
        wait_for_leader_exit(
            child,
            Instant::now() + Duration::from_secs(2),
            &mut leader_reaped,
        )?;
        if !leader_reaped {
            return Err(HashaiError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Codex process leader did not exit after SIGKILL",
            )));
        }
    }

    if !leader_reaped {
        wait_for_leader_exit(
            child,
            Instant::now() + Duration::from_secs(2),
            &mut leader_reaped,
        )?;
        if !leader_reaped {
            return Err(HashaiError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Codex process leader did not exit after termination",
            )));
        }
    }
    Ok(())
}

fn wait_for_leader_exit(
    child: &mut std::process::Child,
    deadline: Instant,
    leader_reaped: &mut bool,
) -> Result<(), HashaiError> {
    while !*leader_reaped && Instant::now() < deadline {
        *leader_reaped = child.try_wait()?.is_some();
        if !*leader_reaped {
            thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

fn signal_process_group(group: i32, signal: i32) -> Result<(), HashaiError> {
    let result = unsafe { libc::kill(-group, signal) };
    if result == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error.into());
        }
    }
    Ok(())
}

fn wait_for_process_group_exit(
    child: &mut std::process::Child,
    group: i32,
    deadline: Instant,
    leader_reaped: &mut bool,
) -> Result<bool, HashaiError> {
    loop {
        if !*leader_reaped {
            *leader_reaped = child.try_wait()?.is_some();
        }
        if !process_group_exists(group)? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn process_group_exists(group: i32) -> Result<bool, HashaiError> {
    let result = unsafe { libc::kill(-group, 0) };
    if result == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(error.into()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CodexOutput {
    command: String,
    risk: Risk,
}

impl<'de> Deserialize<'de> for Risk {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match String::deserialize(deserializer)?.as_str() {
            "safe" => Ok(Self::Safe),
            "review" => Ok(Self::Review),
            "dangerous" => Ok(Self::Dangerous),
            _ => Err(serde::de::Error::custom(
                "risk must be safe, review, or dangerous",
            )),
        }
    }
}

pub(crate) fn parse_generation(output: &str) -> Result<Generation, HashaiError> {
    let parsed: CodexOutput = serde_json::from_str(output).map_err(|_| {
        HashaiError::InvalidOutput("provider returned invalid structured output".to_owned())
    })?;
    if parsed.command.trim().is_empty() {
        return Err(HashaiError::InvalidOutput(
            "provider returned an empty command".to_owned(),
        ));
    }
    Ok(Generation {
        command: parsed.command,
        risk: parsed.risk,
    })
}

fn classify_stderr(stderr: &[u8], status: &ExitStatus, output_bytes: usize) -> HashaiError {
    let stderr = String::from_utf8_lossy(stderr);
    let normalized = stderr.to_ascii_lowercase();
    if normalized.contains("codex login")
        || normalized.contains("not logged in")
        || normalized.contains("unauthenticated")
    {
        HashaiError::Unauthenticated("Codex CLI is not authenticated; run `codex login`".to_owned())
    } else if (normalized.contains("model") || normalized.contains("reasoning"))
        && (normalized.contains("unavailable")
            || normalized.contains("not available")
            || normalized.contains("unsupported"))
    {
        HashaiError::ModelUnavailable(
            "The configured Codex model or reasoning effort is unavailable; update hashai configuration".to_owned(),
        )
    } else {
        HashaiError::Io(std::io::Error::other(format!(
            "Codex CLI failed with {status}; stderr bytes: {}; output-file bytes: {output_bytes}",
            stderr.len()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExitCode;

    mod ready_process {
        include!("../tests/support/ready_process.rs");
    }

    #[test]
    fn short_deadline_terminates_ready_descendant_and_removes_both_files() {
        for cancel in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().to_owned();
            let flag = Arc::new(AtomicBool::new(false));
            let hook_flag = Arc::clone(&flag);
            let (tx, rx) = std::sync::mpsc::channel();
            // run() starts its real 100ms deadline on return from spawn.
            // Only hold this private test hook; never suspend the public runner.
            let runner = CodexRunner::with_test_spawn(Arc::new(move |command| {
                let mut child = command.spawn()?;
                match ready_process::Ready::observe(
                    &dir,
                    Instant::now() + ready_process::PREP_BUDGET,
                ) {
                    Ok(ready) => {
                        tx.send(ready).unwrap();
                        hook_flag.store(cancel, Ordering::SeqCst);
                        Ok(child)
                    }
                    Err(e) => {
                        terminate_process_group(&mut child).map_err(io::Error::other)?;
                        Err(e)
                    }
                }
            }));
            let request = RunRequest {
                executable: ready_process::executable(),
                prompt: "test".to_owned(),
                current_dir: temp.path().to_owned(),
                codex: CodexConfig {
                    model: "test-model".to_owned(),
                    ..CodexConfig::default()
                },
                timeout: Duration::from_millis(100),
            };
            let error = runner.run(request, &flag).unwrap_err();
            let ready = rx.try_recv().expect("no pre-deadline readiness evidence");
            let expected = if cancel {
                ExitCode::Cancelled
            } else {
                ExitCode::Timeout
            };
            assert_eq!(error.exit_code(), expected as i32, "{error}");
            ready_process::assert_process_gone(ready.descendant);
            ready.assert_files_removed();
        }
    }

    #[test]
    fn run_retries_busy_spawn_but_not_other_io_errors() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("codex-success");
        std::fs::write(
            &executable,
            "#!/bin/sh\nout=''; while [ \"$#\" -gt 0 ]; do case \"$1\" in --output-last-message) out=\"$2\"; shift 2;; *) shift;; esac; done; cat >/dev/null; printf '%s' '{\"command\":\"printf ok\",\"risk\":\"safe\"}' > \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let request = |executable| RunRequest {
            executable,
            prompt: "test".to_owned(),
            current_dir: temp.path().to_path_buf(),
            codex: CodexConfig {
                model: "test-model".to_owned(),
                ..CodexConfig::default()
            },
            timeout: Duration::from_secs(1),
        };

        let busy_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let busy_hook_attempts = Arc::clone(&busy_attempts);
        let generation = CodexRunner::with_test_spawn(Arc::new(move |command| {
            if busy_hook_attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
            } else {
                command.spawn()
            }
        }))
        .run(request(executable.clone()), &AtomicBool::new(false))
        .unwrap();
        assert_eq!(generation.command, "printf ok");
        assert_eq!(busy_attempts.load(Ordering::SeqCst), 3);

        let deadline_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let deadline_hook_attempts = Arc::clone(&deadline_attempts);
        let deadline_error = CodexRunner::with_test_spawn(Arc::new(move |_| {
            deadline_hook_attempts.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
        }))
        .run(request(executable.clone()), &AtomicBool::new(false))
        .unwrap_err();
        assert_eq!(deadline_error.exit_code(), ExitCode::General as i32);
        assert!(deadline_attempts.load(Ordering::SeqCst) > 1);
        assert!(deadline_error.to_string().contains("Text file busy"));

        let nonbusy_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let nonbusy_hook_attempts = Arc::clone(&nonbusy_attempts);
        let nonbusy_error = CodexRunner::with_test_spawn(Arc::new(move |_| {
            nonbusy_hook_attempts.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no",
            ))
        }))
        .run(request(executable), &AtomicBool::new(false))
        .unwrap_err();
        assert_eq!(nonbusy_error.exit_code(), ExitCode::General as i32);
        assert_eq!(nonbusy_attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn prompt_transfer_retains_leader_failure_when_a_helper_drains_stdin() {
        let runner = CodexRunner::with_test_spawn(Arc::new(|command| {
            let mut child = command.spawn()?;
            // Arrange a known ordering without closing the writer (Child::wait closes it).
            let deadline = Instant::now() + Duration::from_secs(2);
            while child.try_wait()?.is_none() {
                if Instant::now() >= deadline {
                    terminate_process_group(&mut child).map_err(std::io::Error::other)?;
                    return Err(std::io::Error::other("fixture leader did not exit"));
                }
                thread::sleep(Duration::from_millis(1));
            }
            Ok(child)
        }));
        let mut codes = Vec::new();
        for diagnostic in ["not logged in", "model unavailable"] {
            let temp = tempfile::tempdir().unwrap();
            let executable = temp.path().join("codex-with-helper");
            fs::write(
                &executable,
                format!(
                    "#!/bin/sh\nexec 3<&0\ncat <&3 >/dev/null &\necho '{diagnostic}' >&2\nexit 1\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            let request = RunRequest {
                executable,
                prompt: "x".repeat(4 * 1024 * 1024),
                current_dir: temp.path().to_path_buf(),
                codex: CodexConfig {
                    model: "test-model".to_owned(),
                    ..CodexConfig::default()
                },
                timeout: Duration::from_secs(2),
            };
            let error = runner.run(request, &AtomicBool::new(false)).unwrap_err();
            codes.push(error.exit_code());
        }
        assert_eq!(
            codes,
            [
                ExitCode::Unauthenticated as i32,
                ExitCode::ModelUnavailable as i32
            ]
        );
    }
}
