//! Local audio outputs (Mac speakers, wired headphones, AirPods and other
//! Bluetooth/USB devices).
//!
//! Muzak doesn't route audio itself. Picking an output switches the macOS
//! system default output device, and everything Muzak plays (the WebKit
//! YouTube player and the Spotify pipeline) follows the system default. AirPlay
//! speakers are chosen in Control Center like any other app; when one is the
//! current default it is listed so the UI can show where audio is going, but
//! Muzak does not control it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(target_os = "macos")]
use coreaudio::{
    AudioObject, DEVICE_IS_HIDDEN, DEVICE_NAME, DEVICE_OUTPUT_DATA_SOURCE,
    DEVICE_OUTPUT_STREAM_CONFIGURATION, DEVICE_TRANSPORT_TYPE, DEVICE_UID, MissingElement,
    SYSTEM_DEFAULT_OUTPUT, SYSTEM_DEFAULT_SYSTEM_OUTPUT, SYSTEM_DEVICES, Scope, System,
};

#[cfg(target_os = "macos")]
use super::route_monitor::{DATA_SOURCE_HEADPHONES, DATA_SOURCE_LINE_OUT, DATA_SOURCE_SPDIF};
use super::route_monitor::{
    TRANSPORT_AIRPLAY, TRANSPORT_BLUETOOTH, TRANSPORT_BLUETOOTH_LE, TRANSPORT_BUILT_IN,
};
use crate::models::{AudioOutputDevice, AudioOutputKind, AudioOutputsSnapshot};

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(target_os = "macos")]
fn infer_built_in_data_source_from_uid(uid: &str) -> Option<u32> {
    let lower = uid.to_ascii_lowercase();
    if lower.contains("headphone") {
        Some(DATA_SOURCE_HEADPHONES)
    } else if lower.contains("lineout") || lower.contains("line_out") || lower.contains("line-out")
    {
        Some(DATA_SOURCE_LINE_OUT)
    } else if lower.contains("spdif") || lower.contains("digital") {
        Some(DATA_SOURCE_SPDIF)
    } else {
        None
    }
}

/// Devices that should never be offered as a selectable output: hidden
/// devices, aggregates, and AirPlay (picked in Control Center instead).
pub fn should_exclude_local_device(
    uid: &str,
    name: &str,
    transport_type: u32,
    is_hidden: bool,
) -> bool {
    if is_hidden {
        return true;
    }
    if uid.starts_with("coreaudio.aggregate.")
        || uid.starts_with("muzak.aggregate.")
        || name.contains("Muzak Multi-Output")
    {
        return true;
    }
    transport_type == TRANSPORT_AIRPLAY
}

pub fn classify_local_output_kind(
    transport_type: u32,
    data_source: Option<u32>,
    name: &str,
) -> AudioOutputKind {
    let lower = name.to_ascii_lowercase();
    if lower.contains("airpods") {
        return AudioOutputKind::AirPods;
    }
    if matches!(transport_type, TRANSPORT_BLUETOOTH | TRANSPORT_BLUETOOTH_LE) {
        return AudioOutputKind::Bluetooth;
    }
    if transport_type == TRANSPORT_BUILT_IN {
        let is_wired_external = matches!(
            data_source,
            Some(
                super::route_monitor::DATA_SOURCE_HEADPHONES
                    | super::route_monitor::DATA_SOURCE_LINE_OUT
                    | super::route_monitor::DATA_SOURCE_SPDIF
            )
        ) || lower.contains("headphone")
            || lower.contains("earphone")
            || lower.contains("headset")
            || lower.contains("line out")
            || lower.contains("optical")
            || lower.contains("digital out");
        if is_wired_external {
            return AudioOutputKind::External;
        }
        return AudioOutputKind::BuiltIn;
    }
    AudioOutputKind::External
}

