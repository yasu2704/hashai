//! Bounded, redaction-safe readiness diagnostics for the hashai CLI.

use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::{
    fd::{AsRawFd, FromRawFd},
    unix::process::CommandExt,
};

use serde::Serialize;

use crate::{
    config::{Config, Provider, Shell},
    integration::{IntegrationInspection, IntegrationManager, OwnershipState},
    runner::{CodexRunner, RunRequest},
};

pub const SCHEMA_VERSION: u8 = 2;
const IDS: &[&str] = &[
    "platform",
    "shell.kind",
    "shell.version",
    "codex.command",
    "codex.version",
    "codex.exec",
    "codex.ephemeral",
    "codex.ignore_user_config",
    "codex.ignore_rules",
    "codex.model",
    "codex.config",
    "codex.sandbox",
    "codex.disable.shell_tool",
    "codex.disable.browser_use",
    "codex.disable.computer_use",
    "codex.disable.apps",
    "codex.skip_git_repo_check",
    "codex.output_schema",
    "codex.output_last_message",
    "codex.project_doc_max_bytes",
    "codex.project_doc_fallback_filenames",
    "auth",
    "model_reasoning",
    "keybinding",
    "integration.artifact",
    "integration.startup_loader",
    "integration.startup_activation",
    "json_processing",
    "outside_git_repository",
    "live_probe",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Status {
    Pass,
    Warn,
    Fail,
}
impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub status: Status,
    pub message: &'static str,
    pub exit: i32,
}
#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u8,
    pub mode: &'static str,
    pub checks: Vec<Check>,
    pub overall: Status,
    pub exit: i32,
}
enum Probe {
    Ok(String),
    Missing,
    Failed(String),
    Cancelled,
}

pub fn run(
    config: &Config,
    requested_shell: Option<&str>,
    live: bool,
    os: &str,
    cancelled: &AtomicBool,
) -> Report {
    let mut checks = Vec::with_capacity(IDS.len());
    let platform_ok = matches!(os, "linux" | "macos");
    let parsed_shell = requested_shell
        .map(Shell::parse)
        .unwrap_or_else(|| Ok(config.shell.clone()))
        .and_then(|shell| shell.resolve(std::env::var("SHELL").ok().as_deref()));
    let shell_kind_ok = matches!(parsed_shell, Ok(Shell::Bash | Shell::Zsh | Shell::Fish));
    checks.push(named(
        "platform",
        if platform_ok {
            pass("supported operating system")
        } else {
            fail(9, "unsupported operating system")
        },
    ));
    checks.push(named(
        "shell.kind",
        if shell_kind_ok {
            pass("supported shell")
        } else {
            fail(9, "unsupported shell")
        },
    ));
    let shell = parsed_shell.unwrap_or(Shell::Bash);
    checks.push(named(
        "shell.version",
        match if shell_kind_ok {
            shell_version(&shell, cancelled)
        } else {
            Probe::Failed(String::new())
        } {
            Probe::Ok(text) if version_at_least(&text, &shell) => pass("supported shell version"),
            Probe::Ok(_) if matches!(shell, Shell::Bash) => {
                fail(9, "interactive integration requires Bash 5.2 or later")
            }
            Probe::Ok(_) => fail(9, "unsupported shell version"),
            Probe::Missing | Probe::Failed(_) => fail(1, "shell version unavailable or invalid"),
            Probe::Cancelled => fail(7, "shell version inspection cancelled"),
        },
    ));

    let codex = codex_executable();
    if config.generation.provider == Some(Provider::Openai) {
        for id in &IDS[3..23] {
            checks.push(named(
                id,
                warn("not checked in OpenAI API mode; no provider request was made"),
            ));
        }
    } else {
        let version = bounded(&codex, &["--version"], cancelled);
        let present =
            matches!(version, Probe::Ok(ref text) if normalized_codex_version(text).is_some());
        let version_exit = if matches!(version, Probe::Missing) {
            3
        } else {
            1
        };
        checks.push(named(
            "codex.command",
            match version {
                Probe::Ok(ref text) if normalized_codex_version(text).is_some() => {
                    pass("Codex CLI is available")
                }
                Probe::Ok(_) => fail(1, "Codex CLI version is malformed"),
                Probe::Missing => fail(3, "Codex CLI is missing"),
                Probe::Cancelled => fail(7, "Codex CLI inspection cancelled"),
                Probe::Failed(_) => fail(1, "Codex CLI could not be inspected"),
            },
        ));
        checks.push(named(
            "codex.version",
            if present {
                pass("Codex version is readable")
            } else {
                fail(version_exit, "Codex version is unavailable")
            },
        ));
        let help = if present {
            bounded(&codex, &["exec", "--help"], cancelled)
        } else {
            Probe::Missing
        };
        let help_text = match &help {
            Probe::Ok(text) => text.as_str(),
            _ => "",
        };
        for (id, needle, live_only) in capabilities() {
            checks.push(named(
            id,
            if live_only {
                warn("requires strict behavioral verification; live invocation alone is insufficient")
            } else if !present {
                warn("Codex capability cannot be inspected while Codex is unavailable")
            } else if present && has_token(help_text, needle) {
                pass("required Codex capability available")
            } else {
                fail(1, "required Codex capability missing")
            },
        ));
        }
        checks.push(named("auth", static_auth(&codex, cancelled)));
        checks.push(named(
            "model_reasoning",
            warn("model and reasoning availability requires --live"),
        ));
    }
    let keybinding = if live {
        keymap_probe(&shell, config, cancelled)
    } else {
        warn("keybinding inspection requires --live")
    };
    let activation_proven = live && config.trigger_enabled && keybinding.status == Status::Pass;
    checks.push(named("keybinding", keybinding));
    let (artifact, loader, activation) = integration_checks(&shell, config, activation_proven);
    checks.push(named("integration.artifact", artifact));
    checks.push(named("integration.startup_loader", loader));
    checks.push(named("integration.startup_activation", activation));
    checks.push(named(
        "json_processing",
        pass("JSON processing is built into hashai"),
    ));
    checks.push(named(
        "outside_git_repository",
        pass("doctor uses no Git repository state"),
    ));
    let live_result = match (live, config.generation.selection()) {
        (true, Some((Provider::Codex, model))) => {
            live_probe(config, model, codex, cancelled, &mut checks)
        }
        (true, Some((Provider::Openai, _))) => warn("OpenAI API is not contacted by doctor"),
        (true, None) => {
            warn("no generation provider/model selected; no live generation probe was made")
        }
        (false, _) => warn("live probe was not requested"),
    };
    checks.push(named("live_probe", live_result));
    debug_assert_eq!(checks.iter().map(|check| check.id).collect::<Vec<_>>(), IDS);
    finalize(if live { "live" } else { "static" }, checks)
}

