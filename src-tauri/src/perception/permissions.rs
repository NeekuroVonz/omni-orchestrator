//! What the operating system lets this app do, and how the user can change that.

use serde::{Deserialize, Serialize};

use crate::memory::workflows::ObservedApp;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Granted,
    Denied,
    NotAsked,
    /// This system does not say, or has no such permission.
    Unknown,
    NotNeeded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Permissions {
    pub microphone: Permission,
    pub computer_sound: Permission,
    pub accessibility: Permission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionKind {
    Microphone,
    ComputerSound,
    Accessibility,
}

pub fn current() -> Permissions {
    system::current()
}

/// Whether every one of `apps` may be observed.
pub fn can_observe(apps: &[ObservedApp]) -> bool {
    system::can_observe(apps, false)
}

/// Shows the system's own question about `apps`, and no others where the system can tell
/// them apart. Does not wait for the answer.
pub fn ask_to_observe(apps: &[ObservedApp]) {
    system::can_observe(apps, true);
}

/// Shows the system's own question if it has not been answered, or else opens the settings
/// page where the answer can be changed. May block until the page is open.
pub fn request(kind: PermissionKind) -> std::io::Result<()> {
    system::request(kind)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod system {
    use block2::RcBlock;
    use objc2_application_services::{
        AXIsProcessTrusted, AXIsProcessTrustedWithOptions, kAXTrustedCheckOptionPrompt,
    };
    use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
    use objc2_core_foundation::{
        CFArray, CFDictionary, CFRetained, CFString, CFType, kCFBooleanFalse, kCFBooleanTrue,
    };

    use super::{ObservedApp, Permission, PermissionKind, Permissions};

    pub fn current() -> Permissions {
        Permissions {
            microphone: microphone(),
            // There is no way to ask. macOS shows its question when a recording starts.
            computer_sound: Permission::Unknown,
            // SAFETY: takes no arguments and only reads.
            accessibility: if unsafe { AXIsProcessTrusted() } {
                Permission::Granted
            } else if target_apps().is_some() {
                // The question is about the apps to observe, so it comes when they are chosen.
                Permission::Unknown
            } else {
                Permission::Denied
            },
        }
    }

    /// The option that names the apps a question is about. Older systems than macOS 27.3 do
    /// not have it, and there the permission covers all apps.
    fn target_apps() -> Option<&'static CFString> {
        // SAFETY: the name ends in a null byte. If it exists, it is a constant that holds a
        // string for as long as the program runs.
        unsafe {
            let constant = libc::dlsym(
                libc::RTLD_DEFAULT,
                c"kAXTrustedCheckOptionTargetBundleIdentifier".as_ptr(),
            )
            .cast::<*const CFString>();
            constant.as_ref()?.as_ref()
        }
    }

    /// With `ask`, the system also shows its question if the answer is no.
    pub fn can_observe(apps: &[ObservedApp], ask: bool) -> bool {
        let ids: Vec<CFRetained<CFString>> =
            apps.iter().map(|app| CFString::from_str(&app.id)).collect();
        let ids = CFArray::from_retained_objects(&ids);
        // SAFETY: the constants are set when their frameworks load, and the dictionary has the
        // types these options are documented to take.
        unsafe {
            let Some(ask) = (if ask { kCFBooleanTrue } else { kCFBooleanFalse }) else {
                return false;
            };
            let mut keys = vec![kAXTrustedCheckOptionPrompt];
            let mut values: Vec<&CFType> = vec![ask.as_ref()];
            if let Some(target_apps) = target_apps() {
                keys.push(target_apps);
                values.push(ids.as_ref());
            }
            let options = CFDictionary::from_slices(&keys, &values);
            AXIsProcessTrustedWithOptions(Some(options.as_opaque()))
        }
    }

    fn microphone() -> Permission {
        // SAFETY: the constant is set when the framework loads, and audio is a type the
        // method accepts.
        let status = unsafe {
            let Some(audio) = AVMediaTypeAudio else {
                return Permission::Unknown;
            };
            AVCaptureDevice::authorizationStatusForMediaType(audio)
        };
        match status {
            AVAuthorizationStatus::Authorized => Permission::Granted,
            AVAuthorizationStatus::NotDetermined => Permission::NotAsked,
            _ => Permission::Denied,
        }
    }

    pub fn request(kind: PermissionKind) -> std::io::Result<()> {
        let page = match kind {
            PermissionKind::Microphone if microphone() == Permission::NotAsked => {
                let answered = RcBlock::new(|_| {});
                // SAFETY: as in `microphone`. The block captures nothing.
                unsafe {
                    if let Some(audio) = AVMediaTypeAudio {
                        AVCaptureDevice::requestAccessForMediaType_completionHandler(
                            audio, &answered,
                        );
                    }
                }
                return Ok(());
            }
            PermissionKind::Microphone => "Privacy_Microphone",
            PermissionKind::ComputerSound => "Privacy_AudioCapture",
            PermissionKind::Accessibility => {
                // On older systems, also puts the app on the list, so the user only has to turn
                // it on. On newer ones that would ask for control of every app.
                if target_apps().is_none() {
                    can_observe(&[], true);
                }
                "Privacy_Accessibility"
            }
        };
        super::open(
            "/usr/bin/open",
            &format!("x-apple.systempreferences:com.apple.preference.security?{page}"),
        )
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod system {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::{HSTRING, w};

    use super::{ObservedApp, Permission, PermissionKind, Permissions};

    const MICROPHONE: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";

    pub fn current() -> Permissions {
        // One switch for all apps, and one for apps that are not from the store.
        let switches =
            [MICROPHONE.to_owned(), format!(r"{MICROPHONE}\NonPackaged")].map(|key| consent(&key));
        let microphone = if switches.contains(&Some(false)) {
            Permission::Denied
        } else if switches.contains(&None) {
            Permission::Unknown
        } else {
            Permission::Granted
        };
        Permissions {
            microphone,
            computer_sound: Permission::NotNeeded,
            accessibility: Permission::NotNeeded,
        }
    }

    pub fn can_observe(_apps: &[ObservedApp], _ask: bool) -> bool {
        true
    }

    fn consent(key: &str) -> Option<bool> {
        let mut value = [0u16; 16];
        let mut size = size_of_val(&value) as u32;
        // SAFETY: `value` and `size` outlive the call, and `size` is the buffer's in bytes.
        let result = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                w!("Value"),
                RRF_RT_REG_SZ,
                None,
                Some(value.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        result.ok().ok()?;
        let text = String::from_utf16_lossy(&value);
        Some(text.trim_end_matches('\0') == "Allow")
    }

    pub fn request(kind: PermissionKind) -> std::io::Result<()> {
        match kind {
            PermissionKind::Microphone => {
                super::open("explorer.exe", "ms-settings:privacy-microphone")
            }
            PermissionKind::ComputerSound | PermissionKind::Accessibility => Ok(()),
        }
    }
}

/// `address` is always one of the fixed ones above.
fn open(program: &str, address: &str) -> std::io::Result<()> {
    std::process::Command::new(program)
        .arg(address)
        .status()
        .map(drop)
}
