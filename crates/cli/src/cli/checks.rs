//! `[checks]`: the shell commands that check the agent's work, run as plain
//! processes in the workspace.
//!
//! A check is the user's own command, so it does not go through the model's
//! shell tool: no allowlist, no rtk rewrite, and the output of a failing
//! command is kept whole (stdout and stderr in the order they were written),
//! because that output is exactly what the model needs to see.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use app::{CheckOutcome, CheckRunnerPort};

pub(crate) struct ProcessChecks {
    root: PathBuf,
    timeout: Duration,
}

impl ProcessChecks {
    pub(crate) fn new(root: PathBuf, timeout_ms: u64) -> Self {
        Self {
            root,
            timeout: Duration::from_millis(timeout_ms),
        }
    }
}

impl CheckRunnerPort for ProcessChecks {
    fn run(&mut self, command: &str) -> CheckOutcome {
        let (program, flag, script) = if cfg!(target_os = "windows") {
            ("cmd", "/C", format!("{command} 2>&1"))
        } else {
            // One pipe for both streams keeps them in the order written.
            ("sh", "-c", format!("exec 2>&1\n{command}"))
        };
        let mut child = match Command::new(program)
            .arg(flag)
            .arg(script)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                return CheckOutcome {
                    passed: false,
                    output: format!("could not start `{command}`: {e}"),
                }
            }
        };
        // Read on a thread so a large output cannot fill the pipe and stall
        // the command while this thread waits for it to exit.
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            bytes
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if started.elapsed() >= self.timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break None,
            }
        };
        let Some(status) = status else {
            // A grandchild may still hold the pipe open, so the reader is not
            // waited for.
            return CheckOutcome {
                passed: false,
                output: format!(
                    "`{command}` did not finish within {} s and was stopped",
                    self.timeout.as_secs()
                ),
            };
        };
        let mut output = String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned();
        if status.success() {
            return CheckOutcome {
                passed: true,
                output,
            };
        }
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&format!("({status})"));
        CheckOutcome {
            passed: false,
            output,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn checks(timeout_ms: u64) -> ProcessChecks {
        ProcessChecks::new(std::env::temp_dir(), timeout_ms)
    }

    #[test]
    fn a_passing_command_passes_with_its_output() {
        let outcome = checks(10_000).run("echo fine");
        assert!(outcome.passed);
        assert_eq!(outcome.output, "fine\n");
    }

    #[test]
    fn a_failing_command_keeps_both_streams_in_order_and_its_status() {
        let outcome = checks(10_000).run("echo one; echo two >&2; echo three; exit 3");
        assert!(!outcome.passed);
        assert!(
            outcome.output.starts_with("one\ntwo\nthree\n"),
            "{}",
            outcome.output
        );
        assert!(outcome.output.contains('3'), "{}", outcome.output);
    }

    #[test]
    fn a_command_that_runs_too_long_is_stopped_and_fails() {
        let outcome = checks(200).run("sleep 5");
        assert!(!outcome.passed);
        assert!(
            outcome.output.contains("did not finish"),
            "{}",
            outcome.output
        );
    }

    #[test]
    fn it_runs_in_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker.txt"), "x").unwrap();
        let outcome = ProcessChecks::new(dir.path().to_path_buf(), 10_000).run("ls");
        assert!(outcome.output.contains("marker.txt"), "{}", outcome.output);
    }
}