fn capabilities() -> [(&'static str, &'static str, bool); 16] {
    [
        ("codex.exec", "exec", false),
        ("codex.ephemeral", "--ephemeral", false),
        ("codex.ignore_user_config", "--ignore-user-config", false),
        ("codex.ignore_rules", "--ignore-rules", false),
        ("codex.model", "--model", false),
        ("codex.config", "--config", false),
        ("codex.sandbox", "--sandbox", false),
        ("codex.disable.shell_tool", "--disable", true),
        ("codex.disable.browser_use", "--disable", true),
        ("codex.disable.computer_use", "--disable", true),
        ("codex.disable.apps", "--disable", true),
        ("codex.skip_git_repo_check", "--skip-git-repo-check", false),
        ("codex.output_schema", "--output-schema", false),
        ("codex.output_last_message", "--output-last-message", false),
        ("codex.project_doc_max_bytes", "--config", true),
        ("codex.project_doc_fallback_filenames", "--config", true),
    ]
}

fn static_auth(codex: &PathBuf, cancelled: &AtomicBool) -> Check {
    let Probe::Ok(help) = bounded(codex, &["login", "--help"], cancelled) else {
        return warn("authentication status is not advertised");
    };
    if !help.contains("status") {
        return warn("authentication status is not advertised");
    }
    match bounded(codex, &["login", "status"], cancelled) {
        Probe::Ok(text)
            if contains_any(&text, &["logged in", "authenticated"])
                && !contains_any(&text, &["not logged", "unauthenticated"]) =>
        {
            pass("authentication is available")
        }
        Probe::Ok(text)
            if contains_any(&text, &["not logged", "unauthenticated", "logged out"]) =>
        {
            fail(4, "Codex CLI is not authenticated")
        }
        Probe::Failed(text)
            if contains_any(
                &text,
                &["not logged", "unauthenticated", "logged out", "codex login"],
            ) =>
        {
            fail(4, "Codex CLI is not authenticated")
        }
        Probe::Cancelled => fail(7, "authentication status inspection cancelled"),
        _ => warn("authentication status is unknown"),
    }
}

fn live_probe(
    config: &Config,
    model: &str,
    codex: PathBuf,
    cancelled: &AtomicBool,
    checks: &mut [Check],
) -> Check {
    match CodexRunner::new().run(
        RunRequest {
            executable: codex,
            prompt: "Return a harmless shell command in the required JSON schema.".to_owned(),
            current_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            codex: crate::config::CodexConfig {
                model: model.to_owned(),
                ..config.codex.clone()
            },
            timeout: Duration::from_secs(config.timeout_seconds),
        },
        cancelled,
    ) {
        Ok(_) => {
            replace(
                checks,
                "auth",
                pass("live probe authenticated successfully"),
            );
            replace(
                checks,
                "model_reasoning",
                pass("configured model and reasoning are available"),
            );
            // Acceptance of the complete argv is useful evidence, but it does not
            // prove a particular disable/config control was honored. Those IDs stay
            // WARN until Codex offers a strict, per-setting acknowledgement.
            pass("one complete isolated Codex invocation succeeded")
        }
        Err(error) => {
            let code = error.exit_code();
            match code {
                4 => replace(checks, "auth", fail(4, "Codex CLI is not authenticated")),
                5 => {
                    replace(
                        checks,
                        "auth",
                        pass("authentication accepted by live probe"),
                    );
                    replace(
                        checks,
                        "model_reasoning",
                        fail(5, "configured model or reasoning is unavailable"),
                    );
                }
                _ => {}
            }
            fail(code, "isolated Codex probe failed")
        }
    }
}

fn keymap_probe(shell: &Shell, config: &Config, cancelled: &AtomicBool) -> Check {
    let artifact = match IntegrationManager::from_system()
        .and_then(|manager| manager.list_with_config(config))
    {
        Ok(items) => match items
            .into_iter()
            .find(|item| item.shell == *shell && item.is_current)
        {
            Some(item) => item.path,
            None => {
                return warn(
                    "current integration artifact is required for live keybinding inspection",
                );
            }
        },
        Err(_) => return warn("integration artifact could not be inspected for keybinding probe"),
    };
    let key = match (shell, config.keybinding.as_str()) {
        (Shell::Bash, "ctrl-g") => "\\C-g",
        (Shell::Bash, "ctrl-x") => "\\C-x",
        (Shell::Zsh, "ctrl-g") => "^G",
        (Shell::Zsh, "ctrl-x") => "^X",
        (Shell::Fish, "ctrl-g") => "\x07",
        (Shell::Fish, "ctrl-x") => "\x18",
        _ => return warn("keybinding shell is unknown"),
    };
    let script = keymap_harness_script(shell);
    let artifact = artifact.to_string_lossy();
    let args: Vec<&str> = match shell {
        // --live loads interactive startup files to observe the binding before
        // Hashai mutates it; the subprocess is still bounded and session-isolated.
        Shell::Bash => vec!["-ic", &script, "hashai-doctor", &artifact, key],
        Shell::Zsh => vec!["-ic", &script, "hashai-doctor", &artifact, key],
        Shell::Fish => vec!["-ic", &script, "--", key],
        Shell::Auto => unreachable!(),
    };
    match bounded_interactive(&shell_executable(shell), &args, cancelled) {
        Ok(output) if *shell == Shell::Fish => fish_keymap_result(&output, config.trigger_enabled),
        Ok(output) => keymap_result(&output, config.trigger_enabled, *shell == Shell::Bash),
        Err(InteractiveError::Cancelled) => fail(7, "keybinding inspection cancelled"),
        #[cfg(unix)]
        Err(error) if *shell == Shell::Fish => warn(error.fish_message()),
        Err(_) => warn("keybinding inspection could not run"),
    }
}

