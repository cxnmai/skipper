//! PipeWire audio input/output device enumeration and fallback resolution.
use std::collections::{HashMap, HashSet};

use anyhow::{Result, ensure};

pub const DEFAULT_DEVICE_VALUE: &str = "default";
const MAX_DEVICE_NAME_LEN: usize = 512;

/// An enumerated microphone (input) or speaker (output) device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    /// Stable identifier passed to `pacat --device=<id>`.
    pub id: String,
    /// Human-friendly display label for UI dropdowns.
    pub label: String,
    /// True when this device is currently reported as the system default.
    pub is_default: bool,
}

/// Snapshot of available microphones and speakers on the local host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioDeviceList {
    pub inputs: Vec<AudioDevice>,
    pub outputs: Vec<AudioDevice>,
    pub warning: Option<String>,
}

/// Outcome of resolving a configured device name against currently available devices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedDevice {
    /// No custom device requested; use system default.
    SystemDefault,
    /// Use this specific device ID/name.
    Selected(String),
    /// The saved device was not found among currently available devices;
    /// callers should log a notice and fall back to the system default.
    FallbackToDefault { requested: String },
}

impl ResolvedDevice {
    pub fn device_arg(&self) -> Option<&str> {
        match self {
            Self::Selected(id) => Some(id.as_str()),
            Self::SystemDefault | Self::FallbackToDefault { .. } => None,
        }
    }
}

/// Normalize a configured or CLI device name.
/// Empty strings and `"default"` (case-insensitive) map to `None` (system default).
pub fn normalize_device_name(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(DEFAULT_DEVICE_VALUE) {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Validate that a device name is single-line printable text of reasonable length.
pub fn validate_device_name(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    ensure!(
        trimmed.len() <= MAX_DEVICE_NAME_LEN && !trimmed.chars().any(char::is_control),
        "Audio device names must be single-line text up to {MAX_DEVICE_NAME_LEN} characters"
    );
    Ok(())
}

/// Resolve a requested device name against an optional list of available devices.
///
/// - `None`, empty, or `"default"` resolves to [`ResolvedDevice::SystemDefault`].
/// - If `available` is `Some`, matches by exact `id` first and then by `label`;
///   if the saved device is missing (e.g. unplugged), returns
///   [`ResolvedDevice::FallbackToDefault`].
/// - If `available` is `None` (enumeration unavailable), passes the requested
///   name through as [`ResolvedDevice::Selected`].
pub fn resolve_device(
    requested: Option<&str>,
    available: Option<&[AudioDevice]>,
) -> ResolvedDevice {
    let Some(name) = normalize_device_name(requested) else {
        return ResolvedDevice::SystemDefault;
    };
    let Some(devices) = available else {
        return ResolvedDevice::Selected(name);
    };
    if let Some(found) = devices
        .iter()
        .find(|d| d.id == name)
        .or_else(|| devices.iter().find(|d| d.label == name))
    {
        ResolvedDevice::Selected(found.id.clone())
    } else {
        ResolvedDevice::FallbackToDefault { requested: name }
    }
}

/// Format the current dropdown label and indicate whether the saved device is missing.
pub fn selection_display(selected: Option<&str>, devices: &[AudioDevice]) -> (String, bool) {
    let Some(name) = normalize_device_name(selected) else {
        return ("System default".to_owned(), false);
    };
    if let Some(found) = devices
        .iter()
        .find(|d| d.id == name)
        .or_else(|| devices.iter().find(|d| d.label == name))
    {
        (found.label.clone(), false)
    } else {
        (format!("{name} (unavailable)"), true)
    }
}

/// Parse `pactl list short sources` or `pactl list short sinks` output into device IDs.
/// When `filter_monitors` is true, `.monitor` sources are excluded from the microphone list.
pub fn parse_pactl_short(stdout: &str, filter_monitors: bool) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut devices = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let name = if line.contains('\t') {
            line.split('\t').nth(1)
        } else {
            trimmed.split_whitespace().nth(1)
        }
        .map(str::trim)
        .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        if filter_monitors && is_monitor_source(name) {
            continue;
        }
        if seen.insert(name.to_owned()) {
            devices.push(name.to_owned());
        }
    }
    devices
}

fn is_monitor_source(name: &str) -> bool {
    name.len() >= ".monitor".len()
        && name[name.len() - ".monitor".len()..].eq_ignore_ascii_case(".monitor")
}

/// Parse `LC_ALL=C pactl list sources` or `pactl list sinks` output to map `Name` -> `Description`.
pub fn parse_pactl_descriptions(stdout: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut current_name: Option<String> = None;
    let mut current_desc: Option<String> = None;

    let flush = |name: &mut Option<String>,
                 desc: &mut Option<String>,
                 out: &mut HashMap<String, String>| {
        if let (Some(n), Some(d)) = (name.take(), desc.take())
            && !n.is_empty()
            && !d.is_empty()
        {
            out.insert(n, d);
        } else {
            *name = None;
            *desc = None;
        }
    };

    for line in stdout.lines() {
        if line.starts_with("Source #") || line.starts_with("Sink #") {
            flush(&mut current_name, &mut current_desc, &mut map);
            continue;
        }
        let trimmed = line.trim_start();
        if current_name.is_none()
            && let Some(rest) = trimmed.strip_prefix("Name:")
        {
            let value = rest.trim();
            if !value.is_empty() {
                current_name = Some(value.to_owned());
            }
        } else if current_desc.is_none()
            && let Some(rest) = trimmed.strip_prefix("Description:")
        {
            let value = rest.trim();
            if !value.is_empty() {
                current_desc = Some(value.to_owned());
            }
        }
    }
    flush(&mut current_name, &mut current_desc, &mut map);
    map
}

