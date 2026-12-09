use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const DISK_WORKER_COUNT: usize = 2;
const HTTP_WORKER_COUNT: usize = 10;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const POOL_MAX_IDLE_PER_HOST: usize = 12;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const COVER_TARGET_PT: f32 = 256.0;
const COVER_TARGET_SCALE: f32 = 2.0;
const MAX_IN_MEMORY_IMAGES: usize = 1200;
const MAX_FAILURE_ENTRIES: usize = 1024;
const PROCEDURAL_SIZE: u32 = 256;
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const SIDEBAR_ICON_PROD: &[u8] = include_bytes!("../assets/SidebarIcon.png");
const SIDEBAR_ICON_DEV: &[u8] = include_bytes!("../assets/SidebarIconDev.png");

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn brand_icon_bytes(is_dev: bool) -> &'static [u8] {
    if is_dev {
        SIDEBAR_ICON_DEV
    } else {
        SIDEBAR_ICON_PROD
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchPriority {
    Normal,
    High,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureKind {
    Transient,
    NotFound,
}

#[derive(Clone, Copy, Debug)]
struct FailureState {
    attempts: u32,
    retry_after: Instant,
}

#[derive(Clone, Copy, Debug)]
struct BackoffPolicy {
    transient: [Duration; 4],
    not_found: Duration,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            transient: [
                Duration::from_secs(3),
                Duration::from_secs(10),
                Duration::from_secs(30),
                Duration::from_secs(120),
            ],
            not_found: Duration::from_secs(300),
        }
    }
}