fn keymap_harness_script(shell: &Shell) -> String {
    match shell {
        Shell::Bash => r#"classify() {
    # The first line identifies the active map; two matching rows are
    # contradictory observations, not evidence of an unowned binding.
    case "$1" in
        *$'\n'*$'\n'*) return 1;;
        *$'\n'foreign:*) printf foreign;;
        *$'\n'owner:*) printf owner;;
        *$'\n'default:*) printf default;;
        *) printf unbound;;
    esac
}
mapping() {
    local bare="\"$2\"" legacy="\"$2\\000\"" row rhs map="" settings functions macros commands
    # The command substitution confines this to the inspection, not startup.
    shopt -u nocasematch
    # A failed listing can contain partial rows: require all queries to finish.
    settings=$(bind -v 2>/dev/null) || return 1
    functions=$(bind -p 2>/dev/null) || return 1
    macros=$(bind -s 2>/dev/null) || return 1
    commands=$(bind -X 2>/dev/null) || return 1
    while IFS= read -r row; do
        case "$row" in
            'set keymap '*)
                [ -z "$map" ] || return 1
                map=${row#'set keymap '}
                [ -n "$map" ] || return 1
                ;;
        esac
    done <<< "$settings"
    [ -n "$map" ] || return 1
    printf 'map:%s\n' "$map"
    while IFS= read -r row; do
        case "$row" in
            "$legacy: "*) rhs=${row#"$legacy: "};;
            "$bare: "*) rhs=${row#"$bare: "};;
            "$legacy"*|"$bare"*) return 1;;
            *) continue;;
        esac
        # Only the observed default for this map and exact key is safe.
        # A matching function does not prove how it got assigned.
        case "$map:$2:$rhs" in
            'emacs:\C-g:abort'|'emacs-meta:\C-g:abort'|'emacs-ctlx:\C-g:abort'|'vi:\C-g:abort'|\
            'emacs-ctlx:\C-x:exchange-point-and-mark'|'vi-insert:\C-g:self-insert'|'vi-insert:\C-x:self-insert')
                printf 'default:%s\n' "$row";;
            *) printf 'foreign:%s\n' "$row";;
        esac
    done <<< "$functions"
    # -s emits inputrc syntax, not the human-readable -S report.
    while IFS= read -r row; do
        case "$row" in
            "$legacy: "*|"$bare: "*) printf 'foreign:%s\n' "$row";;
        esac
    done <<< "$macros"
    while IFS= read -r row; do
        # Bash 5.2 uses a colon and the prefix-key NUL sentinel; Bash 5.3
        # can use a space and the bare key. Match the whole quoted key.
        case "$row" in
            "$legacy: "*) rhs=${row#"$legacy: "};;
            "$bare: "*) rhs=${row#"$bare: "};;
            "$bare "*) rhs=${row#"$bare "};;
            *) continue;;
        esac
        if [ "$rhs" = '"__hashai_bash_replace_line"' ]; then
            printf 'owner:%s\n' "$row"
        else
            printf 'foreign:%s\n' "$row"
        fi
    done <<< "$commands"
}
pre=$(mapping "$1" "$2") || exit 1
pre_state=$(classify "$pre") || exit 1
printf 'HASHAI_PRE:%s\n' "$pre_state"
source "$1"
post=$(mapping "$1" "$2") || exit 1
post_state=$(classify "$post") || exit 1
[ "${pre%%$'\n'*}" = "${post%%$'\n'*}" ] || exit 1
printf 'HASHAI_POST:%s\n' "$post_state"
[ "$pre" = "$post" ] && printf 'HASHAI_UNCHANGED:yes\n' || printf 'HASHAI_UNCHANGED:no\n'"#.to_owned(),
        Shell::Zsh => r#"classify() { case "$1" in *'__hashai_zsh_replace_buffer'*) print -r -- owner;; *undefined-key*|'') print -r -- unbound;; *) print -r -- foreign;; esac; }
pre_emacs=$(bindkey -M emacs "$2")
pre_viins=$(bindkey -M viins "$2")
print -r -- "HASHAI_PRE:$(classify "$pre_emacs"),$(classify "$pre_viins")"
source "$1"
post_emacs=$(bindkey -M emacs "$2")
post_viins=$(bindkey -M viins "$2")
print -r -- "HASHAI_POST:$(classify "$post_emacs"),$(classify "$post_viins")"
[[ $pre_emacs == "$post_emacs" && $pre_viins == "$post_viins" ]] && print -r -- HASHAI_UNCHANGED:yes || print -r -- HASHAI_UNCHANGED:no"#.to_owned(),
        Shell::Fish => r#"function __hashai_doctor_binding --argument-names mode key
    # --user excludes the lower-priority preset. --silent suppresses only
    # the expected missing-binding diagnostic; retain other errors privately.
    set -l row (builtin bind --silent --user -M "$mode" -- "$key" 2>&1)
    set -l rc $status
    if test $rc -eq 1; and not set -q row[1]
        echo unbound
        return 0
    end
    test $rc -eq 0; and test (count $row) -eq 1; or return 1

    # Fish emits a recreatable command. Tokenize, never evaluate, its arguments.
    set -l fields
    builtin printf '%s\n' "$row" | builtin read --tokenize --array fields; or return 1
    test "$fields[1]" = bind; or return 1
    set -e fields[1]
    if test "$fields[1]" = -M
        test "$fields[2]" = "$mode"; or return 1
        set -e fields[1..2]
    else if test "$mode" != default
        return 1
    end
    set -l switches_mode 0
    if test "$fields[1]" = -m
        test -n "$fields[2]"; or return 1
        set switches_mode 1
        set -e fields[1..2]
    end
    # The exact query selected the key. Fish can print its terminfo name
    # (-k NAME), escaped control byte (3.x), or symbolic name (4.x).
    if test "$fields[1]" = -k
        set -e fields[1]
    else if not contains -- "$fields[1]" "$key"
        switch "$key:$fields[1]"
            case \cg:ctrl-g \cx:ctrl-x
            case '*'
                return 1
        end
    end
    test -n "$fields[1]"; and set -q fields[2]; or return 1
    if test $switches_mode -eq 0; and test (count $fields) -eq 2; and test "$fields[2]" = __hashai_fish_replace_buffer
        echo owner
    else
        echo foreign
    end
end
# An interactive -c invocation reads startup files but does not display its
# first prompt. Run all first-prompt hooks, even if the one-shot loader hook
# is gone. Re-sourcing the loader here would overwrite the user's bindings.
emit fish_prompt
functions -q __hashai_fish_replace_buffer; or begin
    builtin printf '\nHASHAI_FISH_FAILURE:function\n'
    exit 71
