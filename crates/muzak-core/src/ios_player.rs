use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
#[cfg(not(target_os = "ios"))]
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use reqwest::header::{CONTENT_RANGE, CONTENT_TYPE, ORIGIN, RANGE, USER_AGENT};
use serde_json::Value;

pub const IOS_USER_AGENT: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
pub const VISIONOS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
pub const IOS_HEAD_MAX_BYTES: u64 = 1_048_576;
pub const PREWARM_HEAD_BYTES: u64 = 262_144;
pub const STREAM_START_MIN_BYTES: u64 = 32_768;
pub const STREAM_READ_CHUNK_BYTES: usize = 16_384;

const IOS_PLAYER_ENDPOINT: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const VISIONOS_VISITOR_ID_ENDPOINT: &str =
    "https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false";
const IOS_CLIENT_NAME_HEADER: &str = "X-YouTube-Client-Name";
const IOS_CLIENT_VERSION_HEADER: &str = "X-YouTube-Client-Version";
const VISITOR_ID_HEADER: &str = "X-Goog-Visitor-Id";
const IOS_CLIENT_NAME_ID: &str = "5";
const IOS_CLIENT_VERSION: &str = "20.10.4";
const VISIONOS_CLIENT_NAME: &str = "VISIONOS";
const VISIONOS_CLIENT_NAME_ID: &str = "101";
const VISIONOS_CLIENT_VERSION: &str = "1.02";
const VISIONOS_DEVICE_MAKE: &str = "Apple";
const VISIONOS_DEVICE_MODEL: &str = "RealityDevice17,1";
const VISIONOS_OS_NAME: &str = "visionOS";
const VISIONOS_OS_VERSION: &str = "26.5.23O471";
const VISITOR_DATA_TTL: Duration = Duration::from_secs(30 * 60);
const YOUTUBE_ORIGIN: &str = "https://www.youtube.com";

const PREWARM_CACHE_MAX_ENTRIES: usize = 16;
const PREWARM_CACHE_TTL: Duration = Duration::from_secs(20 * 60);
const PREWARM_QUEUE_MAX_LEN: usize = 12;
const PREWARM_WORKER_COUNT: usize = 2;
const IN_FLIGHT_WAIT_SLICE: Duration = Duration::from_millis(25);
const IN_FLIGHT_MAX_WAIT: Duration = Duration::from_millis(2_500);
const ACTIVE_PLAYBACK_YIELD_SLICE: Duration = Duration::from_millis(50);
const ACTIVE_PLAYBACK_YIELD_MAX: Duration = Duration::from_millis(400);

const VISIONOS_STREAM_CACHE_TTL: Duration = Duration::from_secs(20 * 60);
const VISIONOS_STREAM_CACHE_MAX_ENTRIES: usize = 64;
const VISIONOS_PREWARM_QUEUE_MAX_LEN: usize = 32;
const VISIONOS_PREWARM_WORKER_COUNT: usize = 3;
const VISIONOS_IN_FLIGHT_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct IosFastStream {
    pub video_id: String,
    pub itag: u32,
    pub url: String,
    pub ext: String,
    pub acodec: String,
    pub bitrate_kbps: Option<u32>,
    pub content_length: Option<u64>,
    pub duration_secs: Option<f64>,
    pub user_agent: String,
}

#[derive(Clone)]
pub struct PrewarmedHead {
    pub stream: IosFastStream,
    pub bytes: Arc<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VisionOsPlaybackStream {
    pub video_id: String,
    pub url: String,
    pub fallback_url: Option<String>,
    pub user_agent: String,
    pub codec: String,
    pub bitrate_kbps: Option<u32>,
    pub duration_secs: Option<f64>,
    pub ext: String,
}

struct CachedVisitorData {
    value: String,
    fetched_at: Instant,
}

struct VisitorFetchState {
    cached: Option<CachedVisitorData>,
    in_flight: bool,
    fetch_seq: u64,
    last_result: Option<(u64, Result<String, String>)>,
}

struct VisitorDataCache {
    state: Mutex<VisitorFetchState>,
    cv: Condvar,
}

struct VisitorFetchGuard<'a> {
    cache: &'a VisitorDataCache,
    seq: u64,
    finished: bool,
}

impl VisitorFetchGuard<'_> {
    fn finish(mut self, result: Result<String, String>) {
        self.finished = true;
        {
            let mut state = lock_unpoison(&self.cache.state);
            state.in_flight = false;
            if let Ok(ref value) = result {
                state.cached = Some(CachedVisitorData {
                    value: value.clone(),
                    fetched_at: Instant::now(),
                });
            }
            state.last_result = Some((self.seq, result));
        }
        self.cache.cv.notify_all();
    }
}

impl Drop for VisitorFetchGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut state = lock_unpoison(&self.cache.state);
            state.in_flight = false;
            state.last_result = Some((
                self.seq,
                Err("VISIONOS visitor_id fetch aborted unexpectedly.".to_string()),
            ));
        }
        self.cache.cv.notify_all();
    }
}

impl VisitorDataCache {
    fn new() -> Self {
        Self {
            state: Mutex::new(VisitorFetchState {
                cached: None,
                in_flight: false,
                fetch_seq: 0,
                last_result: None,
            }),
            cv: Condvar::new(),
        }
    }

    fn is_fresh_or_in_flight(&self) -> bool {
        let state = lock_unpoison(&self.state);
        state.in_flight
            || state.cached.as_ref().is_some_and(|entry| {
                Instant::now().saturating_duration_since(entry.fetched_at) < VISITOR_DATA_TTL
            })
    }

    fn invalidate(&self, expected: &str) {
        let mut state = lock_unpoison(&self.state);
        if state
            .cached
            .as_ref()
            .is_some_and(|entry| entry.value == expected)
        {
            state.cached = None;
        }
    }

    fn get_or_fetch_with<F>(&self, fetcher: F) -> Result<(String, bool), String>
    where
        F: FnOnce() -> Result<String, String>,
    {
        let fetch_seq = {
            let mut state = lock_unpoison(&self.state);
            if let Some(entry) = state.cached.as_ref()
                && Instant::now().saturating_duration_since(entry.fetched_at) < VISITOR_DATA_TTL
            {
                return Ok((entry.value.clone(), true));
            }

            if state.in_flight {
                let target_seq = state.fetch_seq;
                while state.in_flight && state.fetch_seq == target_seq {
                    state = wait_unpoison(&self.cv, state);
                }
                if let Some((seq, ref res)) = state.last_result
                    && seq == target_seq
                {
                    return match res {
                        Ok(value) => Ok((value.clone(), false)),
                        Err(err) => Err(err.clone()),
                    };
                }
                if let Some(entry) = state.cached.as_ref()
                    && Instant::now().saturating_duration_since(entry.fetched_at) < VISITOR_DATA_TTL
                {
                    return Ok((entry.value.clone(), true));
                }
                return Err("VISIONOS visitor_id fetch produced no result.".to_string());
            }

            state.in_flight = true;
            state.fetch_seq = state.fetch_seq.wrapping_add(1);
            state.fetch_seq
        };

        let guard = VisitorFetchGuard {
            cache: self,
            seq: fetch_seq,
            finished: false,
        };
        let result = fetcher();
        guard.finish(result.clone());
        result.map(|value| (value, false))
    }
}

fn visionos_visitor_cache() -> &'static VisitorDataCache {
    static CACHE: OnceLock<VisitorDataCache> = OnceLock::new();
    CACHE.get_or_init(VisitorDataCache::new)
}

static VISIONOS_VISITOR_PREWARM_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct AtomicBoolResetGuard(&'static AtomicBool);

impl Drop for AtomicBoolResetGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub fn prewarm_visionos_visitor_data_async() {
    if visionos_visitor_cache().is_fresh_or_in_flight() {
        return;
    }

    if VISIONOS_VISITOR_PREWARM_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    if thread::Builder::new()
        .name("visionos-visitor-prewarm".to_string())
        .spawn(|| {
            let _guard = AtomicBoolResetGuard(&VISIONOS_VISITOR_PREWARM_IN_FLIGHT);
            let _ = get_or_fetch_visionos_visitor_data();
        })
        .is_err()
    {
        VISIONOS_VISITOR_PREWARM_IN_FLIGHT.store(false, Ordering::Release);
    }
}

type VisionOsCacheKey = (String, crate::models::AudioQuality);
type VisionOsStreamResolver = dyn Fn(&str, crate::models::AudioQuality) -> Result<VisionOsPlaybackStream, String>
    + Send
    + Sync;

struct CachedVisionOsEntry {
    stream: VisionOsPlaybackStream,
    inserted_at: Instant,
    last_used_seq: u64,
    resolve_seq: u64,
}

struct InFlightSlotState {
    completed: bool,
    result: Option<Result<VisionOsPlaybackStream, String>>,
}

struct InFlightSlot {
    state: Mutex<InFlightSlotState>,
    cv: Condvar,
}

impl InFlightSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(InFlightSlotState {
                completed: false,
                result: None,
            }),
            cv: Condvar::new(),
        }
    }

    fn complete(&self, result: Result<VisionOsPlaybackStream, String>) {
        {
            let mut guard = lock_unpoison(&self.state);
            guard.result = Some(result);
            guard.completed = true;
        }
        self.cv.notify_all();
    }
}

struct ActiveSlot {
    key: VisionOsCacheKey,
    resolve_seq: u64,
    slot: Arc<InFlightSlot>,
}

struct VisionOsStreamCacheState {
    cache: HashMap<VisionOsCacheKey, CachedVisionOsEntry>,
    access_seq: u64,
    resolve_seq: u64,
    min_resolve_seq: HashMap<VisionOsCacheKey, u64>,
    queue: VecDeque<VisionOsCacheKey>,
    in_flight: HashMap<VisionOsCacheKey, Arc<InFlightSlot>>,
    active_slots: Vec<ActiveSlot>,
    shutdown: bool,
    workers_spawned: bool,
}

impl VisionOsStreamCacheState {
    fn next_resolve_seq(&mut self) -> u64 {
        self.resolve_seq = self.resolve_seq.wrapping_add(1);
        self.resolve_seq
    }

    fn prune_min_resolve_seq(&mut self, key: &VisionOsCacheKey) {
        if let Some(&min_seq) = self.min_resolve_seq.get(key) {
            let has_older_in_flight = self
                .active_slots
                .iter()
                .any(|active| &active.key == key && active.resolve_seq < min_seq);
            if !has_older_in_flight {
                self.min_resolve_seq.remove(key);
            }
        }
    }
}

struct VisionOsStreamCacheInner {
    resolver: Arc<VisionOsStreamResolver>,
    is_shutdown: AtomicBool,
    state: Mutex<VisionOsStreamCacheState>,
    queue_cv: Condvar,
}

struct InFlightGuard {
    inner: Arc<VisionOsStreamCacheInner>,
    key: VisionOsCacheKey,
    slot: Arc<InFlightSlot>,
    resolve_seq: u64,
    finished: bool,
}

impl InFlightGuard {
    fn finish(mut self, result: Result<VisionOsPlaybackStream, String>) {
        self.finished = true;
        {
            let mut state = lock_unpoison(&self.inner.state);
            if state
                .in_flight
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.slot))
            {
                state.in_flight.remove(&self.key);
            }
            state
                .active_slots
                .retain(|active| !Arc::ptr_eq(&active.slot, &self.slot));
            if !state.shutdown
                && let Ok(ref stream) = result
            {
                insert_visionos_entry(
                    &mut state,
                    self.key.clone(),
                    stream.clone(),
                    Instant::now(),
                    self.resolve_seq,
                );
            }
            state.prune_min_resolve_seq(&self.key);
        }
        self.slot.complete(result);
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut state = lock_unpoison(&self.inner.state);
            if state
                .in_flight
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.slot))
            {
                state.in_flight.remove(&self.key);
            }
            state
                .active_slots
                .retain(|active| !Arc::ptr_eq(&active.slot, &self.slot));
            state.prune_min_resolve_seq(&self.key);
        }
        self.slot.complete(Err(
            "VisionOS stream resolution aborted unexpectedly.".to_string(),
        ));
    }
}

