use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
const FLATPAK_APP_ID: &str = "io.github.CyberTimon.RapidRAW";
#[cfg(target_os = "linux")]
const FLATPAK_DETECT_TIMEOUT: Duration = Duration::from_secs(2);
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RapidRawDetection {
    pub found: bool,
    pub label: String,
    pub command: String,
    pub args_prefix: Vec<String>,
}

fn binary_in_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
        #[cfg(target_os = "windows")]
        if !name.to_ascii_lowercase().ends_with(".exe") {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Runs `cmd` with null stdio and bounded `timeout`, returning `true` only if the process
/// exits cleanly with a zero status before `timeout` elapses. On timeout (or wait error),
/// the child process is killed and reaped so no zombie processes remain.
pub(crate) fn run_command_success_with_timeout(mut cmd: Command, timeout: Duration) -> bool {
    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(COMMAND_POLL_INTERVAL));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn has_flatpak_rapidraw() -> bool {
    let mut cmd = Command::new("flatpak");
    cmd.args(["info", FLATPAK_APP_ID]);
    run_command_success_with_timeout(cmd, FLATPAK_DETECT_TIMEOUT)
}

/// Splits a custom command line supporting quoted segments (`"..."` / `'...'`).
fn split_command_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;

    for ch in input.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

pub fn detect_rapidraw(custom_command: Option<&str>) -> RapidRawDetection {
    if let Some(custom) = custom_command.map(str::trim).filter(|s| !s.is_empty()) {
        // Direct executable path (handles paths containing spaces like `/opt/My Apps/RapidRAW.AppImage`)
        let unquoted = custom.trim_matches('"').trim_matches('\'');
        if Path::new(unquoted).is_file() {
            return RapidRawDetection {
                found: true,
                label: format!("Custom ({unquoted})"),
                command: unquoted.to_string(),
                args_prefix: Vec::new(),
            };
        }

        // Command with arguments (e.g. `flatpak run io.github.CyberTimon.RapidRAW`)
        let parts = split_command_args(custom);
        if let Some((cmd, rest)) = parts.split_first() {
            let exists = Path::new(cmd).is_file() || binary_in_path(cmd).is_some();
            return RapidRawDetection {
                found: exists,
                label: format!("Custom ({custom})"),
                command: cmd.clone(),
                args_prefix: rest.to_vec(),
            };
        }
    }

    for candidate in ["RapidRAW", "rapidraw"] {
        if let Some(full) = binary_in_path(candidate) {
            return RapidRawDetection {
                found: true,
                label: full.clone(),
                command: full,
                args_prefix: Vec::new(),
            };
        }
    }

    #[cfg(target_os = "linux")]
    if has_flatpak_rapidraw() {
        return RapidRawDetection {
            found: true,
            label: format!("Flatpak ({FLATPAK_APP_ID})"),
            command: "flatpak".to_string(),
            args_prefix: vec!["run".to_string(), FLATPAK_APP_ID.to_string()],
        };
    }

    #[cfg(target_os = "macos")]
    {
        let mut mac_bundles = vec![std::path::PathBuf::from("/Applications/RapidRAW.app")];
        if let Some(home) = dirs::home_dir() {
            mac_bundles.push(home.join("Applications/RapidRAW.app"));
        }
        for bundle in &mac_bundles {
            let bin = bundle.join("Contents/MacOS/RapidRAW");
            if bin.is_file() {
                let s = bin.to_string_lossy().into_owned();
                return RapidRawDetection {
                    found: true,
                    label: s.clone(),
                    command: s,
                    args_prefix: Vec::new(),
                };
            }
            if bundle.is_dir() {
                let b = bundle.to_string_lossy().into_owned();
                return RapidRawDetection {
                    found: true,
                    label: format!("macOS App ({b})"),
                    command: "open".to_string(),
                    args_prefix: vec!["-a".to_string(), b],
                };
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let win_bin = format!(r"{local}\RapidRAW\RapidRAW.exe");
            if Path::new(&win_bin).is_file() {
                return RapidRawDetection {
                    found: true,
                    label: win_bin.clone(),
                    command: win_bin,
                    args_prefix: Vec::new(),
                };
            }
        }
        let prog_bin = r"C:\Program Files\RapidRAW\RapidRAW.exe";
        if Path::new(prog_bin).is_file() {
            return RapidRawDetection {
                found: true,
                label: prog_bin.to_string(),
                command: prog_bin.to_string(),
                args_prefix: Vec::new(),
            };
        }
    }

    RapidRawDetection {
        found: false,
        label: "RapidRAW not automatically detected".to_string(),
        command: String::new(),
        args_prefix: Vec::new(),
    }
}

pub fn launch_rapidraw(target_path: Option<&str>, custom_command: Option<&str>) -> Result<()> {
    let det = detect_rapidraw(custom_command);
    if !det.found {
        bail!(
            "RapidRAW was not found. Please configure the path to RapidRAW in Settings (e.g. binary, AppImage, or 'flatpak run io.github.CyberTimon.RapidRAW')."
        );
    }

    let mut cmd = Command::new(&det.command);
    cmd.args(&det.args_prefix);
    if let Some(target) = target_path {
        cmd.arg(target);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .with_context(|| format!("Failed to launch RapidRAW ({})", det.label))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_paths_with_spaces() {
        let parts = split_command_args(r#""/opt/My Apps/RapidRAW.AppImage" --edit"#);
        assert_eq!(parts, vec!["/opt/My Apps/RapidRAW.AppImage", "--edit"]);

        let flatpak = split_command_args("flatpak run io.github.CyberTimon.RapidRAW");
        assert_eq!(
            flatpak,
            vec!["flatpak", "run", "io.github.CyberTimon.RapidRAW"]
        );
    }

    #[test]
    fn run_command_success_with_timeout_bounds_hanging_commands_and_accepts_fast_success() {
        #[cfg(unix)]
        let (fast_ok, fast_fail, hang_cmd) = {
            let ok = Command::new("true");
            let fail = Command::new("false");
            let mut hang = Command::new("sleep");
            hang.arg("10");
            (ok, fail, hang)
        };
        #[cfg(windows)]
        let (fast_ok, fast_fail, hang_cmd) = {
            let mut ok = Command::new("cmd");
            ok.args(["/C", "exit", "0"]);
            let mut fail = Command::new("cmd");
            fail.args(["/C", "exit", "1"]);
            let mut hang = Command::new("ping");
            hang.args(["127.0.0.1", "-n", "11"]);
            (ok, fail, hang)
        };

        assert!(
            run_command_success_with_timeout(fast_ok, Duration::from_secs(2)),
            "fast succeeding command should return true"
        );
        assert!(
            !run_command_success_with_timeout(fast_fail, Duration::from_secs(2)),
            "fast failing command should return false"
        );

        let started = Instant::now();
        let timed_out_ok = run_command_success_with_timeout(hang_cmd, Duration::from_millis(100));
        let elapsed = started.elapsed();
        assert!(
            !timed_out_ok,
            "hanging command must time out and return false"
        );
        assert!(
            elapsed < Duration::from_millis(800),
            "hanging command should terminate well under 1s, took {elapsed:?}"
        );
    }
}
