//! User-scoped setup storage. Open directory components and files without
//! following symlinks and keep all writes relative to the held directory.
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde::{Deserialize, Serialize};

use crate::{HashaiError, config::user_config_path};

pub(crate) const CONFIG: &CStr = c"config.toml";
pub(crate) const CREDENTIALS: &CStr = c"credentials.toml";
pub(crate) const MAX_KEY: usize = 512;
const MAX_CONFIG: usize = 256 * 1024;
const MAX_CREDENTIALS: usize = 4096;
static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredKey {
    openai_api_key: String,
}

pub(crate) fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub fn load_openai_key() -> Result<Option<String>, HashaiError> {
    load_openai_key_at(&user_config_path()?)
}

pub(crate) fn load_openai_key_at(path: &Path) -> Result<Option<String>, HashaiError> {
    let Some(dir) = ConfigDir::open(path, false)? else {
        return Ok(None);
    };
    let Some(contents) = dir.read(CREDENTIALS)? else {
        return Ok(None);
    };
    let stored: StoredKey = toml::from_str(&contents).map_err(|_| invalid_credentials())?;
    if !valid_key(&stored.openai_api_key) {
        return Err(invalid_credentials());
    }
    Ok(Some(stored.openai_api_key))
}

pub(crate) fn key_contents(key: String) -> Result<String, HashaiError> {
    if !valid_key(&key) {
        return Err(invalid_credentials());
    }
    toml::to_string(&StoredKey {
        openai_api_key: key,
    })
    .map_err(|_| invalid_credentials())
}

fn invalid_credentials() -> HashaiError {
    HashaiError::ArgumentOrConfig(
        "invalid OpenAI credentials; replace the key with `hashai setup`".to_owned(),
    )
}