pub struct VisionOsStreamCache {
    inner: Arc<VisionOsStreamCacheInner>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for VisionOsStreamCache {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl VisionOsStreamCache {
    pub fn new() -> Arc<Self> {
        Self::with_resolver(resolve_visionos_playback_stream)
    }

    pub fn with_resolver<F>(resolver: F) -> Arc<Self>
    where
        F: Fn(&str, crate::models::AudioQuality) -> Result<VisionOsPlaybackStream, String>
            + Send
            + Sync
            + 'static,
    {
        Arc::new(Self {
            inner: Arc::new(VisionOsStreamCacheInner {
                resolver: Arc::new(resolver),
                is_shutdown: AtomicBool::new(false),
                state: Mutex::new(VisionOsStreamCacheState {
                    cache: HashMap::with_capacity(VISIONOS_STREAM_CACHE_MAX_ENTRIES),
                    access_seq: 0,
                    resolve_seq: 0,
                    min_resolve_seq: HashMap::new(),
                    queue: VecDeque::with_capacity(VISIONOS_PREWARM_QUEUE_MAX_LEN),
                    in_flight: HashMap::with_capacity(VISIONOS_PREWARM_WORKER_COUNT + 4),
                    active_slots: Vec::with_capacity(VISIONOS_PREWARM_WORKER_COUNT + 4),
                    shutdown: false,
                    workers_spawned: false,
                }),
                queue_cv: Condvar::new(),
            }),
            workers: Mutex::new(Vec::new()),
        })
    }

    pub fn resolve(
        &self,
        video_id: &str,
        quality: crate::models::AudioQuality,
        bypass_cache: bool,
    ) -> Result<VisionOsPlaybackStream, String> {
        let trimmed = video_id.trim();
        if trimmed.is_empty() {
            return Err("video_id cannot be empty".to_string());
        }

        let key = (trimmed.to_string(), quality);

        if bypass_cache {
            let (slot, resolve_seq) = {
                let mut state = lock_unpoison(&self.inner.state);
                if state.shutdown {
                    return Err("VisionOS stream cache has been shut down.".to_string());
                }
                state.cache.remove(&key);
                if let Some(pos) = state.queue.iter().position(|queued| queued == &key) {
                    state.queue.remove(pos);
                }
                let resolve_seq = state.next_resolve_seq();
                state.min_resolve_seq.insert(key.clone(), resolve_seq);
                let slot = Arc::new(InFlightSlot::new());
                state.in_flight.insert(key.clone(), Arc::clone(&slot));
                state.active_slots.push(ActiveSlot {
                    key: key.clone(),
                    resolve_seq,
                    slot: Arc::clone(&slot),
                });
                (slot, resolve_seq)
            };

            let guard = InFlightGuard {
                inner: Arc::clone(&self.inner),
                key,
                slot,
                resolve_seq,
                finished: false,
            };
            let result = (self.inner.resolver)(trimmed, quality);
            guard.finish(result.clone());
            return result;
        }

        enum ResolveAction {
            Hit(VisionOsPlaybackStream),
            Wait(Arc<InFlightSlot>),
            Fetch {
                slot: Arc<InFlightSlot>,
                resolve_seq: u64,
            },
        }

        let action = {
            let mut state = lock_unpoison(&self.inner.state);
            if state.shutdown {
                return Err("VisionOS stream cache has been shut down.".to_string());
            }
            let now = Instant::now();
            if let Some(stream) = get_fresh_visionos_entry(&mut state, &key, now) {
                ResolveAction::Hit(stream)
            } else if let Some(slot) = state.in_flight.get(&key) {
                ResolveAction::Wait(Arc::clone(slot))
            } else {
                if let Some(pos) = state.queue.iter().position(|queued| queued == &key) {
                    state.queue.remove(pos);
                }
                let slot = Arc::new(InFlightSlot::new());
                let resolve_seq = state.next_resolve_seq();
                state.in_flight.insert(key.clone(), Arc::clone(&slot));
                state.active_slots.push(ActiveSlot {
                    key: key.clone(),
                    resolve_seq,
                    slot: Arc::clone(&slot),
                });
                ResolveAction::Fetch { slot, resolve_seq }
            }
        };

        match action {
            ResolveAction::Hit(stream) => Ok(stream),
            ResolveAction::Wait(slot) => self.wait_for_in_flight_slot(&slot, trimmed),
            ResolveAction::Fetch { slot, resolve_seq } => {
                let guard = InFlightGuard {
                    inner: Arc::clone(&self.inner),
                    key,
                    slot,
                    resolve_seq,
                    finished: false,
                };
                let result = (self.inner.resolver)(trimmed, quality);
                guard.finish(result.clone());
                result
            }
        }
    }

    pub fn enqueue_prewarm(
        self: &Arc<Self>,
        video_ids: Vec<String>,
        quality: crate::models::AudioQuality,
    ) -> usize {
        if video_ids.is_empty() || self.inner.is_shutdown.load(Ordering::Acquire) {
            return 0;
        }

        let (queued_count, need_spawn) = {
            let mut state = lock_unpoison(&self.inner.state);
            if state.shutdown {
                return 0;
            }
            let now = Instant::now();
            let mut queued_count = 0usize;

            for raw_id in video_ids {
                if state.queue.len() >= VISIONOS_PREWARM_QUEUE_MAX_LEN {
                    break;
                }
                let trimmed = raw_id.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let key = (trimmed.to_string(), quality);
                if touch_fresh_visionos_entry(&mut state, &key, now) {
                    continue;
                }
                if state.in_flight.contains_key(&key) {
                    continue;
                }
                if state.queue.iter().any(|queued| queued == &key) {
                    continue;
                }
                state.queue.push_back(key);
                queued_count += 1;
            }

            let need_spawn = queued_count > 0 && !state.workers_spawned;
            (queued_count, need_spawn)
        };

        if queued_count > 0 {
            if need_spawn {
                self.ensure_workers_spawned();
            }
            if queued_count == 1 {
                self.inner.queue_cv.notify_one();
            } else {
                self.inner.queue_cv.notify_all();
            }
        }

        queued_count
    }

    pub fn shutdown(&self) {
        self.inner.is_shutdown.store(true, Ordering::Release);
        let in_flight_slots: Vec<Arc<InFlightSlot>> = {
            let mut state = lock_unpoison(&self.inner.state);
            state.shutdown = true;
            state.queue.clear();
            state
                .active_slots
                .iter()
                .map(|active| Arc::clone(&active.slot))
                .collect()
        };
        self.inner.queue_cv.notify_all();
        for slot in in_flight_slots {
            // Acquire slot state briefly after storing is_shutdown so waiting callers cannot miss the wakeup.
            let _guard = lock_unpoison(&slot.state);
            drop(_guard);
            slot.cv.notify_all();
        }

        // Detach worker threads so shutdown returns immediately without blocking on network I/O.
        let handles = std::mem::take(&mut *lock_unpoison(&self.workers));
        drop(handles);
    }

    fn wait_for_in_flight_slot(
        &self,
        slot: &InFlightSlot,
        video_id: &str,
    ) -> Result<VisionOsPlaybackStream, String> {
        let deadline = Instant::now() + VISIONOS_IN_FLIGHT_WAIT_TIMEOUT;
        let mut guard = lock_unpoison(&slot.state);
        loop {
            if guard.completed {
                return guard.result.clone().unwrap_or_else(|| {
                    Err(format!(
                        "in-flight VisionOS stream resolution produced no result for {video_id}"
                    ))
                });
            }
            if self.inner.is_shutdown.load(Ordering::Acquire) {
                return Err("VisionOS stream cache has been shut down.".to_string());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "timed out waiting for in-flight VisionOS stream resolution for {video_id}"
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            guard = wait_timeout_unpoison(&slot.cv, guard, remaining);
        }
    }

    fn ensure_workers_spawned(&self) {
        let mut workers = lock_unpoison(&self.workers);
        {
            let mut state = lock_unpoison(&self.inner.state);
            if state.shutdown || state.workers_spawned {
                return;
            }
            state.workers_spawned = true;
        }

        for idx in 0..VISIONOS_PREWARM_WORKER_COUNT {
            let inner = Arc::clone(&self.inner);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("visionos-stream-prewarm-{idx}"))
                .spawn(move || visionos_prewarm_worker_loop(inner))
            {
                workers.push(handle);
            }
        }

        if workers.is_empty() {
            let mut state = lock_unpoison(&self.inner.state);
            state.workers_spawned = false;
        }
    }
}

fn visionos_prewarm_worker_loop(inner: Arc<VisionOsStreamCacheInner>) {
    loop {
        let (key, slot, resolve_seq) = {
            let mut state = lock_unpoison(&inner.state);
            loop {
                if state.shutdown {
                    return;
                }
                let now = Instant::now();
                let mut chosen = None;
                while let Some(candidate) = state.queue.pop_front() {
                    if state.in_flight.contains_key(&candidate) {
                        continue;
                    }
                    if touch_fresh_visionos_entry(&mut state, &candidate, now) {
                        continue;
                    }
                    let slot = Arc::new(InFlightSlot::new());
                    let resolve_seq = state.next_resolve_seq();
                    state.in_flight.insert(candidate.clone(), Arc::clone(&slot));
                    state.active_slots.push(ActiveSlot {
                        key: candidate.clone(),
                        resolve_seq,
                        slot: Arc::clone(&slot),
                    });
                    chosen = Some((candidate, slot, resolve_seq));
                    break;
                }
                if let Some(item) = chosen {
                    break item;
                }
                state = wait_unpoison(&inner.queue_cv, state);
            }
        };

        let guard = InFlightGuard {
            inner: Arc::clone(&inner),
            key: key.clone(),
            slot,
            resolve_seq,
            finished: false,
        };
        let result = (inner.resolver)(&key.0, key.1);
        guard.finish(result);
    }
}

fn touch_fresh_visionos_entry(
    state: &mut VisionOsStreamCacheState,
    key: &VisionOsCacheKey,
    now: Instant,
) -> bool {
    let is_fresh = state.cache.get(key).is_some_and(|entry| {
        now.saturating_duration_since(entry.inserted_at) < VISIONOS_STREAM_CACHE_TTL
    });

    if is_fresh {
        state.access_seq = state.access_seq.wrapping_add(1);
        let seq = state.access_seq;
        if let Some(entry) = state.cache.get_mut(key) {
            entry.last_used_seq = seq;
        }
        return true;
    }

    state.cache.remove(key);
    false
}

fn get_fresh_visionos_entry(
    state: &mut VisionOsStreamCacheState,
    key: &VisionOsCacheKey,
    now: Instant,
) -> Option<VisionOsPlaybackStream> {
    if !touch_fresh_visionos_entry(state, key, now) {
        return None;
    }
    state.cache.get(key).map(|entry| entry.stream.clone())
}

fn insert_visionos_entry(
    state: &mut VisionOsStreamCacheState,
    key: VisionOsCacheKey,
    stream: VisionOsPlaybackStream,
    now: Instant,
    resolve_seq: u64,
) {
    state.cache.retain(|_, entry| {
        now.saturating_duration_since(entry.inserted_at) < VISIONOS_STREAM_CACHE_TTL
    });

    if let Some(&min_seq) = state.min_resolve_seq.get(&key)
        && resolve_seq < min_seq
    {
        return;
    }

    if let Some(existing) = state.cache.get(&key)
        && existing.resolve_seq > resolve_seq
    {
        return;
    }

    state.access_seq = state.access_seq.wrapping_add(1);
    let seq = state.access_seq;
    state.cache.insert(
        key.clone(),
        CachedVisionOsEntry {
            stream,
            inserted_at: now,
            last_used_seq: seq,
            resolve_seq,
        },
    );
    state.prune_min_resolve_seq(&key);

    while state.cache.len() > VISIONOS_STREAM_CACHE_MAX_ENTRIES {
        let oldest_key = state
            .cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_used_seq)
            .map(|(k, _)| k.clone());
        match oldest_key {
            Some(k) => {
                state.cache.remove(&k);
            }
            None => break,
        }
    }
}

pub fn ios_http_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    match CLIENT.get_or_init(|| {
        let builder = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(6);
        #[cfg(not(target_os = "ios"))]
        let builder = builder.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        builder
            .build()
            .map_err(|e| format!("failed to build iOS HTTP client: {e}"))
    }) {
        Ok(client) => Ok(client),
        Err(err) => Err(err.clone()),
    }
}

