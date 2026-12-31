//! Device instructions, which for Skydive accompany its built-in macOS key profile.
use crate::options::Mode;
use serde_json::Value;

pub fn profile(_mode: Mode) -> &'static str {
    "macos"
}

pub fn extra_keys(_mode: Mode) -> Option<Value> {
    None
}

pub fn instructions(mode: Mode, skydive: bool) -> String {
    let device = match mode {
        Mode::Linux => {
            "Pond OS Linux desktop running niri. Use Ctrl for application shortcuts and Alt for option. Keys go to the focused application; cmd does not trigger window manager shortcuts. Use hotkey spotlight to open Vicinae, type the application name, and press enter. Check the screen for the resulting window."
        }
        Mode::Sandbox => "Linux desktop.",
    };
    if !skydive {
        return device.to_owned();
    }
    format!(
        "{device} Skydive has no built-in profile for this device, so its general keyboard and app control instructions describe macOS. This device is not a Mac and has no menu bar or Dock. Follow the device instructions here wherever they differ."
    )
}
