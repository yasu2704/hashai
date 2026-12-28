// Shared by the public-runner tests and the private spawn-hook short-deadline test.
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

pub const PREP_BUDGET: Duration = Duration::from_secs(2);

pub fn executable() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/ready-process.sh")
}

pub struct Ready {
    pub descendant: i32,
    files: [PathBuf; 2],
}

impl Ready {
    pub fn observe(dir: &Path, deadline: Instant) -> io::Result<Self> {
        let marker = dir.join("ready");
        let record = loop {
            if Instant::now() >= deadline {
                return Err(io::Error::other("fixture readiness deadline expired"));
            }
            match fs::read_to_string(&marker) {
                Ok(record) => break record,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        };
        let lines: Vec<_> = record.lines().collect();
        let [leader, pid, schema, output] = lines.as_slice() else {
            return Err(io::Error::other("incomplete fixture readiness record"));
        };
        let leader: i32 = leader.parse().map_err(io::Error::other)?;
        let pid: i32 = pid.parse().map_err(io::Error::other)?;
        if leader <= 1
            || pid <= 1
            || leader == pid
            || unsafe { libc::getpgid(leader) } != leader
            || unsafe { libc::getpgid(pid) } != leader
            || process_is_zombie(pid)
        {
            return Err(io::Error::other("no live descendant in the fixture group"));
        }
        let files = [PathBuf::from(schema), PathBuf::from(output)];
        let a = fs::symlink_metadata(&files[0])?;
        let b = fs::symlink_metadata(&files[1])?;
        if !a.is_file() || !b.is_file() || (a.dev(), a.ino()) == (b.dev(), b.ino()) {
            return Err(io::Error::other("expected two distinct private files"));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(
                "resources observed after readiness deadline",
            ));
        }
        Ok(Self {
            descendant: pid,
            files,
        })
    }

    pub fn assert_files_removed(&self) {
        for file in &self.files {
            assert!(
                matches!(fs::symlink_metadata(file), Err(e) if e.kind() == io::ErrorKind::NotFound),
                "temporary file was not removed: {}",
                file.display()
            );
        }
    }
}

pub fn assert_process_gone(pid: i32) {
    let deadline = Instant::now() + PREP_BUDGET;
    loop {
        if (unsafe { libc::kill(pid, 0) } == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            || process_is_zombie(pid)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "descendant {pid} survived process-group termination"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
fn process_is_zombie(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(") ")
                .map(|(_, state)| state.starts_with('Z'))
        })
        .unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn process_is_zombie(pid: i32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .ok()
        .is_some_and(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim_start()
                .starts_with('Z')
        })
}