fn post_ios_player_json(video_id: &str) -> Result<Value, String> {
    let trimmed = video_id.trim();
    if trimmed.is_empty() {
        return Err("video_id cannot be empty".to_string());
    }

    let payload = serde_json::json!({
        "videoId": trimmed,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": {
            "client": {
                "clientName": "IOS",
                "clientVersion": IOS_CLIENT_VERSION,
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82",
                "hl": "en",
                "gl": "US"
            }
        }
    });
    let body = serde_json::to_vec(&payload)
        .map_err(|e| format!("failed to serialize iOS player payload for {trimmed}: {e}"))?;

    let client = ios_http_client()?;
    let resp = client
        .post(IOS_PLAYER_ENDPOINT)
        .header(CONTENT_TYPE, "application/json")
        .header(USER_AGENT, IOS_USER_AGENT)
        .header(IOS_CLIENT_NAME_HEADER, IOS_CLIENT_NAME_ID)
        .header(IOS_CLIENT_VERSION_HEADER, IOS_CLIENT_VERSION)
        .header(ORIGIN, YOUTUBE_ORIGIN)
        .body(body)
        .send()
        .map_err(|e| format!("iOS player request failed for {trimmed}: {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "iOS player endpoint returned HTTP {status} for {trimmed}"
        ));
    }

    resp.json()
        .map_err(|e| format!("failed to parse iOS player JSON for {trimmed}: {e}"))
}

pub fn resolve_ios_fast_stream(video_id: &str) -> Result<IosFastStream, String> {
    let trimmed = video_id.trim();
    let json = post_ios_player_json(trimmed)?;
    parse_ios_player_response(trimmed, &json)
}

pub fn fetch_ios_track_metadata(video_id: &str) -> Result<crate::models::Track, String> {
    let trimmed = video_id.trim();
    let json = post_ios_player_json(trimmed)?;
    parse_ios_track_metadata(trimmed, &json)
}

