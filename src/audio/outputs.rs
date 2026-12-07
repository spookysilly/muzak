#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use std::io::{BufRead, BufReader, Read};
#[cfg(target_os = "macos")]
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

#[cfg(target_os = "macos")]
use coreaudio::{
    AudioObject, DEVICE_IS_HIDDEN, DEVICE_NAME, DEVICE_OUTPUT_DATA_SOURCE,
    DEVICE_OUTPUT_STREAM_CONFIGURATION, DEVICE_TRANSPORT_TYPE, DEVICE_UID, MissingElement,
    SYSTEM_DEFAULT_OUTPUT, SYSTEM_DEVICES, Scope, System,
};

use super::route_monitor::{
    DATA_SOURCE_HEADPHONES, DATA_SOURCE_LINE_OUT, DATA_SOURCE_SPDIF, TRANSPORT_AIRPLAY,
    TRANSPORT_BLUETOOTH, TRANSPORT_BLUETOOTH_LE, TRANSPORT_BUILT_IN,
};
use crate::models::{AudioOutputDevice, AudioOutputKind};

const DEFAULT_AIRPLAY_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(2_200);
#[cfg(target_os = "macos")]
const MAX_DNSSD_BROWSE_WINDOW: Duration = Duration::from_millis(1_200);
#[cfg(target_os = "macos")]
const MAX_DNSSD_LOOKUP_WINDOW: Duration = Duration::from_millis(800);
const AIRPLAY_REFRESH_INTERVAL: Duration = Duration::from_secs(25);
const AIRPLAY_MISS_GRACE_SCANS: u8 = 3;
const DEFAULT_LOCAL_OUTPUT_VOLUME: f32 = 1.0;
#[cfg(target_os = "macos")]
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(25);
#[cfg(target_os = "macos")]
const LOCAL_IDENTITY_BUDGET: Duration = Duration::from_millis(250);
#[cfg(target_os = "macos")]
const MAX_CONCURRENT_LOOKUPS: usize = 16;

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
            Some(DATA_SOURCE_HEADPHONES | DATA_SOURCE_LINE_OUT | DATA_SOURCE_SPDIF)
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

#[cfg(target_os = "macos")]
pub fn enumerate_local_outputs() -> Vec<AudioOutputDevice> {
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

        // Local per-device volume is applied strictly as software gain, so start at unity (1.0)
        // rather than seeding from macOS hardware scalar volume (which would double-attenuate).
        let volume = DEFAULT_LOCAL_OUTPUT_VOLUME;

        let kind = classify_local_output_kind(transport_type, data_source, &name);
        let is_default = default_device_id == Some(device.id());

        outputs.push(AudioOutputDevice {
            id: format!("local:{uid}"),
            name,
            kind,
            is_active: false,
            volume,
            is_default,
            is_stereo_pair: false,
            requires_home_access: false,
            model: None,
            host: None,
            port: None,
            device_uid: Some(uid),
            group_id: None,
            status_error: None,
        });
    }

    sort_outputs(&mut outputs);
    outputs
}

#[cfg(not(target_os = "macos"))]
pub fn enumerate_local_outputs() -> Vec<AudioOutputDevice> {
    Vec::new()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawAirPlayRecord {
    pub instance_name: String,
    pub host: String,
    pub port: u16,
    pub has_raop: bool,
    pub txt: HashMap<String, String>,
}

pub fn raop_instance_display_name(raw: &str) -> &str {
    match raw.split_once('@') {
        Some((_, name)) if !name.is_empty() => name,
        _ => raw,
    }
}

pub fn parse_dnssd_browse_instances(stdout: &str) -> Vec<String> {
    let mut instances = Vec::new();
    let mut seen = HashSet::new();

    for line in stdout.lines() {
        let mut tokens = Vec::with_capacity(6);
        let bytes = line.as_bytes();
        let mut i = 0;

        while i < bytes.len() && tokens.len() < 6 {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            tokens.push((&line[start..i], i));
        }

        let add_idx = match tokens.first().map(|(t, _)| *t) {
            Some("Add") => 0,
            _ => match tokens.get(1).map(|(t, _)| *t) {
                Some("Add") => 1,
                _ => continue,
            },
        };

        let Some((service_type, service_end)) = tokens.get(add_idx + 4) else {
            continue;
        };
        if !service_type.starts_with('_') || !service_type.contains("._") {
            continue;
        }

        let name = line[*service_end..].trim();
        if !name.is_empty() && seen.insert(name.to_string()) {
            instances.push(name.to_string());
        }
    }

    instances
}

pub fn parse_dnssd_lookup_output(
    instance_name: &str,
    stdout: &str,
) -> Option<(String, u16, HashMap<String, String>)> {
    let _ = instance_name;
    let mut found_endpoint: Option<(String, u16)> = None;
    let mut txt = HashMap::new();

    for line in stdout.lines() {
        if let Some(after) = line.split_once("can be reached at ").map(|(_, rest)| rest) {
            if found_endpoint.is_some() {
                break;
            }
            let Some(host_port) = after.split_whitespace().next() else {
                continue;
            };
            let Some((raw_host, raw_port)) = host_port.rsplit_once(':') else {
                continue;
            };
            let Ok(port) = raw_port.parse::<u16>() else {
                continue;
            };
            if port == 0 {
                continue;
            }
            let host = raw_host
                .trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim_end_matches('.')
                .to_string();
            if host.is_empty() {
                continue;
            }
            found_endpoint = Some((host, port));
            continue;
        }

        if found_endpoint.is_some() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("Lookup ")
                || trimmed.starts_with("DATE:")
                || trimmed.contains("...STARTING...")
            {
                continue;
            }
            parse_dnssd_txt_line(trimmed, &mut txt);
            break;
        }
    }

    found_endpoint.map(|(host, port)| (host, port, txt))
}

fn parse_dnssd_txt_line(line: &str, out: &mut HashMap<String, String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut token = Vec::new();
    let mut in_quotes = false;

    let flush_token = |buf: &mut Vec<u8>, map: &mut HashMap<String, String>| {
        if buf.is_empty() {
            return;
        }
        let decoded = String::from_utf8_lossy(buf).into_owned();
        buf.clear();
        if let Some((raw_key, raw_val)) = decoded.split_once('=') {
            let key = raw_key.trim().to_ascii_lowercase();
            if !key.is_empty() {
                map.insert(key, raw_val.to_string());
            }
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        if !in_quotes && b.is_ascii_whitespace() {
            flush_token(&mut token, out);
            i += 1;
            continue;
        }

        if b == b'\\' {
            if i + 3 < bytes.len()
                && bytes[i + 1].is_ascii_digit()
                && bytes[i + 2].is_ascii_digit()
                && bytes[i + 3].is_ascii_digit()
            {
                let value = u16::from(bytes[i + 1] - b'0') * 100
                    + u16::from(bytes[i + 2] - b'0') * 10
                    + u16::from(bytes[i + 3] - b'0');
                if let Ok(byte) = u8::try_from(value) {
                    token.push(byte);
                    i += 4;
                    continue;
                }
            }
            if i + 1 < bytes.len() {
                let rest = &line[i + 1..];
                if let Some(ch) = rest.chars().next() {
                    let mut utf8 = [0u8; 4];
                    let encoded = ch.encode_utf8(&mut utf8);
                    token.extend_from_slice(encoded.as_bytes());
                    i += 1 + ch.len_utf8();
                    continue;
                }
            }
            token.push(b'\\');
            i += 1;
            continue;
        }

        if b == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }

        token.push(b);
        i += 1;
    }

    flush_token(&mut token, out);
}