fn owner() -> u32 {
    // SAFETY: getuid has no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

fn settings_error(action: &str, error: io::Error) -> HashaiError {
    HashaiError::ArgumentOrConfig(format!("{action}: {error}"))
}

#[derive(Debug)]
pub(crate) struct ConfigDir(File);

impl ConfigDir {
    pub(crate) fn open(path: &Path, create: bool) -> Result<Option<Self>, HashaiError> {
        let open_dir = |parent, name: &CStr| {
            open_at(
                parent,
                name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
                0,
            )
        };
        let mut dir = open_dir(libc::AT_FDCWD, c"/")?;
        let parent = path
            .parent()
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                HashaiError::ArgumentOrConfig(
                    "config directory must be an absolute path".to_owned(),
                )
            })?;
        for component in parent.components() {
            let name = match component {
                Component::RootDir => continue,
                Component::Normal(name) => CString::new(name.as_bytes()).map_err(|_| {
                    HashaiError::ArgumentOrConfig("invalid config directory".to_owned())
                })?,
                _ => {
                    return Err(HashaiError::ArgumentOrConfig(
                        "unsafe config directory path".to_owned(),
                    ));
                }
            };
            // Never write below a Git worktree, even if XDG_CONFIG_HOME points there.
            reject_worktree(&dir)?;
            let opened = open_dir(dir.as_raw_fd(), &name);
            dir = match opened {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound && !create => {
                    return Ok(None);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // SAFETY: the parent descriptor is open and name is NUL-terminated.
                    let made = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) };
                    if made == -1 {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::AlreadyExists {
                            return Err(settings_error("could not create config directory", error));
                        }
                    }
                    open_dir(dir.as_raw_fd(), &name).map_err(|error| {
                        settings_error("unsafe or inaccessible config directory", error)
                    })?
                }
                Err(error) => {
                    return Err(settings_error(
                        "unsafe or inaccessible config directory",
                        error,
                    ));
                }
            };
            let meta = dir.metadata()?;
            let trusted_owner = meta.uid() == owner() || meta.uid() == 0;
            // A root-owned sticky directory such as /tmp permits creating new
            // entries, but not replacement of a component owned by us or root.
            let root_sticky = meta.uid() == 0 && meta.mode() & 0o1000 != 0;
            if !trusted_owner || (meta.mode() & 0o022 != 0 && !root_sticky) {
                return Err(HashaiError::ArgumentOrConfig(
                    "unsafe config directory ownership or permissions".to_owned(),
                ));
            }
        }
        let meta = dir.metadata()?;
        if meta.uid() != owner() || meta.mode() & 0o022 != 0 {
            return Err(HashaiError::ArgumentOrConfig(
                "config directory must be user-owned and not writable by others".to_owned(),
            ));
        }
        reject_worktree(&dir)?;
        Ok(Some(Self(dir)))
    }

    pub(crate) fn lock(&self) -> Result<(), HashaiError> {
        fs2::FileExt::try_lock_exclusive(&self.0)
            .map_err(|error| settings_error("could not lock config directory for setup", error))
    }

    pub(crate) fn read(&self, name: &CStr) -> Result<Option<String>, HashaiError> {
        let file = match open_at(
            self.0.as_raw_fd(),
            name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(settings_error(
                    "unsafe or inaccessible settings file",
                    error,
                ));
            }
        };
        let meta = file.metadata()?;
        let credentials = name == CREDENTIALS;
        let private = meta.mode() & 0o7777 == 0o600;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != owner()
            || (credentials && !private)
            || (!credentials && meta.mode() & 0o7022 != 0)
        {
            return Err(HashaiError::ArgumentOrConfig(
                "unsafe settings file; credentials must be a user-owned regular file with mode 0600".to_owned(),
            ));
        }
        let max = if credentials {
            MAX_CREDENTIALS
        } else {
            MAX_CONFIG
        };
        let mut bytes = Vec::new();
        file.take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| settings_error("could not read settings file", error))?;
        if bytes.len() > max {
            return Err(HashaiError::ArgumentOrConfig(
                "settings file exceeds size limit".to_owned(),
            ));
        }
        String::from_utf8(bytes).map(Some).map_err(|_| {
            HashaiError::ArgumentOrConfig(
                "settings file is not valid UTF-8; repair it before setup".to_owned(),
            )
        })
    }

    pub(crate) fn replace(&self, name: &CStr, bytes: &[u8]) -> Result<(), HashaiError> {
        let max = if name == CREDENTIALS {
            MAX_CREDENTIALS
        } else {
            MAX_CONFIG
        };
        if bytes.len() > max {
            return Err(HashaiError::ArgumentOrConfig(
                "settings file exceeds size limit".to_owned(),
            ));
        }
        let fd = self.0.as_raw_fd();
        let (mut file, temp) = (0..32)
            .find_map(|_| {
                let name = CString::new(format!(
                    ".hashai-{}-{}",
                    std::process::id(),
                    NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
                ))
                .expect("generated filename contains no NUL");
                match open_at(
                    fd,
                    &name,
                    libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CREAT | libc::O_EXCL,
                    0o600,
                ) {
                    Ok(file) => Some(Ok((file, name))),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(error) => Some(Err(error)),
                }
            })
            .unwrap_or_else(|| {
                Err(io::Error::other(
                    "could not allocate a private temporary file",
                ))
            })?;
        let before_rename = (|| -> io::Result<()> {
            // SAFETY: file is open; this only restores owner bits if umask removed them.
            cvt(unsafe { libc::fchmod(file.as_raw_fd(), 0o600) })?;
            file.write_all(bytes)?;
            file.sync_all()?;
            // SAFETY: both names are NUL-terminated relative to the held directory.
            cvt(unsafe { libc::renameat(fd, temp.as_ptr(), fd, name.as_ptr()) })?;
            Ok(())
        })();
        if let Err(error) = before_rename {
            // SAFETY: temp is the private, NUL-terminated name created above.
            unsafe { libc::unlinkat(fd, temp.as_ptr(), 0) };
            return Err(settings_error("could not replace settings file", error));
        }
        self.sync_after_change()
    }

    pub(crate) fn remove_key(&self) -> Result<(), HashaiError> {
        // SAFETY: the name is relative to the held directory, and unlink never follows a link.
        cvt(unsafe { libc::unlinkat(self.0.as_raw_fd(), CREDENTIALS.as_ptr(), 0) })
            .map_err(|error| settings_error("could not remove OpenAI credentials file", error))?;
        self.sync_after_change()
    }

    fn sync_after_change(&self) -> Result<(), HashaiError> {
        self.0.sync_all().map_err(|error| {
            settings_error(
                "settings changed, but directory sync failed; check state before retrying",
                error,
            )
        })
    }
}

fn reject_worktree(dir: &File) -> Result<(), HashaiError> {
    // O_PATH is not portable. Check only entry existence; don't read or follow it.
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: stat points to writable storage and both the directory and name are valid.
    let status = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c".git".as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status == 0 {
        return Err(HashaiError::ArgumentOrConfig(
            "hashai setup files must be outside Git worktrees".to_owned(),
        ));
    }
    let error = io::Error::last_os_error();
    if error.kind() != io::ErrorKind::NotFound {
        return Err(settings_error("could not verify config location", error));
    }
    Ok(())
}

fn open_at(
    dir: libc::c_int,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<File> {
    // SAFETY: name is NUL-terminated. Upon success, the descriptor is newly owned.
    let fd = unsafe {
        libc::openat(
            dir,
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            libc::c_uint::from(mode),
        )
    };
    if fd == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn cvt(status: libc::c_int) -> io::Result<()> {
    if status == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
