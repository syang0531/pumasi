//! The Windows Event Log (1.27): Pumasi's services record when they start,
//! stop, fail, upgrade and roll back in the Application log, source
//! `Pumasi`, where Event Viewer and monitoring tools look. The log file
//! (`pumasi service logs`) keeps the details.
//!
//! Entries are written with `eventcreate`, which ships with Windows and
//! registers the source the first time (that needs administrator, which
//! the Windows service has; a user agent's entries are written once the
//! source exists, and skipped before that). Elsewhere this does nothing.

// Most of this is for the Windows and macOS services.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::service::Role;

/// What happened. The number is the entry's event ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Event {
    Started = 1,
    Stopped = 2,
    Upgraded = 3,
    RolledBack = 4,
    Failed = 5,
    Restarting = 6,
}

/// The source the entries are written under.
pub const SOURCE: &str = "Pumasi";

impl Event {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn kind(self) -> &'static str {
        match self {
            Event::Failed => "ERROR",
            Event::RolledBack => "WARNING",
            _ => "INFORMATION",
        }
    }
}

/// The entry's text: the service, what happened, and `detail`.
pub fn message(role: Role, event: Event, detail: &str) -> String {
    let what = match event {
        Event::Started => "started",
        Event::Stopped => "stopped",
        Event::Upgraded => "upgraded",
        Event::RolledBack => "rolled back to the previous binary",
        Event::Failed => "failed",
        Event::Restarting => "restarting",
    };
    let mut m = format!(
        "Pumasi {} {what} (version {})",
        role.as_str(),
        pumasi_proto::version()
    );
    if !detail.is_empty() {
        m.push_str(": ");
        m.push_str(detail);
    }
    // eventcreate takes up to 32 KiB; keep entries short and on one line.
    m.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(1000)
        .collect()
}

/// Writes an entry (Windows; nothing elsewhere). Failures are logged and
/// otherwise ignored.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn record(role: Role, event: Event, detail: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let text = message(role, event, detail).replace('"', "'");
        let out = std::process::Command::new("eventcreate")
            .args([
                "/L",
                "APPLICATION",
                "/T",
                event.kind(),
                "/SO",
                SOURCE,
                "/ID",
            ])
            .arg((event as u32).to_string())
            .raw_arg(format!("/D \"{text}\""))
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => tracing::debug!(
                "could not write to the Event Log: {}",
                String::from_utf8_lossy(&o.stdout).trim()
            ),
            Err(e) => tracing::debug!("could not run eventcreate: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_one_short_line() {
        let m = message(Role::Agent, Event::RolledBack, "it died\nat start");
        assert!(m.starts_with("Pumasi agent rolled back to the previous binary (version "));
        assert!(m.ends_with(": it died at start"));
        assert_eq!(
            message(Role::Ui, Event::Started, "").matches(':').count(),
            0
        );
        assert!(message(Role::Cluster, Event::Failed, &"x".repeat(5000)).len() <= 1000);
        assert_eq!(Event::Failed.kind(), "ERROR");
        assert_eq!(Event::Upgraded as u32, 3);
    }
}
