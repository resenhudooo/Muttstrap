//! Custom Integrations runner (`integrations.json -> customIntegrations`):
//! Spawns configured `{name, location, launchArgs, autoClose}` applications on Roblox launch
//! and cleanly terminates `autoClose` children when the Roblox session exits.
use crate::integrations::CustomIntegration;
use crate::log;
use crate::stream_mode;
use std::path::Path;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

const LOG_CAT: &str = "Integrations";

/// Splits a raw `launchArgs` string into individual argv entries, handling newlines,
/// quoted spans (`"..."` / `'...'`), and `\"` escapes without invoking a shell.
pub fn split_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, q @ ('"' | '\'')) => {
                quote = Some(q);
                in_token = true;
            }
            (Some(q), c) if c == q => {
                quote = None;
            }
            (Some('"'), '\\') if chars.peek() == Some(&'"') => {
                cur.push(chars.next().unwrap());
            }
            (None, c) if c.is_whitespace() => {
                if in_token {
                    args.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            (_, c) => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    if in_token {
        args.push(cur);
    }
    args
}

/// Holds `autoClose` child processes spawned alongside a Roblox session.
pub struct RunningIntegrations {
    children: Vec<(String, Child)>,
}

impl RunningIntegrations {
    pub fn auto_close_count(&self) -> usize {
        self.children.len()
    }

    /// Spawns every valid entry in `items` and retains handles for those with `auto_close: true`.
    pub fn spawn_configured(items: &[CustomIntegration]) -> Self {
        let mut children = Vec::new();
        for item in items {
            let loc = item.location.trim();
            if loc.is_empty() {
                continue;
            }
            let path = Path::new(loc);
            if !path.exists() {
                log::line(
                    LOG_CAT,
                    &format!("Custom integration '{}' skipped: file not found", display_name(item)),
                );
                continue;
            }
            let args = split_args(&item.launch_args);
            let mut cmd = Command::new(path);
            cmd.args(&args);
            if let Some(dir) = path.parent().filter(|d| d.is_dir()) {
                cmd.current_dir(dir);
            }
            match cmd.spawn() {
                Ok(child) => {
                    let name = display_name(item);
                    let pid = child.id();
                    log::line(
                        LOG_CAT,
                        &format!(
                            "Started custom integration '{name}' (pid={pid}, autoClose={})",
                            item.auto_close
                        ),
                    );
                    if item.auto_close {
                        children.push((name, child));
                    }
                }
                Err(e) => {
                    log::line(
                        LOG_CAT,
                        &format!("Failed to start custom integration '{}': {e}", display_name(item)),
                    );
                }
            }
        }
        Self { children }
    }

    /// Politely closes all retained `autoClose` children, then kills any that do not exit promptly.
    pub fn close_auto_close(&mut self) {
        let entries = std::mem::take(&mut self.children);
        for (name, mut child) in entries {
            let pid = child.id();
            if matches!(child.try_wait(), Ok(Some(_))) {
                continue;
            }
            let sent_wm_close = stream_mode::close_pid_windows(pid);
            let grace = if sent_wm_close {
                Duration::from_millis(1500)
            } else {
                Duration::from_millis(150)
            };
            let deadline = Instant::now() + grace;
            let mut exited = false;
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            if !exited {
                let _ = child.kill();
                let _ = child.wait();
            }
            log::line(LOG_CAT, &format!("Closed custom integration '{name}' (pid={pid})"));
        }
    }
}

fn display_name(item: &CustomIntegration) -> String {
    let n = item.name.trim();
    if !n.is_empty() {
        return n.to_owned();
    }
    Path::new(item.location.trim())
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Custom Integration".into())
}

/// Opens a native Windows file-picker dialog for selecting an executable/script.
pub fn pick_executable() -> Option<String> {
    crate::win::file_dialog::pick_file(
        "Select Custom Integration",
        "Executables (*.exe;*.bat;*.cmd)\0*.exe;*.bat;*.cmd\0All Files (*.*)\0*.*\0",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn split_args_handles_quotes_newlines_and_paths() {
        assert!(split_args("   \r\n ").is_empty());
        assert_eq!(
            split_args(r#"--profile "C:\My Tools\obs.json" --flag='a b' /k echo"#),
            vec!["--profile", r"C:\My Tools\obs.json", "--flag=a b", "/k", "echo"]
        );
        assert_eq!(split_args("--a\r\n--b\n--c"), vec!["--a", "--b", "--c"]);
        assert_eq!(split_args(r#""say \"hi\"""#), vec![r#"say "hi""#]);
    }

    #[test]
    fn spawn_skips_missing_and_closes_autoclose_child() {
        let missing = CustomIntegration {
            name: "Missing".into(),
            location: r"Q:\muttstrap\missing\tool.exe".into(),
            launch_args: String::new(),
            auto_close: true,
        };
        let mut r = RunningIntegrations::spawn_configured(&[missing]);
        assert_eq!(r.auto_close_count(), 0);
        r.close_auto_close();

        // Spawn a harmless blocked cmd child (pause waiting on piped stdin) and verify auto-close cleans it up.
        let mut child = Command::new("cmd.exe")
            .args(["/C", "pause > nul"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert!(child.try_wait().unwrap().is_none(), "child is alive before close");
        let mut running = RunningIntegrations {
            children: vec![("TestChild".into(), child)],
        };
        running.close_auto_close();
        assert_eq!(running.auto_close_count(), 0);
    }
}
