//! Scheduled tasks inspection and enable/disable management.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduledTask {
    pub name: String,
    pub path: String,
    pub state: String,
    pub command: String,
    pub author: String,
    pub enabled: bool,
    pub is_microsoft: bool,
}

impl From<wtm_sys::tasks::Task> for ScheduledTask {
    fn from(task: wtm_sys::tasks::Task) -> Self {
        Self {
            name: task.path.rsplit('\\').next().unwrap_or_default().to_owned(),
            is_microsoft: is_microsoft(&task.path),
            path: task.path,
            state: task.state.to_owned(),
            command: task.command,
            author: task.author,
            enabled: task.enabled,
        }
    }
}

pub(crate) fn is_microsoft(path: &str) -> bool {
    path.to_ascii_lowercase().starts_with(r"\microsoft\")
}

/// Lists scheduled tasks from Windows Task Scheduler.
pub fn list_tasks() -> Result<Vec<ScheduledTask>, String> {
    let mut tasks: Vec<ScheduledTask> = wtm_sys::tasks::list()
        .map_err(|e| format!("Could not query scheduled tasks: {e}"))?
        .into_iter()
        .map(ScheduledTask::from)
        .collect();

    tasks.sort_by(|a, b| {
        a.is_microsoft
            .cmp(&b.is_microsoft)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(tasks)
}

/// Enables or disables a scheduled task by its full task path.
pub fn set_task_enabled(path: &str, enabled: bool) -> Result<(), String> {
    if path.is_empty() || path.chars().any(char::is_control) {
        return Err("Invalid scheduled task path".into());
    }
    match wtm_sys::tasks::set_enabled(path, enabled) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "Failed to update task '{path}': it no longer exists"
        )),
        Err(e) if e.is_access_denied() => Err(format!(
            "Failed to update task '{path}' (administrator rights may be required)"
        )),
        Err(e) => Err(format!("Failed to update task '{path}': {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(path: &str, state: &'static str, enabled: bool) -> ScheduledTask {
        wtm_sys::tasks::Task {
            path: path.to_owned(),
            author: "Alice".to_owned(),
            command: r#""C:\Program Files\App\app.exe" --bg"#.to_owned(),
            programs: vec![r"C:\Program Files\App\app.exe".to_owned()],
            state,
            enabled,
        }
        .into()
    }

    #[test]
    fn a_task_keeps_its_name_command_and_state() {
        let own = task(r"\Ordner\Prüfung, täglich", "Disabled", false);
        assert_eq!(own.name, "Prüfung, täglich");
        assert_eq!(own.path, r"\Ordner\Prüfung, täglich");
        assert_eq!(own.command, r#""C:\Program Files\App\app.exe" --bg"#);
        assert_eq!(own.state, "Disabled");
        assert!(!own.enabled && !own.is_microsoft);

        let windows = task(r"\Microsoft\Windows\Defrag\ScheduledDefrag", "Ready", true);
        assert_eq!(windows.name, "ScheduledDefrag");
        assert!(windows.enabled && windows.is_microsoft);
        assert!(!task(r"\MicrosoftEdgeUpdate", "Ready", true).is_microsoft);
    }

    #[test]
    fn switching_a_missing_or_invalid_task_fails() {
        for path in ["", "\\a\nb", r"\RustWTM-test\does-not-exist"] {
            assert!(set_task_enabled(path, false).is_err(), "{path:?}");
        }
    }
}
