//! Start the helper with administrator rights.
//!
//! * macOS: `sudo -A` with an AppleScript password dialog as the askpass
//!   program, like Etcher. The helper stays a child of this process, so it
//!   keeps our access to privacy-protected folders (see `platform_spawn`).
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

/// Password dialog for `sudo -A` (same approach as Etcher's
/// `sudo-askpass.osascript-*.js`). Cancel makes osascript exit non-zero,
/// which sudo reports as "no password was provided".
#[cfg(target_os = "macos")]
const ASKPASS: &str = r#"#!/bin/sh
exec /usr/bin/osascript \
  -e 'set msg to "etcher-rs needs administrator access to write to your drive." & return & return & "Enter your password:"' \
  -e 'text returned of (display dialog msg default answer "" with hidden answer with title "etcher-rs" with icon caution buttons {"Cancel", "OK"} default button "OK")'
"#;

/// macOS: run the helper under `sudo -A` as a *child of this process*.
///
/// `osascript … with administrator privileges` would also work, but the
/// helper then isn't attributed to our app by macOS privacy controls (TCC),
/// so it can't read images in ~/Downloads, ~/Desktop or ~/Documents
/// ("Operation not permitted") even as root. Under sudo it inherits our
/// app's access, as Etcher's helper does.
#[cfg(target_os = "macos")]
fn platform_spawn(exe: &Path, env: &[(String, String)]) -> Result<Spawned> {
    use std::os::unix::fs::PermissionsExt;
    let askpass = std::env::temp_dir().join(format!("etcher-rs-askpass-{}.sh", std::process::id()));
    std::fs::write(&askpass, ASKPASS).map_err(Error::Spawn)?;
    std::fs::set_permissions(&askpass, std::fs::Permissions::from_mode(0o700))
        .map_err(Error::Spawn)?;
    let child = Command::new("/usr/bin/sudo")
        .arg("-A") // use SUDO_ASKPASS, never a terminal prompt
        .arg("--")
        .args(env_command(exe, env))
        .env("SUDO_ASKPASS", &askpass)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .map_err(Error::Spawn)?;
    // `sudo` waits for the password and then runs the helper; callers use
    // `Client::connect_spawned`, which notices if sudo exits (cancel / wrong password).
    Ok(Spawned { child: Some(child) })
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