fn parse_ios_track_metadata(video_id: &str, json: &Value) -> Result<crate::models::Track, String> {
    let Some(details) = json.get("videoDetails") else {
        let playability = json.get("playabilityStatus");
        let status = playability
            .and_then(|p| p.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN");
        let reason = playability
            .and_then(|p| p.get("reason"))
            .and_then(Value::as_str)
            .or_else(|| {
                playability
                    .and_then(|p| p.get("messages"))
                    .and_then(Value::as_array)
                    .and_then(|msgs| msgs.first())
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());
        return Err(match reason {
            Some(r) => format!(
                "iOS player response missing videoDetails for {video_id} (status={status}: {r})"
            ),
            None => format!(
                "iOS player response missing videoDetails for {video_id} (status={status})"
            ),
        });
    };

    let resolved_video_id = details
        .get("videoId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(video_id)
        .to_string();

    let title = details
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("iOS player videoDetails missing title for {video_id}"))?
        .to_string();

    let raw_author = details
        .get("author")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cleaned_author = clean_topic_author(raw_author);
    let artist = if cleaned_author.is_empty() {
        "Unknown Artist".to_string()
    } else {
        cleaned_author
    };

    let duration_secs = parse_u64_field(details.get("lengthSeconds"))
        .map(|s| s as f64)
        .or_else(|| parse_f64_field(details.get("lengthSeconds")))
        .filter(|d| d.is_finite() && *d > 0.0);
    let duration_text = duration_secs.map(crate::models::format_seconds);

    let thumbnail_url = details
        .get("thumbnail")
        .and_then(|t| t.get("thumbnails"))
        .and_then(Value::as_array)
        .and_then(|thumbs| {
            thumbs
                .iter()
                .enumerate()
                .filter_map(|(idx, item)| {
                    let url = item
                        .get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    let width = parse_u64_field(item.get("width")).unwrap_or(0);
                    let height = parse_u64_field(item.get("height")).unwrap_or(0);
                    let area = width.saturating_mul(height);
                    Some((area, width, height, idx, url))
                })
                .max_by_key(|&(area, width, height, idx, _)| (area, width, height, idx))
                .map(|(_, _, _, _, url)| url.to_string())
        });

    Ok(crate::models::Track {
        provider: crate::models::MusicProvider::YouTubeMusic,
        video_id: resolved_video_id,
        title,
        artist,
        artist_browse_id: None,
        album: None,
        album_browse_id: None,
        duration_text,
        duration_secs,
        thumbnail_url,
        playlist_id: None,
        set_video_id: None,
        is_liked: false,
    })
}

fn clean_topic_author(raw: &str) -> String {
    let trimmed = raw.trim();
    const TOPIC_SUFFIX: &str = " - Topic";
    if let Some(split) = trimmed.len().checked_sub(TOPIC_SUFFIX.len())
        && trimmed.is_char_boundary(split)
        && trimmed[split..].eq_ignore_ascii_case(TOPIC_SUFFIX)
    {
        let stripped = trimmed[..split].trim();
        if !stripped.is_empty() {
            return stripped.to_string();
        }
    }
    trimmed.to_string()
}

fn parse_ios_player_response(video_id: &str, json: &Value) -> Result<IosFastStream, String> {
    let playability = json.get("playabilityStatus");
    let playability_status = playability
        .and_then(|p| p.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");

    if playability_status != "OK" {
        let reason = playability
            .and_then(|p| p.get("reason"))
            .and_then(Value::as_str)
            .or_else(|| {
                playability
                    .and_then(|p| p.get("messages"))
                    .and_then(Value::as_array)
                    .and_then(|msgs| msgs.first())
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());

        return Err(match reason {
            Some(r) => {
                format!("iOS player playabilityStatus={playability_status} for {video_id}: {r}")
            }
            None => format!("iOS player playabilityStatus={playability_status} for {video_id}"),
        });
    }

    let formats = json
        .get("streamingData")
        .and_then(|s| s.get("adaptiveFormats"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            format!("iOS player response missing streamingData.adaptiveFormats for {video_id}")
        })?;

    struct Candidate<'a> {
        index: usize,
        itag: u32,
        bitrate: u64,
        is_mp4: bool,
        is_non_drc: bool,
        is_default_audio: bool,
        url: &'a str,
        mime_type: &'a str,
        raw: &'a Value,
    }

    let mut candidates = Vec::new();
    for (index, fmt) in formats.iter().enumerate() {
        let Some(url) = fmt
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(mime_type) = fmt.get("mimeType").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let mime_lower = mime_type.to_ascii_lowercase();
        if !mime_lower.starts_with("audio/") {
            continue;
        }

        let itag = parse_u64_field(fmt.get("itag"))
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let bitrate = parse_u64_field(fmt.get("bitrate")).unwrap_or(0);
        let is_mp4 = mime_lower.starts_with("audio/mp4");
        let is_non_drc = fmt
            .get("xtags")
            .and_then(Value::as_str)
            .is_none_or(|xtags| !xtags.contains("drc=1"));
        let is_default_audio = fmt
            .get("audioTrack")
            .and_then(|t| t.get("audioIsDefault"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        candidates.push(Candidate {
            index,
            itag,
            bitrate,
            is_mp4,
            is_non_drc,
            is_default_audio,
            url,
            mime_type,
            raw: fmt,
        });
    }

    let rank =
        |c: &&Candidate<'_>| (c.is_non_drc, c.is_default_audio, c.bitrate, Reverse(c.index));
    let selected = candidates
        .iter()
        .filter(|c| c.itag == 140)
        .max_by_key(rank)
        .or_else(|| candidates.iter().filter(|c| c.is_mp4).max_by_key(rank))
        .or_else(|| candidates.iter().max_by_key(rank))
        .ok_or_else(|| {
            format!("iOS player response had no direct audio adaptiveFormats for {video_id}")
        })?;

    let content_length = parse_u64_field(selected.raw.get("contentLength")).filter(|&n| n > 0);
    let duration_secs = parse_duration_secs(selected.raw, json);
    let bitrate_bps = parse_u64_field(selected.raw.get("averageBitrate"))
        .filter(|&n| n > 0)
        .or_else(|| (selected.bitrate > 0).then_some(selected.bitrate));
    let bitrate_kbps = bitrate_bps
        .map(|bps| bps.saturating_add(500) / 1000)
        .filter(|&kbps| kbps > 0)
        .and_then(|kbps| u32::try_from(kbps).ok());

    let mime_lower = selected.mime_type.to_ascii_lowercase();
    let ext = if mime_lower.starts_with("audio/mp4") {
        "m4a"
    } else if mime_lower.starts_with("audio/webm") {
        "webm"
    } else {
        "m4a"
    };

    let acodec = parse_codecs_from_mime(selected.mime_type).unwrap_or_else(|| {
        if ext == "webm" {
            "opus".to_string()
        } else {
            "mp4a.40.2".to_string()
        }
    });

    Ok(IosFastStream {
        video_id: video_id.to_string(),
        itag: selected.itag,
        url: selected.url.to_string(),
        ext: ext.to_string(),
        acodec,
        bitrate_kbps,
        content_length,
        duration_secs,
        user_agent: IOS_USER_AGENT.to_string(),
    })
}

fn parse_u64_field(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    value.as_str()?.trim().parse::<u64>().ok()
}

fn parse_f64_field(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    if let Some(n) = value.as_f64() {
        return Some(n);
    }
    value.as_str()?.trim().parse::<f64>().ok()
}

fn parse_duration_secs(selected_format: &Value, root: &Value) -> Option<f64> {
    let from_ms = parse_u64_field(selected_format.get("approxDurationMs"))
        .map(|ms| ms as f64 / 1000.0)
        .or_else(|| parse_f64_field(selected_format.get("approxDurationMs")).map(|ms| ms / 1000.0))
        .filter(|d| d.is_finite() && *d > 0.0);

    if from_ms.is_some() {
        return from_ms;
    }

    let length_val = root
        .get("videoDetails")
        .and_then(|v| v.get("lengthSeconds"));
    parse_u64_field(length_val)
        .map(|s| s as f64)
        .or_else(|| parse_f64_field(length_val))
        .filter(|d| d.is_finite() && *d > 0.0)
}

fn parse_codecs_from_mime(mime_type: &str) -> Option<String> {
    for param in mime_type.split(';').skip(1) {
        let trimmed = param.trim();
        let Some((key, raw_value)) = trimmed.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("codecs") {
            let value = raw_value.trim().trim_matches('"').trim_matches('\'').trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn parse_content_range_total(header_value: &str) -> Option<u64> {
    let total_part = header_value
        .rsplit_once('/')
        .map(|(_, total)| total.trim())?;
    if total_part == "*" {
        return None;
    }
    total_part.parse::<u64>().ok().filter(|&n| n > 0)
}

fn fetch_prewarmed_head(
    video_id: &str,
    is_shutdown: &AtomicBool,
) -> Result<PrewarmedHead, String> {
    if is_shutdown.load(Ordering::Acquire) {
        return Err("shutdown".to_string());
    }
    let trimmed = video_id.trim();
    if trimmed.is_empty() {
        return Err("video_id cannot be empty".to_string());
    }

    let mut stream = resolve_ios_fast_stream(trimmed)?;
    if is_shutdown.load(Ordering::Acquire) {
        return Err("shutdown".to_string());
    }
    let end = match stream.content_length {
        Some(len) if len > 0 => (PREWARM_HEAD_BYTES - 1).min(len - 1),
        _ => PREWARM_HEAD_BYTES - 1,
    };

    let client = ios_http_client()?;
    let mut resp = client
        .get(&stream.url)
        .header(USER_AGENT, IOS_USER_AGENT)
        .header(RANGE, format!("bytes=0-{end}"))
        .send()
        .map_err(|e| format!("failed to fetch prewarm head for {trimmed}: {e}"))?;
    if is_shutdown.load(Ordering::Acquire) {
        return Err("shutdown".to_string());
    }

    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "prewarm head request returned HTTP {status} for {trimmed}"
        ));
    }

    if stream.content_length.is_none() {
        if let Some(total) = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total)
        {
            stream.content_length = Some(total);
        } else if status.as_u16() == 200
            && let Some(total) = resp.content_length().filter(|&n| n > 0)
        {
            stream.content_length = Some(total);
        }
    }

    let max_bytes = PREWARM_HEAD_BYTES as usize;
    let initial_cap = ((end + 1) as usize).min(max_bytes);
    let mut bytes = Vec::with_capacity(initial_cap);
    let mut buf = [0u8; STREAM_READ_CHUNK_BYTES];

    while bytes.len() < max_bytes {
        if is_shutdown.load(Ordering::Acquire) {
            return Err("shutdown".to_string());
        }
        let remaining = max_bytes - bytes.len();
        let to_read = remaining.min(buf.len());
        let read_n = resp
            .read(&mut buf[..to_read])
            .map_err(|e| format!("failed to read prewarm head for {trimmed}: {e}"))?;
        if read_n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..read_n]);
    }
    if is_shutdown.load(Ordering::Acquire) {
        return Err("shutdown".to_string());
    }

    let min_required = match stream.content_length {
        Some(len) if len > 0 => STREAM_START_MIN_BYTES.min(len),
        _ => STREAM_START_MIN_BYTES,
    };
    if bytes.is_empty() || (bytes.len() as u64) < min_required {
        return Err(format!(
            "prewarmed head for {trimmed} too small: got {} bytes (expected at least {min_required})",
            bytes.len()
        ));
    }

    Ok(PrewarmedHead {
        stream,
        bytes: Arc::new(bytes),
    })
}

pub struct ActivePlaybackGuard {
    active_playbacks: Arc<AtomicUsize>,
}

impl Drop for ActivePlaybackGuard {
    fn drop(&mut self) {
        self.active_playbacks.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CachedHeadEntry {
    head: PrewarmedHead,
    inserted_at: Instant,
    last_used_seq: u64,
}

struct PrewarmerState {
    cache: HashMap<String, CachedHeadEntry>,
    access_seq: u64,
    queue: VecDeque<String>,
    in_flight: HashSet<String>,
    shutdown: bool,
    workers_spawned: bool,
}

struct PrewarmerInner {
    is_cached_on_disk: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    is_shutdown: AtomicBool,
    state: Mutex<PrewarmerState>,
    cv: Condvar,
    in_flight_cv: Condvar,
    active_playbacks: Arc<AtomicUsize>,
}

pub struct HeadPrewarmer {
    inner: Arc<PrewarmerInner>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for HeadPrewarmer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl HeadPrewarmer {
    pub fn new(is_cached_on_disk: Arc<dyn Fn(&str) -> bool + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(PrewarmerInner {
                is_cached_on_disk,
                is_shutdown: AtomicBool::new(false),
                state: Mutex::new(PrewarmerState {
                    cache: HashMap::with_capacity(PREWARM_CACHE_MAX_ENTRIES),
                    access_seq: 0,
                    queue: VecDeque::with_capacity(PREWARM_QUEUE_MAX_LEN),
                    in_flight: HashSet::with_capacity(PREWARM_WORKER_COUNT),
                    shutdown: false,
                    workers_spawned: false,
                }),
                cv: Condvar::new(),
                in_flight_cv: Condvar::new(),
                active_playbacks: Arc::new(AtomicUsize::new(0)),
            }),
            workers: Mutex::new(Vec::new()),
        })
    }

    pub fn enqueue(self: &Arc<Self>, video_id: String, high_priority: bool) {
        let trimmed = video_id.trim();
        if trimmed.is_empty() || self.inner.is_shutdown.load(Ordering::Acquire) {
            return;
        }

        let need_spawn = {
            let mut state = lock_unpoison(&self.inner.state);
            if state.shutdown {
                return;
            }
            let now = Instant::now();
            if touch_fresh_cached_head(&mut state, trimmed, now) {
                return;
            }
            if state.in_flight.contains(trimmed) {
                return;
            }

            if let Some(pos) = state.queue.iter().position(|id| id == trimmed) {
                if !high_priority {
                    return;
                }
                if pos > 0
                    && let Some(existing) = state.queue.remove(pos)
                {
                    state.queue.push_front(existing);
                }
            } else if high_priority {
                state.queue.push_front(trimmed.to_string());
                while state.queue.len() > PREWARM_QUEUE_MAX_LEN {
                    state.queue.pop_back();
                }
            } else if state.queue.len() < PREWARM_QUEUE_MAX_LEN {
                state.queue.push_back(trimmed.to_string());
            } else {
                return;
            }

            !state.workers_spawned
        };

        if need_spawn {
            self.ensure_workers_spawned();
        }
        self.inner.cv.notify_one();
    }

    pub fn prewarm_blocking(
        self: &Arc<Self>,
        video_id: &str,
    ) -> Result<PrewarmedHead, String> {
        let trimmed = video_id.trim();
        if trimmed.is_empty() {
            return Err("video_id cannot be empty".to_string());
        }

        let head = fetch_prewarmed_head(trimmed, &self.inner.is_shutdown)?;
        self.store_head(trimmed, head.clone());
        Ok(head)
    }

    pub fn get_or_wait_in_flight(
        &self,
        video_id: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Option<PrewarmedHead> {
        let trimmed = video_id.trim();
        if trimmed.is_empty() {
            return None;
        }

        let mut state = lock_unpoison(&self.inner.state);
        let now = Instant::now();
        if let Some(head) = get_fresh_cached_head(&mut state, trimmed, now) {
            return Some(head);
        }

        if let Some(pos) = state.queue.iter().position(|id| id == trimmed) {
            state.queue.remove(pos);
            return None;
        }

        if !state.in_flight.contains(trimmed) {
            return None;
        }

        let deadline = Instant::now() + IN_FLIGHT_MAX_WAIT;
        while state.in_flight.contains(trimmed) {
            if cancel() || state.shutdown {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait_for = IN_FLIGHT_WAIT_SLICE.min(deadline.saturating_duration_since(now));
            state = wait_timeout_unpoison(&self.inner.in_flight_cv, state, wait_for);
        }

        if cancel() {
            return None;
        }
        get_fresh_cached_head(&mut state, trimmed, Instant::now())
    }

    pub fn store_head(&self, video_id: &str, head: PrewarmedHead) {
        let trimmed = video_id.trim();
        if trimmed.is_empty() {
            return;
        }

        let mut state = lock_unpoison(&self.inner.state);
        if let Some(pos) = state.queue.iter().position(|id| id == trimmed) {
            state.queue.remove(pos);
        }
        insert_cached_head(&mut state, trimmed.to_string(), head, Instant::now());
    }

    pub fn begin_active_playback(&self) -> ActivePlaybackGuard {
        self.inner.active_playbacks.fetch_add(1, Ordering::AcqRel);
        ActivePlaybackGuard {
            active_playbacks: Arc::clone(&self.inner.active_playbacks),
        }
    }

    pub fn shutdown(&self) {
        self.inner.is_shutdown.store(true, Ordering::Release);
        {
            let mut state = lock_unpoison(&self.inner.state);
            state.shutdown = true;
            state.queue.clear();
        }
        self.inner.cv.notify_all();
        self.inner.in_flight_cv.notify_all();

        // Detach worker threads so shutdown returns immediately even when a worker
        // is blocked in a network syscall; workers hold only Arc<PrewarmerInner>.
        let handles = std::mem::take(&mut *lock_unpoison(&self.workers));
        drop(handles);
    }

    fn ensure_workers_spawned(&self) {
        let mut workers = lock_unpoison(&self.workers);
        {
            let mut state = lock_unpoison(&self.inner.state);
            if state.shutdown || state.workers_spawned {
                return;
            }
            state.workers_spawned = true;
        }

        for idx in 0..PREWARM_WORKER_COUNT {
            let inner = Arc::clone(&self.inner);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("ios-prewarm-{idx}"))
                .spawn(move || prewarm_worker_loop(inner))
            {
                workers.push(handle);
            }
        }

        if workers.is_empty() {
            let mut state = lock_unpoison(&self.inner.state);
            state.workers_spawned = false;
        }
    }
}

fn prewarm_worker_loop(inner: Arc<PrewarmerInner>) {
    loop {
        {
            let mut state = lock_unpoison(&inner.state);
            while state.queue.is_empty() && !state.shutdown {
                state = wait_unpoison(&inner.cv, state);
            }
            if state.shutdown {
                return;
            }
        }

        if inner.active_playbacks.load(Ordering::Acquire) > 0 {
            let yield_deadline = Instant::now() + ACTIVE_PLAYBACK_YIELD_MAX;
            while inner.active_playbacks.load(Ordering::Acquire) > 0 {
                let now = Instant::now();
                if now >= yield_deadline {
                    break;
                }
                let mut state = lock_unpoison(&inner.state);
                if state.shutdown {
                    return;
                }
                let slice =
                    ACTIVE_PLAYBACK_YIELD_SLICE.min(yield_deadline.saturating_duration_since(now));
                // Wait on in_flight_cv so shutdown wakes immediately without enqueue spuriously waking.
                state = wait_timeout_unpoison(&inner.in_flight_cv, state, slice);
                if state.shutdown {
                    return;
                }
            }
        }

        let Some(video_id) = ({
            let mut state = lock_unpoison(&inner.state);
            if state.shutdown {
                return;
            }
            let now = Instant::now();
            let mut chosen = None;
            while let Some(candidate) = state.queue.pop_front() {
                if state.in_flight.contains(&candidate) {
                    continue;
                }
                if touch_fresh_cached_head(&mut state, &candidate, now) {
                    continue;
                }
                state.in_flight.insert(candidate.clone());
                chosen = Some(candidate);
                break;
            }
            chosen
        }) else {
            continue;
        };

        if inner.is_shutdown.load(Ordering::Acquire) || (inner.is_cached_on_disk)(&video_id) {
            {
                let mut state = lock_unpoison(&inner.state);
                state.in_flight.remove(&video_id);
            }
            inner.in_flight_cv.notify_all();
            if inner.is_shutdown.load(Ordering::Acquire) {
                return;
            }
            continue;
        }

        let result = fetch_prewarmed_head(&video_id, &inner.is_shutdown);

        {
            let mut state = lock_unpoison(&inner.state);
            state.in_flight.remove(&video_id);
            if !state.shutdown
                && let Ok(head) = result
            {
                insert_cached_head(&mut state, video_id, head, Instant::now());
            }
        }
        inner.in_flight_cv.notify_all();
    }
}

fn touch_fresh_cached_head(state: &mut PrewarmerState, video_id: &str, now: Instant) -> bool {
    let is_fresh = state
        .cache
        .get(video_id)
        .is_some_and(|entry| now.saturating_duration_since(entry.inserted_at) < PREWARM_CACHE_TTL);

    if is_fresh {
        state.access_seq = state.access_seq.wrapping_add(1);
        let seq = state.access_seq;
        if let Some(entry) = state.cache.get_mut(video_id) {
            entry.last_used_seq = seq;
        }
        return true;
    }

    state.cache.remove(video_id);
    false
}

fn get_fresh_cached_head(
    state: &mut PrewarmerState,
    video_id: &str,
    now: Instant,
) -> Option<PrewarmedHead> {
    if !touch_fresh_cached_head(state, video_id, now) {
        return None;
    }
    state.cache.get(video_id).map(|entry| entry.head.clone())
}

fn insert_cached_head(
    state: &mut PrewarmerState,
    video_id: String,
    head: PrewarmedHead,
    now: Instant,
) {
    state
        .cache
        .retain(|_, entry| now.saturating_duration_since(entry.inserted_at) < PREWARM_CACHE_TTL);

    state.access_seq = state.access_seq.wrapping_add(1);
    let seq = state.access_seq;
    state.cache.insert(
        video_id,
        CachedHeadEntry {
            head,
            inserted_at: now,
            last_used_seq: seq,
        },
    );

    while state.cache.len() > PREWARM_CACHE_MAX_ENTRIES {
        let oldest_key = state
            .cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_used_seq)
            .map(|(k, _)| k.clone());
        match oldest_key {
            Some(key) => {
                state.cache.remove(&key);
            }
            None => break,
        }
    }
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait_unpoison<'a, T>(cv: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    cv.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

fn wait_timeout_unpoison<'a, T>(
    cv: &Condvar,
    guard: MutexGuard<'a, T>,
    duration: Duration,
) -> MutexGuard<'a, T> {
    cv.wait_timeout(guard, duration)
        .unwrap_or_else(PoisonError::into_inner)
        .0
}

pub fn resolve_visionos_playback_stream(
    video_id: &str,
    quality: crate::models::AudioQuality,
) -> Result<VisionOsPlaybackStream, String> {
    let trimmed = video_id.trim();
    if trimmed.is_empty() {
        return Err("video_id cannot be empty".to_string());
    }

    let (visitor_data, was_cached) = get_or_fetch_visionos_visitor_data()?;
    let mut already_retried = false;
    let mut json = match post_visionos_player_json(trimmed, &visitor_data) {
        Ok(val) => val,
        Err(err) if was_cached => {
            already_retried = true;
            invalidate_visionos_visitor_data(&visitor_data);
            let (fresh_visitor_data, _) = get_or_fetch_visionos_visitor_data()?;
            post_visionos_player_json(trimmed, &fresh_visitor_data).map_err(|retry_err| {
                format!("{retry_err} (initial cached visitorData error: {err})")
            })?
        }
        Err(err) => return Err(err),
    };

    if playability_status_str(&json) != "OK" && was_cached && !already_retried {
        invalidate_visionos_visitor_data(&visitor_data);
        let (fresh_visitor_data, _) = get_or_fetch_visionos_visitor_data()?;
        json = post_visionos_player_json(trimmed, &fresh_visitor_data)?;
    }

    parse_visionos_player_response(trimmed, &json, quality, fetch_visionos_hls_manifest)
}

fn get_or_fetch_visionos_visitor_data() -> Result<(String, bool), String> {
    visionos_visitor_cache().get_or_fetch_with(fetch_visionos_visitor_data)
}

fn invalidate_visionos_visitor_data(expected: &str) {
    visionos_visitor_cache().invalidate(expected);
}

fn fetch_visionos_visitor_data() -> Result<String, String> {
    let payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": VISIONOS_CLIENT_NAME,
                "clientVersion": VISIONOS_CLIENT_VERSION,
                "hl": "en"
            }
        }
    });
    let body = serde_json::to_vec(&payload)
        .map_err(|e| format!("failed to serialize VISIONOS visitor_id payload: {e}"))?;

    let client = ios_http_client()?;
    let resp = client
        .post(VISIONOS_VISITOR_ID_ENDPOINT)
        .header(CONTENT_TYPE, "application/json")
        .header(USER_AGENT, VISIONOS_USER_AGENT)
        .header(IOS_CLIENT_NAME_HEADER, VISIONOS_CLIENT_NAME_ID)
        .header(IOS_CLIENT_VERSION_HEADER, VISIONOS_CLIENT_VERSION)
        .header(ORIGIN, YOUTUBE_ORIGIN)
        .body(body)
        .send()
        .map_err(|e| format!("VISIONOS visitor_id request failed: {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "VISIONOS visitor_id endpoint returned HTTP {status}"
        ));
    }

    let json: Value = resp
        .json()
        .map_err(|e| format!("failed to parse VISIONOS visitor_id JSON: {e}"))?;

    let visitor_data = json
        .get("responseContext")
        .and_then(|ctx| ctx.get("visitorData"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "VISIONOS visitor_id response missing responseContext.visitorData".to_string())?
        .to_string();

    Ok(visitor_data)
}

