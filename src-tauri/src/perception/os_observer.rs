//! Notices which allowlisted app is in use and what kind of control has the focus, through
//! the accessibility API. It never asks for text, values, titles or window contents.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::permissions;
use crate::memory::db::Db;
use crate::memory::workflows::{self, ObservedApp, Step, StepKind};
use crate::memory::{MemoryError, NamespaceId};

const LOOK_EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum ObserverError {
    #[error("choose at least one app to observe")]
    NoApps,
    #[error("the system has not allowed OmniOrchestrator to observe these apps")]
    NotPermitted,
    #[error("could not start observing: {0}")]
    Start(std::io::Error),
    #[error(transparent)]
    Memory(#[from] MemoryError),
}

/// Observes until it is dropped.
pub struct Observer {
    stop: CancellationToken,
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Calls `on_step` each time the app or the kind of control changes.
pub fn start(
    apps: Vec<ObservedApp>,
    mut on_step: impl FnMut(Step) + Send + 'static,
) -> Result<Observer, ObserverError> {
    if apps.is_empty() {
        return Err(ObserverError::NoApps);
    }
    if !permissions::can_observe(&apps) {
        return Err(ObserverError::NotPermitted);
    }
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    // shortcut: looks once a second, so quicker steps are missed. Subscribe to focus events
    // if patterns turn out too rough.
    std::thread::Builder::new()
        .name("observer".into())
        .spawn(move || {
            let Some(eye) = system::Eye::open() else {
                return;
            };
            let mut last = None;
            while !stopped.is_cancelled() {
                let step = eye.look(&apps);
                if step.is_some() && step != last && !stopped.is_cancelled() {
                    last.clone_from(&step);
                    step.into_iter().for_each(&mut on_step);
                }
                std::thread::sleep(LOOK_EVERY);
            }
        })
        .map_err(ObserverError::Start)?;
    Ok(Observer { stop })
}

/// Starts what the user chose and stores what it sees. `None` if observing is off.
pub async fn start_chosen(db: &Db) -> Result<Option<Observer>, ObserverError> {
    let Some(watch) = workflows::watch(db).await?.filter(|watch| watch.enabled) else {
        return Ok(None);
    };
    let (steps, seen) = mpsc::unbounded_channel();
    let observer = start(watch.apps, move |step| drop(steps.send(step)))?;
    tokio::spawn(store(db.clone(), watch.namespace, seen));
    Ok(Some(observer))
}

async fn store(db: Db, ns: NamespaceId, mut seen: mpsc::UnboundedReceiver<Step>) {
    while let Some(step) = seen.recv().await {
        if let Err(error) = workflows::record(&db, ns, step).await {
            eprintln!("could not store an observed step: {error}");
        }
    }
}

/// The apps with a window or a Dock icon, by name.
pub fn running_apps() -> Vec<ObservedApp> {
    let mut apps = system::running_apps();
    apps.sort_by_key(|app| app.name.to_lowercase());
    apps.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));
    apps
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod system {
    use std::ptr::NonNull;

    use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
    use objc2_application_services::{AXError, AXUIElement};
    use objc2_core_foundation::{CFBoolean, CFRetained, CFString, CFType};
    use objc2_foundation::NSString;

    use super::{ObservedApp, Step, StepKind};

    pub struct Eye;

    impl Eye {
        pub fn open() -> Option<Self> {
            Some(Self)
        }

        /// Asks only `apps` whether they are in front, never the system which app is. Since
        /// macOS 27.3 the user can allow single apps, and then only those answer.
        pub fn look(&self, apps: &[ObservedApp]) -> Option<Step> {
            let (name, app) = apps.iter().find_map(|app| {
                let front = running(&app.id).into_iter().find(is_in_front)?;
                Some((app.name.clone(), front))
            })?;
            let role = attribute(&app, "AXFocusedUIElement")
                .and_then(|focused| focused.downcast::<AXUIElement>().ok())
                .and_then(|focused| attribute(&focused, "AXRole"))
                .and_then(|role| role.downcast::<CFString>().ok());
            Some(Step {
                app: name,
                kind: role.map_or(StepKind::Other, |role| kind(&role.to_string())),
            })
        }
    }

    fn running(id: &str) -> Vec<CFRetained<AXUIElement>> {
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(id))
            .iter()
            .map(|app| {
                // SAFETY: takes any process id and returns a new object.
                let app = unsafe { AXUIElement::new_application(app.processIdentifier()) };
                // An app that hangs must not hold up the observer for long.
                // SAFETY: `app` is a valid element.
                unsafe { app.set_messaging_timeout(0.5) };
                app
            })
            .collect()
    }

    fn is_in_front(app: &CFRetained<AXUIElement>) -> bool {
        attribute(app, "AXFrontmost")
            .and_then(|front| front.downcast::<CFBoolean>().ok())
            .is_some_and(|front| front.as_bool())
    }

    fn attribute(of: &AXUIElement, name: &'static str) -> Option<CFRetained<CFType>> {
        let mut value: *const CFType = std::ptr::null();
        // SAFETY: `value` outlives the call. On success it holds a new reference, or null.
        let result = unsafe {
            of.copy_attribute_value(&CFString::from_static_str(name), NonNull::from(&mut value))
        };
        if result != AXError::Success {
            return None;
        }
        // SAFETY: the "copy" in its name means that the caller owns the reference.
        NonNull::new(value.cast_mut()).map(|value| unsafe { CFRetained::from_raw(value) })
    }

    fn kind(role: &str) -> StepKind {
        match role {
            "AXTextField" | "AXTextArea" | "AXSearchField" | "AXWebArea" => StepKind::Text,
            "AXButton" | "AXMenuButton" | "AXLink" | "AXDisclosureTriangle" => StepKind::Button,
            "AXCheckBox" | "AXRadioButton" | "AXPopUpButton" | "AXComboBox" | "AXSlider"
            | "AXIncrementor" | "AXSwitch" | "AXDateTimeArea" => StepKind::Choice,
            "AXTable" | "AXOutline" | "AXList" | "AXBrowser" | "AXRow" | "AXCell" | "AXGrid" => {
                StepKind::List
            }
            "AXMenu" | "AXMenuItem" | "AXMenuBar" | "AXMenuBarItem" => StepKind::Menu,
            _ => StepKind::Other,
        }
    }

    pub fn running_apps() -> Vec<ObservedApp> {
        NSWorkspace::sharedWorkspace()
            .runningApplications()
            .iter()
            .filter(|app| app.activationPolicy() == NSApplicationActivationPolicy::Regular)
            .filter_map(|app| {
                Some(ObservedApp {
                    id: app.bundleIdentifier()?.to_string(),
                    name: app.localizedName()?.to_string(),
                })
            })
            .collect()
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod system {
    use std::path::Path;

    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::Accessibility::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId,
        IsWindowVisible,
    };
    use windows::core::{BOOL, PWSTR};

    use super::{ObservedApp, Step, StepKind};

    /// Store apps draw inside a window of this program, so it says nothing about the app.
    const STORE_APP_FRAME: &str = "ApplicationFrameHost.exe";

    pub struct Eye {
        // Before `_com`, so it is released first.
        automation: IUIAutomation,
        _com: Com,
    }

    struct Com;

    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: pairs with the successful `CoInitializeEx` in `open`, on the same
            // thread, since `Eye` never leaves the observer's thread.
            unsafe { CoUninitialize() };
        }
    }

    impl Eye {
        pub fn open() -> Option<Self> {
            // SAFETY: called once on a thread of its own, before any other COM call.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .ok()?;
            let com = Com;
            // SAFETY: COM is initialized, and this class implements the interface.
            let automation =
                unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()?;
            Some(Self {
                automation,
                _com: com,
            })
        }

        /// Reads nothing but the program's name if it is not one of `apps`.
        pub fn look(&self, apps: &[ObservedApp]) -> Option<Step> {
            // SAFETY: plain calls on valid interfaces.
            let (focused, pid) = unsafe {
                let focused = self.automation.GetFocusedElement().ok()?;
                let pid = focused.CurrentProcessId().ok()?;
                (focused, pid)
            };
            let program = program(pid.try_into().ok()?)?;
            let app = apps
                .iter()
                .find(|app| app.id.eq_ignore_ascii_case(&program))?;
            // SAFETY: as above.
            let control = unsafe { focused.CurrentControlType() };
            Some(Step {
                app: app.name.clone(),
                kind: control.map_or(StepKind::Other, kind),
            })
        }
    }

    #[allow(non_upper_case_globals)] // Windows names its constants this way
    fn kind(control: UIA_CONTROLTYPE_ID) -> StepKind {
        match control {
            UIA_EditControlTypeId | UIA_DocumentControlTypeId => StepKind::Text,
            UIA_ButtonControlTypeId | UIA_SplitButtonControlTypeId | UIA_HyperlinkControlTypeId => {
                StepKind::Button
            }
            UIA_CheckBoxControlTypeId
            | UIA_RadioButtonControlTypeId
            | UIA_ComboBoxControlTypeId
            | UIA_SliderControlTypeId
            | UIA_SpinnerControlTypeId => StepKind::Choice,
            UIA_ListControlTypeId
            | UIA_ListItemControlTypeId
            | UIA_TreeControlTypeId
            | UIA_TreeItemControlTypeId
            | UIA_TableControlTypeId
            | UIA_DataGridControlTypeId
            | UIA_DataItemControlTypeId => StepKind::List,
            UIA_MenuControlTypeId | UIA_MenuBarControlTypeId | UIA_MenuItemControlTypeId => {
                StepKind::Menu
            }
            _ => StepKind::Other,
        }
    }

    /// The file name of a running program.
    fn program(pid: u32) -> Option<String> {
        let mut path = [0u16; 1024];
        let mut length = path.len() as u32;
        // SAFETY: `path` and `length` outlive the calls, `length` is the buffer's size, and
        // the handle is closed on every way out.
        let read = unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let read = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut length,
            );
            let _ = CloseHandle(process);
            read
        };
        read.ok()?;
        let path = String::from_utf16_lossy(path.get(..length as usize)?);
        Some(Path::new(&path).file_name()?.to_str()?.to_owned())
    }

    pub fn running_apps() -> Vec<ObservedApp> {
        let mut pids: Vec<u32> = Vec::new();
        // SAFETY: the callback only runs during this call, while `pids` is alive.
        let _ = unsafe { EnumWindows(Some(add_window), LPARAM(&raw mut pids as isize)) };
        pids.sort_unstable();
        pids.dedup();
        pids.into_iter()
            .filter(|&pid| pid != std::process::id())
            .filter_map(program)
            .filter(|program| !program.eq_ignore_ascii_case(STORE_APP_FRAME))
            .map(|program| ObservedApp {
                name: Path::new(&program).file_stem().map_or_else(
                    || program.clone(),
                    |stem| stem.to_string_lossy().into_owned(),
                ),
                id: program,
            })
            .collect()
    }

    unsafe extern "system" fn add_window(window: HWND, pids: LPARAM) -> BOOL {
        // SAFETY: `window` comes from Windows, and `pids` is passed on unchanged.
        unsafe {
            if IsWindowVisible(window).as_bool() && GetWindowTextLengthW(window) > 0 {
                let _ = add_process(window, pids);
                // Finds the app inside the frame of a store app.
                let _ = EnumChildWindows(Some(window), Some(add_process), pids);
            }
        }
        true.into()
    }

    unsafe extern "system" fn add_process(window: HWND, pids: LPARAM) -> BOOL {
        let mut pid = 0;
        // SAFETY: `pids` is the vector that `running_apps` lends for the length of the call,
        // and Windows runs these callbacks one after another on the same thread.
        unsafe {
            GetWindowThreadProcessId(window, Some(&mut pid));
            (*(pids.0 as *mut Vec<u32>)).push(pid);
        }
        true.into()
    }
}
