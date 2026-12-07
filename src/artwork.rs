use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

const WORKER_COUNT: usize = 4;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const PROCEDURAL_SIZE: u32 = 256;
const SIDEBAR_ICON_PROD: &[u8] = include_bytes!("../assets/SidebarIcon.png");
const SIDEBAR_ICON_DEV: &[u8] = include_bytes!("../assets/SidebarIconDev.png");

fn brand_icon_bytes(is_dev: bool) -> &'static [u8] {
    if is_dev {
        SIDEBAR_ICON_DEV
    } else {
        SIDEBAR_ICON_PROD
    }
}

struct FetchResult {
    url: String,
    bytes: Option<Vec<u8>>,
}

struct WakerSlot {
    waker: Option<rune::Waker>,
    missed: bool,
}

pub struct ArtworkManager {
    cache: rune::ImageCache,
    brand_icon: rune::Image,
    cache_dir: Option<PathBuf>,
    waker_slot: Arc<Mutex<WakerSlot>>,
    images: HashMap<String, rune::Image>,
    procedural: HashMap<String, rune::Pixels>,
    in_flight: HashSet<String>,
    failed: HashSet<String>,
    job_tx: mpsc::Sender<String>,
    result_rx: mpsc::Receiver<FetchResult>,
}

impl Default for ArtworkManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ArtworkManager {
    pub fn new() -> Self {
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
        let (job_tx, job_rx) = mpsc::channel::<String>();
        let (result_tx, result_rx) = mpsc::channel::<FetchResult>();
        let shared_rx = Arc::new(Mutex::new(job_rx));

        let cache_dir = disk_cache_dir();
        if let Some(ref dir) = cache_dir {
            let _ = fs::create_dir_all(dir);
        }

        let client = reqwest::blocking::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());

        for idx in 0..WORKER_COUNT {
            let rx = Arc::clone(&shared_rx);
            let tx = result_tx.clone();
            let worker_client = client.clone();
            let worker_dir = cache_dir.clone();
            let worker_waker = Arc::clone(&forward_waker);

            let _ = thread::Builder::new()
                .name(format!("artwork-worker-{idx}"))
                .spawn(move || {
                    worker_loop(rx, tx, worker_client, worker_dir, worker_waker);
                });
        }

        Self {
            cache,
            brand_icon,
            cache_dir,
            waker_slot,
            images: HashMap::new(),
            procedural: HashMap::new(),
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            job_tx,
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

    /// Queue a batch of thumbnail URLs to fetch in background (no-op if cached, failed, or in-flight).
    pub fn request_urls<I, S>(&mut self, urls: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for url in urls {
            self.request_url(url.as_ref());
        }
    }

    /// Queue a single URL to fetch in background.
    pub fn request_url(&mut self, url: &str) {
        if url.is_empty()
            || self.procedural.contains_key(url)
            || self.images.contains_key(url)
            || self.in_flight.contains(url)
            || self.failed.contains(url)
        {
            return;
        }
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return;
        }

        let owned = url.to_string();
        if self.job_tx.send(owned.clone()).is_ok() {
            self.in_flight.insert(owned);
        }
    }

    /// Drain newly fetched image bytes from background workers into Rune's ImageCache.
    /// Returns true if any new image was inserted.
    pub fn poll(&mut self) -> bool {
        let mut inserted = false;
        while let Ok(result) = self.result_rx.try_recv() {
            self.in_flight.remove(&result.url);
            match result.bytes {
                Some(bytes) if !bytes.is_empty() => {
                    let image = self.cache.load(bytes);
                    self.images.insert(result.url, image);
                    inserted = true;
                }
                _ => {
                    self.failed.insert(result.url);
                }
            }
        }
        inserted
    }

    /// Immutable lookup for view rendering. Returns Some(&Pixels) once the image is ready or registered.
    pub fn pixels(&self, url: &str) -> Option<&rune::Pixels> {
        if let Some(pixels) = self.procedural.get(url) {
            return Some(pixels);
        }
        self.images
            .get(url)
            .filter(|img| img.size().is_some())
            .map(|img| img.pixels())
    }

    pub fn brand_icon_pixels(&self) -> Option<&rune::Pixels> {
        self.brand_icon
            .size()
            .is_some()
            .then(|| self.brand_icon.pixels())
    }

    /// Return the on-disk cached artwork path for `url` if already downloaded and valid.
    pub fn cached_file_path(&self, url: &str) -> Option<PathBuf> {
        if url.is_empty() || (!url.starts_with("http://") && !url.starts_with("https://")) {
            return None;
        }
        let path = self
            .cache_dir
            .as_ref()?
            .join(format!("{:016x}.bin", fnv1a_64(url.as_bytes())));
        fs::metadata(&path)
            .is_ok_and(|m| m.is_file() && m.len() >= 16)
            .then_some(path)
    }

    /// Synchronously generate and insert a high-craft procedural 256x256 album cover RGBA buffer
    /// under `key` (used for deterministic offline/headless showcase scenes and placeholders).
    pub fn insert_procedural_cover(&mut self, key: &str, seed: usize) {
        let rgba = render_procedural_cover(PROCEDURAL_SIZE, seed);
        let pixels = rune::Pixels::new();
        pixels.set(PROCEDURAL_SIZE, PROCEDURAL_SIZE, rgba);
        self.procedural.insert(key.to_string(), pixels);
    }
}

fn worker_loop(
    rx: Arc<Mutex<mpsc::Receiver<String>>>,
    tx: mpsc::Sender<FetchResult>,
    client: reqwest::blocking::Client,
    cache_dir: Option<PathBuf>,
    waker: rune::Waker,
) {
    loop {
        let url = {
            let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
            match guard.recv() {
                Ok(url) => url,
                Err(_) => break,
            }
        };

        let bytes = load_or_fetch(&url, &client, cache_dir.as_deref());
        let send_res = tx.send(FetchResult { url, bytes });
        if send_res.is_err() {
            break;
        }
        waker();
    }
}

fn load_or_fetch(
    url: &str,
    client: &reqwest::blocking::Client,
    cache_dir: Option<&Path>,
) -> Option<Vec<u8>> {
    let cache_path = cache_dir.map(|dir| dir.join(format!("{:016x}.bin", fnv1a_64(url.as_bytes()))));

    if let Some(ref path) = cache_path
        && let Ok(bytes) = fs::read(path)
        && bytes.len() >= 16
        && bytes.len() <= MAX_IMAGE_BYTES
    {
        return Some(bytes);
    }

    let response = client.get(url).send().ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = response.bytes().ok()?.to_vec();
    if bytes.len() < 16 || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }

    if let Some(ref path) = cache_path {
        write_cache_atomic(path, &bytes);
    }

    Some(bytes)
}

fn write_cache_atomic(path: &Path, bytes: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = fs::create_dir_all(parent);
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, path).is_err() {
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
    use super::brand_icon_bytes;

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
}