fn normalize_host_label(input: &str) -> String {
    let lower = input.trim().to_lowercase();
    let without_dot = lower.trim_end_matches('.');
    let without_local = without_dot
        .strip_suffix(".local")
        .unwrap_or(without_dot)
        .trim_end_matches('.');

    let mut out = String::with_capacity(without_local.len());
    let mut prev_space = false;
    for ch in without_local.chars() {
        // Strip straight and curly apostrophes so "Alex’s MacBook Pro" matches "Alexs-MacBook-Pro".
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{02BC}') {
            continue;
        }
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space && !out.is_empty() {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn normalize_ip_token(input: &str) -> String {
    let trimmed = input
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let without_zone = trimmed.split('%').next().unwrap_or(trimmed);
    without_zone.to_ascii_lowercase()
}

pub fn is_local_machine_airplay(
    record: &RawAirPlayRecord,
    local_hostnames: &[String],
    local_ips: &[String],
) -> bool {
    let record_name = normalize_host_label(&record.instance_name);
    let record_host_label = normalize_host_label(&record.host);
    let record_ip = normalize_ip_token(&record.host);

    for local_name in local_hostnames {
        let norm = normalize_host_label(local_name);
        if norm.is_empty() {
            continue;
        }
        if norm == record_name || norm == record_host_label {
            return true;
        }
    }

    if !record_ip.is_empty() {
        for local_ip in local_ips {
            let norm = normalize_ip_token(local_ip);
            if !norm.is_empty() && norm == record_ip {
                return true;
            }
        }
    }

    false
}

pub fn is_audio_capable_airplay(record: &RawAirPlayRecord) -> bool {
    if record.has_raop {
        return true;
    }
    if record
        .txt
        .get("am")
        .is_some_and(|am| !am.trim().is_empty())
    {
        return true;
    }
    if let Some(model) = record.txt.get("model") {
        let lower = model.trim().to_ascii_lowercase();
        const AUDIO_MODEL_PREFIXES: &[&str] = &[
            "audioaccessory",
            "homepod",
            "appletv",
            "airport",
            "sonos",
        ];
        if AUDIO_MODEL_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
        {
            return true;
        }
    }
    false
}

fn strip_trailing_numbered_suffix(name: &str) -> String {
    let trimmed = name.trim();
    if let Some(without_paren) = trimmed.strip_suffix(')')
        && let Some((prefix, digits)) = without_paren.rsplit_once(" (")
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        let cleaned = prefix.trim_end();
        if !cleaned.is_empty() {
            return cleaned.to_string();
        }
    }
    trimmed.to_string()
}

fn is_group_leader(record: &RawAirPlayRecord) -> bool {
    record
        .txt
        .get("igl")
        .is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
}

fn classify_airplay_kind(model: Option<&str>) -> AudioOutputKind {
    if let Some(m) = model {
        let lower = m.trim().to_ascii_lowercase();
        if lower.starts_with("audioaccessory") || lower.contains("homepod") {
            return AudioOutputKind::HomePod;
        }
    }
    AudioOutputKind::AirPlay
}

fn build_airplay_device(
    record: &RawAirPlayRecord,
    display_name: String,
    is_stereo_pair: bool,
) -> AudioOutputDevice {
    let model = record
        .txt
        .get("model")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let kind = classify_airplay_kind(model.as_deref());
    let device_uid = record
        .txt
        .get("deviceid")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let host_clean = record.host.trim().trim_end_matches('.').to_string();
    let id = match device_uid.as_deref() {
        Some(uid) => format!("airplay:{uid}"),
        None => format!("airplay:{host_clean}:{}", record.port),
    };
    let requires_home_access = record.txt.get("acl").map(|s| s.trim()) == Some("1");
    let group_id = record
        .txt
        .get("gid")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    AudioOutputDevice {
        id,
        name: display_name,
        kind,
        is_active: false,
        volume: 1.0,
        is_default: false,
        is_stereo_pair,
        requires_home_access,
        model,
        host: (!host_clean.is_empty()).then_some(host_clean),
        port: Some(record.port),
        device_uid,
        group_id,
        status_error: None,
    }
}

pub fn collapse_airplay_speakers(
    records: Vec<RawAirPlayRecord>,
    local_hostnames: &[String],
    local_ips: &[String],
) -> Vec<AudioOutputDevice> {
    let eligible: Vec<RawAirPlayRecord> = records
        .into_iter()
        .filter(|record| {
            !is_local_machine_airplay(record, local_hostnames, local_ips)
                && is_audio_capable_airplay(record)
        })
        .collect();

    let mut group_order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<RawAirPlayRecord>> = HashMap::new();
    let mut ungrouped: Vec<RawAirPlayRecord> = Vec::new();

    for record in eligible {
        let gid = record
            .txt
            .get("gid")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if let Some(gid) = gid {
            if !grouped.contains_key(&gid) {
                group_order.push(gid.clone());
            }
            grouped.entry(gid).or_default().push(record);
        } else {
            ungrouped.push(record);
        }
    }

    let mut devices = Vec::new();

    for gid in group_order {
        let Some(mut members) = grouped.remove(&gid) else {
            continue;
        };
        if members.len() >= 2 {
            members.sort_by(|a, b| {
                a.instance_name
                    .to_ascii_lowercase()
                    .cmp(&b.instance_name.to_ascii_lowercase())
                    .then_with(|| a.instance_name.cmp(&b.instance_name))
            });
            let leader_idx = members
                .iter()
                .position(is_group_leader)
                .unwrap_or(0);
            let group_name = members[leader_idx]
                .txt
                .get("gpn")
                .or_else(|| members.iter().find_map(|m| m.txt.get("gpn")))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| strip_trailing_numbered_suffix(&members[leader_idx].instance_name));
            let leader = &members[leader_idx];
            devices.push(build_airplay_device(leader, group_name, true));
        } else if let Some(solo) = members.into_iter().next() {
            let name = solo.instance_name.trim().to_string();
            devices.push(build_airplay_device(&solo, name, false));
        }
    }

    for solo in ungrouped {
        let name = solo.instance_name.trim().to_string();
        devices.push(build_airplay_device(&solo, name, false));
    }

    // Disambiguate duplicate display names when a stereo pair shares a room name with a solo speaker.
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for device in &devices {
        *name_counts
            .entry(device.name.to_ascii_lowercase())
            .or_insert(0) += 1;
    }
    for device in &mut devices {
        if device.is_stereo_pair
            && name_counts
                .get(&device.name.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1
            && !device.name.to_ascii_lowercase().ends_with(" (pair)")
        {
            device.name.push_str(" (Pair)");
        }
    }

    sort_outputs(&mut devices);
    devices
}

pub fn sort_outputs(devices: &mut [AudioOutputDevice]) {
    devices.sort_by(|a, b| {
        let group_rank = |k: AudioOutputKind| if k.is_local() { 0u8 } else { 1u8 };
        let default_rank = |d: &AudioOutputDevice| {
            if d.kind.is_local() && d.is_default {
                0u8
            } else {
                1u8
            }
        };
        let kind_rank = |k: AudioOutputKind| match k {
            AudioOutputKind::AirPods => 0u8,
            AudioOutputKind::Bluetooth => 1u8,
            AudioOutputKind::BuiltIn => 2u8,
            AudioOutputKind::External => 3u8,
            AudioOutputKind::HomePod => 4u8,
            AudioOutputKind::AirPlay => 5u8,
        };

        group_rank(a.kind)
            .cmp(&group_rank(b.kind))
            .then_with(|| default_rank(a).cmp(&default_rank(b)))
            .then_with(|| kind_rank(a.kind).cmp(&kind_rank(b.kind)))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(target_os = "macos")]
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

#[cfg(target_os = "macos")]
fn run_dnssd_browse(
    service_type: &str,
    duration: Duration,
    cancel: Option<&AtomicBool>,
) -> String {
    if duration.is_zero() || is_cancelled(cancel) {
        return String::new();
    }

    let Ok(mut child) = Command::new("/usr/bin/dns-sd")
        .args(["-B", service_type, "local."])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return String::new();
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return String::new();
    };

    let (line_tx, line_rx) = mpsc::channel::<String>();
    let reader = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line_tx.send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let deadline = Instant::now() + duration;
    let mut collected = String::new();

    loop {
        if is_cancelled(cancel) {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match line_rx.recv_timeout(remaining.min(CANCEL_POLL_SLICE)) {
            Ok(line) => collected.push_str(&line),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    drop(line_rx);
    let _ = reader.join();
    collected
}

#[cfg(target_os = "macos")]
fn run_dnssd_lookup(
    instance_name: &str,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> String {
    if timeout.is_zero() || is_cancelled(cancel) {
        return String::new();
    }

    let Ok(mut child) = Command::new("/usr/bin/dns-sd")
        .args(["-L", instance_name, "_airplay._tcp", "local."])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return String::new();
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return String::new();
    };

    let (line_tx, line_rx) = mpsc::channel::<String>();
    let reader = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line_tx.send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let deadline = Instant::now() + timeout;
    let mut collected = String::new();
    let mut saw_reachable = false;

    loop {
        if is_cancelled(cancel) {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match line_rx.recv_timeout(remaining.min(CANCEL_POLL_SLICE)) {
            Ok(line) => {
                let is_reachable = line.contains("can be reached at ");
                let trimmed = line.trim();
                let is_txt = saw_reachable
                    && !is_reachable
                    && !trimmed.is_empty()
                    && !trimmed.starts_with("Lookup ")
                    && !trimmed.starts_with("DATE:")
                    && !trimmed.contains("...STARTING...");
                collected.push_str(&line);
                if saw_reachable && (is_txt || is_reachable) {
                    break;
                }
                if is_reachable {
                    saw_reachable = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    drop(line_rx);
    let _ = reader.join();
    collected
}

#[cfg(target_os = "macos")]
fn resolve_socket_addrs_cancellable(
    host: &str,
    port: u16,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Vec<SocketAddr> {
    if is_cancelled(cancel) || Instant::now() >= deadline {
        return Vec::new();
    }
    let host_owned = host.to_string();
    let (tx, rx) = mpsc::channel::<Vec<SocketAddr>>();
    let _ = thread::Builder::new()
        .name("airplay-dns-resolve".to_string())
        .spawn(move || {
            let addrs = (host_owned.as_str(), port)
                .to_socket_addrs()
                .ok()
                .map(|iter| iter.collect::<Vec<_>>())
                .unwrap_or_default();
            let _ = tx.send(addrs);
        });

    loop {
        if is_cancelled(cancel) {
            return Vec::new();
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Vec::new();
        }
        match rx.recv_timeout(remaining.min(CANCEL_POLL_SLICE)) {
            Ok(addrs) => return addrs,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Vec::new(),
        }
    }
}

#[cfg(target_os = "macos")]
fn resolve_preferred_ipv4(
    host: &str,
    port: u16,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> String {
    let clean = host.trim().trim_end_matches('.');
    if clean.is_empty() || clean.parse::<IpAddr>().is_ok() {
        return clean.to_string();
    }
    if is_cancelled(cancel) || Instant::now() >= deadline {
        return clean.to_string();
    }

    for addr in resolve_socket_addrs_cancellable(clean, port, deadline, cancel) {
        if let SocketAddr::V4(v4) = addr
            && !v4.ip().is_unspecified()
        {
            return v4.ip().to_string();
        }
    }

    clean.to_string()
}

#[cfg(target_os = "macos")]
fn run_command_stdout(
    program: &str,
    args: &[&str],
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Option<String> {
    if is_cancelled(cancel) || Instant::now() >= deadline {
        return None;
    }
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let status = loop {
        if is_cancelled(cancel) || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(remaining.min(CANCEL_POLL_SLICE));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };

    if !status.success() {
        return None;
    }
    let mut stdout = child.stdout.take()?;
    let mut raw = Vec::new();
    stdout.read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[cfg(target_os = "macos")]
fn gather_local_identity(
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> (Vec<String>, Vec<String>) {
    let mut hostnames = Vec::new();
    let mut seen_hosts = HashSet::new();
    let mut push_host = |h: String| {
        let trimmed = h.trim().to_string();
        if !trimmed.is_empty() && seen_hosts.insert(trimmed.clone()) {
            hostnames.push(trimmed);
        }
    };

    if let Some(computer_name) =
        run_command_stdout("/usr/sbin/scutil", &["--get", "ComputerName"], deadline, cancel)
    {
        push_host(computer_name);
    }
    if let Some(local_host_name) =
        run_command_stdout("/usr/sbin/scutil", &["--get", "LocalHostName"], deadline, cancel)
    {
        let dotted = format!("{local_host_name}.local");
        push_host(local_host_name);
        push_host(dotted);
    }
    if let Some(hostname) = run_command_stdout("/bin/hostname", &[], deadline, cancel) {
        push_host(hostname);
    }

    let mut ips = vec!["127.0.0.1".to_string(), "::1".to_string()];
    let mut seen_ips: HashSet<String> = ips.iter().cloned().collect();
    for host in &hostnames {
        if is_cancelled(cancel) || Instant::now() >= deadline {
            break;
        }
        let lookup_host = if host.contains('.') {
            host.clone()
        } else if !host.contains(' ') {
            format!("{host}.local")
        } else {
            continue;
        };
        for addr in resolve_socket_addrs_cancellable(lookup_host.as_str(), 0, deadline, cancel) {
            let ip = addr.ip().to_string();
            if seen_ips.insert(ip.clone()) {
                ips.push(ip);
            }
        }
    }

    (hostnames, ips)
}

#[cfg(target_os = "macos")]
fn discover_airplay_outputs_cancellable(
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Vec<AudioOutputDevice> {
    if timeout.is_zero() || is_cancelled(cancel) {
        return Vec::new();
    }

    let started = Instant::now();
    let deadline = started + timeout;
    let browse_budget = if timeout >= Duration::from_millis(2_000) {
        MAX_DNSSD_BROWSE_WINDOW
    } else {
        let scaled_ms = timeout.as_millis().saturating_mul(55) / 100;
        Duration::from_millis(u64::try_from(scaled_ms).unwrap_or(u64::MAX).max(1))
            .min(MAX_DNSSD_BROWSE_WINDOW)
            .min(timeout)
    };

    let (airplay_stdout, raop_stdout) = thread::scope(|scope| {
        let airplay_handle =
            scope.spawn(|| run_dnssd_browse("_airplay._tcp", browse_budget, cancel));
        let raop_handle = scope.spawn(|| run_dnssd_browse("_raop._tcp", browse_budget, cancel));
        (
            airplay_handle.join().unwrap_or_default(),
            raop_handle.join().unwrap_or_default(),
        )
    });

    if is_cancelled(cancel) {
        return Vec::new();
    }

    let airplay_instances = parse_dnssd_browse_instances(&airplay_stdout);
    if airplay_instances.is_empty() {
        return Vec::new();
    }

    let raop_instances = parse_dnssd_browse_instances(&raop_stdout);
    let mut raop_names = HashSet::with_capacity(raop_instances.len());
    let mut raop_macs = HashSet::with_capacity(raop_instances.len());
    for raw in &raop_instances {
        raop_names.insert(raop_instance_display_name(raw).to_ascii_lowercase());
        if let Some((prefix, _)) = raw.split_once('@') {
            let mac = prefix.trim().replace(':', "").to_ascii_uppercase();
            if !mac.is_empty() {
                raop_macs.insert(mac);
            }
        }
    }

    let lookup_budget = timeout
        .saturating_sub(started.elapsed())
        .min(MAX_DNSSD_LOOKUP_WINDOW);
    if lookup_budget.is_zero() || is_cancelled(cancel) {
        return Vec::new();
    }

    let next_index = AtomicUsize::new(0);
    let records = Mutex::new(Vec::<RawAirPlayRecord>::with_capacity(
        airplay_instances.len(),
    ));
    let worker_count = airplay_instances.len().clamp(1, MAX_CONCURRENT_LOOKUPS);

    thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    if is_cancelled(cancel) {
                        break;
                    }
                    let idx = next_index.fetch_add(1, Ordering::Relaxed);
                    let Some(instance_name) = airplay_instances.get(idx) else {
                        break;
                    };
                    let remaining = timeout
                        .saturating_sub(started.elapsed())
                        .min(MAX_DNSSD_LOOKUP_WINDOW);
                    if remaining.is_zero() {
                        break;
                    }

                    let lookup_stdout = run_dnssd_lookup(instance_name, remaining, cancel);
                    if is_cancelled(cancel) {
                        break;
                    }
                    let Some((raw_host, port, txt)) =
                        parse_dnssd_lookup_output(instance_name, &lookup_stdout)
                    else {
                        continue;
                    };

                    let has_raop = raop_names.contains(&instance_name.to_ascii_lowercase())
                        || txt.get("deviceid").is_some_and(|id| {
                            raop_macs.contains(&id.trim().replace(':', "").to_ascii_uppercase())
                        });
                    let host = resolve_preferred_ipv4(&raw_host, port, deadline, cancel);

                    lock_unpoison(&records).push(RawAirPlayRecord {
                        instance_name: instance_name.clone(),
                        host,
                        port,
                        has_raop,
                        txt,
                    });
                }
            });
        }
    });

    if is_cancelled(cancel) {
        return Vec::new();
    }

    let identity_deadline = deadline.max(Instant::now() + LOCAL_IDENTITY_BUDGET);
    let (local_hostnames, local_ips) = gather_local_identity(identity_deadline, cancel);
    if is_cancelled(cancel) {
        return Vec::new();
    }
    let collected = std::mem::take(&mut *lock_unpoison(&records));
    collapse_airplay_speakers(collected, &local_hostnames, &local_ips)
}

#[cfg(target_os = "macos")]
pub fn discover_airplay_outputs(timeout: Duration) -> Vec<AudioOutputDevice> {
    discover_airplay_outputs_cancellable(timeout, None)
}

#[cfg(not(target_os = "macos"))]
pub fn discover_airplay_outputs(_timeout: Duration) -> Vec<AudioOutputDevice> {
    Vec::new()
}

#[cfg(not(target_os = "macos"))]
fn discover_airplay_outputs_cancellable(
    _timeout: Duration,
    _cancel: Option<&AtomicBool>,
) -> Vec<AudioOutputDevice> {
    Vec::new()
}

enum DiscoverySignal {
    LocalChanged,
    RefreshAll,
    Shutdown,
}

pub(crate) fn merge_airplay_with_grace(
    previous: &[AudioOutputDevice],
    fresh: Vec<AudioOutputDevice>,
    miss_counts: &mut HashMap<String, u8>,
    grace_scans: u8,
) -> Vec<AudioOutputDevice> {
    let fresh_ids: HashSet<String> = fresh.iter().map(|d| d.id.clone()).collect();
    for id in &fresh_ids {
        miss_counts.remove(id);
    }

    let mut merged = fresh;
    for prev in previous {
        if fresh_ids.contains(&prev.id) {
            continue;
        }
        let misses = miss_counts.entry(prev.id.clone()).or_insert(0);
        *misses = misses.saturating_add(1);
        if *misses <= grace_scans {
            merged.push(prev.clone());
        } else {
            miss_counts.remove(&prev.id);
        }
    }

    let kept_ids: HashSet<&str> = merged.iter().map(|d| d.id.as_str()).collect();
    miss_counts.retain(|id, _| kept_ids.contains(id.as_str()));
    sort_outputs(&mut merged);
    merged
}

struct DiscoveryState {
    local: Vec<AudioOutputDevice>,
    airplay: Vec<AudioOutputDevice>,
    airplay_miss_counts: HashMap<String, u8>,
    merged: Vec<AudioOutputDevice>,
}

impl DiscoveryState {
    fn new() -> Self {
        Self {
            local: Vec::new(),
            airplay: Vec::new(),
            airplay_miss_counts: HashMap::new(),
            merged: Vec::new(),
        }
    }

    fn update_airplay(&mut self, fresh: Vec<AudioOutputDevice>) {
        self.airplay = merge_airplay_with_grace(
            &self.airplay,
            fresh,
            &mut self.airplay_miss_counts,
            AIRPLAY_MISS_GRACE_SCANS,
        );
    }

    fn rebuild_merged(&mut self) -> (Vec<AudioOutputDevice>, bool) {
        let mut next = Vec::with_capacity(self.local.len() + self.airplay.len());
        next.extend(self.local.iter().cloned());
        next.extend(self.airplay.iter().cloned());
        sort_outputs(&mut next);
        let changed = next != self.merged;
        self.merged = next.clone();
        (next, changed)
    }
}

struct DiscoveryShared {
    state: Mutex<DiscoveryState>,
    active_scans: AtomicUsize,
    is_discovering: AtomicBool,
    has_completed_initial_scan: Arc<AtomicBool>,
    scan_generation: Arc<AtomicU64>,
    is_shutdown: AtomicBool,
    on_update: Arc<dyn Fn(Vec<AudioOutputDevice>) + Send + Sync>,
}

struct DiscoveringGuard<'a> {
    counter: &'a AtomicUsize,
}

impl<'a> DiscoveringGuard<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter }
    }
}

impl Drop for DiscoveringGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct OutputDiscoveryService {
    shared: Arc<DiscoveryShared>,
    has_completed_initial_scan: Arc<AtomicBool>,
    scan_generation: Arc<AtomicU64>,
    signal_tx: Mutex<Option<mpsc::Sender<DiscoverySignal>>>,
    worker_handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl OutputDiscoveryService {
    pub fn start<F>(on_update: F) -> Self
    where
        F: Fn(Vec<AudioOutputDevice>) + Send + Sync + 'static,
    {
        let has_completed_initial_scan = Arc::new(AtomicBool::new(false));
        let scan_generation = Arc::new(AtomicU64::new(0));
        let shared = Arc::new(DiscoveryShared {
            state: Mutex::new(DiscoveryState::new()),
            active_scans: AtomicUsize::new(0),
            is_discovering: AtomicBool::new(true),
            has_completed_initial_scan: Arc::clone(&has_completed_initial_scan),
            scan_generation: Arc::clone(&scan_generation),
            is_shutdown: AtomicBool::new(false),
            on_update: Arc::new(on_update),
        });
        let (tx, rx) = mpsc::channel::<DiscoverySignal>();

        let worker_shared = Arc::clone(&shared);
        let worker_tx = tx.clone();
        let handle = thread::Builder::new()
            .name("audio-output-discovery".to_string())
            .spawn(move || run_discovery_worker(worker_shared, rx, worker_tx))
            .ok();

        if handle.is_none() {
            shared.is_discovering.store(false, Ordering::Release);
        }

        Self {
            shared,
            has_completed_initial_scan,
            scan_generation,
            signal_tx: Mutex::new(Some(tx)),
            worker_handle: Mutex::new(handle),
        }
    }

    pub fn devices(&self) -> Vec<AudioOutputDevice> {
        lock_unpoison(&self.shared.state).merged.clone()
    }

    pub fn is_discovering(&self) -> bool {
        self.shared.is_discovering.load(Ordering::Acquire)
            || self.shared.active_scans.load(Ordering::Acquire) > 0
    }

    pub fn has_completed_initial_scan(&self) -> bool {
        self.has_completed_initial_scan.load(Ordering::Acquire)
    }

    pub fn scan_generation(&self) -> u64 {
        self.scan_generation.load(Ordering::Acquire)
    }

    pub fn refresh_now(&self) {
        if self.shared.is_shutdown.load(Ordering::Acquire) {
            return;
        }
        self.shared.is_discovering.store(true, Ordering::Release);
        if let Some(ref tx) = *lock_unpoison(&self.signal_tx) {
            let _ = tx.send(DiscoverySignal::RefreshAll);
        }
        if !self.shared.is_shutdown.load(Ordering::Acquire) {
            (self.shared.on_update)(self.devices());
        }
    }

    pub fn refresh_blocking(&self, timeout: Duration) -> Vec<AudioOutputDevice> {
        let guard = DiscoveringGuard::enter(&self.shared.active_scans);
        let local = enumerate_local_outputs();
        let airplay =
            discover_airplay_outputs_cancellable(timeout, Some(&self.shared.is_shutdown));
        let merged = {
            let mut state = lock_unpoison(&self.shared.state);
            state.local = local;
            state.update_airplay(airplay);
            state.rebuild_merged().0
        };
        drop(guard);
        self.shared.is_discovering.store(false, Ordering::Release);
        if !self.shared.is_shutdown.load(Ordering::Acquire) {
            (self.shared.on_update)(merged.clone());
            self.shared
                .has_completed_initial_scan
                .store(true, Ordering::Release);
            self.shared.scan_generation.fetch_add(1, Ordering::AcqRel);
        }
        merged
    }

    pub fn shutdown(&self) {
        self.shared.is_shutdown.store(true, Ordering::Release);
        self.shared.is_discovering.store(false, Ordering::Release);
        if let Some(tx) = lock_unpoison(&self.signal_tx).take() {
            let _ = tx.send(DiscoverySignal::Shutdown);
        }
        let handle = lock_unpoison(&self.worker_handle).take();
        if let Some(handle) = handle
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for OutputDiscoveryService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn finish_airplay_scan(
    shared: &DiscoveryShared,
    local: Option<Vec<AudioOutputDevice>>,
    airplay: Vec<AudioOutputDevice>,
    guard: DiscoveringGuard<'_>,
) {
    if shared.is_shutdown.load(Ordering::Acquire) {
        drop(guard);
        shared.is_discovering.store(false, Ordering::Release);
        return;
    }
    let merged = {
        let mut state = lock_unpoison(&shared.state);
        if let Some(local_devices) = local {
            state.local = local_devices;
        }
        state.update_airplay(airplay);
        state.rebuild_merged().0
    };
    drop(guard);
    if !shared.is_shutdown.load(Ordering::Acquire) {
        (shared.on_update)(merged);
        shared
            .has_completed_initial_scan
            .store(true, Ordering::Release);
        shared.scan_generation.fetch_add(1, Ordering::AcqRel);
    }
}

fn run_discovery_worker(
    shared: Arc<DiscoveryShared>,
    rx: mpsc::Receiver<DiscoverySignal>,
    tx: mpsc::Sender<DiscoverySignal>,
) {
    // Register CoreAudio listeners before the first enumeration so hot-plug events during startup are not missed.
    #[cfg(target_os = "macos")]
    let (devices_listener, default_output_listener) = {
        let system = AudioObject::<System>::default();
        let devices_tx = Mutex::new(tx.clone());
        let devices_listener = system
            .add_listener_with(SYSTEM_DEVICES, move |_res| {
                if let Ok(sender) = devices_tx.lock() {
                    let _ = sender.send(DiscoverySignal::LocalChanged);
                }
            })
            .ok();

        let default_tx = Mutex::new(tx);
        let default_listener = system
            .add_listener_with(SYSTEM_DEFAULT_OUTPUT, move |_res| {
                if let Ok(sender) = default_tx.lock() {
                    let _ = sender.send(DiscoverySignal::LocalChanged);
                }
            })
            .ok();

        (devices_listener, default_listener)
    };

    #[cfg(not(target_os = "macos"))]
    let _ = tx;

    // Immediate CoreAudio local enumeration on startup.
    if !shared.is_shutdown.load(Ordering::Acquire) {
        let local = enumerate_local_outputs();
        let merged = {
            let mut state = lock_unpoison(&shared.state);
            state.local = local;
            state.rebuild_merged().0
        };
        if !shared.is_shutdown.load(Ordering::Acquire) {
            (shared.on_update)(merged);
        }
    }

    // Initial AirPlay mDNS discovery on startup.
    if !shared.is_shutdown.load(Ordering::Acquire) {
        let guard = DiscoveringGuard::enter(&shared.active_scans);
        shared.is_discovering.store(false, Ordering::Release);
        let airplay = discover_airplay_outputs_cancellable(
            DEFAULT_AIRPLAY_DISCOVERY_TIMEOUT,
            Some(&shared.is_shutdown),
        );
        finish_airplay_scan(&shared, None, airplay, guard);
    } else {
        shared.is_discovering.store(false, Ordering::Release);
    }

    let mut next_airplay_refresh = Instant::now() + AIRPLAY_REFRESH_INTERVAL;

    loop {
        if shared.is_shutdown.load(Ordering::Acquire) {
            break;
        }

        let wait = next_airplay_refresh.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(signal) => {
                let mut should_shutdown = matches!(signal, DiscoverySignal::Shutdown);
                let mut refresh_local = matches!(
                    signal,
                    DiscoverySignal::LocalChanged | DiscoverySignal::RefreshAll
                );
                let mut refresh_airplay = matches!(signal, DiscoverySignal::RefreshAll);

                while let Ok(extra) = rx.try_recv() {
                    match extra {
                        DiscoverySignal::Shutdown => {
                            should_shutdown = true;
                            break;
                        }
                        DiscoverySignal::LocalChanged => refresh_local = true,
                        DiscoverySignal::RefreshAll => {
                            refresh_local = true;
                            refresh_airplay = true;
                        }
                    }
                }

                if should_shutdown || shared.is_shutdown.load(Ordering::Acquire) {
                    break;
                }

                if refresh_local && !refresh_airplay {
                    let local = enumerate_local_outputs();
                    let (merged, changed) = {
                        let mut state = lock_unpoison(&shared.state);
                        state.local = local;
                        state.rebuild_merged()
                    };
                    if changed && !shared.is_shutdown.load(Ordering::Acquire) {
                        (shared.on_update)(merged);
                    }
                }

                if refresh_airplay {
                    let guard = DiscoveringGuard::enter(&shared.active_scans);
                    shared.is_discovering.store(false, Ordering::Release);
                    let local = enumerate_local_outputs();
                    let airplay = discover_airplay_outputs_cancellable(
                        DEFAULT_AIRPLAY_DISCOVERY_TIMEOUT,
                        Some(&shared.is_shutdown),
                    );
                    finish_airplay_scan(&shared, Some(local), airplay, guard);
                    next_airplay_refresh = Instant::now() + AIRPLAY_REFRESH_INTERVAL;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if shared.is_shutdown.load(Ordering::Acquire) {
                    break;
                }
                let guard = DiscoveringGuard::enter(&shared.active_scans);
                let local = enumerate_local_outputs();
                let airplay = discover_airplay_outputs_cancellable(
                    DEFAULT_AIRPLAY_DISCOVERY_TIMEOUT,
                    Some(&shared.is_shutdown),
                );
                finish_airplay_scan(&shared, Some(local), airplay, guard);
                next_airplay_refresh = Instant::now() + AIRPLAY_REFRESH_INTERVAL;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    shared.is_discovering.store(false, Ordering::Release);

    #[cfg(target_os = "macos")]
    {
        drop(default_output_listener);
        drop(devices_listener);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::route_monitor::{DATA_SOURCE_INTERNAL_SPEAKER, TRANSPORT_USB};

    fn make_txt(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_ascii_lowercase(), (*v).to_string()))
            .collect()
    }

    fn make_local_device(
        id: &str,
        name: &str,
        kind: AudioOutputKind,
        is_default: bool,
    ) -> AudioOutputDevice {
        AudioOutputDevice {
            id: id.to_string(),
            name: name.to_string(),
            kind,
            is_active: false,
            volume: 1.0,
            is_default,
            is_stereo_pair: false,
            requires_home_access: false,
            model: None,
            host: None,
            port: None,
            device_uid: Some(id.to_string()),
            group_id: None,
            status_error: None,
        }
    }

    #[test]
    fn output_discovery_service_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<OutputDiscoveryService>();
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

    #[test]
    fn parse_dnssd_browse_instances_handles_unicode_spaces_raop_and_dedup() {
        let airplay_stdout = "\
Browsing for _airplay._tcp.local.
DATE: ---Sun 06 Dec 2026---
20:42:27.776  ...STARTING...
Timestamp     A/R    Flags  if Domain               Service Type         Instance Name
20:42:27.777  Add        3  15 local.               _airplay._tcp.       Office
20:42:27.777  Add        3  15 local.               _airplay._tcp.       Alex\u{2019}s MacBook Pro
20:42:27.777  Add        3  15 local.               _airplay._tcp.       Kitchen (2)
20:42:27.777  Add        3  15 local.               _airplay._tcp.       Kitchen (3)
20:42:27.777  Add        3  15 local.               _airplay._tcp.       Kitchen
20:42:27.777  Add        3  15 local.               _airplay._tcp.       Samsung 7 Series (65)
20:42:27.777  Add        3   1 local.               _airplay._tcp.       Alex\u{2019}s MacBook Pro
20:42:27.777  Add        2  15 local.               _airplay._tcp.       Living Room
20:42:28.000  Rmv        2  15 local.               _airplay._tcp.       Removed Speaker
";

        assert_eq!(
            parse_dnssd_browse_instances(airplay_stdout),
            vec![
                "Office",
                "Alex\u{2019}s MacBook Pro",
                "Kitchen (2)",
                "Kitchen (3)",
                "Kitchen",
                "Samsung 7 Series (65)",
                "Living Room",
            ]
        );

        let raop_stdout = "\
Browsing for _raop._tcp.local.
Timestamp     A/R    Flags  if Domain               Service Type         Instance Name
20:42:28.582  Add        3  15 local.               _raop._tcp.          AABBCCDDEE01@Living Room
20:42:28.582  Add        3  15 local.               _raop._tcp.          AABBCCDDEE03@Kitchen (2)
20:42:28.582  Add        3  15 local.               _raop._tcp.          AABBCCDDEEFF@Alex\u{2019}s MacBook Pro
";

        let raop_raw = parse_dnssd_browse_instances(raop_stdout);
        assert_eq!(
            raop_raw,
            vec![
                "AABBCCDDEE01@Living Room",
                "AABBCCDDEE03@Kitchen (2)",
                "AABBCCDDEEFF@Alex\u{2019}s MacBook Pro",
            ]
        );
        assert_eq!(
            raop_instance_display_name("AABBCCDDEE01@Living Room"),
            "Living Room"
        );
        assert_eq!(
            raop_instance_display_name("AABBCCDDEE03@Kitchen (2)"),
            "Kitchen (2)"
        );
        assert_eq!(raop_instance_display_name("PlainName"), "PlainName");
    }

    #[test]
    fn parse_dnssd_lookup_output_parses_host_port_and_escaped_txt() {
        let lookup_backslash_space = "\
Lookup Living Room (2)._airplay._tcp.local.
DATE: ---Sun 06 Dec 2026---
20:42:35.481  ...STARTING...
20:42:35.481  Living\\032Room\\032(2)._airplay._tcp.local. can be reached at Living-Room-2.local.:7000 (interface 15)
 act=1 acl=1 deviceid=AA:BB:CC:DD:EE:03 gid=11111111-1111-1111-1111-111111111111 igl=1 gpn=Living\\ Room model=AudioAccessory5,1
";

        let (host, port, txt) =
            parse_dnssd_lookup_output("Living Room (2)", lookup_backslash_space)
                .expect("should parse lookup output");
        assert_eq!(host, "Living-Room-2.local");
        assert_eq!(port, 7000);
        assert_eq!(txt.get("acl").map(String::as_str), Some("1"));
        assert_eq!(txt.get("igl").map(String::as_str), Some("1"));
        assert_eq!(
            txt.get("gid").map(String::as_str),
            Some("11111111-1111-1111-1111-111111111111")
        );
        assert_eq!(txt.get("gpn").map(String::as_str), Some("Living Room"));
        assert_eq!(
            txt.get("model").map(String::as_str),
            Some("AudioAccessory5,1")
        );

        let lookup_decimal_and_quotes = "\
20:42:35.481  Living\\032Room._airplay._tcp.local. can be reached at Living-Room.local.:7000 (interface 15)
 acl=1 gpn=Living\\032Room note=\"Living \\\"Main\\\"\" slash=a\\\\b unicode=Alex\\226\\128\\153s\\ Room
";
        let (host2, port2, txt2) =
            parse_dnssd_lookup_output("Living Room", lookup_decimal_and_quotes)
                .expect("should parse decimal escapes and quotes");
        assert_eq!(host2, "Living-Room.local");
        assert_eq!(port2, 7000);
        assert_eq!(txt2.get("gpn").map(String::as_str), Some("Living Room"));
        assert_eq!(txt2.get("note").map(String::as_str), Some("Living \"Main\""));
        assert_eq!(txt2.get("slash").map(String::as_str), Some("a\\b"));
        assert_eq!(
            txt2.get("unicode").map(String::as_str),
            Some("Alex\u{2019}s Room")
        );
    }

    #[test]
    fn collapse_airplay_speakers_matches_real_world_network_and_sorting() {
        let pair_gid = "11111111-1111-1111-1111-111111111111+0+22222222-2222-2222-2222-222222222222";

        let records = vec![
            RawAirPlayRecord {
                instance_name: "Office".to_string(),
                host: "192.0.2.21".to_string(),
                port: 7000,
                has_raop: true,
                txt: make_txt(&[
                    ("acl", "1"),
                    ("deviceid", "AA:BB:CC:DD:EE:02"),
                    ("gid", "33333333-3333-3333-3333-333333333333"),
                    ("igl", "1"),
                    ("model", "AudioAccessory5,1"),
                ]),
            },
            RawAirPlayRecord {
                instance_name: "Living Room".to_string(),
                host: "192.0.2.22".to_string(),
                port: 7000,
                has_raop: true,
                txt: make_txt(&[
                    ("acl", "1"),
                    ("deviceid", "AA:BB:CC:DD:EE:01"),
                    ("gid", "44444444-4444-4444-4444-444444444444"),
                    ("igl", "1"),
                    ("model", "AudioAccessory5,1"),
                ]),
            },
            RawAirPlayRecord {
                instance_name: "Kitchen".to_string(),
                host: "192.0.2.23".to_string(),
                port: 7000,
                has_raop: true,
                txt: make_txt(&[
                    ("acl", "1"),
                    ("deviceid", "AA:BB:CC:DD:EE:04"),
                    ("gid", "55555555-5555-5555-5555-555555555555"),
                    ("igl", "0"),
                    ("model", "AudioAccessory1,1"),
                ]),
            },
            RawAirPlayRecord {
                instance_name: "Kitchen (3)".to_string(),
                host: "192.0.2.25".to_string(),
                port: 7000,
                has_raop: true,
                txt: make_txt(&[
                    ("acl", "1"),
                    ("deviceid", "AA:BB:CC:DD:EE:05"),
                    ("gid", pair_gid),
                    ("igl", "0"),
                    ("gpn", "Kitchen"),
                    ("model", "AudioAccessory5,1"),
                ]),
            },
            RawAirPlayRecord {
                instance_name: "Kitchen (2)".to_string(),
                host: "192.0.2.24".to_string(),
                port: 7000,
                has_raop: true,
                txt: make_txt(&[
                    ("acl", "1"),
                    ("deviceid", "AA:BB:CC:DD:EE:03"),
                    ("gid", pair_gid),
                    ("igl", "1"),
                    ("gpn", "Kitchen"),
                    ("model", "AudioAccessory5,1"),
                ]),
            },
            RawAirPlayRecord {
                instance_name: "Alex\u{2019}s MacBook Pro".to_string(),
                host: "Alexs-MacBook-Pro.local".to_string(),
                port: 7000,
                has_raop: true,
                txt: make_txt(&[
                    ("acl", "0"),
                    ("deviceid", "AA:BB:CC:DD:EE:FF"),
                    ("gid", "66666666-6666-6666-6666-666666666666"),
                    ("model", "Mac17,8"),
                ]),
            },
            RawAirPlayRecord {
                instance_name: "Alex's MacBook Pro".to_string(),
                host: "192.0.2.10".to_string(),
                port: 7000,
                has_raop: true,
                txt: make_txt(&[
                    ("acl", "0"),
                    ("deviceid", "AA:BB:CC:DD:EE:FE"),
                    ("model", "Mac17,8"),
                ]),
            },
            RawAirPlayRecord {
                instance_name: "Samsung 7 Series (65)".to_string(),
                host: "tizen.local".to_string(),
                port: 44154,
                has_raop: false,
                txt: make_txt(&[
                    ("acl", "0"),
                    ("deviceid", "AA:BB:CC:DD:EE:06"),
                    ("model", "URU7100"),
                ]),
            },
        ];

        let local_hostnames = vec![
            "Alex's MacBook Pro".to_string(),
            "Alexs-MacBook-Pro".to_string(),
            "Alexs-MacBook-Pro.local".to_string(),
        ];
        let local_ips = vec!["192.0.2.10".to_string(), "127.0.0.1".to_string()];

        let collapsed = collapse_airplay_speakers(records, &local_hostnames, &local_ips);
        let names: Vec<&str> = collapsed.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Kitchen", "Kitchen (Pair)", "Living Room", "Office"]
        );

        assert!(collapsed.iter().all(|d| d.kind == AudioOutputKind::HomePod));
        assert!(collapsed.iter().all(|d| d.requires_home_access));

        let kitchen_og = &collapsed[0];
        assert!(!kitchen_og.is_stereo_pair);
        assert_eq!(kitchen_og.model.as_deref(), Some("AudioAccessory1,1"));
        assert_eq!(kitchen_og.id, "airplay:AA:BB:CC:DD:EE:04");

        let kitchen_pair = &collapsed[1];
        assert!(kitchen_pair.is_stereo_pair);
        assert_eq!(kitchen_pair.id, "airplay:AA:BB:CC:DD:EE:03");
        assert_eq!(kitchen_pair.host.as_deref(), Some("192.0.2.24"));
        assert_eq!(kitchen_pair.group_id.as_deref(), Some(pair_gid));
        assert_eq!(kitchen_pair.model.as_deref(), Some("AudioAccessory5,1"));

        // Verify sort_outputs places local devices first (default, AirPods, Bluetooth, BuiltIn, External),
        // then HomePod, then AirPlay.
        let mut combined = vec![
            AudioOutputDevice {
                id: "airplay:atv".to_string(),
                name: "Apple TV".to_string(),
                kind: AudioOutputKind::AirPlay,
                is_active: false,
                volume: 1.0,
                is_default: false,
                is_stereo_pair: false,
                requires_home_access: false,
                model: Some("AppleTV14,1".to_string()),
                host: Some("192.0.2.30".to_string()),
                port: Some(7000),
                device_uid: None,
                group_id: None,
                status_error: None,
            },
            make_local_device("local:usb", "USB DAC", AudioOutputKind::External, false),
            make_local_device(
                "local:bt",
                "Sony WH-1000XM5",
                AudioOutputKind::Bluetooth,
                false,
            ),
            make_local_device(
                "local:speakers",
                "MacBook Pro Speakers",
                AudioOutputKind::BuiltIn,
                true,
            ),
            make_local_device(
                "local:airpods",
                "AirPods Pro",
                AudioOutputKind::AirPods,
                false,
            ),
            make_local_device(
                "local:builtin-alt",
                "Built-in Secondary",
                AudioOutputKind::BuiltIn,
                false,
            ),
        ];
        combined.extend(collapsed);
        sort_outputs(&mut combined);

        let ordered_names: Vec<&str> = combined.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            ordered_names,
            vec![
                "MacBook Pro Speakers",
                "AirPods Pro",
                "Sony WH-1000XM5",
                "Built-in Secondary",
                "USB DAC",
                "Kitchen",
                "Kitchen (Pair)",
                "Living Room",
                "Office",
                "Apple TV",
            ]
        );
    }

    #[test]
    fn stereo_pair_without_gpn_strips_numbered_suffix_and_picks_sorted_fallback() {
        let records = vec![
            RawAirPlayRecord {
                instance_name: "Office (2)".to_string(),
                host: "office-2.local".to_string(),
                port: 7000,
                has_raop: true,
                txt: make_txt(&[
                    ("acl", "0"),
                    ("deviceid", "BB:00:00:00:00:02"),
                    ("gid", "PAIR-OFFICE"),
                    ("model", "AudioAccessory5,1"),
                ]),
            },
            RawAirPlayRecord {
                instance_name: "Office (1)".to_string(),
                host: "office-1.local".to_string(),
                port: 7000,
                has_raop: true,
                txt: make_txt(&[
                    ("acl", "0"),
                    ("deviceid", "BB:00:00:00:00:01"),
                    ("gid", "PAIR-OFFICE"),
                    ("model", "AudioAccessory5,1"),
                ]),
            },
        ];

        let collapsed = collapse_airplay_speakers(records, &[], &[]);
        assert_eq!(collapsed.len(), 1);
        assert_eq!(collapsed[0].name, "Office");
        assert!(collapsed[0].is_stereo_pair);
        assert!(!collapsed[0].requires_home_access);
        assert_eq!(collapsed[0].id, "airplay:BB:00:00:00:00:01");
    }

    #[test]
    fn enumerate_local_outputs_defaults_volume_to_unity_without_hardware_double_attenuation() {
        assert!((DEFAULT_LOCAL_OUTPUT_VOLUME - 1.0).abs() < f32::EPSILON);
        let locals = enumerate_local_outputs();
        for dev in &locals {
            assert!(
                (dev.volume - 1.0).abs() < f32::EPSILON,
                "local device '{}' should default to unity volume 1.0, got {}",
                dev.name,
                dev.volume
            );
        }
    }

    #[test]
    fn airplay_miss_grace_retains_for_three_missed_scans_then_evicts_and_resets_on_reappear() {
        let speaker_a = AudioOutputDevice {
            id: "airplay:AA:00:00:00:00:01".to_string(),
            name: "Living Room".to_string(),
            kind: AudioOutputKind::HomePod,
            is_active: false,
            volume: 1.0,
            is_default: false,
            is_stereo_pair: false,
            requires_home_access: false,
            model: Some("AudioAccessory5,1".to_string()),
            host: Some("192.0.2.21".to_string()),
            port: Some(7000),
            device_uid: Some("AA:00:00:00:00:01".to_string()),
            group_id: None,
            status_error: None,
        };
        let speaker_b = AudioOutputDevice {
            id: "airplay:BB:00:00:00:00:02".to_string(),
            name: "Office".to_string(),
            kind: AudioOutputKind::HomePod,
            is_active: false,
            volume: 1.0,
            is_default: false,
            is_stereo_pair: false,
            requires_home_access: false,
            model: Some("AudioAccessory5,1".to_string()),
            host: Some("192.0.2.22".to_string()),
            port: Some(7000),
            device_uid: Some("BB:00:00:00:00:02".to_string()),
            group_id: None,
            status_error: None,
        };

        let mut miss_counts = HashMap::new();
        let mut current = vec![speaker_a.clone(), speaker_b.clone()];

        // Miss 1, 2, 3: speaker_b is absent from fresh scan, must still be retained.
        for miss in 1..=AIRPLAY_MISS_GRACE_SCANS {
            current = merge_airplay_with_grace(
                &current,
                vec![speaker_a.clone()],
                &mut miss_counts,
                AIRPLAY_MISS_GRACE_SCANS,
            );
            assert_eq!(current.len(), 2, "miss {miss} should retain speaker_b");
            assert_eq!(miss_counts.get(&speaker_b.id).copied(), Some(miss));
        }

        // Reappearing on the next scan resets miss counter.
        current = merge_airplay_with_grace(
            &current,
            vec![speaker_a.clone(), speaker_b.clone()],
            &mut miss_counts,
            AIRPLAY_MISS_GRACE_SCANS,
        );
        assert_eq!(current.len(), 2);
        assert!(!miss_counts.contains_key(&speaker_b.id));

        // Miss 4 consecutive scans: retained for 1..=3, evicted on 4.
        for _ in 1..=AIRPLAY_MISS_GRACE_SCANS {
            current = merge_airplay_with_grace(
                &current,
                vec![speaker_a.clone()],
                &mut miss_counts,
                AIRPLAY_MISS_GRACE_SCANS,
            );
            assert_eq!(current.len(), 2);
        }
        current = merge_airplay_with_grace(
            &current,
            vec![speaker_a.clone()],
            &mut miss_counts,
            AIRPLAY_MISS_GRACE_SCANS,
        );
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].id, speaker_a.id);
        assert!(!miss_counts.contains_key(&speaker_b.id));
    }
}
