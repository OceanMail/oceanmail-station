//! The Wharf state file: keys, certificate, pinned CA, and what waits.

use super::WharfError;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const VERSION: u32 = 1;

/// How long [`WharfStore::lock`] tries before it answers
/// [`WharfError::Busy`].
pub const LOCK_WAIT: Duration = Duration::from_secs(2);

/// A registration the Wharf's operator has not decided yet.
#[derive(Clone, Serialize, Deserialize)]
pub struct Pending {
    pub url: String,
    pub call_sign: String,
    pub ca_pem: String,
    pub registration_id: String,
    pub poll_token: String,
    pub csr_sha256: String,
    pub key_pem: String,
}

/// The identity in use.
#[derive(Clone, Serialize, Deserialize)]
pub struct Current {
    pub url: String,
    pub call_sign: String,
    pub ca_pem: String,
    pub key_pem: String,
    pub certificate_pem: String,
}

/// Everything in the file. It holds secrets, so it has no `Debug`.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    version: u32,
    pub current: Option<Current>,
    pub pending: Option<Pending>,
    /// Unix seconds: no registration request before this.
    pub register_after: Option<i64>,
    /// Unix seconds: no renewal before this.
    pub renew_after: Option<i64>,
    /// Unix seconds, by kind of request: no such request before this
    /// ([`super::control`]).
    #[serde(default)]
    pub control_after: BTreeMap<String, i64>,
}

/// The state file held for one change; see [`WharfStore::lock`].
pub struct StoreLock {
    _file: fs::File,
}

/// The state file at a path. The directory must exist and belong to the
/// user that runs this; the file must be that user's alone.
#[derive(Clone, Debug)]
pub struct WharfStore {
    path: PathBuf,
}

impl WharfStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The state, or an empty one when there is no file yet.
    pub fn load(&self) -> Result<State, WharfError> {
        let dir = self.dir();
        check_owner(&fs::metadata(dir).map_err(at(dir))?).map_err(at(dir))?;
        let text = match fs::File::open(&self.path) {
            Ok(file) => {
                let metadata = file.metadata()?;
                check_owner(&metadata)
                    .and_then(|()| check_private(&metadata))
                    .map_err(at(&self.path))?;
                io::read_to_string(file).map_err(at(&self.path))?
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(State {
                    version: VERSION,
                    ..State::default()
                })
            }
            Err(err) => return Err(at(&self.path)(err).into()),
        };
        // The parse error could quote the file, which holds keys: leave it out.
        let state: State = serde_json::from_str(&text).map_err(|_| {
            at(&self.path)(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a Wharf state file",
            ))
        })?;
        if state.version != VERSION {
            return Err(at(&self.path)(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown version {}", state.version),
            ))
            .into());
        }
        Ok(state)
    }

    /// Replace the file: written beside it with mode 0600, synced, renamed
    /// over it, and the directory synced.
    pub fn save(&self, state: &State) -> Result<(), WharfError> {
        let dir = self.dir();
        let temporary = dir.join(format!(".wharf-{}.tmp", uuid::Uuid::new_v4()));
        let text = serde_json::to_string_pretty(state).map_err(io::Error::from)?;
        let written = write_private(&temporary, text.as_bytes())
            .and_then(|()| fs::rename(&temporary, &self.path));
        if let Err(err) = written {
            let _ = fs::remove_file(&temporary);
            return Err(at(&self.path)(err).into());
        }
        #[cfg(unix)]
        fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(at(dir))?;
        Ok(())
    }

    /// Hold the state file for one whole change: load, the Wharf's answer
    /// and save. Another process that holds it makes this
    /// [`WharfError::Busy`] after 2 seconds (`LOCK_WAIT`), rather than wait for that
    /// change or overwrite what that process saves (Codex P2 on #831). The
    /// lock is on a file beside the state, `<state>.lock`, mode 0600, and
    /// ends when the guard is dropped or the process exits.
    ///
    /// The short wait is for a lock that is only just being let go: a
    /// child that this process forks keeps the lock's open file until it
    /// execs, so a lock dropped a moment before can still look held.
    pub fn lock(&self) -> Result<StoreLock, WharfError> {
        self.lock_within(LOCK_WAIT)
    }

    fn lock_within(&self, wait: Duration) -> Result<StoreLock, WharfError> {
        let dir = self.dir();
        check_owner(&fs::metadata(dir).map_err(at(dir))?).map_err(at(dir))?;
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        let path = dir.join(name);
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(at(&path))?;
        check_owner(&file.metadata()?).map_err(at(&path))?;
        let until = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(StoreLock { _file: file }),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(fs::TryLockError::WouldBlock) => return Err(WharfError::Busy),
                Err(fs::TryLockError::Error(err)) => return Err(at(&path)(err).into()),
            }
        }
    }

    fn dir(&self) -> &Path {
        match self.path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        }
    }
}