fn post_visionos_player_json(video_id: &str, visitor_data: &str) -> Result<Value, String> {
    let payload = serde_json::json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": {
            "client": {
                "clientName": VISIONOS_CLIENT_NAME,
                "clientVersion": VISIONOS_CLIENT_VERSION,
                "deviceMake": VISIONOS_DEVICE_MAKE,
                "deviceModel": VISIONOS_DEVICE_MODEL,
                "osName": VISIONOS_OS_NAME,
                "osVersion": VISIONOS_OS_VERSION,
                "userAgent": VISIONOS_USER_AGENT,
                "visitorData": visitor_data,
                "hl": "en",
                "gl": "US"
            }
        }
    });
    let body = serde_json::to_vec(&payload)
        .map_err(|e| format!("failed to serialize VISIONOS player payload for {video_id}: {e}"))?;

    let client = ios_http_client()?;
    let resp = client
        .post(IOS_PLAYER_ENDPOINT)
        .header(CONTENT_TYPE, "application/json")
        .header(USER_AGENT, VISIONOS_USER_AGENT)
        .header(IOS_CLIENT_NAME_HEADER, VISIONOS_CLIENT_NAME_ID)
        .header(IOS_CLIENT_VERSION_HEADER, VISIONOS_CLIENT_VERSION)
        .header(VISITOR_ID_HEADER, visitor_data)
        .header(ORIGIN, YOUTUBE_ORIGIN)
        .body(body)
        .send()
        .map_err(|e| format!("VISIONOS player request failed for {video_id}: {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "VISIONOS player endpoint returned HTTP {status} for {video_id}"
        ));
    }

    resp.json()
        .map_err(|e| format!("failed to parse VISIONOS player JSON for {video_id}: {e}"))
}

fn fetch_visionos_hls_manifest(manifest_url: &str) -> Result<String, String> {
    let client = ios_http_client()?;
    let resp = client
        .get(manifest_url)
        .header(USER_AGENT, VISIONOS_USER_AGENT)
        .send()
        .map_err(|e| format!("VISIONOS HLS manifest request failed: {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(format!("VISIONOS HLS manifest returned HTTP {status}"));
    }

    resp.text()
        .map_err(|e| format!("failed to read VISIONOS HLS manifest body: {e}"))
}

fn playability_status_str(json: &Value) -> &str {
    json.get("playabilityStatus")
        .and_then(|p| p.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN")
}

fn playability_error(client_label: &str, video_id: &str, json: &Value) -> String {
    let playability = json.get("playabilityStatus");
    let status = playability_status_str(json);
    let reason = playability
        .and_then(|p| p.get("reason"))
        .and_then(Value::as_str)
        .or_else(|| {
            playability
                .and_then(|p| p.get("messages"))
                .and_then(Value::as_array)
                .and_then(|msgs| msgs.first())
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match reason {
        Some(r) => format!("{client_label} player playabilityStatus={status} for {video_id}: {r}"),
        None => format!("{client_label} player playabilityStatus={status} for {video_id}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HlsAudioTrack {
    index: usize,
    uri: String,
    group_id: Option<String>,
    name: Option<String>,
    is_default: bool,
    group_itag: Option<u32>,
    is_drc: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct DirectAudioStream {
    url: String,
    codec: String,
    bitrate_kbps: Option<u32>,
    duration_secs: Option<f64>,
    ext: String,
}

fn parse_visionos_player_response<F>(
    video_id: &str,
    json: &Value,
    quality: crate::models::AudioQuality,
    fetch_hls: F,
) -> Result<VisionOsPlaybackStream, String>
where
    F: FnOnce(&str) -> Result<String, String>,
{
    if playability_status_str(json) != "OK" {
        return Err(playability_error("VISIONOS", video_id, json));
    }

    let streaming_data = json.get("streamingData");
    let direct_audio = select_visionos_direct_audio(json, quality);
    let adaptive_bitrates = collect_adaptive_audio_bitrates(json);

    let hls_manifest_url = streaming_data
        .and_then(|s| s.get("hlsManifestUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut hls_failure: Option<String> = None;

    if let Some(manifest_url) = hls_manifest_url {
        match fetch_hls(manifest_url) {
            Ok(manifest_body) => {
                let tracks = parse_hls_audio_tracks(&manifest_body, manifest_url);
                if let Some(selected) = select_hls_audio_track(&tracks, quality, &adaptive_bitrates)
                {
                    let codec = hls_codec_for_itag(selected.group_itag).to_string();
                    let bitrate_kbps = known_hls_bitrate_kbps(selected, &adaptive_bitrates)
                        .or_else(|| default_bitrate_kbps_for_itag(selected.group_itag));
                    let duration_secs = parse_visionos_duration_secs(json, selected.group_itag)
                        .or_else(|| direct_audio.as_ref().and_then(|d| d.duration_secs));

                    return Ok(VisionOsPlaybackStream {
                        video_id: video_id.to_string(),
                        url: selected.uri.clone(),
                        fallback_url: direct_audio.map(|d| d.url),
                        user_agent: VISIONOS_USER_AGENT.to_string(),
                        codec,
                        bitrate_kbps,
                        duration_secs,
                        ext: "m3u8".to_string(),
                    });
                }
                hls_failure = Some("HLS manifest contained no TYPE=AUDIO playlist".to_string());
            }
            Err(err) => {
                hls_failure = Some(err);
            }
        }
    }

    if let Some(direct) = direct_audio {
        return Ok(VisionOsPlaybackStream {
            video_id: video_id.to_string(),
            url: direct.url,
            fallback_url: None,
            user_agent: VISIONOS_USER_AGENT.to_string(),
            codec: direct.codec,
            bitrate_kbps: direct.bitrate_kbps,
            duration_secs: direct.duration_secs,
            ext: direct.ext,
        });
    }

    match hls_failure {
        Some(err) => Err(format!(
            "VISIONOS playback resolution failed for {video_id} ({err}) and no direct audio adaptiveFormats were available"
        )),
        None => Err(format!(
            "VISIONOS player response had no hlsManifestUrl or direct audio adaptiveFormats for {video_id}"
        )),
    }
}

fn parse_hls_attributes(input: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            if i < bytes.len() && bytes[i] == b',' {
                i += 1;
            }
            continue;
        }

        let key = input[key_start..i].trim().to_ascii_uppercase();
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let val = input[val_start..i].to_string();
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
            }
            val
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[val_start..i].trim().to_string()
        };

        if !key.is_empty() {
            attrs.push((key, value));
        }
    }

    attrs
}

fn resolve_hls_uri(raw_uri: &str, base_url: &str) -> String {
    let trimmed = raw_uri.trim();
    if trimmed
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || trimmed
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        return trimmed.to_string();
    }
    url::Url::parse(base_url)
        .and_then(|base| base.join(trimmed))
        .map(|u| u.to_string())
        .unwrap_or_else(|_| trimmed.to_string())
}

fn parse_hls_audio_tracks(manifest: &str, base_url: &str) -> Vec<HlsAudioTrack> {
    let mut tracks = Vec::new();
    for line in manifest.lines() {
        let trimmed = line.trim();
        let Some(raw_attrs) = trimmed.strip_prefix("#EXT-X-MEDIA:") else {
            continue;
        };

        let attrs = parse_hls_attributes(raw_attrs);
        let mut media_type: Option<&str> = None;
        let mut raw_uri: Option<&str> = None;
        let mut group_id: Option<String> = None;
        let mut name: Option<String> = None;
        let mut is_default = false;

        for (key, value) in &attrs {
            match key.as_str() {
                "TYPE" => media_type = Some(value.as_str()),
                "URI" => raw_uri = Some(value.as_str()),
                "GROUP-ID" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        group_id = Some(v.to_string());
                    }
                }
                "NAME" => {
                    let v = value.trim();
                    if !v.is_empty() {
                        name = Some(v.to_string());
                    }
                }
                "DEFAULT" => {
                    is_default = value.trim().eq_ignore_ascii_case("YES");
                }
                _ => {}
            }
        }

        if !media_type.is_some_and(|t| t.trim().eq_ignore_ascii_case("AUDIO")) {
            continue;
        }
        let Some(raw_uri) = raw_uri.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };

        let uri = resolve_hls_uri(raw_uri, base_url);
        let group_itag = parse_hls_group_itag(group_id.as_deref(), &uri);
        let is_drc = group_id.as_deref().is_some_and(has_drc_token)
            || name.as_deref().is_some_and(has_drc_token)
            || uri_has_drc(&uri);

        let index = tracks.len();
        tracks.push(HlsAudioTrack {
            index,
            uri,
            group_id,
            name,
            is_default,
            group_itag,
            is_drc,
        });
    }
    tracks
}

fn parse_hls_group_itag(group_id: Option<&str>, uri: &str) -> Option<u32> {
    if let Some(itag) = extract_uri_param(uri, "itag")
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .filter(|&v| v > 0)
    {
        return Some(itag);
    }

    if let Some(gid) = group_id.map(str::trim).filter(|s| !s.is_empty()) {
        let digits_len = gid.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len > 0 {
            let rest = &gid[digits_len..];
            if (rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric())
                && let Ok(itag) = gid[..digits_len].parse::<u32>()
                && itag > 0
            {
                return Some(itag);
            }
        }
        for token in gid.split(|c: char| !c.is_ascii_alphanumeric()) {
            if !token.is_empty()
                && token.bytes().all(|b| b.is_ascii_digit())
                && let Ok(itag) = token.parse::<u32>()
                && itag > 0
            {
                return Some(itag);
            }
        }
    }

    None
}

fn has_drc_token(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| token.eq_ignore_ascii_case("drc"))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_truthy_drc_value(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
}

fn xtags_has_drc(raw: &str) -> bool {
    let decoded = percent_decode_lossy(raw);
    for part in decoded.split([':', '&', ';', ',']) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=') {
            if key.trim().eq_ignore_ascii_case("drc") && is_truthy_drc_value(val) {
                return true;
            }
        } else if trimmed.eq_ignore_ascii_case("drc") {
            return true;
        }
    }
    false
}

fn segment_has_explicit_drc_assignment(segment: &str) -> bool {
    let decoded = percent_decode_lossy(segment);
    for part in decoded.split([':', '&', ';', ',']) {
        if let Some((key, val)) = part.trim().split_once('=')
            && key.trim().eq_ignore_ascii_case("drc")
            && is_truthy_drc_value(val)
        {
            return true;
        }
    }
    false
}