end
set -l d (__hashai_doctor_binding default "$argv[1]"); or begin
    builtin printf '\nHASHAI_FISH_FAILURE:default\n'
    exit 72
end
set -l i (__hashai_doctor_binding insert "$argv[1]"); or begin
    builtin printf '\nHASHAI_FISH_FAILURE:insert\n'
    exit 73
end
# Startup output (e.g. a terminal title) need not end with a newline.
builtin printf '\nHASHAI_FISH_POST:%s,%s\n' "$d" "$i""#.to_owned(),
        Shell::Auto => unreachable!(),
    }
}

fn fish_keymap_result(output: &str, enabled: bool) -> Check {
    // Interactive startup may print arbitrary text. A zero exit or a partial
    // or repeated marker is not evidence about either of the two maps.
    let inconclusive = || warn("Fish keybinding inspection after startup was inconclusive");
    let mut records = output
        .lines()
        .filter_map(|line| line.strip_prefix("HASHAI_FISH_POST:"));
    let Some((default, insert)) = records.next().and_then(|row| row.split_once(',')) else {
        return inconclusive();
    };
    let maps = [default, insert];
    if records.next().is_some()
        || !maps
            .iter()
            .all(|state| matches!(*state, "owner" | "foreign" | "unbound"))
    {
        return inconclusive();
    }
    if !enabled {
        return if maps.contains(&"owner") {
            warn("disabled configured Fish key is still Hashai-owned after startup")
        } else {
            pass("disabled configured Fish key is not Hashai-owned after startup")
        };
    }
    if maps.contains(&"foreign") {
        warn("configured Fish key has another binding after startup")
    } else if maps.contains(&"unbound") {
        warn("configured Fish key has no user binding in at least one map after startup")
    } else {
        pass("configured Fish key is Hashai-owned in both default and insert maps after startup")
    }
}

fn keymap_result(output: &str, enabled: bool, bash: bool) -> Check {
    let pre = output
        .lines()
        .find_map(|line| line.strip_prefix("HASHAI_PRE:"));
    let post = output
        .lines()
        .find_map(|line| line.strip_prefix("HASHAI_POST:"));
    let unchanged = output
        .lines()
        .find_map(|line| line.strip_prefix("HASHAI_UNCHANGED:"));
    let Some(pre) = pre else {
        return warn("keybinding pre-source inspection was inconclusive");
    };
    let Some(post) = post else {
        return warn("keybinding post-source ownership check was inconclusive");
    };
    let Some(unchanged) = unchanged else {
        return warn("keybinding pre/post comparison was inconclusive");
    };
    if !enabled {
        if unchanged == "yes"
            && pre.split(',').all(|state| state != "owner")
            && post.split(',').all(|state| state != "owner")
        {
            return pass("disabled integration leaves the configured keybinding unchanged");
        }
        return warn("disabled integration changed or claimed the configured keybinding");
    }
    if pre.split(',').any(|state| state == "foreign") {
        return warn("configured keybinding is occupied before Hashai loads");
    }
    if pre
        .split(',')
        .any(|state| !(matches!(state, "unbound" | "owner") || bash && state == "default"))
    {
        return warn("keybinding pre-source inspection was inconclusive");
    }
    if post.split(',').all(|state| state == "owner") {
        if bash && pre == "default" {
            return pass(
                "configured keybinding matched the default Readline function before loading and is Hashai-owned after loading",
            );
        }
        pass(
            "configured keybinding was unbound or Hashai-owned before loading and is Hashai-owned after loading",
        )
    } else {
        warn("configured keybinding ownership was not confirmed after loading the artifact")
    }
}

fn integration_checks(
    shell: &Shell,
    config: &Config,
    activation_proven: bool,
) -> (Check, Check, Check) {
    let inspection = IntegrationManager::from_system()
        .and_then(|manager| manager.inspect(shell, config))
        .unwrap_or(IntegrationInspection {
            artifact: OwnershipState::Unreadable,
            loader: Some(OwnershipState::Unreadable),
            desired_mode: None,
        });
    let artifact = match inspection.artifact {
        OwnershipState::Absent => warn("absent"),
        OwnershipState::UntrackedExactExpected => warn("untracked-expected"),
        OwnershipState::TrackedExact => pass("current"),
        OwnershipState::TrackedPrior => warn("prior-supported"),
        OwnershipState::Modified => warn("modified"),
        OwnershipState::Foreign => warn("foreign"),
        OwnershipState::Unsafe => fail(1, "unsafe"),
        OwnershipState::Unreadable => fail(1, "unreadable"),
        OwnershipState::InterruptedRecoverable => warn("interrupted-recoverable"),
    };
    if *shell != Shell::Fish {
        return (artifact, warn("manual-startup"), warn("manual-startup"));
    }
    let loader_state = inspection.loader.unwrap_or(OwnershipState::Absent);
    if matches!(
        loader_state,
        OwnershipState::Unsafe | OwnershipState::Unreadable
    ) {
        return (
            artifact,
            fail(1, "loader-unsafe-or-unreadable"),
            warn("artifact-not-evaluated"),
        );
    }
    if artifact.status == Status::Fail {
        return (
            artifact,
            warn("artifact-not-evaluated"),
            warn("artifact-not-evaluated"),
        );
    }
    let loader = match loader_state {
        OwnershipState::TrackedExact => pass("loader-state"),
        _ => warn("loader-state"),
    };
    let activation = if loader.status == Status::Pass && activation_proven {
        pass("current-and-active")
    } else {
        warn("loader-state")
    };
    (artifact, loader, activation)
}

fn shell_version(shell: &Shell, cancelled: &AtomicBool) -> Probe {
    bounded(&shell_executable(shell), &["--version"], cancelled)
}
fn shell_executable(shell: &Shell) -> PathBuf {
    let key = format!("HASHAI_DOCTOR_{}_BIN", shell.as_str().to_ascii_uppercase());
    std::env::var_os(key)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(shell.as_str()))
}
fn codex_executable() -> PathBuf {
    std::env::var_os("HASHAI_CODEX_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("codex"))
}

// Keep the PTY failure distinct from captured shell text. Only fixed messages
// leave the diagnostic, and only the Fish keybinding check uses the detail.
enum InteractiveError {
    Cancelled,
    #[cfg(unix)]
    Pty,
    #[cfg(unix)]
    Spawn,
    #[cfg(unix)]
    Wait,
    #[cfg(unix)]
    Timeout,
    #[cfg(unix)]
    Child(std::process::ExitStatus, String),
    #[cfg(not(unix))]
    Unavailable,
}

#[cfg(unix)]
impl InteractiveError {
    fn fish_message(&self) -> &'static str {
        match self {
            Self::Cancelled => "keybinding inspection cancelled",
            Self::Pty => "keybinding inspection could not run (Fish: PTY setup failed)",
            Self::Spawn => "keybinding inspection could not run (Fish: child spawn failed)",
            Self::Wait => "keybinding inspection could not run (Fish: child wait failed)",
            Self::Timeout => "keybinding inspection could not run (Fish: 1 s timeout)",
            Self::Child(status, output) => match status.code() {
                None => "keybinding inspection could not run (Fish: child terminated by signal)",
                Some(code) => fish_child_message(code, output),
            },
        }
    }
}

