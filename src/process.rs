//! Child processes: hidden, logged to a file, and never outliving the gateway.

use anyhow::{Context, Result};
use std::{fs::File, path::Path, process::Stdio};
use tokio::process::{Child, Command};

/// Puts this process in a job object, so Windows kills every child when the gateway goes away,
/// even if it crashes or is ended from Task Manager.
#[cfg(windows)]
pub fn tie_children_to_us() -> Result<()> {
    let job = win32job::Job::create()?;
    let mut info = job.query_extended_limit_info()?;
    info.limit_kill_on_job_close();
    job.set_extended_limit_info(&info)?;
    job.assign_current_process()?;
    // Windows closes the handle when we exit, which is what triggers the kill.
    std::mem::forget(job);
    Ok(())
}

#[cfg(not(windows))]
pub fn tie_children_to_us() -> Result<()> {
    Ok(())
}

pub fn spawn(command: &mut Command, log: &Path) -> Result<Child> {
    let file = File::create(log).with_context(|| format!("cannot write {}", log.display()))?;
    command
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file)
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
        .spawn()
        .with_context(|| format!("cannot start {:?}", command.as_std().get_program()))
}

/// The end of a log file, for error messages in the gateway's own log.
pub fn log_tail(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(15)..].join("\n")
}

/// What llama-server itself says went wrong, for whoever is trying out settings.
pub fn log_errors(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let errors: Vec<&str> = text
        .lines()
        .filter_map(|line| match line.split_once(" E ") {
            Some((_, message)) => Some(message),
            None => line.starts_with("error").then_some(line),
        })
        .map(str::trim)
        .collect();
    // The first ones are the cause, the rest usually repeat it.
    errors[..errors.len().min(2)].join(" | ")
}