fn uri_has_drc(uri: &str) -> bool {
    if let Ok(parsed) = url::Url::parse(uri) {
        for (key, value) in parsed.query_pairs() {
            if key.eq_ignore_ascii_case("drc") && is_truthy_drc_value(&value) {
                return true;
            }
            if key.eq_ignore_ascii_case("xtags") && xtags_has_drc(&value) {
                return true;
            }
        }

        if let Some(segments) = parsed.path_segments() {
            let segs: Vec<&str> = segments.collect();
            for pair in segs.windows(2) {
                if pair[0].eq_ignore_ascii_case("drc") && is_truthy_drc_value(pair[1]) {
                    return true;
                }
                if pair[0].eq_ignore_ascii_case("xtags") && xtags_has_drc(pair[1]) {
                    return true;
                }
            }
            if segs
                .iter()
                .any(|seg| segment_has_explicit_drc_assignment(seg))
            {
                return true;
            }
        }
        return false;
    }

    let decoded = percent_decode_lossy(uri);
    let parts: Vec<&str> = decoded.split(['/', '?', '&']).collect();
    for pair in parts.windows(2) {
        if pair[0].eq_ignore_ascii_case("drc") && is_truthy_drc_value(pair[1]) {
            return true;
        }
        if pair[0].eq_ignore_ascii_case("xtags") && xtags_has_drc(pair[1]) {
            return true;
        }
    }
    parts
        .iter()
        .any(|part| segment_has_explicit_drc_assignment(part))
}

fn extract_uri_param(uri: &str, param_name: &str) -> Option<String> {
    let parsed = url::Url::parse(uri).ok()?;
    for (key, value) in parsed.query_pairs() {
        if key.eq_ignore_ascii_case(param_name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    let segs: Vec<&str> = parsed.path_segments()?.collect();
    for pair in segs.windows(2) {
        if pair[0].eq_ignore_ascii_case(param_name) {
            let trimmed = pair[1].trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn matching_adaptive_itag(hls_itag: u32) -> u32 {
    match hls_itag {
        234 => 140,
        233 => 139,
        235 => 141,
        other => other,
    }
}

fn hls_codec_for_itag(itag: Option<u32>) -> &'static str {
    match itag {
        Some(233 | 139) => "HE-AAC",
        _ => "AAC",
    }
}

fn default_bitrate_kbps_for_itag(itag: Option<u32>) -> Option<u32> {
    match itag {
        Some(235 | 141) => Some(256),
        Some(234 | 140) => Some(128),
        Some(233 | 139) => Some(48),
        _ => None,
    }
}

fn bitrate_kbps_from_hls_uri(uri: &str) -> Option<u32> {
    let clen = extract_uri_param(uri, "clen")?.trim().parse::<u64>().ok()?;
    let dur = extract_uri_param(uri, "dur")?.trim().parse::<f64>().ok()?;
    if clen == 0 || !dur.is_finite() || dur <= 0.0 {
        return None;
    }
    let kbps = ((clen as f64) * 8.0 / (dur * 1000.0)).round();
    if !kbps.is_finite() || kbps < 1.0 || kbps > f64::from(u32::MAX) {
        return None;
    }
    Some(kbps as u32)
}

fn known_hls_bitrate_kbps(
    track: &HlsAudioTrack,
    adaptive_bitrates: &HashMap<u32, u32>,
) -> Option<u32> {
    track
        .group_itag
        .and_then(|itag| {
            adaptive_bitrates
                .get(&matching_adaptive_itag(itag))
                .or_else(|| adaptive_bitrates.get(&itag))
                .copied()
        })
        .or_else(|| bitrate_kbps_from_hls_uri(&track.uri))
}

fn select_hls_audio_track<'a>(
    tracks: &'a [HlsAudioTrack],
    quality: crate::models::AudioQuality,
    adaptive_bitrates: &HashMap<u32, u32>,
) -> Option<&'a HlsAudioTrack> {
    match quality {
        crate::models::AudioQuality::Best | crate::models::AudioQuality::High => {
            tracks.iter().max_by_key(|track| {
                let tier: u8 = match track.group_itag {
                    Some(235 | 141) => 3,
                    Some(234 | 140) => 2,
                    Some(233 | 139) => 0,
                    _ => 1,
                };
                let known_kbps = known_hls_bitrate_kbps(track, adaptive_bitrates).unwrap_or(0);
                (
                    !track.is_drc,
                    track.is_default,
                    tier,
                    known_kbps,
                    Reverse(track.index),
                )
            })
        }
        crate::models::AudioQuality::Standard => tracks.iter().max_by_key(|track| {
            let tier: u8 = match track.group_itag {
                Some(233 | 139) => 3,
                Some(234 | 140) => 2,
                Some(235 | 141) => 0,
                _ => 1,
            };
            (!track.is_drc, track.is_default, tier, Reverse(track.index))
        }),
    }
}

fn format_bitrate_kbps(fmt: &Value) -> Option<u32> {
    let bitrate_bps = parse_u64_field(fmt.get("averageBitrate"))
        .filter(|&n| n > 0)
        .or_else(|| parse_u64_field(fmt.get("bitrate")).filter(|&n| n > 0))?;
    let kbps = bitrate_bps.saturating_add(500) / 1000;
    u32::try_from(kbps).ok().filter(|&n| n > 0)
}

pub(crate) fn adaptive_format_is_drc(fmt: &Value, url: Option<&str>) -> bool {
    if fmt.get("isDrc").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if fmt
        .get("xtags")
        .and_then(Value::as_str)
        .is_some_and(xtags_has_drc)
    {
        return true;
    }
    if let Some(track) = fmt.get("audioTrack")
        && (track
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(has_drc_token)
            || track
                .get("displayName")
                .and_then(Value::as_str)
                .is_some_and(has_drc_token))
    {
        return true;
    }
    url.is_some_and(uri_has_drc)
}

fn collect_adaptive_audio_bitrates(json: &Value) -> HashMap<u32, u32> {
    let mut best_by_itag: HashMap<u32, ((bool, bool, u32), u32)> = HashMap::new();
    let Some(formats) = json
        .get("streamingData")
        .and_then(|s| s.get("adaptiveFormats"))
        .and_then(Value::as_array)
    else {
        return HashMap::new();
    };

    for fmt in formats {
        let Some(mime) = fmt.get("mimeType").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if !mime.to_ascii_lowercase().starts_with("audio/") {
            continue;
        }
        let Some(itag) = parse_u64_field(fmt.get("itag"))
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
        else {
            continue;
        };
        let Some(kbps) = format_bitrate_kbps(fmt) else {
            continue;
        };
        let url = fmt.get("url").and_then(Value::as_str).map(str::trim);
        let is_non_drc = !adaptive_format_is_drc(fmt, url);
        let is_default = fmt
            .get("audioTrack")
            .and_then(|t| t.get("audioIsDefault"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rank = (is_non_drc, is_default, kbps);
        match best_by_itag.get(&itag) {
            Some(&(existing_rank, _)) if existing_rank >= rank => {}
            _ => {
                best_by_itag.insert(itag, (rank, kbps));
            }
        }
    }

    best_by_itag
        .into_iter()
        .map(|(itag, (_, kbps))| (itag, kbps))
        .collect()
}

fn parse_approx_duration_secs(fmt: &Value) -> Option<f64> {
    parse_u64_field(fmt.get("approxDurationMs"))
        .map(|ms| ms as f64 / 1000.0)
        .or_else(|| parse_f64_field(fmt.get("approxDurationMs")).map(|ms| ms / 1000.0))
        .filter(|d| d.is_finite() && *d > 0.0)
}

fn parse_visionos_duration_secs(json: &Value, preferred_itag: Option<u32>) -> Option<f64> {
    if let Some(formats) = json
        .get("streamingData")
        .and_then(|s| s.get("adaptiveFormats"))
        .and_then(Value::as_array)
    {
        if let Some(itag) = preferred_itag {
            let mapped = matching_adaptive_itag(itag);
            if let Some(dur) = formats.iter().find_map(|fmt| {
                let fmt_itag = parse_u64_field(fmt.get("itag"))
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                if fmt_itag == mapped || fmt_itag == itag {
                    parse_approx_duration_secs(fmt)
                } else {
                    None
                }
            }) {
                return Some(dur);
            }
        }

        if let Some(dur) = formats.iter().find_map(|fmt| {
            let is_audio = fmt
                .get("mimeType")
                .and_then(Value::as_str)
                .is_some_and(|m| m.trim().to_ascii_lowercase().starts_with("audio/"));
            if is_audio {
                parse_approx_duration_secs(fmt)
            } else {
                None
            }
        }) {
            return Some(dur);
        }

        if let Some(dur) = formats.iter().find_map(parse_approx_duration_secs) {
            return Some(dur);
        }
    }

    let length_val = json
        .get("videoDetails")
        .and_then(|v| v.get("lengthSeconds"));
    parse_u64_field(length_val)
        .map(|s| s as f64)
        .or_else(|| parse_f64_field(length_val))
        .filter(|d| d.is_finite() && *d > 0.0)
}

fn select_visionos_direct_audio(
    json: &Value,
    quality: crate::models::AudioQuality,
) -> Option<DirectAudioStream> {
    let formats = json
        .get("streamingData")
        .and_then(|s| s.get("adaptiveFormats"))
        .and_then(Value::as_array)?;

    struct Candidate<'a> {
        index: usize,
        itag: u32,
        bitrate: u64,
        is_mp4: bool,
        is_non_drc: bool,
        is_default_audio: bool,
        url: &'a str,
        mime_type: &'a str,
        raw: &'a Value,
    }

    let mut candidates = Vec::new();
    for (index, fmt) in formats.iter().enumerate() {
        let Some(url) = fmt
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(mime_type) = fmt.get("mimeType").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let mime_lower = mime_type.to_ascii_lowercase();
        if !mime_lower.starts_with("audio/") {
            continue;
        }

        let itag = parse_u64_field(fmt.get("itag"))
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let bitrate = parse_u64_field(fmt.get("averageBitrate"))
            .filter(|&n| n > 0)
            .or_else(|| parse_u64_field(fmt.get("bitrate")))
            .unwrap_or(0);
        let is_mp4 = mime_lower.starts_with("audio/mp4");
        let is_non_drc = !adaptive_format_is_drc(fmt, Some(url));
        let is_default_audio = fmt
            .get("audioTrack")
            .and_then(|t| t.get("audioIsDefault"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        candidates.push(Candidate {
            index,
            itag,
            bitrate,
            is_mp4,
            is_non_drc,
            is_default_audio,
            url,
            mime_type,
            raw: fmt,
        });
    }

    let selected = candidates.iter().max_by_key(|c| {
        let tier: u8 = match quality {
            crate::models::AudioQuality::Best | crate::models::AudioQuality::High => match c.itag {
                141 => 3,
                140 => 2,
                _ if c.is_mp4 => 1,
                _ => 0,
            },
            crate::models::AudioQuality::Standard => match c.itag {
                139 => 3,
                140 => 2,
                _ if c.is_mp4 => 1,
                _ => 0,
            },
        };
        (
            c.is_non_drc,
            c.is_default_audio,
            tier,
            c.bitrate,
            Reverse(c.index),
        )
    })?;

    let duration_secs = parse_duration_secs(selected.raw, json);
    let bitrate_kbps =
        format_bitrate_kbps(selected.raw).or_else(|| default_bitrate_kbps_for_itag(Some(selected.itag)));

    let mime_lower = selected.mime_type.to_ascii_lowercase();
    let ext = if mime_lower.starts_with("audio/mp4") {
        "m4a"
    } else if mime_lower.starts_with("audio/webm") {
        "webm"
    } else if mime_lower.starts_with("audio/ogg") {
        "ogg"
    } else if mime_lower.starts_with("audio/mpeg") {
        "mp3"
    } else {
        "m4a"
    };

    let parsed_codec = parse_codecs_from_mime(selected.mime_type);
    let codec = if selected.itag == 139
        || parsed_codec
            .as_deref()
            .is_some_and(|c| c.to_ascii_lowercase().contains("mp4a.40.5"))
    {
        "HE-AAC".to_string()
    } else if parsed_codec
        .as_deref()
        .is_some_and(|c| c.to_ascii_lowercase().starts_with("mp4a"))
    {
        "AAC".to_string()
    } else if let Some(parsed) = parsed_codec {
        parsed
    } else if mime_lower.starts_with("audio/mp4") {
        "AAC".to_string()
    } else if ext == "webm" {
        "opus".to_string()
    } else {
        "AAC".to_string()
    };

    Some(DirectAudioStream {
        url: selected.url.to_string(),
        codec,
        bitrate_kbps,
        duration_secs,
        ext: ext.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::AudioQuality;
    use serde_json::json;

    #[test]
    fn hls_media_parsing_handles_quoted_commas_equals_and_drc() {
        let manifest = r#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="233",NAME="English, Original",DEFAULT=YES,URI="https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/233/clen/1440000/dur/240.0/sig/a=b,c/index.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="234",NAME="English, Original",DEFAULT=YES,URI="https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/234/clen/3840000/dur/240.0/sig/abCdrcEF=/index.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="234-drc",NAME="English, Original (DRC)",DEFAULT=YES,URI="https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/234/xtags/drc%3D1/index.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="235",NAME="Spanish",DEFAULT=NO,URI="https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/235/index.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",URI="https://example.com/subs.m3u8"
"#;

        let tracks = parse_hls_audio_tracks(manifest, "https://manifest.googlevideo.com/master.m3u8");
        assert_eq!(tracks.len(), 4);

        assert_eq!(tracks[0].group_itag, Some(233));
        assert_eq!(tracks[0].name.as_deref(), Some("English, Original"));
        assert!(tracks[0].is_default);
        assert!(!tracks[0].is_drc);
        assert!(tracks[0].uri.contains("sig/a=b,c/index.m3u8"));

        // Random base64 substring "drc" inside sig must not trigger DRC false positive.
        assert_eq!(tracks[1].group_itag, Some(234));
        assert!(tracks[1].is_default);
        assert!(!tracks[1].is_drc);

        // Explicit DRC marker in group-id, name, and xtags.
        assert_eq!(tracks[2].group_itag, Some(234));
        assert!(tracks[2].is_drc);

        assert_eq!(tracks[3].group_itag, Some(235));
        assert!(!tracks[3].is_default);
        assert!(!tracks[3].is_drc);
    }

    #[test]
    fn hls_drc_detection_catches_uri_variants_without_base64_false_positives() {
        assert!(uri_has_drc("https://example.com/play.m3u8?drc=1"));
        assert!(uri_has_drc("https://example.com/play.m3u8?xtags=acont%3Doriginal%3Adrc%3D1"));
        assert!(uri_has_drc("https://manifest.googlevideo.com/xtags/drc%3d1/index.m3u8"));
        assert!(uri_has_drc("https://manifest.googlevideo.com/drc/1/index.m3u8"));
        assert!(uri_has_drc("https://manifest.googlevideo.com/drc=1/index.m3u8"));
        assert!(!uri_has_drc("https://manifest.googlevideo.com/drc/0/index.m3u8"));
        assert!(!uri_has_drc("https://manifest.googlevideo.com/sig/aBdrcXYZ123/index.m3u8"));
    }

    #[test]
    fn hls_quality_selection_respects_best_high_standard_and_fallbacks() {
        let manifest = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="233",NAME="English",DEFAULT=YES,URI="https://example.com/233.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="234-drc",NAME="English DRC",DEFAULT=YES,URI="https://example.com/234-drc.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="234",NAME="English",DEFAULT=YES,URI="https://example.com/234.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="235",NAME="English Hi",DEFAULT=YES,URI="https://example.com/235.m3u8"
"#;

        let tracks = parse_hls_audio_tracks(manifest, "https://example.com/master.m3u8");
        let empty = HashMap::new();

        let best = select_hls_audio_track(&tracks, AudioQuality::Best, &empty).unwrap();
        assert_eq!(best.group_itag, Some(235));
        assert!(!best.is_drc);

        let high = select_hls_audio_track(&tracks, AudioQuality::High, &empty).unwrap();
        assert_eq!(high.group_itag, Some(235));

        let standard = select_hls_audio_track(&tracks, AudioQuality::Standard, &empty).unwrap();
        assert_eq!(standard.group_itag, Some(233));

        // When 233 is missing, Standard falls back to 234 over 235.
        let without_233: Vec<HlsAudioTrack> = tracks
            .into_iter()
            .filter(|t| t.group_itag != Some(233))
            .collect();
        let standard_fallback =
            select_hls_audio_track(&without_233, AudioQuality::Standard, &empty).unwrap();
        assert_eq!(standard_fallback.group_itag, Some(234));
        assert!(!standard_fallback.is_drc);
    }

    #[test]
    fn visionos_primary_hls_uses_metadata_and_sets_direct_fallback() {
        let player_json = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "lengthSeconds": "240" },
            "streamingData": {
                "hlsManifestUrl": "https://manifest.googlevideo.com/master.m3u8",
                "adaptiveFormats": [
                    {
                        "itag": 140,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=140&drc=1",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 135000,
                        "approxDurationMs": "240500",
                        "xtags": "drc=1"
                    },
                    {
                        "itag": 140,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=140",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 129600,
                        "approxDurationMs": "240500"
                    },
                    {
                        "itag": 139,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=139",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"",
                        "averageBitrate": 48800,
                        "approxDurationMs": "240500"
                    }
                ]
            }
        });

        let manifest = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="233",NAME="English",DEFAULT=YES,URI="https://manifest.googlevideo.com/233.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="234",NAME="English",DEFAULT=YES,URI="https://manifest.googlevideo.com/234.m3u8"
"#;

        let high = parse_visionos_player_response("vid123", &player_json, AudioQuality::High, |_| {
            Ok(manifest.to_string())
        })
        .expect("high stream");
        assert_eq!(high.url, "https://manifest.googlevideo.com/234.m3u8");
        assert_eq!(
            high.fallback_url.as_deref(),
            Some("https://rr1.googlevideo.com/videoplayback?itag=140")
        );
        assert_eq!(high.codec, "AAC");
        assert_eq!(high.bitrate_kbps, Some(130));
        assert_eq!(high.duration_secs, Some(240.5));
        assert_eq!(high.ext, "m3u8");
        assert_eq!(high.user_agent, VISIONOS_USER_AGENT);

        let std_stream =
            parse_visionos_player_response("vid123", &player_json, AudioQuality::Standard, |_| {
                Ok(manifest.to_string())
            })
            .expect("standard stream");
        assert_eq!(std_stream.url, "https://manifest.googlevideo.com/233.m3u8");
        assert_eq!(
            std_stream.fallback_url.as_deref(),
            Some("https://rr1.googlevideo.com/videoplayback?itag=139")
        );
        assert_eq!(std_stream.codec, "HE-AAC");
        assert_eq!(std_stream.bitrate_kbps, Some(49));
        assert_eq!(std_stream.ext, "m3u8");
    }

    #[test]
    fn visionos_direct_adaptive_selection_and_fallback_when_hls_absent() {
        let player_json = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "lengthSeconds": "180" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 140,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=140&drc=1",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 131000,
                        "xtags": "drc=1"
                    },
                    {
                        "itag": 140,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=140&clean=1",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 128000,
                        "approxDurationMs": "180250"
                    },
                    {
                        "itag": 139,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=139&drc=1",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"",
                        "bitrate": 49000,
                        "xtags": "drc=1"
                    },
                    {
                        "itag": 139,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=139&clean=1",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"",
                        "averageBitrate": 48000,
                        "approxDurationMs": "180250"
                    }
                ]
            }
        });

        let best = parse_visionos_player_response("vid456", &player_json, AudioQuality::Best, |_| {
            panic!("HLS fetcher should not be called when hlsManifestUrl is absent")
        })
        .expect("best direct fallback");
        assert_eq!(
            best.url,
            "https://rr1.googlevideo.com/videoplayback?itag=140&clean=1"
        );
        assert_eq!(best.fallback_url, None);
        assert_eq!(best.codec, "AAC");
        assert_eq!(best.bitrate_kbps, Some(128));
        assert_eq!(best.duration_secs, Some(180.25));
        assert_eq!(best.ext, "m4a");
        assert_eq!(best.user_agent, VISIONOS_USER_AGENT);

        let standard =
            parse_visionos_player_response("vid456", &player_json, AudioQuality::Standard, |_| {
                panic!("HLS fetcher should not be called when hlsManifestUrl is absent")
            })
            .expect("standard direct fallback");
        assert_eq!(
            standard.url,
            "https://rr1.googlevideo.com/videoplayback?itag=139&clean=1"
        );
        assert_eq!(standard.fallback_url, None);
        assert_eq!(standard.codec, "HE-AAC");
        assert_eq!(standard.bitrate_kbps, Some(48));
        assert_eq!(standard.ext, "m4a");
    }

    #[test]
    fn hls_uri_clen_dur_bitrate_and_default_bitrate_fallback() {
        let player_json = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "lengthSeconds": "200" },
            "streamingData": {
                "hlsManifestUrl": "https://manifest.googlevideo.com/master.m3u8"
            }
        });

        let manifest_with_clen = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="234",NAME="English",DEFAULT=YES,URI="https://manifest.googlevideo.com/api/manifest/hls_playlist/clen/3840000/dur/240.0/index.m3u8"
