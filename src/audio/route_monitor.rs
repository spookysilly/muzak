#![allow(dead_code)]

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::sync::{Arc, mpsc};
#[cfg(target_os = "macos")]
use std::thread;

#[cfg(target_os = "macos")]
use coreaudio::{
    AudioObject, CallbackListener, DEVICE_NAME, DEVICE_OUTPUT_DATA_SOURCE, DEVICE_TRANSPORT_TYPE,
    DEVICE_UID, Device, MissingElement, ReadWrite, SYSTEM_DEFAULT_OUTPUT, System,
};

pub const TRANSPORT_BUILT_IN: u32 = u32::from_be_bytes(*b"bltn");
pub const TRANSPORT_BLUETOOTH: u32 = u32::from_be_bytes(*b"blue");
pub const TRANSPORT_BLUETOOTH_LE: u32 = u32::from_be_bytes(*b"blea");
pub const TRANSPORT_AIRPLAY: u32 = u32::from_be_bytes(*b"airp");
pub const TRANSPORT_USB: u32 = u32::from_be_bytes(*b"usb ");
pub const DATA_SOURCE_INTERNAL_SPEAKER: u32 = u32::from_be_bytes(*b"ispk");
pub const DATA_SOURCE_HEADPHONES: u32 = u32::from_be_bytes(*b"hdpn");
pub const DATA_SOURCE_LINE_OUT: u32 = u32::from_be_bytes(*b"line");
pub const DATA_SOURCE_SPDIF: u32 = u32::from_be_bytes(*b"spdf");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputRouteKind {
    BuiltInSpeakers,
    ExternalOrHeadphones,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputRouteInfo {
    pub device_id: u32,
    pub name: String,
    pub transport_type: u32,
    pub data_source: Option<u32>,
    pub kind: OutputRouteKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteChangeEvent {
    pub previous: OutputRouteInfo,
    pub current: OutputRouteInfo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteTransitionAction {
    AutoPause {
        previous_device: String,
        new_device: String,
    },
    Continue,
    NoOp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceLostRecoveryAction {
    PauseForSpeakerFallback { previous_device: String },
    RetryReopen,
}

pub fn is_airplay_transport(transport_type: u32) -> bool {
    transport_type == TRANSPORT_AIRPLAY
}

#[cfg(target_os = "macos")]
pub fn is_default_output_airplay() -> bool {
    let system = AudioObject::<System>::default();
    let Ok(device_id) = system.get_property(SYSTEM_DEFAULT_OUTPUT) else {
        return false;
    };
    if device_id == 0 {
        return false;
    }
    let device = AudioObject::<Device>::from(device_id);
    let Ok(transport) = device.get_property(DEVICE_TRANSPORT_TYPE) else {
        return false;
    };
    is_airplay_transport(u32::from(transport))
}

#[cfg(not(target_os = "macos"))]
pub fn is_default_output_airplay() -> bool {
    false
}

pub fn classify_output_route(
    transport_type: u32,
    data_source: Option<u32>,
    name: &str,
) -> OutputRouteKind {
    if transport_type != TRANSPORT_BUILT_IN {
        return OutputRouteKind::ExternalOrHeadphones;
    }

    if matches!(
        data_source,
        Some(DATA_SOURCE_HEADPHONES | DATA_SOURCE_LINE_OUT | DATA_SOURCE_SPDIF)
    ) {
        return OutputRouteKind::ExternalOrHeadphones;
    }
    if data_source == Some(DATA_SOURCE_INTERNAL_SPEAKER) {
        return OutputRouteKind::BuiltInSpeakers;
    }

    let lower = name.to_ascii_lowercase();
    if lower.contains("headphone")
        || lower.contains("earphone")
        || lower.contains("headset")
        || lower.contains("line out")
        || lower.contains("optical")
        || lower.contains("digital out")
    {
        OutputRouteKind::ExternalOrHeadphones
    } else {
        OutputRouteKind::BuiltInSpeakers
    }
}

pub fn evaluate_route_transition(
    previous: Option<&OutputRouteInfo>,
    current: &OutputRouteInfo,
    is_actively_playing: bool,
) -> RouteTransitionAction {
    let Some(prev) = previous else {
        return RouteTransitionAction::NoOp;
    };

    if prev.device_id == current.device_id && prev.kind == current.kind {
        return RouteTransitionAction::NoOp;
    }

    if !is_actively_playing {
        return RouteTransitionAction::NoOp;
    }

    if prev.kind == OutputRouteKind::ExternalOrHeadphones
        && current.kind == OutputRouteKind::BuiltInSpeakers
    {
        RouteTransitionAction::AutoPause {
            previous_device: prev.name.clone(),
            new_device: current.name.clone(),
        }
    } else {
        RouteTransitionAction::Continue
    }
}

pub fn evaluate_device_lost_recovery(
    previous: Option<&OutputRouteInfo>,
    current: Option<&OutputRouteInfo>,
    desired_playing: bool,
) -> DeviceLostRecoveryAction {
    if !desired_playing {
        return DeviceLostRecoveryAction::RetryReopen;
    }

    if let (Some(prev), Some(curr)) = (previous, current)
        && prev.kind == OutputRouteKind::ExternalOrHeadphones
        && curr.kind == OutputRouteKind::BuiltInSpeakers
    {
        return DeviceLostRecoveryAction::PauseForSpeakerFallback {
            previous_device: prev.name.clone(),
        };
    }

    DeviceLostRecoveryAction::RetryReopen
}

pub fn format_route_pause_toast(previous_device: &str) -> String {
    let trimmed = previous_device.trim();
    if trimmed.is_empty() {
        "Paused · Switched to Speakers".to_string()
    } else {
        format!("Paused · {trimmed} disconnected")
    }
}

struct MonitorState {
    current: Option<OutputRouteInfo>,
    last_speaker_fallback: Option<(String, Instant)>,
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn apply_route_update(
    state: &Mutex<MonitorState>,
    new_route: Option<OutputRouteInfo>,
) -> Option<RouteChangeEvent> {
    let new = new_route?;
    let mut guard = lock_unpoison(state);
    let previous = guard.current.clone();
    guard.current = Some(new.clone());

    let prev = previous?;
    if prev.device_id == new.device_id && prev.kind == new.kind {
        return None;
    }

    if prev.kind == OutputRouteKind::ExternalOrHeadphones
        && new.kind == OutputRouteKind::BuiltInSpeakers
    {
        guard.last_speaker_fallback = Some((prev.name.clone(), Instant::now()));
    } else if new.kind == OutputRouteKind::ExternalOrHeadphones {
        guard.last_speaker_fallback = None;
    }

    Some(RouteChangeEvent {
        previous: prev,
        current: new,
    })
}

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

fn clear_speaker_fallback_state(state: &Mutex<MonitorState>) {
    lock_unpoison(state).last_speaker_fallback = None;
}

fn take_recent_speaker_fallback_state(
    state: &Mutex<MonitorState>,
    window: Duration,
) -> Option<String> {
    let mut guard = lock_unpoison(state);
    if guard
        .current
        .as_ref()
        .is_some_and(|c| c.kind != OutputRouteKind::BuiltInSpeakers)
    {
        return None;
    }
    let is_within_window = guard
        .last_speaker_fallback
        .as_ref()
        .is_some_and(|(_, at)| at.elapsed() <= window);
    if is_within_window {
        guard.last_speaker_fallback.take().map(|(name, _)| name)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
enum Signal {
    DefaultOutputChanged,
    DataSourceChanged,
    Shutdown,
}

#[cfg(target_os = "macos")]
pub struct AudioRouteMonitor {
    state: Arc<Mutex<MonitorState>>,
    is_shutdown: Arc<AtomicBool>,
    shutdown_tx: Mutex<Option<mpsc::Sender<Signal>>>,
}

#[cfg(target_os = "macos")]
impl AudioRouteMonitor {
    pub fn start<F>(on_change: F) -> Self
    where
        F: Fn(RouteChangeEvent) + Send + Sync + 'static,
    {
        let initial = query_default_output_route();
        let state = Arc::new(Mutex::new(MonitorState {
            current: initial.clone(),
            last_speaker_fallback: None,
        }));
        let is_shutdown = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<Signal>();

        let thread_state = Arc::clone(&state);
        let thread_shutdown = Arc::clone(&is_shutdown);
        let thread_tx = tx.clone();
        let _ = thread::Builder::new()
            .name("audio-route-monitor".to_string())
            .spawn(move || {
                run_monitor_thread(
                    thread_state,
                    thread_shutdown,
                    rx,
                    thread_tx,
                    initial,
                    on_change,
                );
            });

        Self {
            state,
            is_shutdown,
            shutdown_tx: Mutex::new(Some(tx)),
        }
    }

    pub fn poll_route_now(&self) -> Option<RouteChangeEvent> {
        let live = query_default_output_route();
        apply_route_update(&self.state, live)
    }

    pub fn clear_speaker_fallback(&self) {
        clear_speaker_fallback_state(&self.state);
    }

    pub fn take_recent_speaker_fallback(&self, window: Duration) -> Option<String> {
        let _ = self.poll_route_now();
        take_recent_speaker_fallback_state(&self.state, window)
    }

    pub fn recent_speaker_fallback(&self, window: Duration) -> Option<String> {
        let _ = self.poll_route_now();
        let guard = lock_unpoison(&self.state);
        if guard
            .current
            .as_ref()
            .is_some_and(|c| c.kind != OutputRouteKind::BuiltInSpeakers)
        {
            return None;
        }
        guard
            .last_speaker_fallback
            .as_ref()
            .and_then(|(name, at)| (at.elapsed() <= window).then(|| name.clone()))
    }

    pub fn current_route(&self) -> Option<OutputRouteInfo> {
        lock_unpoison(&self.state).current.clone()
    }
}

#[cfg(target_os = "macos")]
impl Drop for AudioRouteMonitor {
    fn drop(&mut self) {
        self.is_shutdown.store(true, Ordering::Release);
        if let Some(tx) = lock_unpoison(&self.shutdown_tx).take() {
            let _ = tx.send(Signal::Shutdown);
        }
    }
}

#[cfg(target_os = "macos")]
fn run_monitor_thread<F>(
    state: Arc<Mutex<MonitorState>>,
    is_shutdown: Arc<AtomicBool>,
    rx: mpsc::Receiver<Signal>,
    tx: mpsc::Sender<Signal>,
    initial: Option<OutputRouteInfo>,
    on_change: F,
) where
    F: Fn(RouteChangeEvent) + Send + Sync + 'static,
{
    let system = AudioObject::<System>::default();
    let default_tx = Mutex::new(tx.clone());
    let Ok(_default_output_listener) =
        system.add_listener_with(SYSTEM_DEFAULT_OUTPUT, move |_res| {
            if let Ok(sender) = default_tx.lock() {
                let _ = sender.send(Signal::DefaultOutputChanged);
            }
        })
    else {
        return;
    };

    // Re-poll once after listener registration so any route change during startup is reflected
    // silently in state.current without firing on_change.
    let initial = if let Some(refreshed) = query_default_output_route() {
        lock_unpoison(&state).current = Some(refreshed.clone());
        Some(refreshed)
    } else {
        initial
    };

    let mut watched_device_id = initial.as_ref().map(|info| info.device_id);
    let mut data_source_listener = initial.as_ref().and_then(|info| {
        attach_data_source_listener(info.device_id, info.transport_type, &tx)
    });

    while let Ok(signal) = rx.recv() {
        if matches!(signal, Signal::Shutdown) || is_shutdown.load(Ordering::Acquire) {
            break;
        }

        let mut should_shutdown = false;
        while let Ok(extra) = rx.try_recv() {
            if matches!(extra, Signal::Shutdown) {
                should_shutdown = true;
                break;
            }
        }
        if should_shutdown || is_shutdown.load(Ordering::Acquire) {
            break;
        }

        let live = query_default_output_route();
        let next_device_id = live.as_ref().map(|info| info.device_id);
        if watched_device_id != next_device_id {
            drop(data_source_listener.take());
            data_source_listener = live.as_ref().and_then(|info| {
                attach_data_source_listener(info.device_id, info.transport_type, &tx)
            });
            watched_device_id = next_device_id;
        }

        if let Some(event) = apply_route_update(&state, live)
            && !is_shutdown.load(Ordering::Acquire)
        {
            on_change(event);
        }
    }

    drop(data_source_listener);
    drop(_default_output_listener);
}

#[cfg(target_os = "macos")]
fn attach_data_source_listener(
    device_id: u32,
    transport_type: u32,
    tx: &mpsc::Sender<Signal>,
) -> Option<CallbackListener<u32, Device, ReadWrite>> {
    if device_id == 0 || transport_type != TRANSPORT_BUILT_IN {
        return None;
    }

    let device = AudioObject::<Device>::from(device_id);
    let source_tx = Mutex::new(tx.clone());
    device
        .add_listener_with(DEVICE_OUTPUT_DATA_SOURCE.for_element(0), move |_res| {
            if let Ok(sender) = source_tx.lock() {
                let _ = sender.send(Signal::DataSourceChanged);
            }
        })
        .ok()
}

#[cfg(target_os = "macos")]
fn query_default_output_route() -> Option<OutputRouteInfo> {
    let system = AudioObject::<System>::default();
    let device_id = system.get_property(SYSTEM_DEFAULT_OUTPUT).ok()?;
    if device_id == 0 {
        return None;
    }

    let device = AudioObject::<Device>::from(device_id);
    let transport_type = u32::from(device.get_property(DEVICE_TRANSPORT_TYPE).ok()?);
    let name = device.get_property(DEVICE_NAME).unwrap_or_default();
    let data_source = if transport_type == TRANSPORT_BUILT_IN {
        device
            .get_property(DEVICE_OUTPUT_DATA_SOURCE.for_element(0))
            .ok()
            .or_else(|| {
                device
                    .get_property(DEVICE_UID)
                    .ok()
                    .and_then(|uid| infer_built_in_data_source_from_uid(&uid))
            })
    } else {
        None
    };
    let kind = classify_output_route(transport_type, data_source, &name);

    Some(OutputRouteInfo {
        device_id,
        name,
        transport_type,
        data_source,
        kind,
    })
}

#[cfg(not(target_os = "macos"))]
pub struct AudioRouteMonitor;

#[cfg(not(target_os = "macos"))]
impl AudioRouteMonitor {
    pub fn start<F>(_on_change: F) -> Self
    where
        F: Fn(RouteChangeEvent) + Send + Sync + 'static,
    {
        Self
    }

    pub fn poll_route_now(&self) -> Option<RouteChangeEvent> {
        None
    }

    pub fn clear_speaker_fallback(&self) {}

    pub fn take_recent_speaker_fallback(&self, _window: Duration) -> Option<String> {
        None
    }

    pub fn recent_speaker_fallback(&self, _window: Duration) -> Option<String> {
        None
    }

    pub fn current_route(&self) -> Option<OutputRouteInfo> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(
        device_id: u32,
        name: &str,
        transport_type: u32,
        data_source: Option<u32>,
    ) -> OutputRouteInfo {
        let kind = classify_output_route(transport_type, data_source, name);
        OutputRouteInfo {
            device_id,
            name: name.to_string(),
            transport_type,
            data_source,
            kind,
        }
    }

    #[test]
    fn classify_external_and_wireless_transports() {
        assert_eq!(
            classify_output_route(TRANSPORT_BLUETOOTH, None, "AirPods Pro"),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(TRANSPORT_BLUETOOTH_LE, None, "AirPods Max"),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(TRANSPORT_USB, None, "Schiit Modi USB DAC"),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(TRANSPORT_AIRPLAY, None, "HomePod Mini"),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(u32::from_be_bytes(*b"hdmi"), None, "LG HDR 4K"),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(u32::from_be_bytes(*b"dprt"), None, "Studio Display"),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(u32::from_be_bytes(*b"thun"), None, "CalDigit TS4"),
            OutputRouteKind::ExternalOrHeadphones
        );
    }

    #[test]
    fn classify_built_in_speakers_and_headphones() {
        assert_eq!(
            classify_output_route(
                TRANSPORT_BUILT_IN,
                Some(DATA_SOURCE_INTERNAL_SPEAKER),
                "Built-in Output",
            ),
            OutputRouteKind::BuiltInSpeakers
        );
        assert_eq!(
            classify_output_route(TRANSPORT_BUILT_IN, None, "MacBook Pro Speakers"),
            OutputRouteKind::BuiltInSpeakers
        );
        assert_eq!(
            classify_output_route(
                TRANSPORT_BUILT_IN,
                Some(DATA_SOURCE_HEADPHONES),
                "Built-in Output",
            ),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(
                TRANSPORT_BUILT_IN,
                Some(DATA_SOURCE_LINE_OUT),
                "Built-in Output",
            ),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(
                TRANSPORT_BUILT_IN,
                Some(DATA_SOURCE_SPDIF),
                "Built-in Output",
            ),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(TRANSPORT_BUILT_IN, None, "External Headphones"),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(TRANSPORT_BUILT_IN, None, "Built-in Line Out"),
            OutputRouteKind::ExternalOrHeadphones
        );
        assert_eq!(
            classify_output_route(TRANSPORT_BUILT_IN, None, "Digital Out"),
            OutputRouteKind::ExternalOrHeadphones
        );
    }

    #[test]
    fn transition_auto_pauses_on_headphones_to_speakers_when_playing_or_buffering() {
        let airpods = route(10, "AirPods Pro", TRANSPORT_BLUETOOTH, None);
        let speakers = route(
            20,
            "MacBook Pro Speakers",
            TRANSPORT_BUILT_IN,
            Some(DATA_SOURCE_INTERNAL_SPEAKER),
        );

        assert_eq!(
            evaluate_route_transition(Some(&airpods), &speakers, true),
            RouteTransitionAction::AutoPause {
                previous_device: "AirPods Pro".to_string(),
                new_device: "MacBook Pro Speakers".to_string(),
            }
        );

        // Already paused or stopped -> NoOp
        assert_eq!(
            evaluate_route_transition(Some(&airpods), &speakers, false),
            RouteTransitionAction::NoOp
        );

        // Wired 3.5mm jack on the same built-in device ID switching 'hdpn' -> 'ispk'
        let wired_hp = route(
            20,
            "Built-in Output",
            TRANSPORT_BUILT_IN,
            Some(DATA_SOURCE_HEADPHONES),
        );
        assert_eq!(
            evaluate_route_transition(Some(&wired_hp), &speakers, true),
            RouteTransitionAction::AutoPause {
                previous_device: "Built-in Output".to_string(),
                new_device: "MacBook Pro Speakers".to_string(),
            }
        );
    }

    #[test]
    fn transition_continues_or_noops_for_other_route_changes() {
        let airpods = route(10, "AirPods Pro", TRANSPORT_BLUETOOTH, None);
        let usb_dac = route(30, "USB Headphones", TRANSPORT_USB, None);
        let speakers = route(
            20,
            "MacBook Pro Speakers",
            TRANSPORT_BUILT_IN,
            Some(DATA_SOURCE_INTERNAL_SPEAKER),
        );

        // Startup (no previous route)
        assert_eq!(
            evaluate_route_transition(None, &speakers, true),
            RouteTransitionAction::NoOp
        );

        // Same device and same kind
        assert_eq!(
            evaluate_route_transition(Some(&speakers), &speakers, true),
            RouteTransitionAction::NoOp
        );

        // Speakers -> AirPods continues seamlessly
        assert_eq!(
            evaluate_route_transition(Some(&speakers), &airpods, true),
            RouteTransitionAction::Continue
        );

        // AirPods -> USB headphones continues seamlessly
        assert_eq!(
            evaluate_route_transition(Some(&airpods), &usb_dac, true),
            RouteTransitionAction::Continue
        );
    }

    #[test]
    fn device_lost_recovery_policy() {
        let airpods = route(10, "AirPods Pro", TRANSPORT_BLUETOOTH, None);
        let usb_dac = route(30, "USB Headphones", TRANSPORT_USB, None);
        let speakers = route(
            20,
            "MacBook Pro Speakers",
            TRANSPORT_BUILT_IN,
            Some(DATA_SOURCE_INTERNAL_SPEAKER),
        );

        assert_eq!(
            evaluate_device_lost_recovery(Some(&airpods), Some(&speakers), true),
            DeviceLostRecoveryAction::PauseForSpeakerFallback {
                previous_device: "AirPods Pro".to_string(),
            }
        );

        assert_eq!(
            evaluate_device_lost_recovery(Some(&airpods), Some(&speakers), false),
            DeviceLostRecoveryAction::RetryReopen
        );

        assert_eq!(
            evaluate_device_lost_recovery(Some(&airpods), Some(&airpods), true),
            DeviceLostRecoveryAction::RetryReopen
        );

        assert_eq!(
            evaluate_device_lost_recovery(Some(&airpods), Some(&usb_dac), true),
            DeviceLostRecoveryAction::RetryReopen
        );

        assert_eq!(
            evaluate_device_lost_recovery(Some(&speakers), Some(&airpods), true),
            DeviceLostRecoveryAction::RetryReopen
        );

        assert_eq!(
            evaluate_device_lost_recovery(Some(&airpods), None, true),
            DeviceLostRecoveryAction::RetryReopen
        );
    }

    #[test]
    fn format_route_pause_toast_handles_named_and_empty_devices() {
        assert_eq!(
            format_route_pause_toast("AirPods Pro"),
            "Paused · AirPods Pro disconnected"
        );
        assert_eq!(
            format_route_pause_toast("  USB DAC  "),
            "Paused · USB DAC disconnected"
        );
        assert_eq!(
            format_route_pause_toast(""),
            "Paused · Switched to Speakers"
        );
        assert_eq!(
            format_route_pause_toast("   "),
            "Paused · Switched to Speakers"
        );
    }

    #[test]
    fn apply_route_update_tracks_and_clears_speaker_fallback() {
        let airpods = route(10, "AirPods Pro", TRANSPORT_BLUETOOTH, None);
        let speakers = route(
            20,
            "MacBook Pro Speakers",
            TRANSPORT_BUILT_IN,
            Some(DATA_SOURCE_INTERNAL_SPEAKER),
        );

        let state = Mutex::new(MonitorState {
            current: Some(airpods.clone()),
            last_speaker_fallback: None,
        });

        // Transient None does not erase previous device
        assert_eq!(apply_route_update(&state, None), None);
        assert_eq!(lock_unpoison(&state).current, Some(airpods.clone()));

        // AirPods -> Speakers emits event and records speaker fallback
        let ev = apply_route_update(&state, Some(speakers.clone())).expect("expected route event");
        assert_eq!(ev.previous, airpods);
        assert_eq!(ev.current, speakers);
        assert!(lock_unpoison(&state).last_speaker_fallback.is_some());

        // Duplicate Speakers update is a no-op
        assert_eq!(apply_route_update(&state, Some(speakers.clone())), None);

        // Reconnecting AirPods clears speaker fallback
        let ev2 = apply_route_update(&state, Some(airpods.clone())).expect("expected route event");
        assert_eq!(ev2.previous, speakers);
        assert_eq!(ev2.current, airpods);
        assert!(lock_unpoison(&state).last_speaker_fallback.is_none());
    }

    #[test]
    fn infer_built_in_data_source_from_uid_handles_apple_silicon_uids() {
        assert_eq!(
            infer_built_in_data_source_from_uid("BuiltInHeadphoneOutputDevice"),
            Some(DATA_SOURCE_HEADPHONES)
        );
        assert_eq!(
            infer_built_in_data_source_from_uid("BuiltInLineOutDevice"),
            Some(DATA_SOURCE_LINE_OUT)
        );
        assert_eq!(
            infer_built_in_data_source_from_uid("BuiltInDigitalOutputDevice"),
            Some(DATA_SOURCE_SPDIF)
        );
        assert_eq!(
            infer_built_in_data_source_from_uid("BuiltInSpeakerDevice"),
            None
        );
    }

    #[test]
    fn clear_and_take_recent_speaker_fallback_are_single_use() {
        let airpods = route(10, "AirPods Pro", TRANSPORT_BLUETOOTH, None);
        let speakers = route(
            20,
            "MacBook Pro Speakers",
            TRANSPORT_BUILT_IN,
            Some(DATA_SOURCE_INTERNAL_SPEAKER),
        );

        let state = Mutex::new(MonitorState {
            current: Some(airpods.clone()),
            last_speaker_fallback: None,
        });

        let _ = apply_route_update(&state, Some(speakers.clone()));

        // Consumed once within window
        assert_eq!(
            take_recent_speaker_fallback_state(&state, Duration::from_secs(5)),
            Some("AirPods Pro".to_string())
        );
        assert_eq!(
            take_recent_speaker_fallback_state(&state, Duration::from_secs(5)),
            None
        );

        // Trigger another fallback and explicitly clear it (e.g. user pressed Play on speakers)
        let _ = apply_route_update(&state, Some(airpods));
        let _ = apply_route_update(&state, Some(speakers));
        clear_speaker_fallback_state(&state);
        assert_eq!(
            take_recent_speaker_fallback_state(&state, Duration::from_secs(5)),
            None
        );
    }

    #[test]
    fn is_airplay_transport_matches_only_airplay() {
        assert!(is_airplay_transport(TRANSPORT_AIRPLAY));
        assert!(!is_airplay_transport(TRANSPORT_BUILT_IN));
        assert!(!is_airplay_transport(TRANSPORT_BLUETOOTH));
        assert!(!is_airplay_transport(TRANSPORT_BLUETOOTH_LE));
        assert!(!is_airplay_transport(TRANSPORT_USB));
    }
}
