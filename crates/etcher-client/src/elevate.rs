//! Start the helper with administrator rights.
//!
//! * macOS: `osascript … with administrator privileges` shows the standard
//!   password dialog. Etcher instead uses `sudo --askpass` with an AppleScript
//!   askpass; the result is the same root process.
//! * Linux: `pkexec`, like Etcher (polkit shows the prompt).
//! * Already root: spawn directly.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::{Error, Result, Spawned};

/// POSIX shell single-quoting.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn env_command(exe: &Path, env: &[(String, String)]) -> Vec<String> {
    let mut cmd = vec!["/usr/bin/env".to_string()];
    cmd.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
    cmd.push(exe.display().to_string());
    cmd
}

#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: no preconditions.
    unsafe { libc::geteuid() == 0 }
}

pub fn spawn_elevated(exe: &Path, env: &[(String, String)]) -> Result<Spawned> {
    #[cfg(unix)]
    if is_root() {
        let child = Command::new(exe)
            .envs(env.iter().cloned())
            .stdin(Stdio::null())
            .spawn()
            .map_err(Error::Spawn)?;
        return Ok(Spawned { child: Some(child) });
    }
    platform_spawn(exe, env)
}

#[cfg(target_os = "macos")]
fn platform_spawn(exe: &Path, env: &[(String, String)]) -> Result<Spawned> {
    let shell = format!(
        "{} >/dev/null 2>&1 &",
        env_command(exe, env)
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let applescript = format!(
        "do shell script \"{}\" with prompt \"etcher-rs needs administrator access to write to your drive.\" with administrator privileges",
        shell.replace('\\', "\\\\").replace('"', "\\\"")
    );
    let out = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(applescript)
        .output()
        .map_err(Error::Spawn)?;
    if out.status.success() {
        return Ok(Spawned { child: None }); // the helper is detached and owned by root
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("-128") {
        return Err(Error::ElevationCancelled);
    }
    Err(Error::Elevation(stderr.trim().to_string()))
}

#[cfg(target_os = "linux")]
fn platform_spawn(exe: &Path, env: &[(String, String)]) -> Result<Spawned> {
    let pkexec = ["/usr/bin/pkexec", "/bin/pkexec"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .ok_or_else(|| Error::Elevation("pkexec not found; install polkit".into()))?;
    let child = Command::new(pkexec)
        .arg("--disable-internal-agent")
        .args(env_command(exe, env))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .map_err(Error::Spawn)?;
    // pkexec exits 126 if the prompt is dismissed; callers see that as a
    // failed connection and can check `child.try_wait()`.
    Ok(Spawned { child: Some(child) })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform_spawn(_exe: &Path, _env: &[(String, String)]) -> Result<Spawned> {
    Err(Error::Elevation(
        "elevation is not implemented on this platform yet".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        let cmd = env_command(
            Path::new("/Applications/My App/helper"),
            &[("A".into(), "1".into())],
        );
        assert_eq!(cmd, ["/usr/bin/env", "A=1", "/Applications/My App/helper"]);
    }
}
