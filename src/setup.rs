//! Interactive entry only. Generation hooks never call the wizard.
use std::{
    fs::{File, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    os::fd::{AsRawFd, RawFd},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use crate::{
    HashaiError,
    config::{Provider, parse_user_config, user_config_path},
    credentials::{
        CONFIG, CREDENTIALS, ConfigDir, MAX_KEY, key_contents, load_openai_key_at, valid_key,
    },
    discovery::{codex_models, poll},
    openai,
};

pub const SETUP_REQUIRED: &str =
    "no generation provider/model is configured; run `hashai setup` in a terminal";

pub fn interactive() -> bool {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal()) {
        return false;
    }
    // SAFETY: stdin is a terminal. Do not attempt terminal reads from a background job.
    unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) == libc::getpgrp() }
}

pub fn bare(executable: &Path, cancelled: &AtomicBool) -> Result<(), HashaiError> {
    let path = user_config_path()?;
    if !configured(&path)? {
        return run(executable, cancelled);
    }
    println!("hashai is configured. Use `hashai generate -- <request>` or `hashai setup`.");
    Ok(())
}

fn configured(path: &Path) -> Result<bool, HashaiError> {
    let settings = snapshot(path, false)?;
    let config = settings
        .config
        .as_deref()
        .map(parse_user_config)
        .transpose()?;
    let selection = config
        .as_ref()
        .and_then(|config| config.generation.selection());
    Ok(match selection {
        Some((Provider::Codex, _)) => true,
        Some((Provider::Openai, model)) => {
            load_openai_key_at(path)?.is_some_and(|key| !model.contains(&key))
        }
        None => false,
    })
}

pub fn run(executable: &Path, cancelled: &AtomicBool) -> Result<(), HashaiError> {
    if !interactive() {
        return Err(HashaiError::ArgumentOrConfig(
            "interactive terminal required; run `hashai setup` in a terminal".to_owned(),
        ));
    }
    let mut terminal = Terminal(OpenOptions::new().read(true).write(true).open("/dev/tty")?);
    wizard(
        &mut terminal,
        &user_config_path()?,
        cancelled,
        |timeout, cancelled| codex_models(executable, timeout, cancelled),
        openai::list_models,
    )
}

#[derive(Eq, PartialEq)]
struct Snapshot {
    config: Option<String>,
    credentials: Option<String>,
}

fn snapshot(path: &Path, read_key: bool) -> Result<Snapshot, HashaiError> {
    match ConfigDir::open(path, false)? {
        Some(dir) => read_snapshot(&dir, read_key),
        None => Ok(Snapshot {
            config: None,
            credentials: None,
        }),
    }
}

fn read_snapshot(dir: &ConfigDir, read_key: bool) -> Result<Snapshot, HashaiError> {
    Ok(Snapshot {
        config: dir.read(CONFIG)?,
        credentials: if read_key {
            dir.read(CREDENTIALS)?
        } else {
            None
        },
    })
}

trait Ui {
    fn say(&mut self, message: &str) -> Result<(), HashaiError>;
    fn input(
        &mut self,
        prompt: &str,
        secret: bool,
        cancelled: &AtomicBool,
    ) -> Result<String, HashaiError>;
}

