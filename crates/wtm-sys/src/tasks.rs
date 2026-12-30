//! Scheduled tasks, read and switched through Task Scheduler itself.
//! `schtasks` is no substitute: it translates the state of a task into the
//! language of Windows and writes names in the console's code page.

use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, VARIANT_FALSE, VARIANT_TRUE,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::TaskScheduler::{
    IAction, IExecAction, IRegisteredTask, ITaskDefinition, ITaskFolder, ITaskService,
    TASK_ACTION_COM_HANDLER, TASK_ACTION_EXEC, TASK_ACTION_TYPE, TASK_ENUM_HIDDEN, TASK_STATE,
    TASK_STATE_DISABLED, TASK_STATE_QUEUED, TASK_STATE_READY, TASK_STATE_RUNNING, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Interface};

use crate::Result;
use crate::com::ComScope;

/// Folders nest a few levels at most; this only bounds the walk.
const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    /// Folder and name, such as `\Microsoft\Windows\Defrag\ScheduledDefrag`.
    pub path: String,
    pub author: String,
    /// The programs it starts with their arguments; `COM handler` for one
    /// that runs inside Windows.
    pub command: String,
    /// The path of each program it starts, as the task has it: without the
    /// arguments, maybe in quotes or with environment variables.
    pub programs: Vec<String>,
    /// `Ready`, `Running`, `Queued`, `Disabled` or `Unknown`, in every
    /// language of Windows.
    pub state: &'static str,
    pub enabled: bool,
}

/// Every task this user may see, hidden ones included.
pub fn list() -> Result<Vec<Task>> {
    let _com = ComScope::enter();
    let mut found = Vec::new();
    collect(&root()?, 0, &mut found)?;
    Ok(found)
}

/// Whether the task at `path` is enabled; `None` when there is no such task.
pub fn enabled(path: &str) -> Result<Option<bool>> {
    let _com = ComScope::enter();
    let Some(task) = find(path)? else {
        return Ok(None);
    };
    // SAFETY: plain COM getter on a live interface.
    Ok(Some(unsafe { task.Enabled()? }.as_bool()))
}

/// Enables or disables the task at `path`; `false` when there is no such task.
pub fn set_enabled(path: &str, enabled: bool) -> Result<bool> {
    let _com = ComScope::enter();
    let Some(task) = find(path)? else {
        return Ok(false);
    };
    let value = if enabled { VARIANT_TRUE } else { VARIANT_FALSE };
    // SAFETY: plain COM call on a live interface.
    unsafe { task.SetEnabled(value)? };
    Ok(true)
}

fn root() -> Result<ITaskFolder> {
    // SAFETY: COM is initialised by the caller's `ComScope`; empty variants
    // connect to this PC as the current user.
    unsafe {
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let none = VARIANT::default();
        service.Connect(&none, &none, &none, &none)?;
        Ok(service.GetFolder(&BSTR::from("\\"))?)
    }
}