pub fn sort_outputs(devices: &mut [AudioOutputDevice]) {
    devices.sort_by(|a, b| {
        let kind_rank = |k: AudioOutputKind| match k {
            AudioOutputKind::AirPods => 0u8,
            AudioOutputKind::Bluetooth => 1u8,
            AudioOutputKind::BuiltIn => 2u8,
            AudioOutputKind::External => 3u8,
            AudioOutputKind::AirPlay => 4u8,
        };
        kind_rank(a.kind)
            .cmp(&kind_rank(b.kind))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Every output device CoreAudio knows about: local devices plus, when the
/// system default is an AirPlay device, that device (display only).
/// `is_active`/`is_default` mark the current system default.
#[cfg(target_os = "macos")]
pub fn enumerate_outputs() -> Vec<AudioOutputDevice> {
    let system = AudioObject::<System>::default();
    let default_device_id = system
        .get_property(SYSTEM_DEFAULT_OUTPUT)
        .ok()
        .filter(|&id| id != 0);
    let Ok(devices) = system.devices_with_scope(Scope::Output) else {
        return Vec::new();
    };

    let mut outputs = Vec::with_capacity(devices.len());
    for device in devices {
        let Ok(raw_uid) = device.get_property(DEVICE_UID) else {
            continue;
        };
        let uid = raw_uid.trim().to_string();
        if uid.is_empty() {
            continue;
        }
        let name = device
            .get_property(DEVICE_NAME)
            .ok()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| uid.clone());
        let transport_type = device
            .get_property(DEVICE_TRANSPORT_TYPE)
            .map(u32::from)
            .unwrap_or(0);
        let is_hidden = device.get_property(DEVICE_IS_HIDDEN).unwrap_or(false);
        let is_default = default_device_id == Some(device.id());

        if transport_type == TRANSPORT_AIRPLAY {
            // Only the AirPlay device macOS is currently playing to is shown.
            if is_default && !is_hidden {
                outputs.push(AudioOutputDevice {
                    id: format!("airplay:{uid}"),
                    name,
                    kind: AudioOutputKind::AirPlay,
                    is_active: true,
                    is_default: true,
                    device_uid: Some(uid),
                });
            }
            continue;
        }
        if should_exclude_local_device(&uid, &name, transport_type, is_hidden) {
            continue;
        }

        let total_output_channels: u32 = device
            .get_property(DEVICE_OUTPUT_STREAM_CONFIGURATION)
            .map(|buffers| buffers.into_iter().sum())
            .unwrap_or(0);
        if total_output_channels == 0 {
            continue;
        }

        let data_source = if transport_type == TRANSPORT_BUILT_IN {
            device
                .get_property(DEVICE_OUTPUT_DATA_SOURCE.for_element(0))
                .ok()
                .or_else(|| infer_built_in_data_source_from_uid(&uid))
        } else {
            None
        };

        let kind = classify_local_output_kind(transport_type, data_source, &name);
        outputs.push(AudioOutputDevice {
            id: format!("local:{uid}"),
            name,
            kind,
            is_active: is_default,
            is_default,
            device_uid: Some(uid),
        });
    }

    sort_outputs(&mut outputs);
    outputs
}

#[cfg(not(target_os = "macos"))]
pub fn enumerate_outputs() -> Vec<AudioOutputDevice> {
    Vec::new()
}

/// Finds the output a user meant by `selector`: an id from `list_outputs`, a
/// CoreAudio UID, or a case-insensitive name (exact match first, then a
/// unique substring match).
pub fn find_output<'a>(
    devices: &'a [AudioOutputDevice],
    selector: &str,
) -> Result<&'a AudioOutputDevice, String> {
    let needle = selector.trim();
    if needle.is_empty() {
        return Err("Output selector must not be empty.".to_string());
    }
    if let Some(dev) = devices.iter().find(|d| {
        d.id == needle || d.device_uid.as_deref() == Some(needle)
    }) {
        return Ok(dev);
    }
    let lower = needle.to_lowercase();
    if let Some(dev) = devices.iter().find(|d| d.name.to_lowercase() == lower) {
        return Ok(dev);
    }
    let partial: Vec<&AudioOutputDevice> = devices
        .iter()
        .filter(|d| d.name.to_lowercase().contains(&lower))
        .collect();
    match partial.as_slice() {
        [one] => Ok(one),
        [] => Err(format!(
            "No output matches '{needle}'. Available: {}.",
            devices
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
        many => Err(format!(
            "'{needle}' matches several outputs: {}.",
            many.iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Makes the device with CoreAudio `uid` the macOS default output. If system
/// sounds were following the old default (the usual "Play sound effects
/// through: Selected sound output device" setup) they are moved along too.
#[cfg(target_os = "macos")]
pub fn set_system_default_output(uid: &str) -> Result<(), String> {
    let system = AudioObject::<System>::default();
    let devices = system
        .devices_with_scope(Scope::Output)
        .map_err(|e| format!("could not list audio devices: {e:?}"))?;
    let target = devices
        .into_iter()
        .find(|d| d.get_property(DEVICE_UID).is_ok_and(|u| u.trim() == uid))
        .ok_or_else(|| format!("audio device {uid} is no longer connected"))?;
    let target_id = target.id();

    let previous_default = system.get_property(SYSTEM_DEFAULT_OUTPUT).ok();
    if previous_default == Some(target_id) {
        return Ok(());
    }
    let previous_system = system.get_property(SYSTEM_DEFAULT_SYSTEM_OUTPUT).ok();
    system
        .set_property(SYSTEM_DEFAULT_OUTPUT, target_id)
        .map_err(|e| format!("could not switch output: {e:?}"))?;
    if previous_system.is_some() && previous_system == previous_default {
        let _ = system.set_property(SYSTEM_DEFAULT_SYSTEM_OUTPUT, target_id);
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn set_system_default_output(_uid: &str) -> Result<(), String> {
    Err("Choosing an audio output is only supported on macOS.".to_string())
}

/// CoreAudio property listeners; dropping them unregisters.
type Listeners = Vec<Box<dyn std::any::Any + Send + Sync>>;

/// Keeps a cached list of outputs, re-enumerated lazily after CoreAudio
/// reports a device being added/removed or the default output changing.
pub struct OutputWatcher {
    is_dirty: Arc<AtomicBool>,
    is_listening: bool,
    cached: Mutex<AudioOutputsSnapshot>,
    _listeners: Mutex<Option<Listeners>>,
}

impl OutputWatcher {
    pub fn start<F>(on_change: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let is_dirty = Arc::new(AtomicBool::new(true));
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(on_change);

        let mut listeners: Listeners = Vec::new();
        #[cfg(target_os = "macos")]
        {
            let system = AudioObject::<System>::default();
            let (flag, cb) = (Arc::clone(&is_dirty), Arc::clone(&on_change));
            match system.add_listener_with(SYSTEM_DEVICES, move |_res| {
                flag.store(true, Ordering::Release);
                cb();
            }) {
                Ok(l) => listeners.push(Box::new(l)),
                Err(e) => eprintln!("audio outputs: device-list listener failed: {e:?}"),
            }
            let (flag, cb) = (Arc::clone(&is_dirty), Arc::clone(&on_change));
            match system.add_listener_with(SYSTEM_DEFAULT_OUTPUT, move |_res| {
                flag.store(true, Ordering::Release);
                cb();
            }) {
                Ok(l) => listeners.push(Box::new(l)),
                Err(e) => eprintln!("audio outputs: default-output listener failed: {e:?}"),
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = on_change;

        // Without both listeners changes would go unnoticed, so re-enumerate on
        // every snapshot instead.
        let is_listening = cfg!(target_os = "macos") && listeners.len() == 2;
        if cfg!(target_os = "macos") && !is_listening {
            eprintln!("audio outputs: change notifications unavailable; rescanning on demand");
        }

        Self {
            is_dirty,
            is_listening,
            cached: Mutex::new(AudioOutputsSnapshot::default()),
            _listeners: Mutex::new(Some(listeners)),
        }
    }

    pub fn mark_dirty(&self) {
        self.is_dirty.store(true, Ordering::Release);
    }

    pub fn snapshot(&self) -> AudioOutputsSnapshot {
        let mut cached = lock_unpoison(&self.cached);
        if self.is_dirty.swap(false, Ordering::AcqRel) || !self.is_listening {
            cached.devices = enumerate_outputs();
        }
        cached.clone()
    }

    pub fn set_last_error(&self, err: Option<String>) {
        lock_unpoison(&self.cached).last_error = err;
    }

    pub fn shutdown(&self) {
        lock_unpoison(&self._listeners).take();
    }
}

impl Drop for OutputWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::super::route_monitor::{
        DATA_SOURCE_HEADPHONES, DATA_SOURCE_INTERNAL_SPEAKER, DATA_SOURCE_LINE_OUT,
        DATA_SOURCE_SPDIF, TRANSPORT_USB,
    };
    use super::*;

    fn dev(id: &str, name: &str, kind: AudioOutputKind) -> AudioOutputDevice {
        AudioOutputDevice {
            id: id.to_string(),
            name: name.to_string(),
            kind,
            is_active: false,
            is_default: false,
            device_uid: Some(id.trim_start_matches("local:").to_string()),
        }
    }

    #[test]
    fn output_watcher_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<OutputWatcher>();
    }

    #[test]
    fn sort_puts_headphones_first_and_airplay_last() {
        let mut devices = vec![
            dev("airplay:x", "Bookcase", AudioOutputKind::AirPlay),
            dev("local:spk", "MacBook Pro Speakers", AudioOutputKind::BuiltIn),
            dev("local:pods", "AirPods Pro", AudioOutputKind::AirPods),
            dev("local:dac", "USB DAC", AudioOutputKind::External),
        ];
        sort_outputs(&mut devices);
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            ["AirPods Pro", "MacBook Pro Speakers", "USB DAC", "Bookcase"]
        );
    }

    #[test]
    fn find_output_matches_id_uid_and_names() {
        let devices = vec![
            dev("local:BuiltInSpeakerDevice", "MacBook Pro Speakers", AudioOutputKind::BuiltIn),
            dev("local:20-52-1D:output", "Chase’s AirPods Pro", AudioOutputKind::AirPods),
        ];
        assert_eq!(find_output(&devices, "local:BuiltInSpeakerDevice").unwrap().kind, AudioOutputKind::BuiltIn);
        assert_eq!(find_output(&devices, "20-52-1D:output").unwrap().kind, AudioOutputKind::AirPods);
        assert_eq!(find_output(&devices, "macbook pro speakers").unwrap().kind, AudioOutputKind::BuiltIn);
        assert_eq!(find_output(&devices, "airpods").unwrap().kind, AudioOutputKind::AirPods);
        assert!(find_output(&devices, "HomePod").unwrap_err().contains("No output matches"));
        assert!(find_output(&devices, "o").unwrap_err().contains("several"));
        assert!(find_output(&devices, "  ").is_err());
    }

    #[test]
    fn classify_local_output_kind_covers_all_device_types() {
        assert_eq!(
            classify_local_output_kind(
                TRANSPORT_BUILT_IN,
                Some(DATA_SOURCE_INTERNAL_SPEAKER),
                "MacBook Pro Speakers",
            ),
            AudioOutputKind::BuiltIn
        );
        assert_eq!(
            classify_local_output_kind(TRANSPORT_BUILT_IN, None, "MacBook Pro Speakers"),
            AudioOutputKind::BuiltIn
        );
        assert_eq!(
            classify_local_output_kind(TRANSPORT_BLUETOOTH, None, "Alex’s AirPods Pro"),
            AudioOutputKind::AirPods
        );
        assert_eq!(
            classify_local_output_kind(TRANSPORT_BLUETOOTH_LE, None, "AirPods Max"),
            AudioOutputKind::AirPods
        );
        assert_eq!(
            classify_local_output_kind(TRANSPORT_BLUETOOTH, None, "Sony WH-1000XM5"),
            AudioOutputKind::Bluetooth
        );
        assert_eq!(
            classify_local_output_kind(TRANSPORT_BLUETOOTH_LE, None, "Bose QC Ultra"),
            AudioOutputKind::Bluetooth
        );
        assert_eq!(
            classify_local_output_kind(TRANSPORT_USB, None, "Schiit Modi USB DAC"),
            AudioOutputKind::External
        );
        assert_eq!(
            classify_local_output_kind(
                TRANSPORT_BUILT_IN,
                Some(DATA_SOURCE_HEADPHONES),
                "External Headphones",
            ),
            AudioOutputKind::External
        );
        assert_eq!(
            classify_local_output_kind(
                TRANSPORT_BUILT_IN,
                Some(DATA_SOURCE_LINE_OUT),
                "Built-in Output",
            ),
            AudioOutputKind::External
        );
        assert_eq!(
            classify_local_output_kind(
                TRANSPORT_BUILT_IN,
                Some(DATA_SOURCE_SPDIF),
                "Built-in Output",
            ),
            AudioOutputKind::External
        );
        assert_eq!(
            classify_local_output_kind(TRANSPORT_BUILT_IN, None, "External Headphones"),
            AudioOutputKind::External
        );
    }

    #[test]
    fn should_exclude_local_device_filters_hidden_aggregates_and_airplay_pseudo_device() {
        assert!(should_exclude_local_device(
            "BuiltInSpeakerDevice",
            "MacBook Pro Speakers",
            TRANSPORT_BUILT_IN,
            true,
        ));
        assert!(should_exclude_local_device(
            "coreaudio.aggregate.1234",
            "Aggregate Device",
            TRANSPORT_BUILT_IN,
            false,
        ));
        assert!(should_exclude_local_device(
            "muzak.aggregate.multi",
            "Custom Output",
            TRANSPORT_BUILT_IN,
            false,
        ));
        assert!(should_exclude_local_device(
            "some-uid",
            "Muzak Multi-Output",
            TRANSPORT_BUILT_IN,
            false,
        ));
        assert!(should_exclude_local_device(
            "AirPlay",
            "AirPlay",
            TRANSPORT_AIRPLAY,
            false,
        ));
        assert!(!should_exclude_local_device(
            "BuiltInSpeakerDevice",
            "MacBook Pro Speakers",
            TRANSPORT_BUILT_IN,
            false,
        ));
        assert!(!should_exclude_local_device(
            "78-2B-64-AA-BB-CC:output",
            "AirPods Pro",
            TRANSPORT_BLUETOOTH,
            false,
        ));
    }
}