fn wizard(
    ui: &mut impl Ui,
    path: &Path,
    cancelled: &AtomicBool,
    codex_list: impl FnOnce(Duration, &AtomicBool) -> Result<Vec<String>, HashaiError>,
    api_list: impl FnOnce(&str, Duration, &AtomicBool) -> Result<Vec<openai::Model>, HashaiError>,
) -> Result<(), HashaiError> {
    let existing = snapshot(path, true)?;
    let config = existing
        .config
        .as_deref()
        .map(parse_user_config)
        .transpose()?;
    let timeout = Duration::from_secs(config.as_ref().map_or(30, |config| config.timeout_seconds));
    ui.say("hashai setup (no default provider or model; q or Ctrl+C cancels)\n")?;
    ui.say("  1. Codex CLI\n  2. OpenAI API\n  3. Remove stored OpenAI key\n")?;
    let selected = choose(ui, "Provider or action number: ", 3, cancelled)?;
    let credentials_path = path.with_file_name("credentials.toml");
    if selected == 3 {
        if existing.credentials.is_none() {
            ui.say("No stored OpenAI key to remove.\n")?;
            return Ok(());
        }
        if config
            .as_ref()
            .is_some_and(|config| config.generation.provider == Some(Provider::Openai))
        {
            return Err(HashaiError::ArgumentOrConfig(
                "switch to Codex CLI with `hashai setup` before removing the active OpenAI key"
                    .to_owned(),
            ));
        }
        ui.say(&format!("Remove the local plaintext key at {}? This does not revoke it at OpenAI or erase backups.\n",
            safe_path(&credentials_path)))?;
        confirm(ui, cancelled)?;
        let dir = locked_unchanged(path, &existing)?;
        check(cancelled)?;
        dir.remove_key()?;
        ui.say("Stored OpenAI key removed. Generation settings were not changed.\n")?;
        return Ok(());
    }
    let (provider, model, key) = if selected == 1 {
        ui.say("Reading the local Codex CLI account status and model list. No login or generation requested.\n")?;
        let models = codex_list(timeout, cancelled)?;
        for (index, model) in models.iter().enumerate() {
            ui.say(&format!("  {}. {model}\n", index + 1))?;
        }
        let index = choose(ui, "Model number: ", models.len(), cancelled)? - 1;
        (Provider::Codex, models[index].clone(), None)
    } else {
        ui.say("The key is sent to https://api.openai.com/v1/models to list candidates. No generation is requested. The key is not saved before confirmation.\n")?;
        let key = ui.input("OpenAI API key (hidden; Ctrl+C cancels): ", true, cancelled)?;
        if key.is_empty() {
            return Err(cancelled_error());
        }
        if !valid_key(&key) {
            return Err(HashaiError::ArgumentOrConfig(
                "invalid OpenAI API key input".to_owned(),
            ));
        }
        let models = api_list(&key, timeout, cancelled)?;
        ui.say("Listed models may not support generation or structured output for this key.\n")?;
        let model = choose_openai_model(ui, &models, cancelled)?;
        (Provider::Openai, model, Some(key))
    };
    ui.say(&format!(
        "Save {} / {} in {}\n",
        provider.as_str(),
        model,
        safe_path(path),
    ))?;
    if key.is_some() {
        ui.say(&format!(
            "The OpenAI key will be stored UNENCRYPTED (plaintext, mode 0600) at {}. Keep this file out of sync, shared folders, and backups.\n",
            safe_path(&credentials_path)
        ))?;
    }
    confirm(ui, cancelled)?;

    let mut document: toml::Table = existing.config.as_deref().map_or_else(
        || Ok(toml::Table::new()),
        |text| {
            toml::from_str(text)
                .map_err(|_| HashaiError::ArgumentOrConfig("invalid user config".to_owned()))
        },
    )?;
    document.insert(
        "generation".to_owned(),
        toml::Value::Table(toml::Table::from_iter([
            (
                "provider".to_owned(),
                toml::Value::String(provider.as_str().to_owned()),
            ),
            ("model".to_owned(), toml::Value::String(model)),
        ])),
    );
    let config_bytes = toml::to_string(&document).map_err(|_| {
        HashaiError::ArgumentOrConfig("could not encode generation settings".to_owned())
    })?;
    let dir = locked_unchanged(path, &existing)?;
    check(cancelled)?;
    let wrote_key = if let Some(key) = key {
        let contents = key_contents(key)?;
        if let Err(error) = dir.replace(CREDENTIALS, contents.as_bytes()) {
            return Err(HashaiError::ArgumentOrConfig(format!(
                "{error}; generation config was not saved"
            )));
        }
        true
    } else {
        false
    };
    if let Err(error) = dir.replace(CONFIG, config_bytes.as_bytes()) {
        return Err(if wrote_key {
            HashaiError::ArgumentOrConfig(format!(
                "OpenAI key was saved, but generation config could not be confirmed: {error}"
            ))
        } else {
            error
        });
    }
    ui.say("Setup saved. No shell command was generated.\n")
}