fn find(path: &str) -> Result<Option<IRegisteredTask>> {
    // SAFETY: plain COM call on a live interface.
    match unsafe { root()?.GetTask(&BSTR::from(path)) } {
        Ok(task) => Ok(Some(task)),
        Err(e)
            if [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND]
                .iter()
                .any(|missing| e.code() == missing.to_hresult()) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// Adds the tasks of `folder` and of the folders in it. A task or folder
/// that fails to read, or is deleted meanwhile, is skipped.
fn collect(folder: &ITaskFolder, depth: usize, found: &mut Vec<Task>) -> Result<()> {
    // SAFETY: plain COM calls on live interfaces; both collections count
    // from one.
    unsafe {
        let tasks = folder.GetTasks(TASK_ENUM_HIDDEN.0)?;
        for index in 1..=tasks.Count()? {
            if let Ok(task) = tasks.get_Item(&VARIANT::from(index))
                && let Ok(task) = read(&task)
            {
                found.push(task);
            }
        }
        if depth < MAX_DEPTH {
            let folders = folder.GetFolders(0)?;
            for index in 1..=folders.Count()? {
                if let Ok(inner) = folders.get_Item(&VARIANT::from(index)) {
                    let _ = collect(&inner, depth + 1, found);
                }
            }
        }
    }
    Ok(())
}

fn read(task: &IRegisteredTask) -> Result<Task> {
    // SAFETY: plain COM getters on a live interface; the BSTR is owned.
    unsafe {
        // A task whose definition can't be read can still be switched.
        let definition = task.Definition().ok();
        let actions = definition.as_ref().map(actions).unwrap_or_default();
        Ok(Task {
            path: task.Path()?.to_string(),
            author: definition.as_ref().map(author).unwrap_or_default(),
            command: command(&actions),
            programs: programs(actions),
            state: state_name(task.State()?),
            enabled: task.Enabled()?.as_bool(),
        })
    }
}

fn author(definition: &ITaskDefinition) -> String {
    let mut author = BSTR::new();
    // SAFETY: plain COM getters on live interfaces, into an owned BSTR.
    unsafe {
        if let Ok(info) = definition.RegistrationInfo() {
            let _ = info.Author(&mut author);
        }
    }
    author.to_string()
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Program { path: String, arguments: String },
    ComHandler,
}

fn command(actions: &[Action]) -> String {
    let commands: Vec<String> = actions
        .iter()
        .map(|action| match action {
            Action::Program { path, arguments } => format!("{path} {arguments}").trim().to_owned(),
            Action::ComHandler => "COM handler".to_owned(),
        })
        .collect();
    commands.join("; ")
}

fn programs(actions: Vec<Action>) -> Vec<String> {
    actions
        .into_iter()
        .filter_map(|action| match action {
            Action::Program { path, .. } => Some(path),
            Action::ComHandler => None,
        })
        .collect()
}

fn actions(definition: &ITaskDefinition) -> Vec<Action> {
    let mut found = Vec::new();
    // SAFETY: plain COM getters on live interfaces, into a writable count;
    // the collection counts from one.
    unsafe {
        if let Ok(actions) = definition.Actions() {
            let mut count = 0;
            let _ = actions.Count(&mut count);
            found.extend((1..=count).filter_map(|i| action(&actions.get_Item(i).ok()?)));
        }
    }
    found
}

fn action(action: &IAction) -> Option<Action> {
    let mut kind = TASK_ACTION_TYPE::default();
    // SAFETY: plain COM getters on live interfaces, into owned values.
    unsafe {
        action.Type(&mut kind).ok()?;
        match kind {
            TASK_ACTION_EXEC => {
                let exec: IExecAction = action.cast().ok()?;
                let (mut path, mut arguments) = (BSTR::new(), BSTR::new());
                exec.Path(&mut path).ok()?;
                let _ = exec.Arguments(&mut arguments);
                Some(Action::Program {
                    path: path.to_string(),
                    arguments: arguments.to_string(),
                })
            }
            TASK_ACTION_COM_HANDLER => Some(Action::ComHandler),
            // E-mails and messages, which Windows no longer sends or shows.
            _ => None,
        }
    }
}

fn state_name(state: TASK_STATE) -> &'static str {
    match state {
        TASK_STATE_DISABLED => "Disabled",
        TASK_STATE_QUEUED => "Queued",
        TASK_STATE_READY => "Ready",
        TASK_STATE_RUNNING => "Running",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_have_the_same_name_in_every_language() {
        assert_eq!(state_name(TASK_STATE_DISABLED), "Disabled");
        assert_eq!(state_name(TASK_STATE_QUEUED), "Queued");
        assert_eq!(state_name(TASK_STATE_READY), "Ready");
        assert_eq!(state_name(TASK_STATE_RUNNING), "Running");
        assert_eq!(state_name(TASK_STATE(0)), "Unknown");
        assert_eq!(state_name(TASK_STATE(99)), "Unknown");
    }

    #[test]
    fn every_program_of_a_task_is_kept() {
        let program = |path: &str, arguments: &str| Action::Program {
            path: path.to_owned(),
            arguments: arguments.to_owned(),
        };
        let actions = vec![
            Action::ComHandler,
            program(r"C:\My App\a.exe", ""),
            program("b.exe", "/x; y"),
        ];
        assert_eq!(
            command(&actions),
            r"COM handler; C:\My App\a.exe; b.exe /x; y"
        );
        assert_eq!(programs(actions), [r"C:\My App\a.exe", "b.exe"]);
    }

    #[test]
    fn lists_the_tasks_windows_comes_with() {
        let tasks = list().unwrap();
        assert!(tasks.iter().any(|t| t.path.starts_with(r"\Microsoft\")));
        for task in &tasks {
            assert!(task.path.starts_with('\\'), "{task:?}");
            assert_eq!(task.state == "Disabled", !task.enabled, "{task:?}");
        }
        assert_eq!(enabled(&tasks[0].path).unwrap(), Some(tasks[0].enabled));
    }

    #[test]
    fn a_task_that_is_not_there_is_no_error() {
        for path in [
            r"\RustWTM-test-does-not-exist",
            r"\RustWTM-test\does-not-exist",
        ] {
            assert_eq!(enabled(path).unwrap(), None);
            assert!(!set_enabled(path, false).unwrap());
        }
    }
}