fn at(path: &Path) -> impl Fn(io::Error) -> io::Error + '_ {
    move |err| io::Error::new(err.kind(), format!("{}: {err}", path.display()))
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Run as root, this would leave a file the Station's user cannot read.
#[cfg(unix)]
fn check_owner(metadata: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no arguments or preconditions.
    let euid = unsafe { libc::geteuid() };
    if metadata.uid() == euid {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "owned by uid {}; run this as that user (e.g. runuser -u oceanmail --)",
            metadata.uid()
        ),
    ))
}

#[cfg(unix)]
fn check_private(metadata: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if metadata.permissions().mode() & 0o077 == 0 {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "holds private keys but others can open it; its mode must be 0600",
    ))
}

#[cfg(not(unix))]
fn check_owner(_: &fs::Metadata) -> io::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
fn check_private(_: &fs::Metadata) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("wharf-store-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn state(register_after: i64) -> State {
        State {
            version: VERSION,
            register_after: Some(register_after),
            ..State::default()
        }
    }

    #[test]
    fn a_save_replaces_the_whole_file_and_leaves_nothing_else() {
        let dir = Dir::new();
        let store = WharfStore::new(dir.0.join("wharf.json"));
        assert!(store.load().unwrap().register_after.is_none());
        store.save(&state(1)).unwrap();
        store.save(&state(2)).unwrap();
        assert_eq!(store.load().unwrap().register_after, Some(2));
        let names: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["wharf.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_owner_only_and_a_shared_one_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new();
        let path = dir.0.join("wharf.json");
        let store = WharfStore::new(&path);
        store.save(&state(1)).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let err = store.load().err().unwrap().to_string();
        assert!(err.contains("mode must be 0600"), "{err}");
    }

    #[test]
    fn a_damaged_file_is_refused_without_quoting_it() {
        let dir = Dir::new();
        let path = dir.0.join("wharf.json");
        write_private(&path, b"{\"version\": 1, \"key_pem\": \"SECRET\"}").unwrap();
        let err = WharfStore::new(&path).load().err().unwrap().to_string();
        assert!(err.contains("not a Wharf state file"), "{err}");
        assert!(!err.contains("SECRET") && !err.contains("key_pem"), "{err}");

        fs::remove_file(&path).unwrap();
        write_private(&path, b"{\"version\": 9}").unwrap();
        let err = WharfStore::new(&path).load().err().unwrap().to_string();
        assert!(err.contains("unknown version 9"), "{err}");
    }

    /// Codex P2 on #831: one change at a time. A second holder, in this
    /// process or another (the lock is the operating system's, on an open
    /// file), is turned away until the first lets go.
    #[test]
    fn one_change_at_a_time() {
        let dir = Dir::new();
        let store = WharfStore::new(dir.0.join("wharf.json"));
        let held = store.lock().unwrap();
        let t0 = Instant::now();
        let busy = store.lock_within(Duration::from_millis(200));
        assert!(matches!(busy, Err(WharfError::Busy)));
        assert!(t0.elapsed() >= Duration::from_millis(200));
        assert!(WharfError::Busy.is_temporary());
        drop(held);
        let again = store.lock().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.0.join("wharf.json.lock"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        drop(again);
    }

    /// A lock let go during the wait is taken, as when a forked child
    /// closes the lock's file at its exec (the #848 CI failure).
    #[test]
    fn a_lock_let_go_during_the_wait_is_taken() {
        let dir = Dir::new();
        let store = WharfStore::new(dir.0.join("wharf.json"));
        let held = store.lock().unwrap();
        let letgo = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        let got = store.lock_within(Duration::from_secs(5));
        assert!(got.is_ok(), "{:?}", got.err());
        letgo.join().unwrap();
    }
}