fn safe_path(path: &Path) -> String {
    // Escape non-printing characters in a path without obscuring the location.
    format!("{path:?}")
}

fn locked_unchanged(path: &Path, previous: &Snapshot) -> Result<ConfigDir, HashaiError> {
    let Some(dir) = ConfigDir::open(path, true)? else {
        return Err(HashaiError::ArgumentOrConfig(
            "config directory is unavailable".to_owned(),
        ));
    };
    dir.lock()?;
    if &read_snapshot(&dir, true)? != previous {
        return Err(HashaiError::ArgumentOrConfig(
            "settings changed during setup; nothing was saved; start setup again".to_owned(),
        ));
    }
    Ok(dir)
}

fn choose(
    ui: &mut impl Ui,
    prompt: &str,
    count: usize,
    cancelled: &AtomicBool,
) -> Result<usize, HashaiError> {
    loop {
        check(cancelled)?;
        let answer = ui.input(prompt, false, cancelled)?;
        if answer.trim() == "q" {
            return Err(cancelled_error());
        }
        if let Ok(number) = answer.trim().parse::<usize>()
            && (1..=count).contains(&number)
        {
            return Ok(number);
        }
        ui.say("Enter a listed number explicitly, or q to cancel.\n")?;
    }
}

fn choose_openai_model(
    ui: &mut impl Ui,
    models: &[openai::Model],
    cancelled: &AtomicBool,
) -> Result<String, HashaiError> {
    let mut filter = String::new();
    loop {
        check(cancelled)?;
        let shown: Vec<_> = models
            .iter()
            .filter(|model| model.id.to_ascii_lowercase().contains(&filter))
            .collect();
        if shown.is_empty() {
            ui.say("No match. Enter / to show all models.\n")?;
        }
        for (index, model) in shown.iter().enumerate() {
            let annotation = model
                .shutdown_date
                .as_ref()
                .map_or_else(String::new, |date| format!(" (shutdown: {date})"));
            ui.say(&format!("  {}. {}{annotation}\n", index + 1, model.id))?;
        }
        let answer = ui.input("Model number, /search, or q: ", false, cancelled)?;
        let answer = answer.trim();
        if answer == "q" {
            return Err(cancelled_error());
        }
        if let Some(query) = answer.strip_prefix('/') {
            filter = query.trim().to_ascii_lowercase();
        } else if let Ok(number) = answer.parse::<usize>()
            && let Some(model) = number.checked_sub(1).and_then(|index| shown.get(index))
        {
            return Ok(model.id.clone());
        } else {
            ui.say("Enter a listed number, /search, or q.\n")?;
        }
    }
}

fn confirm(ui: &mut impl Ui, cancelled: &AtomicBool) -> Result<(), HashaiError> {
    if ui
        .input(
            "Type yes to confirm; anything else cancels: ",
            false,
            cancelled,
        )?
        .trim()
        != "yes"
    {
        return Err(cancelled_error());
    }
    check(cancelled)
}

fn check(cancelled: &AtomicBool) -> Result<(), HashaiError> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(cancelled_error());
    }
    Ok(())
}

fn cancelled_error() -> HashaiError {
    HashaiError::Cancelled("setup cancelled".to_owned())
}

struct Terminal(File);

impl Ui for Terminal {
    fn say(&mut self, message: &str) -> Result<(), HashaiError> {
        self.0.write_all(message.as_bytes())?;
        self.0.flush()?;
        Ok(())
    }

