//! Codex app-server model discovery. No login, thread, turn or refresh request.
use std::{
    io::{self, BufRead, BufReader, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::Path,
    process::{ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    HashaiError,
    config::valid_model_id,
    runner::{set_nonblocking, terminate_process_group},
};

const MAX_LINE: usize = 256 * 1024;
const MAX_PAGES: u32 = 12;
const PAGE_SIZE: u32 = 50;

pub fn codex_models(
    executable: &Path,
    timeout: Duration,
    cancelled: &AtomicBool,
) -> Result<Vec<String>, HashaiError> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(cancelled_error());
    }
    let dir = tempfile::tempdir()?;
    let executable = if executable.is_relative() && executable.components().count() > 1 {
        std::env::current_dir()?.join(executable)
    } else {
        executable.to_path_buf()
    };
    let mut command = Command::new(executable);
    command
        .args(["--disable", "plugins", "--disable", "apps"])
        .args([
            "-c",
            "analytics.enabled=false",
            "-c",
            "otel.exporter=\"none\"",
        ])
        .args(["app-server", "--listen", "stdio://"])
        .current_dir(dir.path())
        .env_remove("HASHAI_BASH_FOREGROUND_HANDOFF")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe. Isolate the app server's process group
    // so that a wizard cancellation can clean up its descendants.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            HashaiError::CodexNotFound(
                "Codex CLI not found; install it to use the Codex option".to_owned(),
            )
        } else {
            failed("could not start Codex app-server")
        }
    })?;
    let result = (|| {
        let input = child
            .stdin
            .take()
            .ok_or_else(|| failed("missing Codex input pipe"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| failed("missing Codex output pipe"))?;
        set_nonblocking(&input)?;
        set_nonblocking(&output)?;
        let mut rpc = Rpc {
            input,
            output: BufReader::new(output),
            start: Instant::now(),
            timeout: timeout.min(Duration::from_secs(120)),
            cancelled,
        };
        discover(&mut rpc)
    })();
    let cleanup = terminate_process_group(&mut child);
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(_)) => Err(failed("could not stop Codex app-server")),
        (Ok(models), Ok(())) => Ok(models),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    account: Option<Value>,
    requires_openai_auth: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    data: Vec<Model>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    model: String,
    #[serde(default)]
    hidden: bool,
    input_modalities: Option<Vec<String>>,
}

fn discover(rpc: &mut Rpc<'_>) -> Result<Vec<String>, HashaiError> {
    rpc.request(0, "initialize", json!({
        "clientInfo": { "name": "hashai", "title": "hashai", "version": env!("CARGO_PKG_VERSION") }
    }))?;
    rpc.send(&json!({"method": "initialized", "params": {}}))?;
    let auth: Account = serde_json::from_value(rpc.request(
        1,
        "account/read",
        json!({
            "refreshToken": false
        }),
    )?)
    .map_err(|_| failed("invalid Codex account status"))?;
    if auth.requires_openai_auth && auth.account.is_none() {
        return Err(HashaiError::Unauthenticated(
            "Codex CLI is not authenticated; run `codex login` separately".to_owned(),
        ));
    }
    let mut models = Vec::new();
    let mut cursors = std::collections::HashSet::new();
    let mut cursor = None;
    for index in 0..MAX_PAGES {
        let mut params = json!({ "limit": PAGE_SIZE, "includeHidden": false });
        if let Some(value) = cursor.take() {
            params["cursor"] = Value::String(value);
        }
        let page: Page = serde_json::from_value(rpc.request(index + 2, "model/list", params)?)
            .map_err(|_| failed("invalid Codex model list"))?;
        for entry in page.data {
            if !entry.hidden
                && valid_model_id(&entry.model)
                && entry
                    .input_modalities
                    .as_ref()
                    .is_none_or(|modalities| modalities.iter().any(|item| item == "text"))
                && !models.contains(&entry.model)
            {
                models.push(entry.model);
            }
        }
        let Some(next) = page.next_cursor else {
            if models.is_empty() {
                return Err(HashaiError::ModelUnavailable(
                    "Codex returned no selectable models".to_owned(),
                ));
            }
            return Ok(models);
        };
        if next.is_empty() || next.len() > 512 || !cursors.insert(next.clone()) {
            return Err(failed("invalid or repeated Codex model list cursor"));
        }
        cursor = Some(next);
    }
    Err(failed("Codex model list exceeded pagination limit"))
}

struct Rpc<'a> {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    start: Instant,
    timeout: Duration,
    cancelled: &'a AtomicBool,
}