impl BackoffPolicy {
    fn delay_for(self, kind: FailureKind, attempts: u32) -> Duration {
        match kind {
            FailureKind::NotFound => self.not_found,
            FailureKind::Transient => {
                let idx = (attempts.saturating_sub(1) as usize).min(self.transient.len() - 1);
                self.transient[idx]
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct QueuedUrl {
    url: String,
    batch_id: u64,
    order: u64,
}

impl QueuedUrl {
    fn rank(&self) -> (u64, Reverse<u64>) {
        (self.batch_id, Reverse(self.order))
    }
}

#[derive(Clone, Copy, Debug)]
struct InFlightEntry {
    priority: FetchPriority,
    batch_id: u64,
    order: u64,
}

struct QueueInner {
    disk_high: Vec<QueuedUrl>,
    disk_normal: Vec<QueuedUrl>,
    http_high: Vec<QueuedUrl>,
    http_normal: Vec<QueuedUrl>,
    in_flight: HashMap<String, InFlightEntry>,
    failures: HashMap<String, FailureState>,
    current_high_batch: u64,
    current_high_order: u64,
    next_batch_id: u64,
    closed: bool,
}

impl QueueInner {
    fn new() -> Self {
        Self {
            disk_high: Vec::new(),
            disk_normal: Vec::new(),
            http_high: Vec::new(),
            http_normal: Vec::new(),
            in_flight: HashMap::new(),
            failures: HashMap::new(),
            current_high_batch: 1,
            current_high_order: 0,
            next_batch_id: 2,
            closed: false,
        }
    }

    fn alloc_batch_id(&mut self) -> u64 {
        let id = self.next_batch_id;
        self.next_batch_id = self.next_batch_id.saturating_add(1);
        id
    }

    fn begin_high_batch(&mut self) -> u64 {
        let batch_id = self.alloc_batch_id();
        self.current_high_batch = batch_id;
        self.current_high_order = 0;
        batch_id
    }

    fn next_high_order(&mut self) -> u64 {
        let order = self.current_high_order;
        self.current_high_order = self.current_high_order.saturating_add(1);
        order
    }
}

struct FetchQueue {
    inner: Mutex<QueueInner>,
    disk_cv: Condvar,
    http_cv: Condvar,
}

impl FetchQueue {
    fn new() -> Self {
        Self {
            inner: Mutex::new(QueueInner::new()),
            disk_cv: Condvar::new(),
            http_cv: Condvar::new(),
        }
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).closed
    }
}

type FetchFn = Arc<dyn Fn(&str) -> Result<Vec<u8>, FailureKind> + Send + Sync>;

struct ArtworkConfig {
    cache_dir: Option<PathBuf>,
    disk_workers: usize,
    http_workers: usize,
    max_in_memory_images: usize,
    backoff: BackoffPolicy,
    fetcher: FetchFn,
}

struct FetchResult {
    url: String,
    outcome: Result<Vec<u8>, FailureKind>,
}

struct ImageEntry {
    image: rune::Image,
    last_access: AtomicU64,
    last_render_gen: AtomicU64,
}

struct WakerSlot {
    waker: Option<rune::Waker>,
    missed: bool,
}

pub struct ArtworkManager {
    cache: rune::ImageCache,
    brand_icon: rune::Image,
    brand_icon_settled: bool,
    cache_dir: Option<PathBuf>,
    waker_slot: Arc<Mutex<WakerSlot>>,
    images: HashMap<String, ImageEntry>,
    decoding: HashSet<String>,
    procedural: HashMap<String, rune::Pixels>,
    access_counter: AtomicU64,
    render_gen: AtomicU64,
    max_in_memory_images: usize,
    backoff: BackoffPolicy,
    queue: Arc<FetchQueue>,
    result_rx: mpsc::Receiver<FetchResult>,
}

impl Default for ArtworkManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ArtworkManager {
    fn drop(&mut self) {
        {
            let mut inner = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.closed = true;
        }
        self.queue.disk_cv.notify_all();
        self.queue.http_cv.notify_all();
    }
}

impl ArtworkManager {
    pub fn new() -> Self {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .pool_max_idle_per_host(POOL_MAX_IDLE_PER_HOST)
            .user_agent(USER_AGENT)
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());

        let fetcher: FetchFn = Arc::new(move |url| fetch_http(url, &client));

        Self::with_config(ArtworkConfig {
            cache_dir: disk_cache_dir(),
            disk_workers: DISK_WORKER_COUNT,
            http_workers: HTTP_WORKER_COUNT,
            max_in_memory_images: MAX_IN_MEMORY_IMAGES,
            backoff: BackoffPolicy::default(),
            fetcher,
        })
    }

    fn with_config(config: ArtworkConfig) -> Self {
        let waker_slot = Arc::new(Mutex::new(WakerSlot {
            waker: None,
            missed: false,
        }));

        let forward_waker: rune::Waker = {
            let slot = Arc::clone(&waker_slot);
            Arc::new(move || {
                let cb = {
                    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ref waker) = guard.waker {
                        Some(Arc::clone(waker))
                    } else {
                        guard.missed = true;
                        None
                    }
                };
                if let Some(cb) = cb {
                    cb();
                }
            })
        };

        let cache = rune::ImageCache::new(Arc::clone(&forward_waker));
        let brand_icon = cache.load(brand_icon_bytes(crate::app_env::is_dev_mode()).to_vec());
        let brand_icon_settled = brand_icon.is_ready();

        let queue = Arc::new(FetchQueue::new());
        let (result_tx, result_rx) = mpsc::channel::<FetchResult>();

        if let Some(ref dir) = config.cache_dir {
            let _ = fs::create_dir_all(dir);
        }

        for idx in 0..config.disk_workers {
            let worker_queue = Arc::clone(&queue);
            let tx = result_tx.clone();
            let worker_dir = config.cache_dir.clone();
            let worker_waker = Arc::clone(&forward_waker);

            let _ = thread::Builder::new()
                .name(format!("artwork-disk-{idx}"))
                .spawn(move || {
                    disk_worker_loop(worker_queue, tx, worker_dir, worker_waker);
                });
        }

        for idx in 0..config.http_workers {
            let worker_queue = Arc::clone(&queue);
            let tx = result_tx.clone();
            let worker_dir = config.cache_dir.clone();
            let worker_fetcher = Arc::clone(&config.fetcher);
            let worker_waker = Arc::clone(&forward_waker);

            let _ = thread::Builder::new()
                .name(format!("artwork-http-{idx}"))
                .spawn(move || {
                    http_worker_loop(worker_queue, tx, worker_dir, worker_fetcher, worker_waker);
                });
        }

        Self {
            cache,
            brand_icon,
            brand_icon_settled,
            cache_dir: config.cache_dir,
            waker_slot,
            images: HashMap::new(),
            decoding: HashSet::new(),
            procedural: HashMap::new(),
            access_counter: AtomicU64::new(0),
            render_gen: AtomicU64::new(0),
            max_in_memory_images: config.max_in_memory_images,
            backoff: config.backoff,
            queue,
            result_rx,
        }
    }

    pub fn attach_waker(&mut self, waker: rune::Waker) {
        let should_wake = {
            let mut slot = self.waker_slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.waker = Some(Arc::clone(&waker));
            std::mem::take(&mut slot.missed)
        };
        if should_wake {
            waker();
        }
    }

    pub fn request_urls<I, S>(&mut self, urls: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.enqueue_batch(urls, FetchPriority::Normal);
    }

    pub fn request_urls_high<I, S>(&mut self, urls: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.enqueue_batch(urls, FetchPriority::High);
    }

    pub fn request_url(&mut self, url: &str) {
        self.enqueue_one(url, FetchPriority::Normal);
    }

    pub fn request_url_high(&mut self, url: &str) {
        self.enqueue_one(url, FetchPriority::High);
    }

    pub fn begin_visible_batch(&mut self) {
        let mut inner = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.begin_high_batch();
    }

    pub fn begin_render(&self) {
        self.render_gen.fetch_add(1, Ordering::Relaxed);
    }

    pub fn request_visible(&self, url: &str) {
        if !is_fetchable_url(url)
            || self.procedural.contains_key(url)
            || self.images.contains_key(url)
        {
            return;
        }

        let (notify_disk, notify_http) = {
            let mut inner = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            let batch_id = inner.current_high_batch;
            if let Some(existing) = inner.in_flight.get(url)
                && existing.priority == FetchPriority::High
                && existing.batch_id >= batch_id
            {
                return;
            }
            let now = Instant::now();
            if !inner.in_flight.contains_key(url)
                && inner
                    .failures
                    .get(url)
                    .is_some_and(|failure| now < failure.retry_after)
            {
                return;
            }
            let order = inner.next_high_order();
            enqueue_locked(&mut inner, url, FetchPriority::High, batch_id, order, now)
        };

        if notify_disk {
            self.queue.disk_cv.notify_one();
        }
        if notify_http {
            self.queue.http_cv.notify_one();
        }
    }

    pub fn poll(&mut self) -> bool {
        let mut changed = false;

        if !self.brand_icon_settled && self.brand_icon.is_ready() {
            self.brand_icon_settled = true;
            changed = true;
        }

        let mut drained = Vec::new();
        while let Ok(result) = self.result_rx.try_recv() {
            drained.push(result);
        }

        if !drained.is_empty() {
            let now = Instant::now();
            let mut ready_payloads = Vec::new();
            {
                let mut inner = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
                for result in drained {
                    inner.in_flight.remove(&result.url);
                    match result.outcome {
                        Ok(bytes) if !bytes.is_empty() => {
                            ready_payloads.push((result.url, bytes));
                        }
                        Ok(_) => {
                            record_failure(
                                &mut inner,
                                self.backoff,
                                result.url,
                                FailureKind::Transient,
                                now,
                            );
                        }
                        Err(kind) => {
                            record_failure(&mut inner, self.backoff, result.url, kind, now);
                        }
                    }
                }
            }

            let active_gen = self.render_gen.load(Ordering::Relaxed);
            for (url, bytes) in ready_payloads {
                let image = self
                    .cache
                    .load_scaled(bytes, COVER_TARGET_PT, COVER_TARGET_SCALE);
                let seq = self.next_access_seq();
                self.images.insert(
                    url.clone(),
                    ImageEntry {
                        image,
                        last_access: AtomicU64::new(seq),
                        last_render_gen: AtomicU64::new(active_gen),
                    },
                );
                self.decoding.insert(url);
            }
        }

        if !self.decoding.is_empty() {
            let settled: Vec<(String, Option<bool>)> = self
                .decoding
                .iter()
                .filter_map(|url| match self.images.get(url) {
                    None => Some((url.clone(), None)),
                    Some(entry) if entry.image.is_ready() => {
                        Some((url.clone(), Some(entry.image.size().is_some())))
                    }
                    Some(_) => None,
                })
                .collect();

            let mut succeeded_urls = Vec::new();
            let mut decode_failures = Vec::new();
            for (url, outcome) in settled {
                self.decoding.remove(&url);
                match outcome {
                    None => {}
                    Some(true) => {
                        changed = true;
                        succeeded_urls.push(url);
                    }
                    Some(false) => {
                        self.images.remove(&url);
                        if let Some(ref dir) = self.cache_dir {
                            let _ = fs::remove_file(cache_file_path(dir, &url));
                        }
                        decode_failures.push(url);
                    }
                }
            }

            if !succeeded_urls.is_empty() || !decode_failures.is_empty() {
                let now = Instant::now();
                let mut inner = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
                for url in succeeded_urls {
                    inner.failures.remove(&url);
                }
                for url in decode_failures {
                    record_failure(
                        &mut inner,
                        self.backoff,
                        url,
                        FailureKind::Transient,
                        now,
                    );
                }
            }
        }

        self.evict_lru_if_needed();

        changed
    }

    pub fn pixels(&self, url: &str) -> Option<&rune::Pixels> {
        if let Some(pixels) = self.procedural.get(url) {
            return Some(pixels);
        }
        if let Some(entry) = self.images.get(url) {
            entry
                .last_access
                .store(self.next_access_seq(), Ordering::Relaxed);
            entry
                .last_render_gen
                .store(self.render_gen.load(Ordering::Relaxed), Ordering::Relaxed);
            return entry.image.size().is_some().then(|| entry.image.pixels());
        }
        self.request_visible(url);
        None
    }

    pub fn brand_icon_pixels(&self) -> Option<&rune::Pixels> {
        self.brand_icon
            .size()
            .is_some()
            .then(|| self.brand_icon.pixels())
    }

    pub fn cached_file_path(&self, url: &str) -> Option<PathBuf> {
        if !is_fetchable_url(url) {
            return None;
        }
        let path = cache_file_path(self.cache_dir.as_ref()?, url);
        fs::metadata(&path)
            .is_ok_and(|m| m.is_file() && m.len() >= 16 && m.len() <= MAX_IMAGE_BYTES as u64)
            .then_some(path)
    }

    pub fn insert_procedural_cover(&mut self, key: &str, seed: usize) {
        let rgba = render_procedural_cover(PROCEDURAL_SIZE, seed);
        let pixels = rune::Pixels::new();
        pixels.set(PROCEDURAL_SIZE, PROCEDURAL_SIZE, rgba);
        self.procedural.insert(key.to_string(), pixels);
    }

    fn next_access_seq(&self) -> u64 {
        self.access_counter.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn enqueue_one(&self, url: &str, priority: FetchPriority) {
        if !is_fetchable_url(url)
            || self.procedural.contains_key(url)
            || self.images.contains_key(url)
        {
            return;
        }

        let (notify_disk, notify_http) = {
            let mut inner = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if inner.closed
                || (!inner.in_flight.contains_key(url)
                    && inner
                        .failures
                        .get(url)
                        .is_some_and(|failure| now < failure.retry_after))
            {
                return;
            }
            let (batch_id, order) = match priority {
                FetchPriority::High => {
                    let batch_id = inner.begin_high_batch();
                    let order = inner.next_high_order();
                    (batch_id, order)
                }
                FetchPriority::Normal => (inner.alloc_batch_id(), 0),
            };
            enqueue_locked(&mut inner, url, priority, batch_id, order, now)
        };

        if notify_disk {
            self.queue.disk_cv.notify_one();
        }
        if notify_http {
            self.queue.http_cv.notify_one();
        }
    }

    fn enqueue_batch<I, S>(&self, urls: I, priority: FetchPriority)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let collected: Vec<S> = urls.into_iter().collect();
        let mut batch: Vec<&str> = Vec::with_capacity(collected.len());
        let mut seen: HashSet<&str> = HashSet::with_capacity(collected.len());
        for item in &collected {
            let url = item.as_ref();
            if !is_fetchable_url(url)
                || self.procedural.contains_key(url)
                || self.images.contains_key(url)
            {
                continue;
            }
            if seen.insert(url) {
                batch.push(url);
            }
        }
        if batch.is_empty() {
            if priority == FetchPriority::High && !collected.is_empty() {
                let mut inner = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.begin_high_batch();
            }
            return;
        }

        let (disk_added, http_added) = {
            let mut inner = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            let batch_id = match priority {
                FetchPriority::High => {
                    let id = inner.begin_high_batch();
                    inner.current_high_order = batch.len() as u64;
                    id
                }
                FetchPriority::Normal => inner.alloc_batch_id(),
            };
            let now = Instant::now();
            let mut disk_count = 0usize;
            let mut http_count = 0usize;
            for (order, url) in batch.into_iter().enumerate().rev() {
                let (d, h) = enqueue_locked(&mut inner, url, priority, batch_id, order as u64, now);
                if d {
                    disk_count += 1;
                }
                if h {
                    http_count += 1;
                }
            }
            (disk_count, http_count)
        };

        match disk_added {
            0 => {}
            1 => self.queue.disk_cv.notify_one(),
            _ => self.queue.disk_cv.notify_all(),
        }
        match http_added {
            0 => {}
            1 => self.queue.http_cv.notify_one(),
            _ => self.queue.http_cv.notify_all(),
        }
    }

    fn evict_lru_if_needed(&mut self) {
        let excess = self.images.len().saturating_sub(self.max_in_memory_images);
        if excess == 0 {
            return;
        }

        let active_gen = self.render_gen.load(Ordering::Relaxed);
        let mut evictable: Vec<(u64, String)> = self
            .images
            .iter()
            .filter(|(url, entry)| {
                !self.decoding.contains(*url)
                    && (active_gen == 0
                        || entry.last_render_gen.load(Ordering::Relaxed) < active_gen)
            })
            .map(|(url, entry)| (entry.last_access.load(Ordering::Relaxed), url.clone()))
            .collect();

        if evictable.is_empty() {
            return;
        }

        if evictable.len() > excess {
            evictable.select_nth_unstable_by_key(excess, |(seq, _)| *seq);
            evictable.truncate(excess);
        }

        for (_, url) in evictable {
            self.images.remove(&url);
        }
    }

    #[cfg(test)]
    pub fn settle_brand_icon_for_test(&mut self) {
        let _ = self.brand_icon.wait();
        self.brand_icon_settled = true;
    }

    #[cfg(test)]
    fn with_test_config(
        cache_dir: Option<PathBuf>,
        disk_workers: usize,
        http_workers: usize,
        max_in_memory_images: usize,
        backoff: BackoffPolicy,
        fetcher: FetchFn,
    ) -> Self {
        Self::with_config(ArtworkConfig {
            cache_dir,
            disk_workers,
            http_workers,
            max_in_memory_images,
            backoff,
            fetcher,
        })
    }
}

fn is_fetchable_url(url: &str) -> bool {
    !url.is_empty() && (url.starts_with("http://") || url.starts_with("https://"))
}

fn push_prioritized(queue: &mut Vec<QueuedUrl>, item: QueuedUrl) {
    let rank = item.rank();
    let idx = queue.partition_point(|existing| existing.rank() <= rank);
    queue.insert(idx, item);
}

fn enqueue_locked(
    inner: &mut QueueInner,
    url: &str,
    priority: FetchPriority,
    batch_id: u64,
    order: u64,
    now: Instant,
) -> (bool, bool) {
    if inner.closed {
        return (false, false);
    }

    if let Some(existing) = inner.in_flight.get_mut(url) {
        if priority == FetchPriority::High {
            if existing.priority == FetchPriority::Normal {
                existing.priority = FetchPriority::High;
                existing.batch_id = batch_id;
                existing.order = order;
                if let Some(pos) = inner.disk_normal.iter().position(|item| item.url == url) {
                    let mut moved = inner.disk_normal.remove(pos);
                    moved.batch_id = batch_id;
                    moved.order = order;
                    push_prioritized(&mut inner.disk_high, moved);
                    return (true, false);
                }
                if let Some(pos) = inner.http_normal.iter().position(|item| item.url == url) {
                    let mut moved = inner.http_normal.remove(pos);
                    moved.batch_id = batch_id;
                    moved.order = order;
                    push_prioritized(&mut inner.http_high, moved);
                    return (false, true);
                }
            } else if (batch_id, Reverse(order)) > (existing.batch_id, Reverse(existing.order)) {
                existing.batch_id = batch_id;
                existing.order = order;
                if let Some(pos) = inner.disk_high.iter().position(|item| item.url == url) {
                    let mut moved = inner.disk_high.remove(pos);
                    moved.batch_id = batch_id;
                    moved.order = order;
                    push_prioritized(&mut inner.disk_high, moved);
                } else if let Some(pos) = inner.http_high.iter().position(|item| item.url == url) {
                    let mut moved = inner.http_high.remove(pos);
                    moved.batch_id = batch_id;
                    moved.order = order;
                    push_prioritized(&mut inner.http_high, moved);
                }
            }
        }
        return (false, false);
    }

    if let Some(failure) = inner.failures.get(url)
        && now < failure.retry_after
    {
        return (false, false);
    }

    let owned = url.to_string();
    inner.in_flight.insert(
        owned.clone(),
        InFlightEntry {
            priority,
            batch_id,
            order,
        },
    );
    let item = QueuedUrl {
        url: owned,
        batch_id,
        order,
    };
    match priority {
        FetchPriority::High => push_prioritized(&mut inner.disk_high, item),
        FetchPriority::Normal => push_prioritized(&mut inner.disk_normal, item),
    }
    (true, false)
}

fn record_failure(
    inner: &mut QueueInner,
    policy: BackoffPolicy,
    url: String,
    kind: FailureKind,
    now: Instant,
) {
    let is_new = !inner.failures.contains_key(&url);
    if is_new && inner.failures.len() >= MAX_FAILURE_ENTRIES {
        inner.failures.retain(|_, state| now < state.retry_after);
        if inner.failures.len() >= MAX_FAILURE_ENTRIES
            && let Some(evict_url) = inner
                .failures
                .iter()
                .min_by_key(|(_, state)| state.retry_after)
                .map(|(k, _)| k.clone())
        {
            inner.failures.remove(&evict_url);
        }
    }
    let attempts = inner
        .failures
        .get(&url)
        .map_or(1, |prev| prev.attempts.saturating_add(1));
    let delay = policy.delay_for(kind, attempts);
    inner.failures.insert(
        url,
        FailureState {
            attempts,
            retry_after: now + delay,
        },
    );
}

fn disk_worker_loop(
    queue: Arc<FetchQueue>,
    tx: mpsc::Sender<FetchResult>,
    cache_dir: Option<PathBuf>,
    waker: rune::Waker,
) {
    loop {
        let queued = {
            let mut inner = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if inner.closed {
                    return;
                }
                if let Some(item) = inner.disk_high.pop().or_else(|| inner.disk_normal.pop()) {
                    break item;
                }
                inner = queue.disk_cv.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
        };

        if let Some(bytes) = read_cached_image(&queued.url, cache_dir.as_deref()) {
            if tx
                .send(FetchResult {
                    url: queued.url,
                    outcome: Ok(bytes),
                })
                .is_err()
            {
                return;
            }
            waker();
        } else {
            let queued_http = {
                let mut inner = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.closed {
                    return;
                }
                let meta = inner
                    .in_flight
                    .get(&queued.url)
                    .copied()
                    .unwrap_or(InFlightEntry {
                        priority: FetchPriority::Normal,
                        batch_id: queued.batch_id,
                        order: queued.order,
                    });
                let next_item = QueuedUrl {
                    url: queued.url,
                    batch_id: meta.batch_id,
                    order: meta.order,
                };
                match meta.priority {
                    FetchPriority::High => push_prioritized(&mut inner.http_high, next_item),
                    FetchPriority::Normal => push_prioritized(&mut inner.http_normal, next_item),
                }
                true
            };
            if queued_http {
                queue.http_cv.notify_one();
            }
        }
    }
}

fn http_worker_loop(
    queue: Arc<FetchQueue>,
    tx: mpsc::Sender<FetchResult>,
    cache_dir: Option<PathBuf>,
    fetcher: FetchFn,
    waker: rune::Waker,
) {
    loop {
        let url = {
            let mut inner = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if inner.closed {
                    return;
                }
                if let Some(item) = inner.http_high.pop().or_else(|| inner.http_normal.pop()) {
                    break item.url;
                }
                inner = queue.http_cv.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
        };

        let outcome = match fetcher(&url) {
            Ok(bytes) if (16..=MAX_IMAGE_BYTES).contains(&bytes.len()) => {
                if let Some(ref dir) = cache_dir
                    && !queue.is_closed()
                {
                    let path = cache_file_path(dir, &url);
                    write_cache_atomic(&path, &bytes);
                }
                Ok(bytes)
            }
            Ok(_) => Err(FailureKind::Transient),
            Err(kind) => Err(kind),
        };

        if tx.send(FetchResult { url, outcome }).is_err() {
            return;
        }
        waker();
    }
}

fn fetch_http(url: &str, client: &reqwest::blocking::Client) -> Result<Vec<u8>, FailureKind> {
    let response = client.get(url).send().map_err(|_| FailureKind::Transient)?;
    let status = response.status();
    if !status.is_success() {
        if matches!(status.as_u16(), 404 | 410) {
            return Err(FailureKind::NotFound);
        }
        return Err(FailureKind::Transient);
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_IMAGE_BYTES as u64)
    {
        return Err(FailureKind::Transient);
    }
    let initial_cap = response
        .content_length()
        .map_or(0, |len| (len as usize).min(MAX_IMAGE_BYTES));
    let mut bytes = Vec::with_capacity(initial_cap);
    response
        .take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| FailureKind::Transient)?;
    if !(16..=MAX_IMAGE_BYTES).contains(&bytes.len()) {
        return Err(FailureKind::Transient);
    }
    Ok(bytes)
}