#[cfg(unix)]
fn fish_child_message(code: i32, output: &str) -> &'static str {
    // Startup can emit anything. Require both a reserved exit and exactly one
    // matching, newline-terminated record; never pass through its contents.
    let mut records = output.split_inclusive('\n').filter(|line| {
        line.starts_with("HASHAI_FISH_FAILURE:") || line.starts_with("HASHAI_FISH_POST:")
    });
    let record = records
        .next()
        .and_then(|line| line.strip_suffix('\n'))
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    match (code, record, records.next()) {
        (71, Some("HASHAI_FISH_FAILURE:function"), None) => {
            "keybinding inspection could not run (Fish: probe reported integration function unavailable)"
        }
        (72, Some("HASHAI_FISH_FAILURE:default"), None) => {
            "keybinding inspection could not run (Fish: probe reported incomplete default-map query)"
        }
        (73, Some("HASHAI_FISH_FAILURE:insert"), None) => {
            "keybinding inspection could not run (Fish: probe reported incomplete insert-map query)"
        }
        _ => "keybinding inspection could not run (Fish: child exited unsuccessfully)",
    }
}

#[cfg(unix)]
fn bounded_interactive(
    program: &PathBuf,
    args: &[&str],
    cancelled: &AtomicBool,
) -> Result<String, InteractiveError> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(InteractiveError::Cancelled);
    }
    let mut master = -1;
    let mut slave = -1;
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } != 0
    {
        return Err(InteractiveError::Pty);
    }
    let duplicate = |fd| unsafe { libc::dup(fd) };
    let stdin = duplicate(slave);
    let stdout = duplicate(slave);
    let stderr = duplicate(slave);
    unsafe { libc::close(slave) };
    if stdin < 0 || stdout < 0 || stderr < 0 {
        unsafe {
            libc::close(master);
            for fd in [stdin, stdout, stderr] {
                if fd >= 0 {
                    libc::close(fd);
                }
            }
        }
        return Err(InteractiveError::Pty);
    }
    let (sender, receiver) = mpsc::sync_channel(1);
    let reader_stop = Arc::new(AtomicBool::new(false));
    let reader_stop_for_thread = Arc::clone(&reader_stop);
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        let mut stopped_idle_reads = 0;
        let file = unsafe { File::from_raw_fd(master) };
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        loop {
            let mut chunk = [0; 4096];
            match (&file).read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    output.extend_from_slice(&chunk[..count]);
                    stopped_idle_reads = 0;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if reader_stop_for_thread.load(Ordering::SeqCst) {
                        stopped_idle_reads += 1;
                        if stopped_idle_reads >= 10 {
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        let _ = sender.send(output);
    });
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(unsafe { Stdio::from(File::from_raw_fd(stdin)) })
        .stdout(unsafe { Stdio::from(File::from_raw_fd(stdout)) })
        .stderr(unsafe { Stdio::from(File::from_raw_fd(stderr)) });
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return Err(InteractiveError::Spawn),
    };
    drop(command);
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if cancelled.load(Ordering::SeqCst) => {
                terminate_bounded_group(&mut child);
                let _ = child.wait();
                break Err(InteractiveError::Cancelled);
            }
            Ok(None) if started.elapsed() >= Duration::from_secs(1) => {
                terminate_bounded_group(&mut child);
                let _ = child.wait();
                break Err(InteractiveError::Timeout);
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => break Err(InteractiveError::Wait),
        }
    };
    // The shell leader may successfully exit while a startup hook leaves a
    // descendant attached to the PTY. Never let that descendant keep doctor
    // alive or retain the terminal: drain the whole session before consuming
    // the reader result.
    drain_bounded_group(child.id() as i32);
    reader_stop.store(true, Ordering::SeqCst);
    let output = receiver
        .recv_timeout(Duration::from_millis(250))
        .unwrap_or_default();
    let _ = reader.join();
    let output = String::from_utf8_lossy(&output).into_owned();
    match status {
        Ok(status) if status.success() => Ok(output),
        Ok(status) => Err(InteractiveError::Child(status, output)),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn bounded_interactive(
    program: &PathBuf,
    args: &[&str],
    cancelled: &AtomicBool,
) -> Result<String, InteractiveError> {
    match bounded(program, args, cancelled) {
        Probe::Ok(output) => Ok(output),
        Probe::Cancelled => Err(InteractiveError::Cancelled),
        Probe::Missing | Probe::Failed(_) => Err(InteractiveError::Unavailable),
    }
}

fn bounded(program: &PathBuf, args: &[&str], cancelled: &AtomicBool) -> Probe {
    if cancelled.load(Ordering::SeqCst) {
        return Probe::Cancelled;
    }
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Probe::Missing,
        Err(_) => return Probe::Failed(String::new()),
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => match child.wait_with_output() {
                Ok(output) if output.status.success() => {
                    return Probe::Ok(format!(
                        "{}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
                Ok(output) => {
                    return Probe::Failed(format!(
                        "{}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
                Err(_) => return Probe::Failed(String::new()),
            },
            Ok(None) if cancelled.load(Ordering::SeqCst) => {
                terminate_bounded_group(&mut child);
                let _ = child.wait();
                return Probe::Cancelled;
            }
            Ok(None) if started.elapsed() >= Duration::from_secs(1) => {
                terminate_bounded_group(&mut child);
                let _ = child.wait();
                return Probe::Failed(String::new());
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return Probe::Failed(String::new()),
        }
    }
}
fn terminate_bounded_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        let _ = libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}

#[cfg(unix)]
fn drain_bounded_group(group: i32) {
    unsafe {
        let _ = libc::kill(-group, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        let exists = unsafe { libc::kill(-group, 0) } == 0;
        if !exists {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    unsafe {
        let _ = libc::kill(-group, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn drain_bounded_group(_: i32) {}
fn version_at_least(text: &str, shell: &Shell) -> bool {
    let min = match shell {
        Shell::Bash => (5, 2),
        Shell::Zsh => (5, 8),
        Shell::Fish => (3, 6),
        Shell::Auto => return false,
    };
    let mut found = text
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .find(|part| part.contains('.'))
        .unwrap_or("")
        .split('.')
        .filter_map(|part| part.parse::<u32>().ok());
    matches!((found.next(), found.next()), (Some(a), Some(b)) if (a, b) >= min)
}
fn normalized_codex_version(text: &str) -> Option<(u32, u32, u32)> {
    let candidate = text
        .split_whitespace()
        .find(|token| token.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut parts = candidate.split('.').map(str::parse::<u32>);
    match (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next(),
    ) {
        (major, minor, patch, None) => Some((major, minor, patch)),
        _ => None,
    }
}
fn contains_any(text: &str, values: &[&str]) -> bool {
    let lower = text.to_ascii_lowercase();
    values.iter().any(|value| lower.contains(value))
}
fn has_token(text: &str, expected: &str) -> bool {
    text.split(|character: char| {
        !(character.is_ascii_alphanumeric() || character == '-' || character == '_')
    })
    .any(|token| token == expected)
}
fn named(id: &'static str, mut check: Check) -> Check {
    check.id = id;
    check
}
fn replace(checks: &mut [Check], id: &str, replacement: Check) {
    if let Some(check) = checks.iter_mut().find(|check| check.id == id) {
        *check = named(check.id, replacement);
    }
}
fn pass(message: &'static str) -> Check {
    Check {
        id: "",
        status: Status::Pass,
        message,
        exit: 0,
    }
}
fn warn(message: &'static str) -> Check {
    Check {
        id: "",
        status: Status::Warn,
        message,
        exit: 0,
    }
}
fn fail(exit: i32, message: &'static str) -> Check {
    Check {
        id: "",
        status: Status::Fail,
        message,
        exit,
    }
}
fn finalize(mode: &'static str, checks: Vec<Check>) -> Report {
    const PRECEDENCE: [i32; 8] = [9, 3, 4, 5, 6, 7, 8, 1];
    let exit = PRECEDENCE
        .into_iter()
        .find(|code| {
            checks
                .iter()
                .any(|check| check.status == Status::Fail && check.exit == *code)
        })
        .unwrap_or(0);
    let overall = if exit != 0 {
        Status::Fail
    } else if checks.iter().any(|check| check.status == Status::Warn) {
        Status::Warn
    } else {
        Status::Pass
    };
    Report {
        schema_version: SCHEMA_VERSION,
        mode,
        checks,
        overall,
        exit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_exit_precedence_pair_uses_the_documented_winner() {
        let precedence = [9, 3, 4, 5, 6, 7, 8, 1];
        for (winner_index, winner) in precedence.iter().enumerate() {
            for loser in precedence.iter().skip(winner_index + 1) {
                let report = finalize(
                    "static",
                    vec![
                        named("platform", fail(*winner, "winner")),
                        named("auth", fail(*loser, "loser")),
                    ],
                );
                assert_eq!(report.exit, *winner, "{winner} must win over {loser}");
            }
        }
    }

    #[test]
    fn normalized_codex_version_rejects_partial_and_extra_components() {
        assert_eq!(normalized_codex_version("codex 1.2.3"), Some((1, 2, 3)));
        for malformed in ["codex 1.2", "codex 1.2.3.4", "codex v1.2.3", "unknown"] {
            assert_eq!(normalized_codex_version(malformed), None, "{malformed}");
        }
    }

    #[test]
    fn keymap_result_separates_pre_source_conflicts_from_post_source_ownership() {
        assert_eq!(
            keymap_result(
                "HASHAI_PRE:unbound,owner\nHASHAI_POST:owner,owner\nHASHAI_UNCHANGED:no\n",
                true,
                false,
            )
            .status,
            Status::Pass
        );
        assert_eq!(
            keymap_result(
                "HASHAI_PRE:foreign,unbound\nHASHAI_POST:owner,owner\nHASHAI_UNCHANGED:no\n",
                true,
                false,
            )
            .status,
            Status::Warn
        );
        assert_eq!(
            keymap_result(
                "HASHAI_PRE:unbound\nHASHAI_POST:unbound\nHASHAI_UNCHANGED:yes\n",
                false,
                false,
            )
            .status,
            Status::Pass
        );
        assert_eq!(
            keymap_result(
                "HASHAI_PRE:unbound\nHASHAI_POST:owner\nHASHAI_UNCHANGED:no\n",
                false,
                false,
            )
            .status,
            Status::Warn
        );
        assert_eq!(
            keymap_result(
                "HASHAI_PRE:foreign\nHASHAI_POST:foreign\nHASHAI_UNCHANGED:yes\n",
                false,
                false,
            )
            .status,
            Status::Pass
        );
    }

    #[test]
    fn bash_and_zsh_harnesses_query_required_maps_before_sourcing() {
        let bash = keymap_harness_script(&Shell::Bash);
        assert!(
            ["bind -v", "bind -p", "bind -s", "bind -X"]
                .into_iter()
                .all(|query| bash.contains(query))
        );
        assert!(bash.find("pre=").unwrap() < bash.find("source").unwrap());
        let zsh = keymap_harness_script(&Shell::Zsh);
        assert!(zsh.contains("-M emacs") && zsh.contains("-M viins"));
        assert!(zsh.find("pre_emacs").unwrap() < zsh.find("source").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn fish_parent_failures_have_distinct_fixed_messages() {
        for (error, expected) in [
            (
                InteractiveError::Pty,
                "keybinding inspection could not run (Fish: PTY setup failed)",
            ),
            (
                InteractiveError::Spawn,
                "keybinding inspection could not run (Fish: child spawn failed)",
            ),
            (
                InteractiveError::Wait,
                "keybinding inspection could not run (Fish: child wait failed)",
            ),
        ] {
            assert_eq!(error.fish_message(), expected);
        }
    }

    #[test]
    fn fish_requires_one_complete_post_startup_observation() {
        for output in [
            "",
            "HASHAI_PRE:unbound,unbound\nHASHAI_POST:owner,owner",
            "HASHAI_FISH_POST:owner",
            "HASHAI_FISH_POST:,owner",
            "HASHAI_FISH_POST:owner,unknown",
            "HASHAI_FISH_POST:owner,owner,owner",
            "HASHAI_FISH_POST:owner,owner\nHASHAI_FISH_POST:unbound,unbound",
        ] {
            for enabled in [true, false] {
                assert_eq!(fish_keymap_result(output, enabled).status, Status::Warn);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_keymap_probe_matches_exact_shell_command_records() {
        let setup = r#"shopt -s nocasematch
phase=pre
source() { phase=post; }
bind() {
    case "$1:$phase" in
        -v:*) printf '%s\n' 'set keymap emacs';;
        -p:*) :;;
        -s:*) printf '%s\n' "$MACROS";;
        -X:pre) printf '%s\n' "$PRE_X";;
        -X:post) printf '%s\n' "$POST_X";;
        *) return 2;;
    esac
}"#;
        let script = format!(
            "{setup}\n{}\nshopt -q nocasematch",
            keymap_harness_script(&Shell::Bash)
        );
        let legacy = r#""\C-x\000": "__hashai_bash_replace_line""#;
        let current = r#""\C-x" "__hashai_bash_replace_line""#;
        let cases = [
            (
                "legacy",
                r"\C-x",
                "",
                legacy,
                "",
                true,
                "unbound",
                "owner",
                Status::Pass,
            ),
            (
                "current",
                r"\C-x",
                "",
                current,
                "",
                true,
                "unbound",
                "owner",
                Status::Pass,
            ),
            (
                "legacy Ctrl-G",
                r"\C-g",
                "",
                r#""\C-g": "__hashai_bash_replace_line""#,
                "",
                true,
                "unbound",
                "owner",
                Status::Pass,
            ),
            (
                "longer prefix sequence",
                r"\C-x",
                "",
                r#""\C-x\C-r" "__hashai_bash_replace_line""#,
                "",
                true,
                "unbound",
                "unbound",
                Status::Warn,
            ),
            (
                "handler lookalike",
                r"\C-x",
                "",
                r#""\C-x" "__hashai_bash_replace_line_extra""#,
                "",
                true,
                "unbound",
                "foreign",
                Status::Warn,
            ),
            (
                "case-sensitive handler name",
                r"\C-x",
                r#""\C-x" "__HASHAI_BASH_REPLACE_LINE""#,
                current,
                "",
                true,
                "foreign",
                "owner",
                Status::Warn,
            ),
            (
                "foreign exact pre-binding",
                r"\C-x",
                r#""\C-x" "printf foreign""#,
                current,
                "",
                true,
                "foreign",
                "owner",
                Status::Warn,
            ),
            (
                "macro text is not ownership",
                r"\C-x",
                "",
                "",
                legacy,
                true,
                "foreign",
                "foreign",
                Status::Warn,
            ),
            (
                "legacy exact Ctrl-G macro",
                r"\C-g",
                "",
                "",
                r#""\C-g": "REVIEW_MARK""#,
                true,
                "foreign",
                "foreign",
                Status::Warn,
            ),
            (
                "current exact Ctrl-X macro",
                r"\C-x",
                "",
                "",
                r#""\C-x": "REVIEW_MARK""#,
                true,
                "foreign",
                "foreign",
                Status::Warn,
            ),
            (
                "longer macro sequence",
                r"\C-x",
                "",
                current,
                r#""\C-x\C-r": "REVIEW_MARK""#,
                true,
                "unbound",
                "owner",
                Status::Pass,
            ),
            (
                "matching key text in a different macro value",
                r"\C-x",
                "",
                current,
                r#""\C-a": "\"\\C-x\\000\"""#,
                true,
                "unbound",
                "owner",
                Status::Pass,
            ),
            (
                "disabled macro unchanged",
                r"\C-x",
                "",
                "",
                legacy,
                false,
                "foreign",
                "foreign",
                Status::Pass,
            ),
            (
                "existing owner unchanged",
                r"\C-x",
                current,
                current,
                "",
                true,
                "owner",
                "owner",
                Status::Pass,
            ),
            (
                "disabled owner is not safe",
                r"\C-x",
                current,
                current,
                "",
                false,
                "owner",
                "owner",
                Status::Warn,
            ),
        ];
        for (name, key, pre_x, post_x, macros, enabled, pre, post, expected) in cases {
            let output = Command::new("/bin/bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "-c",
                    &script,
                    "probe",
                    "fixture",
                    key,
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("PRE_X", pre_x)
                .env("POST_X", post_x)
                .env("MACROS", macros)
                .output()
                .unwrap();
            assert!(output.status.success(), "{name}");
            let output = String::from_utf8(output.stdout).unwrap();
            assert!(
                output.contains(&format!("HASHAI_PRE:{pre}\n")),
                "{name}: {output}"
            );
            assert!(
                output.contains(&format!("HASHAI_POST:{post}\n")),
                "{name}: {output}"
            );
            assert_eq!(
                keymap_result(&output, enabled, true).status,
                expected,
                "{name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_keymap_probe_distinguishes_defaults_functions_and_map_changes() {
        use Status::{Pass, Warn};
        let setup = r#"shopt -s nocasematch
phase=pre
source() { phase=post; }
bind() {
    case "$1:$phase" in
        -v:pre) printf 'set keymap %s\n' "$PRE_MAP";;
        -v:post) printf 'set keymap %s\n' "$POST_MAP";;
        -p:pre) printf '%s\n' "$PRE_FN";;
        -p:post) printf '%s\n' "$POST_FN";;
        -X:pre) printf '%s\n' "$PRE_X";;
        -X:post) printf '%s\n' "$POST_X";;
        -s:pre) :;;
        -s:post) printf '%s\n' "$POST_MACRO";;
        *) return 2;;
    esac
}"#;
        let script = format!("{setup}\n{}", keymap_harness_script(&Shell::Bash));
        let g = r"\C-g";
        let x = r"\C-x";
        let e = "emacs";
        let (vg, vx) = ("vi-insert", "emacs-ctlx");
        let abort = r#""\C-g": abort"#;
        let forward = r#""\C-g": forward-word"#;
        let sentinel = r#""\C-x\000": forward-word"#;
        let self_insert = r#""\C-g": self-insert"#;
        let exchange = r#""\C-x": exchange-point-and-mark"#;
        let longer = r#""\C-x\C-r": forward-word"#;
        let owner_g = r#""\C-g": "__hashai_bash_replace_line""#;
        let owner_x = r#""\C-x" "__hashai_bash_replace_line""#;
        let ag = (g, e, e);
        let ax = (x, e, e);
        let go = ("", owner_g);
        let xo = ("", owner_x);
        let unowned = ("", "");
        // Map, key and value all matter; case comparison remains exact even
        // when the interactive startup configured nocasematch.
        let cases = [
            ("default", ag, (abort, ""), go, true, Some(Pass)),
            ("custom function", ag, (forward, ""), go, true, Some(Warn)),
            ("legacy sentinel", ax, (sentinel, ""), xo, true, Some(Warn)),
            (
                "abort on Ctrl-X",
                ax,
                (r#""\C-x": abort"#, ""),
                xo,
                true,
                Some(Warn),
            ),
            (
                "abort in vi-insert",
                (g, vg, vg),
                (abort, ""),
                go,
                true,
                Some(Warn),
            ),
            (
                "vi-insert default",
                (g, vg, vg),
                (self_insert, ""),
                go,
                true,
                Some(Pass),
            ),
            (
                "emacs-ctlx default",
                (x, vx, vx),
                (exchange, ""),
                xo,
                true,
                Some(Pass),
            ),
            ("longer key", ax, (longer, ""), xo, true, Some(Pass)),
            (
                "function case",
                ag,
                (r#""\C-g": ABORT"#, ""),
                go,
                true,
                Some(Warn),
            ),
            (
                "post owner absent",
                ag,
                (abort, abort),
                unowned,
                true,
                Some(Warn),
            ),
            ("contradictory post", ag, (abort, abort), go, true, None),
            ("contradictory macro", ag, (abort, ""), go, true, None),
            ("map change", (g, e, "vi"), (abort, ""), go, true, None),
            (
                "disabled default",
                ag,
                (abort, abort),
                unowned,
                false,
                Some(Pass),
            ),
            (
                "disabled removed default",
                ag,
                (abort, ""),
                unowned,
                false,
                Some(Warn),
            ),
            (
                "disabled case change",
                ag,
                (forward, r#""\C-g": FORWARD-WORD"#),
                unowned,
                false,
                Some(Warn),
            ),
            (
                "disabled owner",
                ag,
                unowned,
                (owner_g, owner_g),
                false,
                Some(Warn),
            ),
        ];
        for (
            name,
            (key, pre_map, post_map),
            (pre_fn, post_fn),
            (pre_x, post_x),
            enabled,
            expected,
        ) in cases
        {
            let post_macro = if name == "contradictory macro" {
                r#""\C-g": "REVIEW_MARK""#
            } else {
                ""
            };
            let output = Command::new("/bin/bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "-c",
                    &script,
                    "probe",
                    "fixture",
                    key,
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("PRE_MAP", pre_map)
                .env("POST_MAP", post_map)
                .env("PRE_FN", pre_fn)
                .env("POST_FN", post_fn)
                .env("PRE_X", pre_x)
                .env("POST_X", post_x)
                .env("POST_MACRO", post_macro)
                .output()
                .unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            match expected {
                Some(expected) => {
                    assert!(output.status.success(), "{name}: {stdout}");
                    let result = keymap_result(&stdout, enabled, true);
                    assert_eq!(result.status, expected, "{name}: {stdout}");
                    if name == "default" {
                        assert!(result.message.contains("default Readline function"));
                    }
                }
                None => {
                    assert_eq!(output.status.code(), Some(1), "{name}: {stdout}");
                    assert!(!stdout.contains("HASHAI_POST:"), "{name}: {stdout}");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_keymap_probe_rejects_failed_listings_even_with_partial_rows() {
        let setup = r#"phase=pre
source() { phase=post; printf '%s\n' FIXTURE_SOURCE_CALLED; }
bind() {
    if [[ $1 == "$FAILED_QUERY" && $phase == "$FAILED_PHASE" ]]; then
        printf '%s\n' "$PARTIAL"
        return 1
    fi
    case "$1:$phase" in
        -X:post) printf '%s\n' '"\C-x" "__hashai_bash_replace_line"';;
        -v:*) printf '%s\n' 'set keymap emacs';;
        -p:*|-s:*|-X:pre) :;;
        *) return 2;;
    esac
}"#;
        let script = format!("{setup}\n{}", keymap_harness_script(&Shell::Bash));
        for phase in ["pre", "post"] {
            for query in ["-v", "-p", "-s", "-X"] {
                for (label, partial) in [
                    ("empty", ""),
                    ("legacy", r#""\C-x\000": "__hashai_bash_replace_line""#),
                    ("modern", r#""\C-x" "__hashai_bash_replace_line""#),
                ] {
                    let output = Command::new("/bin/bash")
                        .args([
                            "--noprofile",
                            "--norc",
                            "-c",
                            &script,
                            "probe",
                            "fixture",
                            r"\C-x",
                        ])
                        .env_clear()
                        .env("PATH", "/usr/bin:/bin")
                        .env("FAILED_PHASE", phase)
                        .env("FAILED_QUERY", query)
                        .env("PARTIAL", partial)
                        .output()
                        .unwrap();
                    let stdout = String::from_utf8(output.stdout).unwrap();
                    assert_eq!(output.status.code(), Some(1), "{phase} {query} {label}");
                    assert!(
                        !stdout.contains("HASHAI_POST:") && !stdout.contains("HASHAI_UNCHANGED:"),
                        "{phase} {query} {label}"
                    );
                    assert_eq!(
                        stdout.contains("HASHAI_PRE:"),
                        phase == "post",
                        "{phase} {query} {label}"
                    );
                    assert_eq!(
                        stdout.contains("FIXTURE_SOURCE_CALLED"),
                        phase == "post",
                        "{phase} {query} {label}"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn interactive_probe_reaps_a_startup_background_descendant_without_hanging() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("background-pid");
        let script = format!("sleep 30 & echo $! > {}; exit 0", marker.display());
        let cancelled = AtomicBool::new(false);
        let started = Instant::now();
        assert!(
            bounded_interactive(
                &PathBuf::from("/bin/sh"),
                &["-c", script.as_str()],
                &cancelled
            )
            .is_ok()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        let pid: i32 = std::fs::read_to_string(marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_millis(250);
        while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_ne!(
            unsafe { libc::kill(pid, 0) },
            0,
            "startup descendant survived"
        );
    }
}
