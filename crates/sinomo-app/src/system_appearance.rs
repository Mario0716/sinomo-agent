//! The operating system's light or dark preference, for the **System** appearance choice.
//!
//! [`detect`] reads the preference once and [`watch`] reports each later change from a background
//! thread. A platform that cannot answer reports `None`, and the app then keeps its dark default.
//!
//! - Windows reads the per-user "apps use light theme" personalization value and blocks on the
//!   registry's change notification, so a change arrives without polling.
//! - Linux asks the desktop settings portal for `org.freedesktop.appearance` `color-scheme`.
//! - macOS reads the global `AppleInterfaceStyle` default.
//!
//! Linux and macOS have no dependency-free change notification, so they are polled at
//! [`POLL_INTERVAL`].

use std::time::Duration;

/// How often platforms without a change notification are asked again.
#[cfg_attr(windows, allow(dead_code))]
const POLL_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemAppearance {
    Light,
    Dark,
}

/// The current OS preference, or `None` when the platform does not report one.
pub fn detect() -> Option<SystemAppearance> {
    platform::detect()
}

/// Report each change of the OS preference to `on_change` from a background thread, for the life
/// of the process. The first call reports only a value that differs from `initial`.
pub fn watch(
    initial: Option<SystemAppearance>,
    on_change: impl Fn(Option<SystemAppearance>) + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name("sinomo-app-appearance".to_string())
        .spawn(move || {
            let mut last = initial;
            loop {
                let current = detect();
                if current != last {
                    last = current;
                    on_change(current);
                }
                if !platform::wait_for_change() {
                    return;
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "failed to start the system appearance watcher");
    }
}

/// Windows stores `AppsUseLightTheme` as a DWORD: zero means dark.
#[cfg_attr(not(windows), allow(dead_code))]
fn from_apps_use_light_theme(value: u32) -> SystemAppearance {
    if value == 0 {
        SystemAppearance::Dark
    } else {
        SystemAppearance::Light
    }
}

/// The settings portal answers `color-scheme` with a `uint32`: 1 prefers dark, 2 prefers light,
/// and 0 states no preference.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn from_portal_reply(reply: &str) -> Option<SystemAppearance> {
    let mut words = reply.split_whitespace();
    while let Some(word) = words.next() {
        if word == "uint32" {
            return match words.next()?.trim_end_matches(')').parse::<u32>().ok()? {
                1 => Some(SystemAppearance::Dark),
                2 => Some(SystemAppearance::Light),
                _ => None,
            };
        }
    }
    None
}

/// `defaults read -g AppleInterfaceStyle` prints `Dark` in dark mode and fails when the key is
/// unset, which is light mode.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn from_apple_interface_style(succeeded: bool, output: &str) -> SystemAppearance {
    if succeeded && output.trim().eq_ignore_ascii_case("dark") {
        SystemAppearance::Dark
    } else {
        SystemAppearance::Light
    }
}

#[cfg(windows)]
mod platform {
    use super::{SystemAppearance, from_apps_use_light_theme};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET, RRF_RT_REG_DWORD,
        RegCloseKey, RegGetValueW, RegNotifyChangeKeyValue, RegOpenKeyExW,
    };

    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
    const VALUE: &str = "AppsUseLightTheme";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn detect() -> Option<SystemAppearance> {
        let key = wide(KEY);
        let value = wide(VALUE);
        let mut data = 0_u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: the key and value names are NUL-terminated, and `data` and `size` describe one
        // DWORD that outlives the call.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut data).cast(),
                &raw mut size,
            )
        };
        (status == ERROR_SUCCESS).then(|| from_apps_use_light_theme(data))
    }

    /// Block until the personalization key changes. `false` ends the watcher.
    pub(super) fn wait_for_change() -> bool {
        let key = wide(KEY);
        let mut handle: HKEY = std::ptr::null_mut();
        // SAFETY: the key name is NUL-terminated and `handle` receives the opened key.
        let opened = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                0,
                KEY_NOTIFY,
                &raw mut handle,
            )
        };
        if opened != ERROR_SUCCESS {
            return false;
        }
        // SAFETY: `handle` is the open key from above; a null event with a synchronous wait
        // blocks this thread until a value under the key changes.
        let status = unsafe {
            RegNotifyChangeKeyValue(
                handle,
                0,
                REG_NOTIFY_CHANGE_LAST_SET,
                std::ptr::null_mut(),
                0,
            )
        };
        // SAFETY: `handle` is open and is not used again.
        unsafe { RegCloseKey(handle) };
        status == ERROR_SUCCESS
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{POLL_INTERVAL, SystemAppearance, from_portal_reply};
    use std::process::{Command, Stdio};

    pub(super) fn detect() -> Option<SystemAppearance> {
        let output = Command::new("dbus-send")
            .args([
                "--session",
                "--print-reply=literal",
                "--reply-timeout=1000",
                "--dest=org.freedesktop.portal.Desktop",
                "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.Settings.Read",
                "string:org.freedesktop.appearance",
                "string:color-scheme",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        from_portal_reply(&String::from_utf8_lossy(&output.stdout))
    }

    pub(super) fn wait_for_change() -> bool {
        std::thread::sleep(POLL_INTERVAL);
        true
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{POLL_INTERVAL, SystemAppearance, from_apple_interface_style};
    use std::process::{Command, Stdio};

    pub(super) fn detect() -> Option<SystemAppearance> {
        let output = Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        Some(from_apple_interface_style(
            output.status.success(),
            &String::from_utf8_lossy(&output.stdout),
        ))
    }

    pub(super) fn wait_for_change() -> bool {
        std::thread::sleep(POLL_INTERVAL);
        true
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    use super::SystemAppearance;

    pub(super) fn detect() -> Option<SystemAppearance> {
        None
    }

    pub(super) fn wait_for_change() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_light_theme_flag_maps_zero_to_dark() {
        assert_eq!(from_apps_use_light_theme(0), SystemAppearance::Dark);
        assert_eq!(from_apps_use_light_theme(1), SystemAppearance::Light);
    }

    #[test]
    fn portal_reply_maps_the_color_scheme_number() {
        assert_eq!(
            from_portal_reply("   variant       variant          uint32 1\n"),
            Some(SystemAppearance::Dark)
        );
        assert_eq!(
            from_portal_reply("variant variant uint32 2"),
            Some(SystemAppearance::Light)
        );
        assert_eq!(from_portal_reply("variant variant uint32 0"), None);
        assert_eq!(from_portal_reply("Error org.freedesktop.DBus.Error"), None);
    }

    #[test]
    fn apple_interface_style_is_dark_only_when_reported() {
        assert_eq!(
            from_apple_interface_style(true, "Dark\n"),
            SystemAppearance::Dark
        );
        assert_eq!(
            from_apple_interface_style(false, ""),
            SystemAppearance::Light
        );
    }

    #[test]
    fn detection_answers_on_this_platform() {
        // The answer depends on the machine; Windows always has the personalization value.
        let appearance = detect();
        if cfg!(windows) {
            assert!(appearance.is_some());
        }
    }
}
