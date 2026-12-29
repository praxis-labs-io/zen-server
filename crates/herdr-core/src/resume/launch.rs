use super::{Identity, Record};
use crate::platform::{self, ProcessState};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::Path;

const MAX_FILE: u64 = 128 << 10;

#[derive(Deserialize, Serialize)]
struct Launch {
    argv: Vec<String>,
    cwd: String,
    shell: Vec<String>,
}

/// What a launch's file holds once its helper took it.
#[derive(Deserialize, Serialize)]
struct Claim {
    #[serde(flatten)]
    helper: Identity,
    at_ms: u64,
}

/// How far a launch got.
#[derive(Debug, PartialEq)]
pub(crate) enum Launched {
    Starting,
    /// Its program runs, since this time in ms.
    Since(u64),
    Ended,
}

pub(super) fn prepare(
    state: &Path,
    id: u32,
    shell: &[String],
    fallback_cwd: &str,
    record: &Record,
) -> io::Result<(String, Vec<String>, String)> {
    platform::secure_state_dir(state)?;
    let is_dir = |path: &str| Path::new(path).is_dir();
    let cwd = if let Some(dir) = &record.reported_cwd {
        if !is_dir(dir) {
            return Err(io::ErrorKind::NotFound.into());
        }
        dir
    } else {
        record.owner_cwd.as_deref().filter(|dir| is_dir(dir)).unwrap_or(fallback_cwd)
    };
    let name = format!("resume-{id}-{}.json", platform::random_hex());
    let path = std::path::absolute(state)?.join(&name);
    let helper = platform::resume_executable()?;
    let argv =
        platform::resume_shell(shell, &helper, &path, record.ancestors.is_empty()).ok_or(io::ErrorKind::Unsupported)?;
    let launch = Launch { argv: record.argv.clone(), cwd: cwd.into(), shell: shell.to_vec() };
    let contents = serde_json::to_vec(&launch)?;
    let mut file = platform::private_file(&path)?;
    if let Err(error) = file.write_all(&contents) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok((name, argv, cwd.into()))
}

fn launch_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else { return false };
    let Some((id, nonce)) =
        name.strip_prefix("resume-").and_then(|s| s.strip_suffix(".json")).and_then(|s| s.split_once('-'))
    else {
        return false;
    };
    id.parse::<u32>().is_ok() && nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn remove_launch(state: &Path, name: Option<&str>) {
    let Some(name) = name.filter(|n| !n.chars().any(std::path::is_separator)) else { return };
    let path = state.join(name);
    if launch_name(&path) {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("claim"));
    }
}

/// The helper that took launch `name`, once it is on record.
pub(super) fn taken_by(state: &Path, name: &str) -> Option<Identity> {
    let claimed = std::fs::read(state.join(name).with_extension("claim")).ok()?;
    serde_json::from_slice(&claimed).ok().map(|Claim { helper, .. }| helper)
}

/// How far launch `name` got. Its program is the process its helper became, or on Windows started.
pub(crate) fn launched(state: &Path, name: &str) -> Launched {
    let path = state.join(name);
    if path.exists() {
        return Launched::Starting;
    }
    let Ok(claimed) = std::fs::read(path.with_extension("claim")) else { return Launched::Ended };
    let Ok(Claim { helper, at_ms }) = serde_json::from_slice(&claimed) else { return Launched::Starting };
    match platform::resume_process(helper.pid) {
        ProcessState::Alive(p) if p.identity == helper => Launched::Since(at_ms),
        ProcessState::Alive(_) | ProcessState::Gone => Launched::Ended,
        ProcessState::Unknown => Launched::Starting,
    }
}