fn cache_file_path(cache_dir: &Path, url: &str) -> PathBuf {
    cache_dir.join(format!("{:016x}.bin", fnv1a_64(url.as_bytes())))
}

fn read_cached_image(url: &str, cache_dir: Option<&Path>) -> Option<Vec<u8>> {
    let path = cache_file_path(cache_dir?, url);
    let bytes = fs::read(&path).ok()?;
    (16..=MAX_IMAGE_BYTES)
        .contains(&bytes.len())
        .then_some(bytes)
}

fn write_cache_atomic(path: &Path, bytes: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = fs::create_dir_all(parent);
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() {
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

fn disk_cache_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|home| home.join(".cache").join("youtube-rune").join("art"))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[derive(Clone, Copy)]
struct CoverPalette {
    bg_a: [f32; 3],
    bg_b: [f32; 3],
    glow: [f32; 3],
    accent: [f32; 3],
    highlight: [f32; 3],
}

const COVER_PALETTES: [CoverPalette; 10] = [
    // 0: Deep Indigo -> Electric Magenta -> Warm Coral
    CoverPalette {
        bg_a: [0.06, 0.05, 0.16],
        bg_b: [0.24, 0.07, 0.28],
        glow: [0.92, 0.22, 0.56],
        accent: [1.00, 0.48, 0.42],
        highlight: [0.98, 0.88, 0.96],
    },
    // 1: Obsidian -> Warm Amber -> Crimson Ember
    CoverPalette {
        bg_a: [0.09, 0.04, 0.05],
        bg_b: [0.30, 0.09, 0.07],
        glow: [0.96, 0.36, 0.18],
        accent: [1.00, 0.72, 0.28],
        highlight: [1.00, 0.93, 0.82],
    },
    // 2: Deep Pine -> Luminous Emerald -> Seafoam Teal
    CoverPalette {
        bg_a: [0.03, 0.11, 0.11],
        bg_b: [0.05, 0.24, 0.22],
        glow: [0.12, 0.74, 0.58],
        accent: [0.46, 0.94, 0.78],
        highlight: [0.88, 1.00, 0.96],
    },
    // 3: Slate Navy -> Cobalt Blue -> Cyan Mist
    CoverPalette {
        bg_a: [0.04, 0.07, 0.16],
        bg_b: [0.08, 0.18, 0.38],
        glow: [0.20, 0.52, 0.98],
        accent: [0.44, 0.84, 1.00],
        highlight: [0.90, 0.96, 1.00],
    },
    // 4: Dark Plum -> Rose Quartz -> Soft Violet
    CoverPalette {
        bg_a: [0.11, 0.05, 0.14],
        bg_b: [0.30, 0.11, 0.24],
        glow: [0.88, 0.34, 0.58],
        accent: [0.76, 0.58, 0.98],
        highlight: [0.98, 0.90, 0.96],
    },
    // 5: Espresso -> Terracotta -> Golden Ochre
    CoverPalette {
        bg_a: [0.10, 0.07, 0.05],
        bg_b: [0.29, 0.15, 0.09],
        glow: [0.84, 0.44, 0.22],
        accent: [0.96, 0.78, 0.44],
        highlight: [1.00, 0.94, 0.86],
    },
    // 6: Charcoal -> Steel Silver -> Ice Blue
    CoverPalette {
        bg_a: [0.07, 0.08, 0.11],
        bg_b: [0.16, 0.20, 0.27],
        glow: [0.54, 0.66, 0.84],
        accent: [0.78, 0.88, 0.98],
        highlight: [0.95, 0.97, 1.00],
    },
    // 7: Deep Crimson -> Sunset Vermilion -> Peach Gold
    CoverPalette {
        bg_a: [0.14, 0.03, 0.07],
        bg_b: [0.38, 0.08, 0.16],
        glow: [0.98, 0.24, 0.36],
        accent: [1.00, 0.64, 0.44],
        highlight: [1.00, 0.92, 0.88],
    },
    // 8: Abyssal Teal -> Cerulean -> Mint Glow
    CoverPalette {
        bg_a: [0.03, 0.09, 0.14],
        bg_b: [0.06, 0.24, 0.34],
        glow: [0.10, 0.68, 0.84],
        accent: [0.38, 0.94, 0.84],
        highlight: [0.88, 0.99, 0.98],
    },
    // 9: Velvet Violet -> Ultraviolet -> Lavender Pink
    CoverPalette {
        bg_a: [0.08, 0.04, 0.17],
        bg_b: [0.20, 0.10, 0.40],
        glow: [0.56, 0.32, 0.96],
        accent: [0.94, 0.56, 0.88],
        highlight: [0.96, 0.92, 1.00],
    },
];

fn render_procedural_cover(size: u32, seed: usize) -> Vec<u8> {
    let pal = COVER_PALETTES[seed % COVER_PALETTES.len()];
    let motif = seed % 5;
    let angle = ((seed.wrapping_mul(37) % 360) as f32).to_radians();
    let (sin_a, cos_a) = angle.sin_cos();

    let glow_cx = 0.5 + 0.24 * cos_a;
    let glow_cy = 0.5 + 0.24 * sin_a;
    let secondary_cx = 0.5 - 0.28 * sin_a;
    let secondary_cy = 0.5 + 0.22 * cos_a;

    let inv = 1.0 / (size.saturating_sub(1).max(1) as f32);
    let mut out = vec![0u8; (size as usize) * (size as usize) * 4];

    for y in 0..size {
        let ny = (y as f32) * inv;
        for x in 0..size {
            let nx = (x as f32) * inv;

            // Directional multi-stop mesh gradient base.
            let diag = ((nx - 0.5) * cos_a + (ny - 0.5) * sin_a + 0.5).clamp(0.0, 1.0);
            let mut rgb = lerp3(pal.bg_a, pal.bg_b, smoothstep(0.0, 1.0, diag));

            // Primary atmospheric radial glow.
            let d_glow = hypot(nx - glow_cx, ny - glow_cy);
            let glow_k = (-d_glow * d_glow * 3.4).exp() * 0.72;
            rgb = screen_blend(rgb, scale3(pal.glow, glow_k));

            // Secondary softer accent bloom.
            let d_sec = hypot(nx - secondary_cx, ny - secondary_cy);
            let sec_k = (-d_sec * d_sec * 4.8).exp() * 0.42;
            rgb = screen_blend(rgb, scale3(pal.accent, sec_k));

            // Geometric motif layer.
            rgb = match motif {
                0 => apply_vinyl_motif(rgb, nx, ny, &pal),
                1 => apply_glass_orbs_motif(rgb, nx, ny, &pal, seed),
                2 => apply_wave_ribbons_motif(rgb, nx, ny, &pal, seed),
                3 => apply_bauhaus_arc_motif(rgb, nx, ny, &pal, seed),
                _ => apply_eclipse_motif(rgb, nx, ny, &pal),
            };

            // Subtle studio vignette and crisp edge sheen.
            let edge_d = hypot(nx - 0.5, ny - 0.5);
            let vignette = 1.0 - smoothstep(0.42, 0.85, edge_d) * 0.24;
            rgb = scale3(rgb, vignette);

            // Fine deterministic film grain to prevent 8-bit gradient banding.
            let grain = (hash_noise(x, y, seed as u32) - 0.5) * (1.8 / 255.0);
            let idx = ((y * size + x) as usize) * 4;
            out[idx] = to_u8(rgb[0] + grain);
            out[idx + 1] = to_u8(rgb[1] + grain);
            out[idx + 2] = to_u8(rgb[2] + grain);
            out[idx + 3] = 255;
        }
    }

    out
}

/// Minimalist vinyl record with subtle concentric grooves and glowing center label.
fn apply_vinyl_motif(mut rgb: [f32; 3], nx: f32, ny: f32, pal: &CoverPalette) -> [f32; 3] {
    let dx = nx - 0.5;
    let dy = ny - 0.5;
    let r = hypot(dx, dy);

    // Outer disc body.
    let disc_mask = 1.0 - smoothstep(0.355, 0.365, r);
    if disc_mask > 0.0 {
        let theta = dy.atan2(dx);
        let sheen = (theta * 2.0 - 0.8).cos().max(0.0).powf(4.0) * 0.14;
        let grooves = ((r * 190.0).sin() * 0.5 + 0.5) * 0.045 * smoothstep(0.14, 0.35, r);
        let disc_col = add3(
            lerp3(scale3(pal.bg_a, 0.55), pal.bg_b, 0.22),
            scale3(pal.highlight, sheen + grooves),
        );
        rgb = lerp3(rgb, disc_col, disc_mask * 0.88);
    }

    // Crisp specular rim around the vinyl edge.
    let rim = ring(r, 0.360, 0.005);
    rgb = screen_blend(rgb, scale3(pal.highlight, rim * 0.42));

    // Accent center label disc.
    let label_mask = 1.0 - smoothstep(0.132, 0.140, r);
    if label_mask > 0.0 {
        let label_grad = lerp3(pal.glow, pal.accent, smoothstep(-0.14, 0.14, dx - dy));
        rgb = lerp3(rgb, label_grad, label_mask * 0.96);
    }

    // Fine inner ring + spindle hole.
    let inner_ring = ring(r, 0.100, 0.0035);
    rgb = screen_blend(rgb, scale3(pal.highlight, inner_ring * 0.5));
    let hole = 1.0 - smoothstep(0.028, 0.034, r);
    rgb = lerp3(rgb, scale3(pal.bg_a, 0.4), hole);

    rgb
}

/// Overlapping luminous glass circles with subtle rim highlights.
fn apply_glass_orbs_motif(
    mut rgb: [f32; 3],
    nx: f32,
    ny: f32,
    pal: &CoverPalette,
    seed: usize,
) -> [f32; 3] {
    let flip = if seed.is_multiple_of(2) { 1.0 } else { -1.0 };
    let r1 = hypot(nx - (0.5 - 0.12 * flip), ny - 0.46);
    let r2 = hypot(nx - (0.5 + 0.14 * flip), ny - 0.56);

    let orb1 = 1.0 - smoothstep(0.245, 0.255, r1);
    let orb2 = 1.0 - smoothstep(0.205, 0.215, r2);

    let orb1_fill = lerp3(pal.glow, pal.highlight, smoothstep(0.25, 0.0, r1) * 0.38);
    rgb = lerp3(rgb, orb1_fill, orb1 * 0.34);
    rgb = screen_blend(rgb, scale3(pal.highlight, ring(r1, 0.25, 0.0045) * 0.55));

    let orb2_fill = lerp3(pal.accent, pal.highlight, smoothstep(0.21, 0.0, r2) * 0.45);
    rgb = lerp3(rgb, orb2_fill, orb2 * 0.38);
    rgb = screen_blend(rgb, scale3(pal.highlight, ring(r2, 0.21, 0.0045) * 0.60));

    // Brightened lens overlap.
    let overlap = orb1 * orb2;
    rgb = screen_blend(rgb, scale3(pal.highlight, overlap * 0.24));

    rgb
}

/// Flowing layered harmonic sound waves.
fn apply_wave_ribbons_motif(
    mut rgb: [f32; 3],
    nx: f32,
    ny: f32,
    pal: &CoverPalette,
    seed: usize,
) -> [f32; 3] {
    let phase = (seed as f32) * 1.15;
    for i in 0..4 {
        let fi = i as f32;
        let base_y = 0.34 + fi * 0.115;
        let amp = 0.055 + fi * 0.014;
        let freq = 4.2 + fi * 1.15;
        let wave_y = base_y + (nx * freq + phase + fi * 0.9).sin() * amp
            + (nx * (freq * 1.7) - phase * 0.6).cos() * (amp * 0.32);

        let dist = (ny - wave_y).abs();
        let line = (-dist * dist * 5500.0).exp();
        let aura = (-dist * dist * 320.0).exp() * 0.22;
        let tint = lerp3(pal.glow, pal.accent, fi / 3.0);

        rgb = screen_blend(rgb, scale3(tint, aura));
        rgb = screen_blend(rgb, scale3(lerp3(tint, pal.highlight, 0.45), line * 0.72));
    }

    rgb
}

/// Architectural Bauhaus split arc and diagonal prism sheen.
fn apply_bauhaus_arc_motif(
    mut rgb: [f32; 3],
    nx: f32,
    ny: f32,
    pal: &CoverPalette,
    seed: usize,
) -> [f32; 3] {
    let px = if seed.is_multiple_of(2) { nx } else { 1.0 - nx };
    let r_corner = hypot(px - 0.16, ny - 0.84);

    // Sweeping quarter-disc bands.
    let outer_arc = 1.0 - smoothstep(0.625, 0.635, r_corner);
    let mid_arc = 1.0 - smoothstep(0.415, 0.425, r_corner);
    let inner_arc = 1.0 - smoothstep(0.215, 0.225, r_corner);

    rgb = lerp3(rgb, lerp3(pal.bg_b, pal.glow, 0.45), outer_arc * 0.48);
    rgb = lerp3(rgb, lerp3(pal.glow, pal.accent, 0.55), mid_arc * 0.52);
    rgb = lerp3(rgb, lerp3(pal.accent, pal.highlight, 0.40), inner_arc * 0.62);

    // Crisp hairline arc dividers.
    rgb = screen_blend(rgb, scale3(pal.highlight, ring(r_corner, 0.630, 0.004) * 0.45));
    rgb = screen_blend(rgb, scale3(pal.highlight, ring(r_corner, 0.420, 0.004) * 0.50));
    rgb = screen_blend(rgb, scale3(pal.highlight, ring(r_corner, 0.220, 0.004) * 0.55));

    // Subtle upper-right dot accent.
    let dot = 1.0 - smoothstep(0.052, 0.058, hypot(px - 0.78, ny - 0.22));
    rgb = lerp3(rgb, pal.highlight, dot * 0.82);

    rgb
}

/// Solar eclipse core with glowing corona and tilted orbital rings.
fn apply_eclipse_motif(mut rgb: [f32; 3], nx: f32, ny: f32, pal: &CoverPalette) -> [f32; 3] {
    let dx = nx - 0.5;
    let dy = ny - 0.5;
    let r = hypot(dx, dy);

    // Radiant corona outside the eclipsed disc.
    let corona = (-(r - 0.22).abs() * 14.0).exp() * 0.85;
    rgb = screen_blend(rgb, scale3(pal.accent, corona));

    // Tilted orbital ellipse.
    let ex = dx * 0.84 - dy * 0.54;
    let ey = (dx * 0.54 + dy * 0.84) * 2.65;
    let orbit_r = hypot(ex, ey);
    let orbit = ring(orbit_r, 0.36, 0.007);
    rgb = screen_blend(rgb, scale3(pal.highlight, orbit * 0.58));

    // Dark eclipsed center body.
    let core = 1.0 - smoothstep(0.205, 0.215, r);
    let core_col = lerp3(scale3(pal.bg_a, 0.45), pal.bg_b, smoothstep(0.21, 0.0, r) * 0.22);
    rgb = lerp3(rgb, core_col, core * 0.96);

    // Asymmetric crescent rim light.
    let crescent = ring(r, 0.210, 0.0055) * smoothstep(-0.18, 0.16, dx - dy);
    rgb = screen_blend(rgb, scale3(pal.highlight, crescent * 0.88));

    rgb
}

#[inline]
fn hypot(x: f32, y: f32) -> f32 {
    (x * x + y * y).sqrt()
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn ring(r: f32, radius: f32, half_width: f32) -> f32 {
    let d = (r - radius).abs();
    1.0 - smoothstep(0.0, half_width, d)
}

#[inline]
fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

#[inline]
fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn screen_blend(base: [f32; 3], overlay: [f32; 3]) -> [f32; 3] {
    [
        1.0 - (1.0 - base[0].clamp(0.0, 1.0)) * (1.0 - overlay[0].clamp(0.0, 1.0)),
        1.0 - (1.0 - base[1].clamp(0.0, 1.0)) * (1.0 - overlay[1].clamp(0.0, 1.0)),
        1.0 - (1.0 - base[2].clamp(0.0, 1.0)) * (1.0 - overlay[2].clamp(0.0, 1.0)),
    ]
}

#[inline]
fn hash_noise(x: u32, y: u32, seed: u32) -> f32 {
    let mut n = x
        .wrapping_mul(374_761_393)
        .wrapping_add(y.wrapping_mul(668_265_263))
        .wrapping_add(seed.wrapping_mul(2_246_822_519));
    n = (n ^ (n >> 13)).wrapping_mul(1_274_126_177);
    n ^= n >> 16;
    (n & 0xFFFF) as f32 / 65_535.0
}

#[inline]
fn to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        ArtworkManager, BackoffPolicy, FailureKind, FailureState, FetchFn, MAX_FAILURE_ENTRIES,
        QueueInner, brand_icon_bytes, cache_file_path, record_failure, write_cache_atomic,
    };

    static TEST_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "muzak-artwork-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct WakeSignal {
        count: Mutex<usize>,
        cv: Condvar,
    }

    impl WakeSignal {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                count: Mutex::new(0),
                cv: Condvar::new(),
            })
        }

        fn waker(self: &Arc<Self>) -> rune::Waker {
            let signal = Arc::clone(self);
            Arc::new(move || {
                let mut count = signal.count.lock().unwrap_or_else(|e| e.into_inner());
                *count = count.saturating_add(1);
                signal.cv.notify_all();
            })
        }

        fn snapshot(&self) -> usize {
            *self.count.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn wait_since(&self, seen: usize, timeout: Duration) -> usize {
            let guard = self.count.lock().unwrap_or_else(|e| e.into_inner());
            if *guard > seen {
                return *guard;
            }
            let (guard, _) = self
                .cv
                .wait_timeout_while(guard, timeout, |c| *c == seen)
                .unwrap_or_else(|e| e.into_inner());
            *guard
        }
    }

    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn adler32(bytes: &[u8]) -> u32 {
        let mut a = 1u32;
        let mut b = 0u32;
        for &byte in bytes {
            a = (a + u32::from(byte)) % 65_521;
            b = (b + a) % 65_521;
        }
        (b << 16) | a
    }

    fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(chunk_type);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32_ieee(&crc_input).to_be_bytes());
    }

    fn make_test_png(r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(96);
        out.extend_from_slice(b"\x89PNG\r\n\x1a\n");

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(6); // RGBA
        ihdr.push(0); // compression
        ihdr.push(0); // filter
        ihdr.push(0); // interlace
        push_png_chunk(&mut out, b"IHDR", &ihdr);

        let raw_scanline = [0u8, r, g, b, 255u8];
        let len = raw_scanline.len() as u16;
        let mut zlib = Vec::with_capacity(2 + 5 + raw_scanline.len() + 4);
        zlib.push(0x78);
        zlib.push(0x01);
        zlib.push(0x01); // final stored block
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw_scanline);
        zlib.extend_from_slice(&adler32(&raw_scanline).to_be_bytes());
        push_png_chunk(&mut out, b"IDAT", &zlib);

        push_png_chunk(&mut out, b"IEND", &[]);
        out
    }

    fn poll_until<F>(manager: &mut ArtworkManager, signal: &WakeSignal, timeout: Duration, mut cond: F) -> bool
    where
        F: FnMut(&ArtworkManager, bool) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let seen = signal.snapshot();
            let changed = manager.poll();
            if cond(manager, changed) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            signal.wait_since(seen, remaining.min(Duration::from_millis(25)));
        }
    }

    struct ReleaseGuard(Arc<(Mutex<bool>, Condvar)>);

    impl ReleaseGuard {
        fn new(gate: &Arc<(Mutex<bool>, Condvar)>) -> Self {
            Self(Arc::clone(gate))
        }

        fn release(&self) {
            let mut released = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
            if !*released {
                *released = true;
                self.0.1.notify_all();
            }
        }
    }

    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            self.release();
        }
    }

    #[test]
    fn brand_icon_payloads_are_distinct_valid_pngs() {
        const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

        let prod = brand_icon_bytes(false);
        let dev = brand_icon_bytes(true);

        assert!(!prod.is_empty());
        assert!(!dev.is_empty());
        assert!(prod.starts_with(PNG_MAGIC));
        assert!(dev.starts_with(PNG_MAGIC));
        assert_ne!(prod, dev);
    }

    #[test]
    fn async_decode_completion_triggers_poll_and_exposes_pixels() {
        let png = make_test_png(12, 34, 56);
        let fetcher: FetchFn = Arc::new(move |_| Ok(png.clone()));
        let signal = WakeSignal::new();

        let mut manager = ArtworkManager::with_test_config(
            None,
            1,
            1,
            16,
            BackoffPolicy::default(),
            fetcher,
        );
        manager.attach_waker(signal.waker());
        manager.settle_brand_icon_for_test();

        let url = "https://example.test/async-decode.png";
        manager.request_url(url);

        let mut saw_poll_true = false;
        let ready = poll_until(&mut manager, &signal, Duration::from_secs(3), |m, changed| {
            if changed {
                saw_poll_true = true;
            }
            saw_poll_true && m.images.get(url).is_some_and(|e| e.image.size().is_some())
        });

        assert!(ready, "cover did not finish async decoding");
        assert!(saw_poll_true, "poll() must return true when Rune finishes decoding");
        assert!(manager.pixels(url).is_some());
        assert!(!manager.poll(), "subsequent poll() should be false once settled");
    }

    #[test]
    fn corrupt_bytes_fail_decode_delete_disk_cache_and_retry_after_backoff() {
        let dir = TempDir::new("corrupt-retry");
        let attempts = Arc::new(AtomicUsize::new(0));
        let valid_png = make_test_png(90, 140, 210);
        let fetcher: FetchFn = {
            let attempts = Arc::clone(&attempts);
            Arc::new(move |_| {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    Ok(b"not-a-valid-png-corrupt-disk-cache-payload".to_vec())
                } else {
                    Ok(valid_png.clone())
                }
            })
        };

        let backoff = BackoffPolicy {
            transient: [
                Duration::from_millis(120),
                Duration::from_millis(260),
                Duration::from_millis(500),
                Duration::from_millis(1000),
            ],
            not_found: Duration::from_millis(150),
        };

        let signal = WakeSignal::new();
        let mut manager = ArtworkManager::with_test_config(
            Some(dir.path.clone()),
            1,
            1,
            16,
            backoff,
            fetcher,
        );
        manager.attach_waker(signal.waker());
        manager.settle_brand_icon_for_test();

        let url = "https://example.test/corrupt.png";
        manager.request_url(url);

        let first_failed = poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            let inner = m.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            attempts.load(Ordering::SeqCst) == 1
                && !m.images.contains_key(url)
                && !m.decoding.contains(url)
                && inner.in_flight.is_empty()
                && inner.failures.get(url).is_some_and(|s| s.attempts == 1)
        });
        assert!(first_failed, "first corrupt decode failure was not processed");
        assert!(
            manager.cached_file_path(url).is_none(),
            "corrupt disk-cache .bin file should be deleted"
        );
        assert!(manager.pixels(url).is_none());
        {
            let inner = manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(
                inner.in_flight.is_empty(),
                "pixels() must not re-enqueue while still in 1st backoff window"
            );
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Wait past 1st cooldown (120ms) and trigger 2nd corrupt decode failure.
        thread::sleep(Duration::from_millis(140));
        assert!(manager.pixels(url).is_none());

        let second_failed = poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            let inner = m.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            attempts.load(Ordering::SeqCst) == 2
                && !m.images.contains_key(url)
                && !m.decoding.contains(url)
                && inner.in_flight.is_empty()
                && inner.failures.get(url).is_some_and(|s| s.attempts == 2)
        });
        assert!(
            second_failed,
            "second corrupt decode failure should escalate attempts to 2"
        );
        assert!(
            manager.cached_file_path(url).is_none(),
            "corrupt disk-cache .bin file should be deleted after 2nd failure"
        );

        // Sleep longer than 1st cooldown (120ms) but inside escalated 2nd cooldown (260ms).
        thread::sleep(Duration::from_millis(140));
        assert!(manager.pixels(url).is_none());
        {
            let inner = manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(
                inner.in_flight.is_empty(),
                "escalated 2nd backoff window must still block retries after 140ms"
            );
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // Wait past 2nd cooldown (260ms total) and recover with valid PNG.
        thread::sleep(Duration::from_millis(150));
        assert!(manager.pixels(url).is_none());

        let mut saw_poll_true = false;
        let recovered = poll_until(&mut manager, &signal, Duration::from_secs(3), |m, changed| {
            if changed {
                saw_poll_true = true;
            }
            saw_poll_true && m.images.get(url).is_some_and(|e| e.image.size().is_some())
        });
        assert!(recovered, "retry after escalated backoff did not recover");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(manager.pixels(url).is_some());
        assert!(manager.cached_file_path(url).is_some());
        assert!(
            !manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .failures
                .contains_key(url),
            "failure entry should clear once Rune decode succeeds"
        );
    }

    #[test]
    fn on_demand_request_visible_filters_dedups_and_prioritizes_high_over_normal() {
        let gate_url = "https://example.test/gate.png";
        let gate_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_guard = ReleaseGuard::new(&gate_release);
        let fetch_order = Arc::new(Mutex::new(Vec::<String>::new()));

        let fetcher: FetchFn = {
            let gate_entered = Arc::clone(&gate_entered);
            let gate_release = Arc::clone(&gate_release);
            let fetch_order = Arc::clone(&fetch_order);
            Arc::new(move |url| {
                fetch_order
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(url.to_string());
                if url == gate_url {
                    {
                        let mut entered = gate_entered.0.lock().unwrap_or_else(|e| e.into_inner());
                        *entered = true;
                        gate_entered.1.notify_all();
                    }
                    let mut released = gate_release.0.lock().unwrap_or_else(|e| e.into_inner());
                    while !*released {
                        released = gate_release
                            .1
                            .wait(released)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                }
                let seed = (url.len() as u8).wrapping_mul(37);
                Ok(make_test_png(seed, seed.wrapping_add(40), seed.wrapping_add(80)))
            })
        };

        let signal = WakeSignal::new();
        let mut manager = ArtworkManager::with_test_config(
            None,
            1,
            1,
            32,
            BackoffPolicy::default(),
            fetcher,
        );
        manager.attach_waker(signal.waker());
        manager.settle_brand_icon_for_test();

        assert!(manager.pixels("").is_none());
        assert!(manager.pixels("demo://cover-1").is_none());
        assert!(manager.pixels("ftp://example.test/cover.png").is_none());
        manager.request_visible("");
        manager.request_visible("demo://cover-2");
        manager.request_visible("file:///tmp/cover.png");
        assert!(
            manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .in_flight
                .is_empty()
        );

        manager.request_url_high(gate_url);
        {
            let mut entered = gate_entered.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*entered {
                entered = gate_entered
                    .1
                    .wait(entered)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }

        let n1 = "https://example.test/normal-1.png";
        let n2 = "https://example.test/normal-2.png";
        let n3 = "https://example.test/normal-3.png";
        let visible = "https://example.test/visible-new.png";

        manager.request_urls([n1, n2, n3, n1]);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let inner = manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if inner.http_normal.len() == 3 && inner.disk_normal.is_empty() {
                break;
            }
            drop(inner);
            assert!(Instant::now() < deadline, "timed out waiting for disk->http handoff");
            thread::sleep(Duration::from_millis(5));
        }

        // Promote normal-3 -> High via &self pixels() lookup, then deduplicate repeated call.
        assert!(manager.pixels(n3).is_none());
        assert!(manager.pixels(n3).is_none());
        // Request a new visible URL at High priority (must follow n3 in top-to-bottom order).
        assert!(manager.pixels(visible).is_none());

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let inner = manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if inner.http_high.len() == 2 && inner.disk_high.is_empty() {
                let high_urls: Vec<&str> = inner.http_high.iter().map(|q| q.url.as_str()).collect();
                let normal_urls: Vec<&str> =
                    inner.http_normal.iter().map(|q| q.url.as_str()).collect();
                assert_eq!(high_urls, vec![visible, n3]);
                assert_eq!(normal_urls, vec![n2, n1]);
                break;
            }
            drop(inner);
            assert!(Instant::now() < deadline, "timed out waiting for visible promotion");
            thread::sleep(Duration::from_millis(5));
        }

        release_guard.release();

        let expected = [gate_url, n3, visible, n1, n2];
        let all_ready = poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            expected
                .iter()
                .all(|u| m.images.get(*u).is_some_and(|e| e.image.size().is_some()))
        });
        assert!(all_ready, "not all queued covers finished decoding");

        let recorded = fetch_order
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        assert_eq!(
            recorded,
            expected.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn visible_requests_append_top_to_bottom_and_new_batches_preempt() {
        let gate_url = "https://example.test/batch-gate.png";
        let gate_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_guard = ReleaseGuard::new(&gate_release);
        let fetch_order = Arc::new(Mutex::new(Vec::<String>::new()));

        let fetcher: FetchFn = {
            let gate_entered = Arc::clone(&gate_entered);
            let gate_release = Arc::clone(&gate_release);
            let fetch_order = Arc::clone(&fetch_order);
            Arc::new(move |url| {
                fetch_order
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(url.to_string());
                if url == gate_url {
                    {
                        let mut entered = gate_entered.0.lock().unwrap_or_else(|e| e.into_inner());
                        *entered = true;
                        gate_entered.1.notify_all();
                    }
                    let mut released = gate_release.0.lock().unwrap_or_else(|e| e.into_inner());
                    while !*released {
                        released = gate_release
                            .1
                            .wait(released)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                }
                Ok(make_test_png(30, 60, 90))
            })
        };

        let signal = WakeSignal::new();
        let mut manager = ArtworkManager::with_test_config(
            None,
            1,
            1,
            32,
            BackoffPolicy::default(),
            fetcher,
        );
        manager.attach_waker(signal.waker());
        manager.settle_brand_icon_for_test();

        manager.request_url_high(gate_url);
        {
            let mut entered = gate_entered.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*entered {
                entered = gate_entered
                    .1
                    .wait(entered)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }

        let h0 = "https://example.test/high-0.png";
        let h1 = "https://example.test/high-1.png";
        let v0 = "https://example.test/vis-0.png";
        let v1 = "https://example.test/vis-1.png";
        let tab2_a = "https://example.test/tab2-a.png";
        let tab2_b = "https://example.test/tab2-b.png";

        // Collection/screen High batch: h0 then h1.
        manager.request_urls_high([h0, h1]);
        // Render-loop pixels() misses append into the SAME High batch: v0 then v1 after h0, h1.
        assert!(manager.pixels(v0).is_none());
        assert!(manager.pixels(v1).is_none());

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let inner = manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if inner.http_high.len() == 4 && inner.disk_high.is_empty() {
                let high_urls: Vec<&str> = inner.http_high.iter().map(|q| q.url.as_str()).collect();
                assert_eq!(high_urls, vec![v1, v0, h1, h0]);
                break;
            }
            drop(inner);
            assert!(Instant::now() < deadline, "timed out waiting for initial high batch");
            thread::sleep(Duration::from_millis(5));
        }

        // Tab switch starts a new High batch that preempts the older batch while staying FIFO.
        manager.begin_visible_batch();
        assert!(manager.pixels(tab2_a).is_none());
        assert!(manager.pixels(tab2_b).is_none());

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let inner = manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if inner.http_high.len() == 6 && inner.disk_high.is_empty() {
                let high_urls: Vec<&str> = inner.http_high.iter().map(|q| q.url.as_str()).collect();
                assert_eq!(high_urls, vec![v1, v0, h1, h0, tab2_b, tab2_a]);
                break;
            }
            drop(inner);
            assert!(Instant::now() < deadline, "timed out waiting for tab2 visible batch");
            thread::sleep(Duration::from_millis(5));
        }

        // Now Playing request_url_high on an already-queued URL bumps it ahead of everything.
        manager.request_url_high(h1);
        {
            let inner = manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let high_urls: Vec<&str> = inner.http_high.iter().map(|q| q.url.as_str()).collect();
            assert_eq!(high_urls, vec![v1, v0, h0, tab2_b, tab2_a, h1]);
        }

        release_guard.release();

        let expected = [gate_url, h1, tab2_a, tab2_b, h0, v0, v1];
        let all_ready = poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            expected
                .iter()
                .all(|u| m.images.get(*u).is_some_and(|e| e.image.size().is_some()))
        });
        assert!(all_ready, "not all prioritized covers finished decoding");

        let recorded = fetch_order
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        assert_eq!(
            recorded,
            expected.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn record_failure_bounds_map_by_pruning_expired_then_earliest_retry() {
        let policy = BackoffPolicy::default();
        let base = Instant::now();
        let mut inner = QueueInner::new();

        // Fill to MAX_FAILURE_ENTRIES with 2 expired entries and the rest active.
        for i in 0..MAX_FAILURE_ENTRIES {
            let retry_after = if i < 2 {
                base + Duration::from_secs(1)
            } else {
                base + Duration::from_secs(100 + i as u64)
            };
            inner.failures.insert(
                format!("https://example.test/fail-{i}.png"),
                FailureState {
                    attempts: 1,
                    retry_after,
                },
            );
        }

        // At base + 2s, the 2 expired entries are pruned before inserting the new URL.
        let prune_now = base + Duration::from_secs(2);
        record_failure(
            &mut inner,
            policy,
            "https://example.test/new-after-prune.png".to_string(),
            FailureKind::Transient,
            prune_now,
        );
        assert_eq!(inner.failures.len(), MAX_FAILURE_ENTRIES - 1);
        assert!(!inner.failures.contains_key("https://example.test/fail-0.png"));
        assert!(!inner.failures.contains_key("https://example.test/fail-1.png"));
        assert!(inner.failures.contains_key("https://example.test/fail-2.png"));
        assert!(
            inner
                .failures
                .contains_key("https://example.test/new-after-prune.png")
        );

        // Fill back to MAX_FAILURE_ENTRIES with all active entries; fail-2 has earliest retry_after.
        inner.failures.insert(
            "https://example.test/active-fill.png".to_string(),
            FailureState {
                attempts: 1,
                retry_after: base + Duration::from_secs(5000),
            },
        );
        // Make sure new-after-prune isn't the earliest (it was prune_now + 3s = base + 5s).
        // So new-after-prune IS the earliest active entry here!
        assert_eq!(inner.failures.len(), MAX_FAILURE_ENTRIES);
        record_failure(
            &mut inner,
            policy,
            "https://example.test/overflow.png".to_string(),
            FailureKind::Transient,
            prune_now,
        );
        assert_eq!(inner.failures.len(), MAX_FAILURE_ENTRIES);
        assert!(
            !inner
                .failures
                .contains_key("https://example.test/new-after-prune.png"),
            "earliest retry_after entry should be evicted when full"
        );
        assert!(inner.failures.contains_key("https://example.test/overflow.png"));
        assert!(inner.failures.contains_key("https://example.test/fail-2.png"));
    }

    #[test]
    fn disk_cache_fast_path_serves_cached_covers_while_http_workers_blocked() {
        let dir = TempDir::new("disk-fast-path");
        let cached_url = "https://example.test/already-cached.png";
        let slow_url = "https://example.test/blocked-http.png";

        let cached_png = make_test_png(220, 120, 40);
        write_cache_atomic(&cache_file_path(&dir.path, cached_url), &cached_png);

        let http_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let http_release = Arc::new((Mutex::new(false), Condvar::new()));
        let release_guard = ReleaseGuard::new(&http_release);
        let cached_http_hits = Arc::new(AtomicUsize::new(0));

        let fetcher: FetchFn = {
            let http_entered = Arc::clone(&http_entered);
            let http_release = Arc::clone(&http_release);
            let cached_http_hits = Arc::clone(&cached_http_hits);
            Arc::new(move |url| {
                if url == cached_url {
                    cached_http_hits.fetch_add(1, Ordering::SeqCst);
                }
                if url == slow_url {
                    {
                        let mut entered = http_entered.0.lock().unwrap_or_else(|e| e.into_inner());
                        *entered = true;
                        http_entered.1.notify_all();
                    }
                    let mut released = http_release.0.lock().unwrap_or_else(|e| e.into_inner());
                    while !*released {
                        released = http_release
                            .1
                            .wait(released)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                }
                Ok(make_test_png(15, 25, 35))
            })
        };

        let signal = WakeSignal::new();
        let mut manager = ArtworkManager::with_test_config(
            Some(dir.path.clone()),
            1,
            1,
            16,
            BackoffPolicy::default(),
            fetcher,
        );
        manager.attach_waker(signal.waker());
        manager.settle_brand_icon_for_test();

        manager.request_url(slow_url);
        {
            let mut entered = http_entered.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*entered {
                entered = http_entered
                    .1
                    .wait(entered)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }

        // Single HTTP worker is now completely blocked. Cached cover must still load via disk lane.
        assert!(manager.pixels(cached_url).is_none());
        let loaded_from_disk = poll_until(&mut manager, &signal, Duration::from_secs(2), |m, _| {
            m.images
                .get(cached_url)
                .is_some_and(|e| e.image.size().is_some())
        });
        assert!(
            loaded_from_disk,
            "disk-cached cover should load immediately while HTTP workers are blocked"
        );
        assert!(manager.pixels(cached_url).is_some());
        assert_eq!(cached_http_hits.load(Ordering::SeqCst), 0);

        release_guard.release();
    }

    #[test]
    fn transient_and_not_found_failures_backoff_and_retry_successfully() {
        let transient_url = "https://example.test/flaky.png";
        let not_found_url = "https://example.test/missing.png";
        let counts = Arc::new(Mutex::new(HashMap::<String, usize>::new()));

        let fetcher: FetchFn = {
            let counts = Arc::clone(&counts);
            Arc::new(move |url| {
                let n = {
                    let mut map = counts.lock().unwrap_or_else(|e| e.into_inner());
                    let entry = map.entry(url.to_string()).or_insert(0);
                    *entry += 1;
                    *entry
                };
                if n == 1 {
                    if url == not_found_url {
                        Err(FailureKind::NotFound)
                    } else {
                        Err(FailureKind::Transient)
                    }
                } else if url == not_found_url {
                    Ok(make_test_png(64, 128, 192))
                } else {
                    Ok(make_test_png(192, 128, 64))
                }
            })
        };

        let backoff = BackoffPolicy {
            transient: [
                Duration::from_millis(120),
                Duration::from_millis(240),
                Duration::from_millis(480),
                Duration::from_millis(960),
            ],
            not_found: Duration::from_millis(150),
        };

        let signal = WakeSignal::new();
        let mut manager = ArtworkManager::with_test_config(
            None,
            1,
            2,
            16,
            backoff,
            fetcher,
        );
        manager.attach_waker(signal.waker());
        manager.settle_brand_icon_for_test();

        manager.request_urls([transient_url, not_found_url]);

        let both_failed = poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            let inner = m.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.failures.contains_key(transient_url)
                && inner.failures.contains_key(not_found_url)
                && inner.in_flight.is_empty()
        });
        assert!(both_failed, "initial failures did not record backoff");

        // Requests during backoff window must be skipped without re-enqueuing.
        assert!(manager.pixels(transient_url).is_none());
        assert!(manager.pixels(not_found_url).is_none());
        {
            let inner = manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(
                inner.in_flight.is_empty(),
                "pixels() must not enqueue during active backoff window"
            );
        }
        {
            let map = counts.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(map.get(transient_url).copied(), Some(1));
            assert_eq!(map.get(not_found_url).copied(), Some(1));
        }

        // Wait for both backoff windows to expire and retry via on-demand pixels().
        thread::sleep(Duration::from_millis(180));
        assert!(manager.pixels(transient_url).is_none());
        assert!(manager.pixels(not_found_url).is_none());

        let both_recovered = poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            m.images
                .get(transient_url)
                .is_some_and(|e| e.image.size().is_some())
                && m.images
                    .get(not_found_url)
                    .is_some_and(|e| e.image.size().is_some())
        });
        assert!(both_recovered, "URLs should retry and succeed after backoff");
        assert!(manager.pixels(transient_url).is_some());
        assert!(manager.pixels(not_found_url).is_some());
        {
            let inner = manager
                .queue
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(!inner.failures.contains_key(transient_url));
            assert!(!inner.failures.contains_key(not_found_url));
        }

        let map = counts.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(map.get(transient_url).copied(), Some(2));
        assert_eq!(map.get(not_found_url).copied(), Some(2));
    }

    #[test]
    fn bounded_lru_eviction_preserves_disk_cache_and_reloads_from_disk() {
        let dir = TempDir::new("lru-eviction");
        let url_a = "https://example.test/lru-a.png";
        let url_b = "https://example.test/lru-b.png";
        let url_c = "https://example.test/lru-c.png";
        let http_counts = Arc::new(Mutex::new(HashMap::<String, usize>::new()));

        let fetcher: FetchFn = {
            let http_counts = Arc::clone(&http_counts);
            Arc::new(move |url| {
                {
                    let mut map = http_counts.lock().unwrap_or_else(|e| e.into_inner());
                    *map.entry(url.to_string()).or_insert(0) += 1;
                }
                match url {
                    u if u == url_a => Ok(make_test_png(255, 0, 0)),
                    u if u == url_b => Ok(make_test_png(0, 255, 0)),
                    _ => Ok(make_test_png(0, 0, 255)),
                }
            })
        };

        let signal = WakeSignal::new();
        let mut manager = ArtworkManager::with_test_config(
            Some(dir.path.clone()),
            1,
            2,
            2,
            BackoffPolicy::default(),
            fetcher,
        );
        manager.attach_waker(signal.waker());
        manager.settle_brand_icon_for_test();

        manager.request_url(url_a);
        assert!(poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            m.images.get(url_a).is_some_and(|e| e.image.size().is_some())
        }));

        manager.request_url(url_b);
        assert!(poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            m.images.get(url_b).is_some_and(|e| e.image.size().is_some())
        }));

        // Touch url_a so url_b becomes least recently used.
        assert!(manager.pixels(url_a).is_some());

        manager.request_url(url_c);
        assert!(poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            m.images.get(url_c).is_some_and(|e| e.image.size().is_some())
        }));

        assert_eq!(manager.images.len(), 2);
        assert!(manager.images.contains_key(url_a));
        assert!(manager.images.contains_key(url_c));
        assert!(!manager.images.contains_key(url_b), "LRU entry url_b should be evicted");
        assert!(
            manager.cached_file_path(url_b).is_some(),
            "LRU eviction must keep .bin disk cache intact"
        );

        // Re-request evicted url_b via pixels() — must reload from disk without another HTTP call.
        assert!(manager.pixels(url_b).is_none());
        assert!(poll_until(&mut manager, &signal, Duration::from_secs(3), |m, _| {
            m.images.get(url_b).is_some_and(|e| e.image.size().is_some())
        }));
        assert!(manager.pixels(url_b).is_some());

        let map = http_counts.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            map.get(url_b).copied(),
            Some(1),
            "evicted cover should reload from disk without re-fetching over HTTP"
        );
    }

    #[test]
    fn frame_pinned_working_set_prevents_thrashing_and_evicts_after_view_switch() {
        let dir = TempDir::new("frame-pinned-working-set");
        let http_counts = Arc::new(Mutex::new(HashMap::<String, usize>::new()));

        let fetcher: FetchFn = {
            let http_counts = Arc::clone(&http_counts);
            Arc::new(move |url| {
                {
                    let mut map = http_counts.lock().unwrap_or_else(|e| e.into_inner());
                    *map.entry(url.to_string()).or_insert(0) += 1;
                }
                let seed = url
                    .bytes()
                    .fold(0u8, |acc, b| acc.wrapping_mul(31).wrapping_add(b));
                Ok(make_test_png(
                    seed,
                    seed.wrapping_add(73),
                    seed.wrapping_add(149),
                ))
            })
        };

        let signal = WakeSignal::new();
        let mut manager = ArtworkManager::with_test_config(
            Some(dir.path.clone()),
            1,
            2,
            4,
            BackoffPolicy::default(),
            fetcher,
        );
        manager.attach_waker(signal.waker());
        manager.settle_brand_icon_for_test();

        let view1_urls: Vec<String> = (0..8)
            .map(|i| format!("https://example.test/view1-cover-{i}.png"))
            .collect();

        // Simulate a large active view referencing 8 distinct URLs (> max_in_memory_images = 4).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen = signal.snapshot();
            manager.begin_render();
            let ready_count = view1_urls
                .iter()
                .filter(|u| manager.pixels(u).is_some())
                .count();
            manager.poll();
            if ready_count == view1_urls.len() && manager.decoding.is_empty() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for all 8 active-view covers to decode"
            );
            signal.wait_since(seen, remaining.min(Duration::from_millis(25)));
        }

        // Additional render/poll cycles must keep all 8 pinned without thrashing or reloading.
        for cycle in 0..5 {
            manager.begin_render();
            for url in &view1_urls {
                assert!(
                    manager.pixels(url).is_some(),
                    "pinned cover {url} missing on steady-state cycle {cycle}"
                );
            }
            assert!(
                !manager.poll(),
                "poll() must return false once working set is settled (cycle {cycle})"
            );
            assert_eq!(manager.images.len(), view1_urls.len());
        }

        {
            let map = http_counts.lock().unwrap_or_else(|e| e.into_inner());
            for url in &view1_urls {
                assert_eq!(
                    map.get(url).copied(),
                    Some(1),
                    "pinned cover {url} should be fetched exactly once"
                );
            }
        }

        // Switch to a new view referencing only 2 new URLs; old unreferenced covers must evict down to cap (4).
        let new_a = "https://example.test/view2-a.png";
        let new_b = "https://example.test/view2-b.png";

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen = signal.snapshot();
            manager.begin_render();
            let a_ready = manager.pixels(new_a).is_some();
            let b_ready = manager.pixels(new_b).is_some();
            manager.poll();
            if a_ready && b_ready && manager.decoding.is_empty() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for new-view covers to decode"
            );
            signal.wait_since(seen, remaining.min(Duration::from_millis(25)));
        }

        assert_eq!(
            manager.images.len(),
            4,
            "cache should evict back down to max_in_memory_images after view switch"
        );
        assert!(manager.images.contains_key(new_a));
        assert!(manager.images.contains_key(new_b));
        assert!(manager.pixels(new_a).is_some());
        assert!(manager.pixels(new_b).is_some());

        let evicted_old = view1_urls
            .iter()
            .filter(|url| !manager.images.contains_key(*url))
            .count();
        assert_eq!(
            evicted_old, 6,
            "6 of the 8 old unreferenced covers should be evicted cleanly"
        );
    }
}