impl Rpc<'_> {
    fn check(&self) -> Result<Duration, HashaiError> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        let remaining = self.timeout.saturating_sub(self.start.elapsed());
        if remaining.is_zero() {
            return Err(HashaiError::Timeout(
                "Codex model discovery timed out".to_owned(),
            ));
        }
        Ok(remaining.min(Duration::from_millis(20)))
    }

    fn send(&mut self, value: &Value) -> Result<(), HashaiError> {
        let mut data = serde_json::to_vec(value).expect("serializing JSON value");
        data.push(b'\n');
        let fd = self.input.as_raw_fd();
        let mut remaining = data.as_slice();
        while !remaining.is_empty() {
            let interval = self.check()?;
            match self.input.write(remaining) {
                Ok(n) if n > 0 => remaining = &remaining[n..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    poll(fd, libc::POLLOUT, interval)?
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                _ => return Err(failed("Codex app-server closed its input")),
            }
        }
        Ok(())
    }

    fn request(&mut self, id: u32, method: &str, params: Value) -> Result<Value, HashaiError> {
        self.send(&json!({ "id": id, "method": method, "params": params }))?;
        for _ in 0..512 {
            let line = self.read_line()?;
            let mut value: Value = serde_json::from_slice(&line)
                .map_err(|_| failed("invalid Codex app-server message"))?;
            if value["id"].as_u64() == Some(id.into()) && value.get("method").is_none() {
                if value.get("error").is_some() || !value["result"].is_object() {
                    return Err(failed(match method {
                        "initialize" => {
                            "Codex app-server declined initialization; check the supported CLI version"
                        }
                        "account/read" => "Codex app-server could not report authentication status",
                        _ => "Codex app-server denied or could not list models",
                    }));
                }
                return Ok(value["result"].take());
            }
            if value.get("id").is_some() && value.get("method").is_some() {
                return Err(failed(
                    "unexpected request from Codex app-server; no action was taken",
                ));
            }
        }
        Err(failed("too many unrelated Codex app-server messages"))
    }

    fn read_line(&mut self) -> Result<Vec<u8>, HashaiError> {
        let fd = self.output.get_ref().as_raw_fd();
        let mut line = Vec::new();
        loop {
            let interval = self.check()?;
            match self.output.fill_buf() {
                Ok([]) => {
                    return Err(failed(
                        "Codex app-server exited before model discovery completed",
                    ));
                }
                Ok(bytes) => {
                    let newline = bytes.iter().position(|b| *b == b'\n');
                    let count = newline.map_or(bytes.len(), |index| index + 1);
                    if line.len() + count > MAX_LINE {
                        return Err(failed("Codex app-server message exceeds size limit"));
                    }
                    line.extend_from_slice(&bytes[..count]);
                    self.output.consume(count);
                    if newline.is_some() {
                        return Ok(line);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    poll(fd, libc::POLLIN, interval)?
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                _ => return Err(failed("could not read Codex app-server message")),
            }
        }
    }
}

pub(crate) fn poll(fd: libc::c_int, events: libc::c_short, interval: Duration) -> io::Result<()> {
    let mut probe = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: probe is one live poll descriptor; the interval is bounded.
    if unsafe { libc::poll(&mut probe, 1, interval.as_millis().max(1) as libc::c_int) } == -1 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

fn failed(message: &str) -> HashaiError {
    HashaiError::Io(io::Error::other(message))
}

fn cancelled_error() -> HashaiError {
    HashaiError::Cancelled("Codex model discovery was cancelled".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn fake_app_server_lists_only_visible_text_models_without_refresh_or_generation() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("mock-app-server");
        fs::write(&fake, r#"#!/bin/sh
set -eu
IFS= read -r line
case "$line" in *'"method":"initialize"'*) ;; *) exit 11;; esac
printf '%s\n' '{"id":0,"result":{}}'
IFS= read -r line
case "$line" in *'"method":"initialized"'*) ;; *) exit 12;; esac
IFS= read -r line
case "$line" in *'"method":"account/read"'*'"refreshToken":false'*) ;; *) exit 13;; esac
printf '%s\n' '{"id":1,"result":{"account":{},"requiresOpenaiAuth":true}}'
IFS= read -r line
case "$line" in *'"method":"model/list"'*'"includeHidden":false'*) ;; *) exit 14;; esac
printf '%s\n' '{"id":2,"result":{"data":[{"model":"mock-visible","hidden":false,"inputModalities":["text"]},{"model":"mock-hidden","hidden":true},{"model":"mock-image","hidden":false,"inputModalities":["image"]}],"nextCursor":null}}'
"#).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let models = codex_models(&fake, Duration::from_secs(2), &AtomicBool::new(false)).unwrap();
        assert_eq!(models, ["mock-visible"]);
    }
}