pub(super) fn remove_abandoned(state: &Path, active: impl Fn(&str) -> bool) {
    for item in std::fs::read_dir(state).into_iter().flatten().flatten() {
        let path = item.path();
        let json = path.with_extension("json");
        if path.extension().is_some_and(|ext| ext == "json" || ext == "claim")
            && launch_name(&json)
            && json.file_name().and_then(|s| s.to_str()).is_some_and(|name| !active(name))
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn claim(path: &Path) -> io::Result<Launch> {
    if !path.is_absolute() || !launch_name(path) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    platform::secure_state_dir(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let claimed = path.with_extension("claim");
    platform::rename_noreplace(path, &claimed)?;
    let read = || -> io::Result<Launch> {
        let file = std::fs::File::open(&claimed)?;
        if !platform::private_launch_file(&file.metadata()?) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(serde_json::from_slice(&bytes)?)
    };
    let recorded = || -> io::Result<()> {
        let ProcessState::Alive(helper) = platform::resume_process(std::process::id()) else {
            return Err(io::ErrorKind::NotFound.into());
        };
        let claim = Claim { helper: helper.identity, at_ms: crate::runtime::now_ms() };
        std::fs::write(&claimed, serde_json::to_vec(&claim)?)
    };
    let data = read();
    if data.is_err() || recorded().is_err() {
        std::fs::remove_file(claimed)?;
    }
    data
}

pub(crate) fn helper(path: &Path, first: bool) -> i32 {
    let launch = claim(path).ok();
    if let Some(launch) = &launch
        && !launch.argv.is_empty()
        && std::env::set_current_dir(&launch.cwd).is_ok()
        && let Ok(code) = platform::run_resume(&launch.argv, &launch.cwd)
    {
        return code;
    }
    if launch_name(path) {
        let left = if launch.is_some() { path.with_extension("claim") } else { path.into() };
        let _ = std::fs::remove_file(left);
    }
    eprintln!("hc: could not resume the program");
    if !first {
        return 1;
    }
    let shell = launch
        .map(|l| l.shell)
        .or_else(|| {
            let paths = crate::paths::Paths::from_env().ok()?;
            crate::config::load(&paths.config).ok()?.shell().ok()
        })
        .unwrap_or_else(platform::own_shell);
    platform::resume_fallback(&shell)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_file_can_only_be_claimed_once() {
        #[cfg(unix)]
        let base = std::env::temp_dir();
        #[cfg(windows)]
        let base = platform::resume_profile().unwrap();
        let dir = base.join(format!("hc-resume-{}", platform::random_hex()));
        platform::private_dir(&dir).unwrap();
        let path = dir.join(format!("resume-1-{}.json", platform::random_hex()));
        let contents = Launch { argv: vec!["example".into()], cwd: String::new(), shell: Vec::new() };
        serde_json::to_writer(platform::private_file(&path).unwrap(), &contents).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(launched(&dir, name), Launched::Starting, "nothing took it yet");
        let before = crate::runtime::now_ms();
        assert_eq!(claim(&path).unwrap().argv, contents.argv);
        assert!(matches!(launched(&dir, name), Launched::Since(at) if at >= before), "this process took it");
        assert_eq!(helper(&path, false), 1, "another helper");
        assert!(matches!(launched(&dir, name), Launched::Since(_)), "it leaves the first one's claim");
        let another = Claim { helper: Identity { pid: std::process::id(), start: 0 }, at_ms: before };
        std::fs::write(path.with_extension("claim"), serde_json::to_vec(&another).unwrap()).unwrap();
        assert_eq!(launched(&dir, name), Launched::Ended, "a later process with its PID");
        remove_launch(&dir, Some(name));
        assert_eq!(launched(&dir, name), Launched::Ended);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_launch_whose_helper_cannot_be_recorded_does_not_stay_undecided() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = std::env::temp_dir().join(format!("hc-resume-{}", platform::random_hex()));
        platform::private_dir(&dir).unwrap();
        let name = format!("resume-1-{}.json", platform::random_hex());
        let contents = Launch { argv: vec!["example".into()], cwd: String::new(), shell: Vec::new() };
        serde_json::to_writer(platform::private_file(&dir.join(&name)).unwrap(), &contents).unwrap();
        std::fs::set_permissions(dir.join(&name), std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(claim(&dir.join(&name)).is_ok(), "the program still resumes");
        assert_eq!(launched(&dir, &name), Launched::Ended);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_launch_its_helper_cannot_take_has_ended() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("hc-resume-{}", platform::random_hex()));
        platform::private_dir(&dir).unwrap();
        let name = format!("resume-1-{}.json", platform::random_hex());
        platform::private_file(&dir.join(&name)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert_eq!(helper(&dir.join(&name), false), 1, "others can read its folder");
        assert_eq!(launched(&dir, &name), Launched::Ended);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn written_launch() -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = crate::test_tmp().join(format!("hc-resume-{}", platform::random_hex()));
        platform::private_dir(&dir).unwrap();
        let path = dir.join(format!("resume-1-{}.json", platform::random_hex()));
        let launch = Launch { argv: vec!["example".into()], cwd: String::new(), shell: Vec::new() };
        serde_json::to_writer(platform::private_file(&path).unwrap(), &launch).unwrap();
        (dir, path)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn one_of_several_claims_wins_where_no_replace_rename_is_unsupported() {
        for _ in 0..50 {
            let (dir, path) = written_launch();
            let won = platform::refusing(&[(libc::SYS_renameat2, libc::EINVAL)], || {
                let start = std::sync::Barrier::new(4);
                std::thread::scope(|scope| {
                    let claims: Vec<_> = (0..4)
                        .map(|_| {
                            scope.spawn(|| {
                                start.wait();
                                claim(&path).is_ok()
                            })
                        })
                        .collect();
                    claims.into_iter().map(|c| c.join().unwrap()).filter(|won| *won).count()
                })
            });
            assert_eq!(won, 1);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_claim_interrupted_before_its_cleanup_is_never_claimed_again() {
        let (dir, path) = written_launch();
        let claimed = path.with_extension("claim");
        std::fs::hard_link(&path, &claimed).unwrap();
        let again = platform::refusing(&[(libc::SYS_renameat2, libc::EINVAL)], || claim(&path).err().unwrap());
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        assert!(path.exists() && claimed.exists());
        remove_launch(&dir, path.file_name().and_then(|n| n.to_str()));
        std::fs::remove_dir(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_launch_file_with_another_link_is_refused_where_no_replace_rename_is_unsupported() {
        let (dir, path) = written_launch();
        std::fs::hard_link(&path, dir.join("other")).unwrap();
        let error = platform::refusing(&[(libc::SYS_renameat2, libc::EINVAL)], || claim(&path).err().unwrap());
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
