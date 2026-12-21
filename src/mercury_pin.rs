//! Station #205 (pre-RF gate G-8, row TRN-2): the Mercury build the Station
//! runs with, pinned with its mode table, and the check that refuses another.
//!
//! The pin is `packaging/mercury-pin.txt`, compiled in here so the check
//! cannot drift from the file that is reviewed. A build is accepted only when
//! `mercury -V` names the pinned version and git hash and `mercury -l` lists
//! exactly the pinned modes (index, name, mode id, frame bits, occupied
//! bandwidth). The protocol minor and the TNC bandwidths are not printed by
//! Mercury; they are recorded in the pin and fixed by the version and hash.
use std::{
    fmt,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The pin file, as reviewed.
pub const PIN_FILE: &str = include_str!("../packaging/mercury-pin.txt");

/// One mode as `mercury -l` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mode {
    pub index: u32,
    pub name: String,
    pub id: u32,
    pub frame_bits: u32,
    /// Occupied bandwidth in Hz; `None` when the build prints none.
    pub bandwidth_hz: Option<u32>,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} (id {}, {} bits, {})",
            self.index,
            self.name,
            self.id,
            self.frame_bits,
            self.bandwidth_hz
                .map_or("no bandwidth".to_string(), |b| format!("{b} Hz"))
        )
    }
}

/// The pinned build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    pub tag: String,
    pub sha: String,
    pub version: String,
    pub git: String,
    pub protocol_minor: u32,
    pub bandwidths_hz: Vec<u32>,
    pub modes: Vec<Mode>,
}

fn num(field: &str, line: &str) -> Result<u32, String> {
    field
        .parse()
        .map_err(|_| format!("mercury pin: bad number {field:?} in {line:?}"))
}

/// Parse the pin file format (see `packaging/mercury-pin.txt`).
pub fn parse_pin(text: &str) -> Result<Pin, String> {
    let (mut tag, mut sha, mut version, mut git) = (None, None, None, None);
    let mut protocol_minor = None;
    let mut bandwidths_hz = None;
    let mut modes = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let one = || -> Result<String, String> {
            match words.as_slice() {
                [_, v] => Ok(v.to_string()),
                _ => Err(format!("mercury pin: expected one value in {line:?}")),
            }
        };
        match words[0] {
            "tag" => tag = Some(one()?),
            "sha" => sha = Some(one()?),
            "version" => version = Some(one()?),
            "git" => git = Some(one()?),
            "protocol-minor" => protocol_minor = Some(num(&one()?, line)?),
            "bandwidths" => {
                bandwidths_hz = Some(
                    words[1..]
                        .iter()
                        .map(|w| num(w, line))
                        .collect::<Result<Vec<_>, _>>()?,
                )
            }
            "mode" => {
                let [_, index, name, id, bits, bw] = words.as_slice() else {
                    return Err(format!("mercury pin: bad mode line {line:?}"));
                };
                modes.push(Mode {
                    index: num(index, line)?,
                    name: name.to_string(),
                    id: num(id, line)?,
                    frame_bits: num(bits, line)?,
                    bandwidth_hz: if *bw == "-" {
                        None
                    } else {
                        Some(num(bw, line)?)
                    },
                });
            }
            other => return Err(format!("mercury pin: unknown key {other:?}")),
        }
    }
    let need = |v: Option<String>, k: &str| v.ok_or(format!("mercury pin: no {k}"));
    let pin = Pin {
        tag: need(tag, "tag")?,
        sha: need(sha, "sha")?,
        version: need(version, "version")?,
        git: need(git, "git")?,
        protocol_minor: protocol_minor.ok_or("mercury pin: no protocol-minor")?,
        bandwidths_hz: bandwidths_hz.ok_or("mercury pin: no bandwidths")?,
        modes,
    };
    if pin.modes.is_empty()
        || pin
            .modes
            .iter()
            .enumerate()
            .any(|(i, m)| m.index as usize != i)
    {
        return Err("mercury pin: modes must be listed from index 0 in order".into());
    }
    if !pin.sha.starts_with(&pin.git) {
        return Err("mercury pin: git is not a prefix of sha".into());
    }
    Ok(pin)
}