"#;
        let stream =
            parse_visionos_player_response("vid789", &player_json, AudioQuality::High, |_| {
                Ok(manifest_with_clen.to_string())
            })
            .expect("clen/dur stream");
        assert_eq!(stream.bitrate_kbps, Some(128));
        assert_eq!(stream.duration_secs, Some(200.0));
        assert_eq!(stream.fallback_url, None);

        let manifest_without_clen = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="235",NAME="English",DEFAULT=YES,URI="https://manifest.googlevideo.com/235.m3u8"
"#;
        let stream_default =
            parse_visionos_player_response("vid789", &player_json, AudioQuality::Best, |_| {
                Ok(manifest_without_clen.to_string())
            })
            .expect("default bitrate stream");
        assert_eq!(stream_default.bitrate_kbps, Some(256));
        assert_eq!(stream_default.codec, "AAC");
    }

    #[test]
    fn visionos_falls_back_to_direct_audio_on_hls_error_or_empty_audio_manifest() {
        let player_json = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "lengthSeconds": "150" },
            "streamingData": {
                "hlsManifestUrl": "https://manifest.googlevideo.com/master.m3u8",
                "adaptiveFormats": [
                    {
                        "itag": 141,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=141",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 256000
                    },
                    {
                        "itag": 140,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=140",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 128000
                    }
                ]
            }
        });

        let on_fetch_err =
            parse_visionos_player_response("vid999", &player_json, AudioQuality::Best, |_| {
                Err("network timeout".to_string())
            })
            .expect("direct fallback on HLS error");
        assert_eq!(
            on_fetch_err.url,
            "https://rr1.googlevideo.com/videoplayback?itag=141"
        );
        assert_eq!(on_fetch_err.fallback_url, None);
        assert_eq!(on_fetch_err.ext, "m4a");
        assert_eq!(on_fetch_err.bitrate_kbps, Some(256));

        let on_no_audio_manifest =
            parse_visionos_player_response("vid999", &player_json, AudioQuality::High, |_| {
                Ok("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nvideo.m3u8\n".to_string())
            })
            .expect("direct fallback on empty audio manifest");
        assert_eq!(
            on_no_audio_manifest.url,
            "https://rr1.googlevideo.com/videoplayback?itag=141"
        );
        assert_eq!(on_no_audio_manifest.fallback_url, None);
        assert_eq!(on_no_audio_manifest.ext, "m4a");
    }

    #[test]
    fn hls_uri_itag_wins_over_non_itag_group_digits_and_is_drc_flag_filtered() {
        let manifest = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="ac-3",NAME="Surround",DEFAULT=YES,URI="https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/234/index.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-0",NAME="Low",DEFAULT=YES,URI="https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/233/index.m3u8"
"#;
        let tracks = parse_hls_audio_tracks(manifest, "https://manifest.googlevideo.com/master.m3u8");
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].group_itag, Some(234));
        assert_eq!(tracks[1].group_itag, Some(233));

        let player_json = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "lengthSeconds": "180" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 140,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=140&flag=drc",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 130000,
                        "isDrc": true
                    },
                    {
                        "itag": 140,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=140&flag=clean",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "averageBitrate": 128000,
                        "isDrc": false
                    }
                ]
            }
        });
        let direct =
            select_visionos_direct_audio(&player_json, AudioQuality::Best).expect("direct audio");
        assert_eq!(
            direct.url,
            "https://rr1.googlevideo.com/videoplayback?itag=140&flag=clean"
        );
    }

    fn fake_visionos_stream(video_id: &str, version: usize) -> VisionOsPlaybackStream {
        VisionOsPlaybackStream {
            video_id: video_id.to_string(),
            url: format!("https://manifest.googlevideo.com/{video_id}/v{version}/index.m3u8"),
            fallback_url: Some(format!(
                "https://rr1.googlevideo.com/videoplayback?id={video_id}&itag=140&v={version}"
            )),
            user_agent: VISIONOS_USER_AGENT.to_string(),
            codec: "AAC".to_string(),
            bitrate_kbps: Some(128),
            duration_secs: Some(210.0),
            ext: "m3u8".to_string(),
        }
    }

    #[test]
    fn visionos_stream_cache_hit_invokes_resolver_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let cache = VisionOsStreamCache::with_resolver(move |video_id, _quality| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(fake_visionos_stream(video_id, n))
        });

        let first = cache
            .resolve("vid_hit", AudioQuality::Best, false)
            .expect("first resolve");
        let second = cache
            .resolve("  vid_hit  ", AudioQuality::Best, false)
            .expect("second cached resolve");
        assert_eq!(first, second);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let different_quality = cache
            .resolve("vid_hit", AudioQuality::Standard, false)
            .expect("different quality resolves separately");
        assert_ne!(different_quality.url, first.url);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let err = cache
            .resolve("   ", AudioQuality::Best, false)
            .expect_err("empty video id fails");
        assert!(err.contains("empty"));

        cache.shutdown();
    }

    #[test]
    fn visionos_stream_cache_bypass_forces_fresh_resolution_and_updates_cache() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let cache = VisionOsStreamCache::with_resolver(move |video_id, _quality| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(fake_visionos_stream(video_id, n))
        });

        let v1 = cache
            .resolve("vid_bypass", AudioQuality::High, false)
            .expect("initial");
        assert!(v1.url.contains("/v1/"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let v1_cached = cache
            .resolve("vid_bypass", AudioQuality::High, false)
            .expect("cached");
        assert_eq!(v1_cached, v1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let v2 = cache
            .resolve("vid_bypass", AudioQuality::High, true)
            .expect("bypass refresh");
        assert!(v2.url.contains("/v2/"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let v2_cached = cache
            .resolve("vid_bypass", AudioQuality::High, false)
            .expect("cached refreshed stream");
        assert_eq!(v2_cached, v2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        cache.shutdown();
    }

    #[test]
    fn visionos_stream_cache_lru_evicts_at_capacity_64() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let cache = VisionOsStreamCache::with_resolver(move |video_id, _quality| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(fake_visionos_stream(video_id, n))
        });

        for i in 0..VISIONOS_STREAM_CACHE_MAX_ENTRIES {
            let id = format!("lru_{i}");
            cache
                .resolve(&id, AudioQuality::Best, false)
                .expect("populate");
        }
        assert_eq!(calls.load(Ordering::SeqCst), VISIONOS_STREAM_CACHE_MAX_ENTRIES);

        // Touch lru_0 so it becomes MRU; lru_1 is now LRU.
        cache
            .resolve("lru_0", AudioQuality::Best, false)
            .expect("touch lru_0");
        assert_eq!(calls.load(Ordering::SeqCst), VISIONOS_STREAM_CACHE_MAX_ENTRIES);

        // Insert 65th entry -> evicts lru_1.
        cache
            .resolve("lru_64", AudioQuality::Best, false)
            .expect("insert 65th");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            VISIONOS_STREAM_CACHE_MAX_ENTRIES + 1
        );

        // lru_0 is still cached.
        cache
            .resolve("lru_0", AudioQuality::Best, false)
            .expect("lru_0 hit");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            VISIONOS_STREAM_CACHE_MAX_ENTRIES + 1
        );

        // lru_1 was evicted and must re-resolve.
        cache
            .resolve("lru_1", AudioQuality::Best, false)
            .expect("lru_1 miss");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            VISIONOS_STREAM_CACHE_MAX_ENTRIES + 2
        );

        cache.shutdown();
    }

    #[test]
    fn visionos_stream_cache_concurrent_resolve_and_prewarm_deduplicates_in_flight() {
        use std::sync::mpsc;

        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::channel::<String>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let calls_clone = Arc::clone(&calls);
        let cache = VisionOsStreamCache::with_resolver(move |video_id, _quality| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = started_tx.send(video_id.to_string());
            let _ = lock_unpoison(&release_rx).recv_timeout(Duration::from_secs(5));
            Ok(fake_visionos_stream(video_id, n))
        });

        let queued = cache.enqueue_prewarm(vec!["dedup_vid".to_string()], AudioQuality::Best);
        assert_eq!(queued, 1);

        // Wait until the prewarm worker enters the resolver so the key is strictly in-flight.
        let started_id = started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("prewarm worker started");
        assert_eq!(started_id, "dedup_vid");

        // Re-enqueueing an in-flight key returns 0.
        assert_eq!(
            cache.enqueue_prewarm(vec!["dedup_vid".to_string()], AudioQuality::Best),
            0
        );

        let c1 = Arc::clone(&cache);
        let h1 = thread::spawn(move || c1.resolve("dedup_vid", AudioQuality::Best, false));
        let c2 = Arc::clone(&cache);
        let h2 = thread::spawn(move || c2.resolve("dedup_vid", AudioQuality::Best, false));

        // Give both threads a moment to park on the slot Condvar, then release the single resolver.
        thread::sleep(Duration::from_millis(30));
        release_tx.send(()).expect("release resolver");

        let r1 = h1.join().expect("thread 1").expect("resolve 1");
        let r2 = h2.join().expect("thread 2").expect("resolve 2");
        assert_eq!(r1, r2);
        assert!(r1.url.contains("/v1/"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        cache.shutdown();
    }

    #[test]
    fn visionos_stream_cache_enqueue_prewarm_populates_cache_and_skips_duplicates() {
        use std::sync::mpsc;

        let calls = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = mpsc::channel::<String>();

        let calls_clone = Arc::clone(&calls);
        let cache = VisionOsStreamCache::with_resolver(move |video_id, _quality| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            let stream = fake_visionos_stream(video_id, n);
            let _ = done_tx.send(video_id.to_string());
            Ok(stream)
        });

        let queued = cache.enqueue_prewarm(
            vec![
                "pw_1".to_string(),
                "pw_2".to_string(),
                " pw_1 ".to_string(),
                "".to_string(),
                "   ".to_string(),
                "pw_3".to_string(),
            ],
            AudioQuality::Best,
        );
        assert_eq!(queued, 3);

        let mut completed = HashSet::new();
        for _ in 0..3 {
            let id = done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("prewarm completed");
            completed.insert(id);
        }
        assert_eq!(completed.len(), 3);

        // Wait briefly for the worker to finish inserting into the cache map after sending done_tx.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let ready = {
                let state = lock_unpoison(&cache.inner.state);
                state.cache.len() == 3 && state.in_flight.is_empty()
            };
            if ready || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        // Subsequent resolves must hit cache with zero additional resolver calls.
        for id in ["pw_1", "pw_2", "pw_3"] {
            let stream = cache
                .resolve(id, AudioQuality::Best, false)
                .expect("prewarmed cache hit");
            assert_eq!(stream.video_id, id);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Re-enqueueing already-cached IDs returns 0.
        assert_eq!(
            cache.enqueue_prewarm(
                vec!["pw_1".to_string(), "pw_2".to_string(), "pw_3".to_string()],
                AudioQuality::Best,
            ),
            0
        );

        // After shutdown, enqueue_prewarm returns 0.
        cache.shutdown();
        assert_eq!(
            cache.enqueue_prewarm(vec!["pw_4".to_string()], AudioQuality::Best),
            0
        );
    }

    #[test]
    fn visionos_stream_cache_older_in_flight_cannot_repopulate_after_bypass() {
        use std::sync::mpsc;

        let calls = Arc::new(AtomicUsize::new(0));
        let (v1_started_tx, v1_started_rx) = mpsc::channel::<()>();
        let (v1_release_tx, v1_release_rx) = mpsc::channel::<()>();
        let (v2_started_tx, v2_started_rx) = mpsc::channel::<()>();
        let (v2_release_tx, v2_release_rx) = mpsc::channel::<()>();
        let v1_release_rx = Arc::new(Mutex::new(v1_release_rx));
        let v2_release_rx = Arc::new(Mutex::new(v2_release_rx));

        let calls_clone = Arc::clone(&calls);
        let cache = VisionOsStreamCache::with_resolver(move |video_id, _quality| {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                let _ = v1_started_tx.send(());
                let _ = lock_unpoison(&v1_release_rx).recv_timeout(Duration::from_secs(5));
            } else if n == 2 {
                let _ = v2_started_tx.send(());
                let _ = lock_unpoison(&v2_release_rx).recv_timeout(Duration::from_secs(5));
            }
            Ok(fake_visionos_stream(video_id, n))
        });

        // 1. Start an older non-bypass resolution (v1) and wait until it is in-flight.
        let c_old = Arc::clone(&cache);
        let old_handle = thread::spawn(move || c_old.resolve("race_vid", AudioQuality::Best, false));
        v1_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("v1 entered resolver");

        // 2. Start a bypass_cache: true resolution (v2) while v1 is still in-flight.
        let c_bypass = Arc::clone(&cache);
        let bypass_handle =
            thread::spawn(move || c_bypass.resolve("race_vid", AudioQuality::Best, true));
        v2_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("v2 entered resolver");

        // 3. A concurrent non-bypass resolve and enqueue_prewarm must coalesce onto bypass v2.
        assert_eq!(
            cache.enqueue_prewarm(vec!["race_vid".to_string()], AudioQuality::Best),
            0
        );
        let c_waiter = Arc::clone(&cache);
        let waiter_handle =
            thread::spawn(move || c_waiter.resolve("race_vid", AudioQuality::Best, false));
        thread::sleep(Duration::from_millis(25));

        // 4. Let older v1 complete BEFORE bypass v2 finishes.
        v1_release_tx.send(()).expect("release v1");
        let old_res = old_handle.join().expect("old thread").expect("v1 result");
        assert!(old_res.url.contains("/v1/"));

        // Cache must NOT have been repopulated with stale v1.
        {
            let state = lock_unpoison(&cache.inner.state);
            assert!(
                !state
                    .cache
                    .contains_key(&("race_vid".to_string(), AudioQuality::Best)),
                "stale in-flight v1 must not repopulate cache after bypass started"
            );
        }

        // 5. Release bypass v2; both bypass caller and coalesced waiter must receive v2.
        v2_release_tx.send(()).expect("release v2");
        let bypass_res = bypass_handle
            .join()
            .expect("bypass thread")
            .expect("v2 result");
        let waiter_res = waiter_handle
            .join()
            .expect("waiter thread")
            .expect("coalesced result");
        assert!(bypass_res.url.contains("/v2/"));
        assert_eq!(waiter_res, bypass_res);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 6. Subsequent non-bypass resolve hits cached v2 with zero extra resolver calls.
        let cached = cache
            .resolve("race_vid", AudioQuality::Best, false)
            .expect("cached v2");
        assert_eq!(cached, bypass_res);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Clean internal bookkeeping after all in-flight work finishes.
        {
            let state = lock_unpoison(&cache.inner.state);
            assert!(state.active_slots.is_empty());
            assert!(state.min_resolve_seq.is_empty());
        }

        cache.shutdown();
    }

    #[test]
    fn visionos_visitor_data_cache_coalesces_concurrent_cold_start_fetches() {
        use std::sync::{Barrier, mpsc};

        let cache = Arc::new(VisitorDataCache::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let barrier = Arc::new(Barrier::new(4));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let cache_c = Arc::clone(&cache);
            let calls_c = Arc::clone(&calls);
            let started_tx_c = started_tx.clone();
            let release_rx_c = Arc::clone(&release_rx);
            let barrier_c = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier_c.wait();
                cache_c.get_or_fetch_with(|| {
                    let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = started_tx_c.send(());
                    let _ = lock_unpoison(&release_rx_c).recv_timeout(Duration::from_secs(5));
                    Ok(format!("CgtTestVisitorData_{n}"))
                })
            }));
        }

        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("single fetcher started");
        thread::sleep(Duration::from_millis(25));
        release_tx.send(()).expect("release fetcher");

        let results: Vec<(String, bool)> = handles
            .into_iter()
            .map(|h| h.join().expect("thread join").expect("visitor data"))
            .collect();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        for (val, _was_cached) in &results {
            assert_eq!(val, "CgtTestVisitorData_1");
        }

        // Subsequent call hits the warm cache without invoking the fetcher.
        let (cached_val, was_cached) = cache
            .get_or_fetch_with(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok("should_not_be_called".to_string())
            })
            .expect("warm cache hit");
        assert_eq!(cached_val, "CgtTestVisitorData_1");
        assert!(was_cached);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