    fn input(
        &mut self,
        prompt: &str,
        secret: bool,
        cancelled: &AtomicBool,
    ) -> Result<String, HashaiError> {
        check(cancelled)?;
        let fd = self.0.as_raw_fd();
        // Disable echo before showing the key prompt; the guard also restores
        // the original settings on read errors and Ctrl+C.
        let echo = secret.then(|| NoEcho::enter(fd)).transpose()?;
        self.say(prompt)?;
        let input = (|| {
            let mut line = Vec::new();
            let max = if secret { MAX_KEY } else { 128 };
            loop {
                check(cancelled)?;
                poll(fd, libc::POLLIN, Duration::from_millis(30))?;
                let byte = readable_byte(&mut self.0)?;
                let Some(byte) = byte else { continue };
                if byte == b'\n' {
                    return String::from_utf8(line).map_err(|_| {
                        HashaiError::ArgumentOrConfig("setup input must be valid UTF-8".to_owned())
                    });
                }
                if line.len() == max {
                    return Err(HashaiError::ArgumentOrConfig(
                        "setup input exceeds size limit".to_owned(),
                    ));
                }
                line.push(byte);
            }
        })();
        drop(echo);
        if secret {
            self.say("\n")?;
        }
        input
    }
}

fn readable_byte(terminal: &mut File) -> Result<Option<u8>, HashaiError> {
    // poll() reports no-ready as well as ready. Test with zero timeout before
    // trying the blocking canonical read, especially when handling Ctrl+C.
    let mut probe = libc::pollfd {
        fd: terminal.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: probe points to one initialized poll descriptor.
    if unsafe { libc::poll(&mut probe, 1, 0) } <= 0 {
        return Ok(None);
    }
    let mut byte = [0];
    match terminal.read(&mut byte) {
        Ok(0) => Err(cancelled_error()),
        Ok(_) => Ok(Some(byte[0])),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct NoEcho {
    fd: RawFd,
    original: libc::termios,
}

impl NoEcho {
    fn enter(fd: RawFd) -> io::Result<Self> {
        let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr initializes the live termios storage on success.
        if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let original = unsafe { original.assume_init() };
        let mut hidden = original;
        hidden.c_lflag &= !(libc::ECHO | libc::ECHONL);
        // SAFETY: hidden points to initialized settings for the same terminal.
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &hidden) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, original })
    }
}