/// The compiled-in pin.
pub fn pin() -> Pin {
    parse_pin(PIN_FILE).expect("packaging/mercury-pin.txt parses (unit-tested)")
}

/// `(version, git)` from `mercury -V` output: "Mercury Version 1.9.27
/// (git 2433fa0d)". Colour codes are ignored.
pub fn parse_version(output: &str) -> Option<(String, String)> {
    let plain = strip_ansi(output);
    let rest = &plain[plain.find("Mercury Version ")? + "Mercury Version ".len()..];
    let (version, rest) = rest.split_once(" (git ")?;
    let (git, _) = rest.split_once(')')?;
    let ok = |s: &str| !s.is_empty() && !s.contains(char::is_whitespace);
    (ok(version) && ok(git)).then(|| (version.to_string(), git.to_string()))
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The modes `mercury -l` lists (its standard output). Lines after
/// "Available LDPC codes:" are not modes and are ignored.
pub fn parse_modes(output: &str) -> Result<Vec<Mode>, String> {
    let output = output.split("Available LDPC codes:").next().unwrap_or("");
    let mut modes = Vec::new();
    for block in output.split("Mode index: ").skip(1) {
        let mut lines = block.lines();
        let index: u32 = lines
            .next()
            .and_then(|l| l.trim().parse().ok())
            .ok_or("mercury -l: a mode index is not a number")?;
        let (mut name, mut id, mut bits, mut bw) = (None, None, None, None);
        for line in lines {
            if let Some(rest) = line.strip_prefix("Opening mode ") {
                let (n, i) = rest
                    .split_once(" (")
                    .ok_or(format!("mercury -l: mode {index}: {line:?}"))?;
                name = Some(n.trim().to_string());
                id = i.trim_end_matches(')').trim().parse().ok();
            } else if let Some(rest) = line.strip_prefix("Modem frame size: ") {
                bits = rest.trim_end_matches(" bits").trim().parse().ok();
            } else if let Some(rest) = line.strip_prefix("occupied bandwidth: ") {
                bw = rest.split(" Hz").next().and_then(|v| v.trim().parse().ok());
            } else if line.starts_with("Failed to open mode") {
                return Err(format!("mercury -l: mode {index}: {}", line.trim()));
            }
        }
        modes.push(Mode {
            index,
            name: name.ok_or(format!("mercury -l: mode {index} has no name"))?,
            id: id.ok_or(format!("mercury -l: mode {index} has no mode id"))?,
            frame_bits: bits.ok_or(format!("mercury -l: mode {index} has no frame size"))?,
            bandwidth_hz: bw,
        });
    }
    if modes.is_empty() {
        return Err("mercury -l listed no modes".into());
    }
    Ok(modes)
}

/// Every way a build differs from `pin`; empty when it matches.
pub fn differences(pin: &Pin, version: &(String, String), modes: &[Mode]) -> Vec<String> {
    let mut out = Vec::new();
    if version.0 != pin.version {
        out.push(format!("version {} (pinned {})", version.0, pin.version));
    }
    if version.1 != pin.git {
        out.push(format!("git {} (pinned {})", version.1, pin.git));
    }
    for i in 0..pin.modes.len().max(modes.len()) {
        match (pin.modes.get(i), modes.get(i)) {
            (Some(p), Some(m)) if p != m => out.push(format!("mode {m} (pinned {p})")),
            (Some(p), None) => out.push(format!("mode {p} missing")),
            (None, Some(m)) => out.push(format!("mode {m} not pinned")),
            _ => {}
        }
    }
    out
}

/// How long `mercury -V` or `-l` may take (both answer at once).
const RUN_TIMEOUT: Duration = Duration::from_secs(10);

/// How often `run` retries a spawn that fails with "Text file busy".
const BUSY_RETRIES: u64 = 5;

/// Start `cmd`, retrying briefly while the program file is busy (ETXTBSY).
/// A file that was just written can stay open for writing for a moment in
/// a process that another thread has forked but not yet exec'd; executing
/// it then fails although nothing is wrong. Tests that write a fake
/// `mercury` hit this at random (#672); an upgrade replacing the binary
/// could too.
fn spawn_retrying_busy(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    let mut tries = 0;
    loop {
        match cmd.spawn() {
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < BUSY_RETRIES =>
            {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20 * tries));
            }
            r => return r,
        }
    }
}