/// Combine `pactl` outputs into a structured list of [`AudioDevice`] entries.
pub fn build_linux_device_list(
    short_stdout: &str,
    long_stdout: Option<&str>,
    default_name: Option<&str>,
    filter_monitors: bool,
) -> Vec<AudioDevice> {
    let ids = parse_pactl_short(short_stdout, filter_monitors);
    let descriptions = long_stdout
        .map(parse_pactl_descriptions)
        .unwrap_or_default();
    let default_id = default_name.map(str::trim).filter(|s| !s.is_empty());

    ids.into_iter()
        .map(|id| {
            let label = descriptions.get(&id).cloned().unwrap_or_else(|| id.clone());
            let is_default = default_id == Some(id.as_str());
            AudioDevice {
                id,
                label,
                is_default,
            }
        })
        .collect()
}

/// Enumerate available microphones and speakers on the current platform.
/// Never fails hard: missing system tools or unavailable audio daemons return an
/// empty list with an explanatory `warning`.
pub fn enumerate_devices() -> AudioDeviceList {
    enumerate_linux_devices()
}

fn run_pactl(args: &[&str]) -> std::io::Result<std::process::Output> {
    use std::process::{Command, Stdio};

    Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
}

fn pactl_stdout(args: &[&str]) -> Option<String> {
    let output = run_pactl(args).ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn enumerate_linux_devices() -> AudioDeviceList {
    if crate::options::executable("pactl").is_none() {
        return AudioDeviceList {
            inputs: Vec::new(),
            outputs: Vec::new(),
            warning: Some("pactl was not found on PATH — using system default devices.".into()),
        };
    }

    let short_sources = pactl_stdout(&["list", "short", "sources"]);
    let short_sinks = pactl_stdout(&["list", "short", "sinks"]);
    if short_sources.is_none() && short_sinks.is_none() {
        return AudioDeviceList {
            inputs: Vec::new(),
            outputs: Vec::new(),
            warning: Some(
                "Could not query audio devices via pactl — using system default devices.".into(),
            ),
        };
    }

    let long_sources = pactl_stdout(&["list", "sources"]);
    let long_sinks = pactl_stdout(&["list", "sinks"]);
    let default_source = pactl_stdout(&["get-default-source"]);
    let default_sink = pactl_stdout(&["get-default-sink"]);

    let inputs = short_sources
        .as_deref()
        .map(|short| {
            build_linux_device_list(
                short,
                long_sources.as_deref(),
                default_source.as_deref(),
                true,
            )
        })
        .unwrap_or_default();
    let outputs = short_sinks
        .as_deref()
        .map(|short| {
            build_linux_device_list(short, long_sinks.as_deref(), default_sink.as_deref(), false)
        })
        .unwrap_or_default();

    AudioDeviceList {
        inputs,
        outputs,
        warning: None,
    }
}

/// Resolve a requested Linux microphone against `pactl list short sources` (excluding `.monitor`).
/// Returns immediately without running `pactl` when `requested` is `None` / `"default"`.

pub fn resolve_linux_input_device(requested: Option<&str>) -> ResolvedDevice {
    if normalize_device_name(requested).is_none() {
        return ResolvedDevice::SystemDefault;
    }
    let available = pactl_stdout(&["list", "short", "sources"])
        .map(|short| build_linux_device_list(&short, None, None, true));
    resolve_device(requested, available.as_deref())
}

/// Resolve a requested Linux speaker against `pactl list short sinks`.
/// Returns immediately without running `pactl` when `requested` is `None` / `"default"`.

pub fn resolve_linux_output_device(requested: Option<&str>) -> ResolvedDevice {
    if normalize_device_name(requested).is_none() {
        return ResolvedDevice::SystemDefault;
    }
    let available = pactl_stdout(&["list", "short", "sinks"])
        .map(|short| build_linux_device_list(&short, None, None, false));
    resolve_device(requested, available.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_device_name_treats_blank_and_default_as_system_default() {
        assert_eq!(normalize_device_name(None), None);
        assert_eq!(normalize_device_name(Some("")), None);
        assert_eq!(normalize_device_name(Some("   ")), None);
        assert_eq!(normalize_device_name(Some("default")), None);
        assert_eq!(normalize_device_name(Some("DEFAULT")), None);
        assert_eq!(normalize_device_name(Some("  Default  ")), None);
        assert_eq!(
            normalize_device_name(Some("  alsa_input.usb-Mic  ")),
            Some("alsa_input.usb-Mic".to_owned())
        );
    }

    #[test]
    fn validate_device_name_rejects_control_chars_and_oversized_strings() {
        assert!(validate_device_name("alsa_input.pci-0000_00_1f.3.analog-stereo").is_ok());
        assert!(validate_device_name("Microphone (Blue Yeti USB)").is_ok());
        assert!(validate_device_name("default").is_ok());
        assert!(validate_device_name("bad\nname").is_err());
        assert!(validate_device_name("bad\0name").is_err());
        assert!(validate_device_name(&"a".repeat(MAX_DEVICE_NAME_LEN + 1)).is_err());
    }

    #[test]
    fn parse_pactl_short_filters_monitor_sources_and_deduplicates() {
        let short_sources = "\
68\talsa_output.pci-0000_00_1f.3.iec958-stereo.monitor\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED
69\talsa_input.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tRUNNING
70\talsa_output.hdmi-stereo.MONITOR\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED
71\talsa_input.usb-Blue_Yeti-00.mono-fallback\tPipeWire\ts16le 1ch 48000Hz\tIDLE
72\talsa_input.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tRUNNING

";
        let mics = parse_pactl_short(short_sources, true);
        assert_eq!(
            mics,
            vec![
                "alsa_input.pci-0000_00_1f.3.analog-stereo",
                "alsa_input.usb-Blue_Yeti-00.mono-fallback",
            ]
        );

        let all_sources = parse_pactl_short(short_sources, false);
        assert_eq!(all_sources.len(), 4);
    }

    #[test]
    fn build_linux_device_list_combines_descriptions_and_default_marker() {
        let short_sinks = "\
68\talsa_output.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tRUNNING
267\talsa_output.pci-0000_01_00.1.hdmi-stereo\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED
";
        let long_sinks = "\
Sink #68
\tState: RUNNING
\tName: alsa_output.pci-0000_00_1f.3.analog-stereo
\tDescription: Built-in Audio Analog Stereo
\tProperties:
\t\tnode.name = \"alsa_output.pci-0000_00_1f.3.analog-stereo\"
Sink #267
\tState: SUSPENDED
\tName: alsa_output.pci-0000_01_00.1.hdmi-stereo
\tDescription: Graphics Card Digital Stereo (HDMI)
";
        let devices = build_linux_device_list(
            short_sinks,
            Some(long_sinks),
            Some("alsa_output.pci-0000_01_00.1.hdmi-stereo\n"),
            false,
        );
        assert_eq!(
            devices,
            vec![
                AudioDevice {
                    id: "alsa_output.pci-0000_00_1f.3.analog-stereo".into(),
                    label: "Built-in Audio Analog Stereo".into(),
                    is_default: false,
                },
                AudioDevice {
                    id: "alsa_output.pci-0000_01_00.1.hdmi-stereo".into(),
                    label: "Graphics Card Digital Stereo (HDMI)".into(),
                    is_default: true,
                },
            ]
        );
    }

    #[test]
    fn resolve_device_falls_back_to_default_when_saved_device_is_unplugged() {
        let available = vec![
            AudioDevice {
                id: "alsa_input.builtin".into(),
                label: "Built-in Mic".into(),
                is_default: true,
            },
            AudioDevice {
                id: "alsa_input.usb".into(),
                label: "Blue Yeti".into(),
                is_default: false,
            },
        ];

        assert_eq!(
            resolve_device(None, Some(&available)),
            ResolvedDevice::SystemDefault
        );
        assert_eq!(
            resolve_device(Some("default"), Some(&available)),
            ResolvedDevice::SystemDefault
        );
        assert_eq!(
            resolve_device(Some("alsa_input.usb"), Some(&available)),
            ResolvedDevice::Selected("alsa_input.usb".into())
        );
        assert_eq!(
            resolve_device(Some("Blue Yeti"), Some(&available)),
            ResolvedDevice::Selected("alsa_input.usb".into())
        );

        let missing = resolve_device(Some("alsa_input.unplugged_headset"), Some(&available));
        assert_eq!(
            missing,
            ResolvedDevice::FallbackToDefault {
                requested: "alsa_input.unplugged_headset".into()
            }
        );
        assert_eq!(missing.device_arg(), None);

        // When enumeration is unavailable (e.g. pactl missing), pass through configured name.
        assert_eq!(
            resolve_device(Some("alsa_input.custom"), None),
            ResolvedDevice::Selected("alsa_input.custom".into())
        );
    }

    #[test]
    fn selection_display_reports_label_or_unavailable_notice() {
        let available = vec![AudioDevice {
            id: "alsa_input.usb".into(),
            label: "Blue Yeti".into(),
            is_default: false,
        }];
        assert_eq!(
            selection_display(None, &available),
            ("System default".into(), false)
        );
        assert_eq!(
            selection_display(Some("default"), &available),
            ("System default".into(), false)
        );
        assert_eq!(
            selection_display(Some("alsa_input.usb"), &available),
            ("Blue Yeti".into(), false)
        );
        assert_eq!(
            selection_display(Some("alsa_input.gone"), &available),
            ("alsa_input.gone (unavailable)".into(), true)
        );
    }
}