impl Drop for NoEcho {
    fn drop(&mut self) {
        // SAFETY: original settings came from this terminal and it outlives the guard.
        // Discard unread key characters rather than leaving them for the shell.
        while unsafe { libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.original) } == -1 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, fs, os::unix::fs::PermissionsExt};

    struct Script {
        entries: VecDeque<&'static str>,
        shown: String,
        hidden_input_count: usize,
    }

    impl Ui for Script {
        fn say(&mut self, message: &str) -> Result<(), HashaiError> {
            self.shown.push_str(message);
            Ok(())
        }

        fn input(
            &mut self,
            message: &str,
            hidden: bool,
            _: &AtomicBool,
        ) -> Result<String, HashaiError> {
            self.say(message)?;
            self.hidden_input_count += usize::from(hidden);
            Ok(self
                .entries
                .pop_front()
                .expect("unexpected prompt")
                .to_owned())
        }
    }

    #[test]
    fn mock_wizard_preserves_legacy_settings_and_never_saves_secret_without_confirmation() {
        // Allow a test-only fixture root outside an executor's synthetic Git mounts.
        // The real ConfigDir safety checks still run without overrides.
        let fixture = std::env::var_os("HASHAI_WIZARD_TEST_TMPDIR")
            .map_or_else(tempfile::tempdir, tempfile::tempdir_in)
            .unwrap();
        let config = fixture.path().canonicalize().unwrap().join("config.toml");
        fs::write(&config, "trigger = '!! '\n").unwrap();
        for (confirmation, saved) in [("n", false), ("yes", true)] {
            let mut ui = Script {
                entries: VecDeque::from(["2", "mock-key", "/new", "1", confirmation]),
                shown: String::new(),
                hidden_input_count: 0,
            };
            let result = wizard(
                &mut ui,
                &config,
                &AtomicBool::new(false),
                |_, _| panic!("unexpected Codex discovery"),
                |key, _, _| {
                    assert_eq!(key, "mock-key");
                    openai::tests::mock_setup_catalog(key)
                },
            );
            assert_eq!(result.is_ok(), saved);
            assert_eq!(ui.hidden_input_count, 1, "{result:?}");
            assert!(!ui.shown.contains("mock-key"));
            let credentials = config.with_file_name("credentials.toml");
            let settings = fs::read_to_string(&config).unwrap();
            assert_eq!(credentials.exists(), saved);
            if saved {
                assert_eq!(
                    fs::metadata(credentials).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                assert_eq!(
                    parse_user_config(&settings).unwrap().generation.selection(),
                    Some((Provider::Openai, "fixture-new-model"))
                );
                assert!(!settings.contains("mock-key"));
                assert!(configured(&config).unwrap());
                let parsed = parse_user_config(&settings).unwrap();
                let (_, model) = parsed.generation.selection().unwrap();
                let key = load_openai_key_at(&config).unwrap().unwrap();
                openai::tests::assert_mock_generation(&key, model);
            } else {
                assert_eq!(settings, "trigger = '!! '\n");
            }
            assert_eq!(parse_user_config(&settings).unwrap().trigger, "!! ");
        }
    }
    #[test]
    fn listing_error_does_not_replace_existing_setup() {
        let fixture = std::env::var_os("HASHAI_WIZARD_TEST_TMPDIR")
            .map_or_else(tempfile::tempdir, tempfile::tempdir_in)
            .unwrap();
        let config = fixture.path().canonicalize().unwrap().join("config.toml");
        let settings = "[generation]\nprovider = 'openai'\nmodel = 'fixture-saved-model'\n";
        std::fs::write(&config, settings).unwrap();
        let stored = key_contents("fixture-old-key".to_owned()).unwrap();
        ConfigDir::open(&config, false)
            .unwrap()
            .unwrap()
            .replace(CREDENTIALS, stored.as_bytes())
            .unwrap();
        let mut ui = Script {
            entries: VecDeque::from(["2", "fixture-new-key"]),
            shown: String::new(),
            hidden_input_count: 0,
        };
        let result = wizard(
            &mut ui,
            &config,
            &AtomicBool::new(false),
            |_, _| panic!("unexpected Codex discovery"),
            |_, _, _| Err(HashaiError::Unauthenticated("listing rejected".to_owned())),
        );
        assert!(result.is_err());
        assert!(!ui.shown.contains("fixture-new-key"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), settings);
        assert_eq!(
            std::fs::read_to_string(config.with_file_name("credentials.toml")).unwrap(),
            stored
        );
    }

    #[test]
    fn removal_rejects_active_openai_and_allows_codex_without_changing_config() {
        let fixture = std::env::var_os("HASHAI_WIZARD_TEST_TMPDIR")
            .map_or_else(tempfile::tempdir, tempfile::tempdir_in)
            .unwrap();
        let config = fixture.path().canonicalize().unwrap().join("config.toml");
        let file = config.with_file_name("credentials.toml");
        let dir = ConfigDir::open(&config, false).unwrap().unwrap();
        let key = key_contents("fake-key".into()).unwrap();
        dir.replace(CREDENTIALS, key.as_bytes()).unwrap();

        for (provider, succeeds) in [("openai", false), ("codex", true)] {
            let settings =
                format!("[generation]\nprovider = '{provider}'\nmodel = 'fixture-model'\n");
            fs::write(&config, &settings).unwrap();
            let mut ui = Script {
                entries: if succeeds {
                    VecDeque::from(["3", "yes"])
                } else {
                    VecDeque::from(["3"])
                },
                shown: String::new(),
                hidden_input_count: 0,
            };
            let outcome = wizard(
                &mut ui,
                &config,
                &AtomicBool::new(false),
                |_, _| panic!("unexpected Codex discovery"),
                |_, _, _| panic!("unexpected OpenAI discovery"),
            );
            assert_eq!(fs::read_to_string(&config).unwrap(), settings);
            assert!(ui.entries.is_empty());
            if succeeds {
                outcome.unwrap();
                assert!(!file.exists());
            } else {
                assert!(
                    outcome
                        .unwrap_err()
                        .to_string()
                        .contains("switch to Codex CLI")
                );
                assert_eq!(fs::read_to_string(&file).unwrap(), key);
            }
        }
    }
}