fn run(mercury: &Path, flag: &str) -> Result<String, String> {
    let what = format!("{} {flag}", mercury.display());
    let mut child = spawn_retrying_busy(
        Command::new(mercury)
            .arg(flag)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .map_err(|e| format!("{what}: {e}"))?;
    // Read both pipes on threads so a full pipe never stalls the child.
    let mut out_pipe = child.stdout.take().expect("piped");
    let mut err_pipe = child.stderr.take().expect("piped");
    let out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out_pipe.read_to_end(&mut b);
        b
    });
    let err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err_pipe.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + RUN_TIMEOUT;
    let status = loop {
        match child.try_wait().map_err(|e| format!("{what}: {e}"))? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{what}: no answer in {} s, stopped",
                    RUN_TIMEOUT.as_secs()
                ));
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        let last = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        return Err(if last.is_empty() {
            format!("{what}: {status}")
        } else {
            format!("{what}: {status}: {}", strip_ansi(last.trim()))
        });
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Check the Mercury binary at `mercury` against the compiled-in pin.
/// `Ok` names the build; `Err` names what differs or why it could not tell.
pub fn check(mercury: &Path) -> Result<String, String> {
    let pin = pin();
    let version_out = run(mercury, "-V")?;
    let version = parse_version(&version_out)
        .ok_or(format!("{} -V: no Mercury version line", mercury.display()))?;
    let modes = parse_modes(&run(mercury, "-l")?)?;
    let diffs = differences(&pin, &version, &modes);
    if diffs.is_empty() {
        Ok(format!(
            "Mercury {} (git {}) at {} matches the pin: {} modes, protocol minor {}, bandwidths {:?} Hz",
            version.0,
            version.1,
            mercury.display(),
            modes.len(),
            pin.protocol_minor,
            pin.bandwidths_hz
        ))
    } else {
        Err(format!(
            "Mercury at {} is not the pinned build {} (git {}), the pin compiled into oceanmail-ocp (packaging/mercury-pin.txt in the source): {}",
            mercury.display(),
            pin.version,
            pin.git,
            diffs.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = include_str!("mercury_pin/mercury-l-v1.9.27.txt");
    const VERSION: &str =
        "\u{1b}[0;31mRhizomatica Mercury Version 1.9.27 (git 2433fa0d)\u{1b}[0m\n";

    fn version() -> (String, String) {
        parse_version(VERSION).unwrap()
    }

    #[test]
    fn the_pin_file_parses_and_names_v1_9_27() {
        let pin = pin();
        assert_eq!(pin.version, "1.9.27");
        assert_eq!(pin.git, "2433fa0d");
        assert_eq!(pin.protocol_minor, 3);
        assert_eq!(pin.bandwidths_hz, vec![500, 2300, 2750]);
        assert_eq!(pin.modes.len(), 21);
        assert_eq!(pin.modes[6].bandwidth_hz, None); // FSK_LDPC prints none
    }

    #[test]
    fn the_pin_agrees_with_build_debs() {
        // The Mercury the packages build is the one the pin names.
        let script = include_str!("../packaging/build-debs.sh");
        let pin = pin();
        assert!(
            script.contains(&format!("MERCURY_TAG={}\n", pin.tag)),
            "tag"
        );
        assert!(
            script.contains(&format!("MERCURY_SHA={}\n", pin.sha)),
            "sha"
        );
        assert_eq!(pin.tag, format!("v{}", pin.version));
    }

    #[test]
    fn the_pinned_build_matches() {
        assert_eq!(version(), ("1.9.27".to_string(), "2433fa0d".to_string()));
        let modes = parse_modes(LIST).unwrap();
        assert_eq!(modes, pin().modes);
        assert!(differences(&pin(), &version(), &modes).is_empty());
    }

    #[test]
    fn another_version_or_git_is_named() {
        let modes = parse_modes(LIST).unwrap();
        let v = parse_version("Rhizomatica Mercury Version 1.9.28 (git 0123abcd)").unwrap();
        let d = differences(&pin(), &v, &modes);
        assert_eq!(
            d,
            vec![
                "version 1.9.28 (pinned 1.9.27)".to_string(),
                "git 0123abcd (pinned 2433fa0d)".to_string()
            ]
        );
    }

    #[test]
    fn a_changed_added_or_missing_mode_is_named() {
        // PSK3 at another bandwidth, a new mode 21, as a build might list.
        let changed = LIST.replacen(
            "Opening mode PSK3 (110)\nModem frame size: 1080 bits",
            "Opening mode PSK3 (110)\nModem frame size: 1200 bits",
            1,
        );
        assert_ne!(changed, LIST);
        let mut modes = parse_modes(&changed).unwrap();
        modes.push(Mode {
            index: 21,
            name: "PSK8".into(),
            id: 112,
            frame_bits: 2048,
            bandwidth_hz: Some(1300),
        });
        let d = differences(&pin(), &version(), &modes);
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(
            d[0].starts_with(
                "mode 19 PSK3 (id 110, 1200 bits, 1300 Hz) (pinned 19 PSK3 (id 110, 1080 bits"
            ),
            "{d:?}"
        );
        assert!(
            d[1].contains("21 PSK8") && d[1].ends_with("not pinned"),
            "{d:?}"
        );
        modes.truncate(20);
        let d = differences(&pin(), &version(), &modes);
        assert!(
            d.iter()
                .any(|x| x.starts_with("mode 20 PSKC") && x.ends_with("missing")),
            "{d:?}"
        );
    }

    #[cfg(unix)]
    fn script(body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("om-mercury-pin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mercury");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_build_reports_its_last_stderr_line() {
        let m = script(
            "echo 'mercury: error while loading shared libraries: libhamlib.so.4' >&2; exit 127",
        );
        let e = check(&m).unwrap_err();
        assert!(
            e.contains("exit status: 127") && e.ends_with("libhamlib.so.4"),
            "{e}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_build_still_open_for_writing_is_retried_not_refused() {
        // #672: hold the script open for writing, as a forked-but-not-yet-
        // exec'd child of another test thread can, and let go shortly after.
        let m = script("echo 'Rhizomatica Mercury Version 1.9.27 (git 2433fa0d)'");
        let busy = std::fs::OpenOptions::new().append(true).open(&m).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(busy);
        });
        let out = run(&m, "-V").unwrap();
        release.join().unwrap();
        assert!(out.contains("Version 1.9.27"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn a_build_busy_for_good_is_refused() {
        let m = script("exit 0");
        let _busy = std::fs::OpenOptions::new().append(true).open(&m).unwrap();
        let e = run(&m, "-V").unwrap_err();
        assert!(e.contains("Text file busy"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_build_is_stopped() {
        let m = script("exec sleep 60");
        let started = Instant::now();
        let e = check(&m).unwrap_err();
        assert!(e.contains("no answer in 10 s"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[cfg(unix)]
    #[test]
    fn another_build_names_the_compiled_in_pin() {
        let m = script(&format!(
            "case \"$1\" in -V) echo 'Rhizomatica Mercury Version 1.9.28 (git 0123abcd)';; -l) cat '{}';; esac",
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/mercury_pin/mercury-l-v1.9.27.txt")
        ));
        let e = check(&m).unwrap_err();
        assert!(e.contains("the pin compiled into oceanmail-ocp"), "{e}");
        assert!(
            e.ends_with("version 1.9.28 (pinned 1.9.27); git 0123abcd (pinned 2433fa0d)"),
            "{e}"
        );
    }

    #[test]
    fn unparsable_output_is_refused() {
        assert!(parse_version("Mercury 1.9.27").is_none());
        assert!(parse_modes("Available modulation modes:\n").is_err());
        assert!(parse_modes("Mode index: 0\nFailed to open mode 10\n").is_err());
        assert!(parse_pin("tag v1\n").is_err());
        assert!(parse_pin(&PIN_FILE.replace("mode  0 ", "mode  1 ")).is_err());
    }
}
