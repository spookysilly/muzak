use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use rune::tok::{motion, radius, space, type_};
use rune::{Anim, Color, ColorScheme, Curve, Easing, El, TextStyle, el, row};
use rune_kit::{DialogMetrics, Kit, StateColors};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

// MIT-licensed OpenCode Rune themes (see `assets/OPENCODE_LICENSE`).
const THEMES_JSON: &str = include_str!("../assets/themes.json");

pub const DEFAULT_THEME_ID: &str = "oc-2";

/// Strong ease-out cubic bezier (`cubic-bezier(0.23, 1, 0.32, 1)`).
pub const STRONG_EASE_OUT: Easing = Easing::cubic(0.23, 1.0, 0.32, 1.0);

/// Asymmetric fast pointer-down curve (90ms strong ease-out, proportional mid-flight reversal).
pub const PRESS_DOWN: Anim = Curve::tween_proportional(0.09, STRONG_EASE_OUT);

/// Crisp spring-free release curve (150ms strong ease-out, proportional mid-flight reversal).
pub const PRESS_UP: Anim = Curve::tween_proportional(0.15, STRONG_EASE_OUT);

/// Hover fade-out curve (instant enter, 100ms strong ease-out exit).
pub const HOVER_EXIT: Anim = Curve::tween_proportional(0.10, STRONG_EASE_OUT);

/// Standardized press scale for buttons, icon buttons, and chips.
pub const PRESS_SCALE_CONTROL: f32 = 0.97;

/// Standardized press scale for full-width rows and cards.
pub const PRESS_SCALE_ROW: f32 = 0.99;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::Dark, Self::Light, Self::System];

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::System => "System",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Dark => 0,
            Self::Light => 1,
            Self::System => 2,
        }
    }

    pub fn from_index(idx: usize) -> Option<Self> {
        Self::ALL.get(idx).copied()
    }

    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Self::Dark => true,
            Self::Light => false,
            Self::System => system_dark,
        }
    }

    pub fn color_scheme(self) -> ColorScheme {
        match self {
            Self::Dark => ColorScheme::Dark,
            Self::Light => ColorScheme::Light,
            Self::System => ColorScheme::System,
        }
    }
}

#[derive(Debug)]
pub struct ThemeInfo {
    pub id: String,
    pub name: String,
    json: &'static str,
    tokens: OnceLock<[Map<String, Value>; 2]>,
}

impl ThemeInfo {
    fn token(&self, dark: bool, key: &str) -> Option<&str> {
        self.tokens()[usize::from(dark)]
            .get(key)
            .and_then(Value::as_str)
    }

    fn tokens(&self) -> &[Map<String, Value>; 2] {
        self.tokens.get_or_init(|| {
            if self.json.is_empty() {
                return Default::default();
            }
            let value: Value = serde_json::from_str(self.json)
                .unwrap_or_else(|err| panic!("themes.json: {}: {err}", self.id));
            ["light", "dark"].map(|mode| value[mode].as_object().cloned().unwrap_or_default())
        })
    }
}

#[derive(Deserialize)]
struct ThemeHead {
    id: String,
    name: String,
}

pub fn all_themes() -> &'static [ThemeInfo] {
    static ALL: OnceLock<Vec<ThemeInfo>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut rest = THEMES_JSON
            .trim_start()
            .strip_prefix('[')
            .unwrap_or_else(|| panic!("themes.json: expected JSON array"));
        let mut parsed: Vec<(ThemeHead, &'static str)> = Vec::new();
        loop {
            rest = rest.trim_start().trim_start_matches(',').trim_start();
            if rest.is_empty() || rest.starts_with(']') {
                break;
            }
            let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<ThemeHead>();
            let head = match stream.next() {
                Some(Ok(head)) => head,
                Some(Err(err)) => panic!("themes.json: {err}"),
                None => break,
            };
            let (json, after) = rest.split_at(stream.byte_offset());
            parsed.push((head, json));
            rest = after;
        }

        let default_json = parsed
            .iter()
            .find(|(head, _)| head.id == DEFAULT_THEME_ID)
            .map_or("", |(_, json)| *json);

        let mut themes = Vec::with_capacity(parsed.len().max(1));
        themes.push(ThemeInfo {
            id: DEFAULT_THEME_ID.to_string(),
            name: "OpenCode".to_string(),
            json: default_json,
            tokens: OnceLock::new(),
        });
        for (head, json) in parsed {
            if head.id != DEFAULT_THEME_ID {
                themes.push(ThemeInfo {
                    id: head.id,
                    name: head.name,
                    json,
                    tokens: OnceLock::new(),
                });
            }
        }
        themes
    })
}

pub fn find_theme(id: &str) -> Option<&'static ThemeInfo> {
    let needle = id.trim();
    all_themes()
        .iter()
        .find(|theme| theme.id.eq_ignore_ascii_case(needle))
}

pub fn normalize_theme_id(id: &str) -> &'static str {
    find_theme(id)
        .map(|theme| theme.id.as_str())
        .unwrap_or(DEFAULT_THEME_ID)
}

pub fn theme_name(id: &str) -> &'static str {
    find_theme(id)
        .map(|theme| theme.name.as_str())
        .unwrap_or("OpenCode")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ThemeSwatch {
    pub sidebar: Color,
    pub stage: Color,
    pub surface: Color,
    pub primary: Color,
    pub accent: Color,
}

fn rgb(hex: u32) -> Color {
    Color {
        r: rune::color::srgb_decode(((hex >> 16) & 0xff) as f32 / 255.0),
        g: rune::color::srgb_decode(((hex >> 8) & 0xff) as f32 / 255.0),
        b: rune::color::srgb_decode((hex & 0xff) as f32 / 255.0),
        a: 1.0,
    }
}

const fn band(sidebar: u32, stage: u32, surface: u32, primary: u32, accent: u32) -> [u32; 5] {
    [sidebar, stage, surface, primary, accent]
}

fn swatch_from_hex(b: [u32; 5]) -> ThemeSwatch {
    ThemeSwatch {
        sidebar: rgb(b[0]),
        stage: rgb(b[1]),
        surface: rgb(b[2]),
        primary: rgb(b[3]),
        accent: rgb(b[4]),
    }
}

// Precomputed 5-band swatches `(id, dark, light)` from OpenCode Rune.
const BUNDLED_SWATCHES: &[(&str, [u32; 5], [u32; 5])] = &[
    ("alabaster", band(0x0e1415, 0x1b2122, 0x262d2e, 0x71ade7, 0xcc8bc9), band(0xe7e7e7, 0xf7f7f7, 0xdfdfdf, 0x325cc0, 0x7a3e9d)),
    ("amoled", band(0x000000, 0x0e0e0e, 0x191919, 0xb388ff, 0xff4081), band(0xe0e0e0, 0xf0f0f0, 0xd8d8d8, 0x6200ff, 0xff0080)),
    ("aura", band(0x15141b, 0x222129, 0x2e2d35, 0xa277ff, 0xff6767), band(0xe6dff2, 0xf5f0ff, 0xded8ea, 0x996df5, 0xd94f4f)),
    ("ayu", band(0x0f1419, 0x1c2127, 0x272d32, 0x3fb7e3, 0xf2856f), band(0xeeeae3, 0xfdfaf4, 0xe6e2da, 0x3797b7, 0xdb6b60)),
    ("carbonfox", band(0x39393a, 0x404041, 0x464647, 0x33b1ff, 0xff8389), band(0xe4e4e4, 0xf4f4f4, 0xdcdcdc, 0x0072c3, 0xda1e28)),
    ("catppuccin", band(0x1e1e2e, 0x2a2a3b, 0x333445, 0xb4befe, 0xf38ba8), band(0xdfe1e6, 0xeff1f5, 0xd7d9de, 0x697cf1, 0xd20f39)),
    ("catppuccin-frappe", band(0x303446, 0x383c4e, 0x3e4255, 0x8caaee, 0xf4b8e4), band(0xdfe1e6, 0xeff1f5, 0xd7d9de, 0x697cf1, 0xd20f39)),
    ("catppuccin-macchiato", band(0x24273a, 0x2e3145, 0x363a4e, 0x8aadf4, 0xf5bde6), band(0xdfe1e6, 0xeff1f5, 0xd7d9de, 0x697cf1, 0xd20f39)),
    ("cobalt2", band(0x193549, 0x223e52, 0x29455a, 0x268af4, 0x2affdf), band(0xeaf0f5, 0xffffff, 0xe1e8ee, 0x0066cc, 0x1a9eb0)),
    ("cursor", band(0x181818, 0x252525, 0x303030, 0x88c0d0, 0x81a1c1), band(0xececec, 0xfcfcfc, 0xe4e4e4, 0x69949f, 0x3c7cab)),
    ("cyberdream", band(0x16181a, 0x232527, 0x2e3033, 0x5ea1ff, 0xbd5eff), band(0xeeeff0, 0xffffff, 0xe6e7e8, 0x0057d1, 0xa018ff)),
    ("dracula", band(0x1d1e28, 0x292a34, 0x33343f, 0xbd93f9, 0xff79c6), band(0xe8e8e1, 0xf8f8f2, 0xe0e0d9, 0x7c6bf5, 0xd16090)),
    ("dune", band(0x1b1811, 0x28251e, 0x333029, 0xe6b450, 0xe8835c), band(0xe8dbbc, 0xf6ebd2, 0xe1d3b3, 0x825600, 0x963919)),
    ("eink", band(0x171716, 0x242423, 0x30302f, 0xa8a8ad, 0xc2c2c7), band(0xdcd9d1, 0xebe9e2, 0xd4d1c9, 0x3b3b3e, 0x4d4d52)),
    ("espresso", band(0x1e1612, 0x2c231f, 0x372e2a, 0xe09052, 0xd98ca3), band(0xe4d4bf, 0xf1e4d3, 0xdcccb7, 0x964b18, 0x7a354e)),
    ("everforest", band(0x2d353b, 0x353d43, 0x3c444a, 0xa7c080, 0xd699b6), band(0xefe6cf, 0xfdf6e3, 0xe7dec6, 0x819214, 0xd45fb0)),
    ("flexoki", band(0x100f0e, 0x1d1c1b, 0x282726, 0xda702c, 0x8b7ec8), band(0xf0ecdd, 0xfffcf0, 0xe8e4d5, 0x205ea6, 0xbc5215)),
    ("github", band(0x0d1117, 0x1a1e25, 0x252930, 0x58a6ff, 0x39c5cf), band(0xedeff2, 0xffffff, 0xe5e7ea, 0x0969da, 0x1b7c83)),
    ("gruvbox", band(0x2a2824, 0x34322e, 0x3d3b36, 0xfabd2f, 0xfb4934), band(0xeee1ad, 0xfbf1c7, 0xe6d9a4, 0xb57614, 0x9d0006)),
    ("kanagawa", band(0x1f1f28, 0x2b2b34, 0x35353e, 0x7e9cd8, 0xd27e99), band(0xe4d9cb, 0xf2e9de, 0xdcd1c3, 0x2d4f67, 0xba6984)),
    ("lucent-orng", band(0x2a1a15, 0x372621, 0x41302b, 0xec5b2b, 0xfff7f1), band(0xf1e5de, 0xfff5f0, 0xe9ddd6, 0xec5b2b, 0xc94d24)),
    ("material", band(0x263238, 0x2f3b41, 0x364249, 0x82aaff, 0x89ddff), band(0xe6ebed, 0xf7fbfd, 0xdee3e6, 0x6182b8, 0x1f9ba4)),
    ("matrix", band(0x0a0e0a, 0x171b17, 0x212621, 0x2eff6a, 0xc770ff), band(0xdde4d9, 0xeef3ea, 0xd6dcd0, 0x229a3f, 0xb65eec)),
    ("mercury", band(0x171721, 0x24242f, 0x2f2f3a, 0x8da4f5, 0x77becf), band(0xeeeef4, 0xffffff, 0xe6e6ec, 0x5266eb, 0x778cdb)),
    ("modus", band(0x000000, 0x0e0e0e, 0x191919, 0x2fafff, 0xb6a0ff), band(0xefefef, 0xffffff, 0xe7e7e7, 0x0031a9, 0x531ab6)),
    ("monokai", band(0x272822, 0x31332c, 0x3a3b35, 0xa6e22e, 0xf92672), band(0xeee8d9, 0xfdf8ec, 0xe6e0d1, 0x5e8b00, 0xd91c5c)),
    ("nightowl", band(0x011627, 0x0c2436, 0x183042, 0x82aaff, 0xf78c6c), band(0xe0dfe7, 0xefeff5, 0xd8d8df, 0x4876d6, 0xaa0982)),
    ("nord", band(0x2e3440, 0x363c48, 0x3d434f, 0x88c0d0, 0xd57780), band(0xdcdfe5, 0xeceff4, 0xd4d7de, 0x5e81ac, 0xbf616a)),
    ("oc-2", band(0x161616, 0x242424, 0x2e2e2e, 0xe4e5e9, 0x3b5cf6), band(0xf2f2f2, 0xffffff, 0xeeeeee, 0x034cff, 0x171717)),
    ("one-dark", band(0x282c34, 0x32363e, 0x393e46, 0x61afef, 0x56b6c2), band(0xe9eaed, 0xf9fafd, 0xe1e2e5, 0x4078f2, 0x0184bc)),
    ("onedarkpro", band(0x1e222a, 0x292d36, 0x333740, 0x61afef, 0xe06c75), band(0xe4e6eb, 0xf4f6fa, 0xdcdee3, 0x4d85f9, 0xd85462)),
    ("orng", band(0x0a0a0a, 0x171717, 0x212121, 0xec5b2b, 0xfff7f1), band(0xefefef, 0xffffff, 0xe7e7e7, 0xec5b2b, 0xc94d24)),
    ("osaka-jade", band(0x111c18, 0x1e2925, 0x283430, 0x2dd5b7, 0x549e6a), band(0xe7e5c8, 0xf6f5dd, 0xdfdebf, 0x239881, 0x3d7a52)),
    ("oxocarbon", band(0x161617, 0x232324, 0x2f2f30, 0x33b1ff, 0xbe95ff), band(0xefefef, 0xffffff, 0xe7e7e7, 0x0f62fe, 0x673ab7)),
    ("palenight", band(0x292d3e, 0x323648, 0x3a3e50, 0x82aaff, 0x89ddff), band(0xe8eaf1, 0xf8faff, 0xe0e2e9, 0x4976eb, 0x139aad)),
    ("poimandres", band(0x1b1e28, 0x272a35, 0x31343f, 0x5de4c7, 0xadd7ff), band(0xd7e0ed, 0xe8f0fa, 0xcfd9e5, 0x1a6fb5, 0xa83b72)),
    ("rosepine", band(0x191724, 0x262432, 0x312f3d, 0xebbcba, 0x9ccfd8), band(0xebe4db, 0xfaf4ed, 0xe3dcd3, 0xb4637a, 0x286983)),
    ("sakura", band(0x24141f, 0x32212c, 0x3d2b37, 0xf26cb2, 0xd58cff), band(0xf0d7e1, 0xfde8f0, 0xe9cfd9, 0xc22575, 0x8f2d8c)),
    ("shadesofpurple", band(0x1a102b, 0x271e3a, 0x332946, 0xc792ff, 0xff7ac6), band(0xe9daf2, 0xf7ebff, 0xe1d2eb, 0x7a5af8, 0xdc4ab5)),
    ("solarized", band(0x002b36, 0x0d3641, 0x173f4b, 0x7177ca, 0xdd418a), band(0xefe6cf, 0xfdf6e3, 0xe7dec6, 0x268bd2, 0xd33682)),
    ("synthwave84", band(0x262335, 0x312e40, 0x3a374a, 0x36f9f6, 0xb084eb), band(0xeae9f0, 0xfaf9ff, 0xe2e1e9, 0x2099ac, 0x9c27b0)),
    ("tokyonight", band(0x1a1b26, 0x262733, 0x31323e, 0x7aa2f7, 0xff9e64), band(0xd1d2d8, 0xe1e2e7, 0xc9cbd1, 0x2b7ae6, 0xb15c00)),
    ("vercel", band(0x000000, 0x0e0e0e, 0x191919, 0x0070f3, 0x8e4ec6), band(0xefefef, 0xffffff, 0xe7e7e7, 0x0070f3, 0x8e4ec6)),
    ("vesper", band(0x101010, 0x1d1d1d, 0x282828, 0xffc799, 0xff8080), band(0xe4e4e4, 0xf4f4f4, 0xdcdcdc, 0x9c5319, 0xb32424)),
    ("vscode", band(0x1f1f1f, 0x2b2b2b, 0x353535, 0x047ad6, 0xc586c0), band(0xefefef, 0xffffff, 0xe7e7e7, 0x005fb8, 0xaf00db)),
    ("witchhazel", band(0x282236, 0x332d41, 0x3c364b, 0xceb1ff, 0xffb8d1), band(0xe3d5ef, 0xf1e6fb, 0xdbcde7, 0x732bc4, 0xad1f73)),
    ("zenburn", band(0x3d3d3a, 0x444441, 0x4a4a47, 0xcc9393, 0x7f9f7f), band(0xefefdc, 0xffffef, 0xe7e7d3, 0x9c4f4f, 0x476b47)),
];

pub fn swatch_for(theme_id: &str, dark: bool) -> ThemeSwatch {
    let canonical = normalize_theme_id(theme_id);
    if canonical == DEFAULT_THEME_ID {
        let mut swatch = swatch_from_hex(if dark {
            band(0x161616, 0x242424, 0x2e2e2e, 0xe4e5e9, 0xfc533a)
        } else {
            band(0xf2f2f2, 0xffffff, 0xeeeeee, 0x171717, 0xfc533a)
        });
        swatch.accent = rune_theme_opencode::brand(dark);
        return swatch;
    }
    if let Some((_, d, l)) = BUNDLED_SWATCHES.iter().find(|(id, _, _)| *id == canonical) {
        return swatch_from_hex(if dark { *d } else { *l });
    }
    let fallback = rune_theme_opencode::kit(dark);
    if let Some(info) = find_theme(canonical) {
        let tok = |key: &str| info.token(dark, key).and_then(parse_token_color);
        let sidebar = tok(if dark {
            "background-bg-base"
        } else {
            "background-bg-deep"
        })
        .unwrap_or(fallback.c.bg_base);
        let stage = tok(if dark {
            "background-bg-layer-01"
        } else {
            "background-bg-base"
        })
        .unwrap_or(fallback.c.layer_01);
        let surface = tok("background-bg-layer-02").unwrap_or(fallback.c.layer_02);
        let accent = tok("background-bg-accent").unwrap_or(fallback.c.bg_accent);
        let primary = tok("text-text-base").unwrap_or(accent);
        return ThemeSwatch {
            sidebar,
            stage,
            surface,
            primary,
            accent,
        };
    }
    ThemeSwatch {
        sidebar: fallback.c.bg_base,
        stage: fallback.c.layer_01,
        surface: fallback.c.layer_02,
        primary: fallback.c.text_base,
        accent: fallback.c.bg_accent,
    }
}

pub fn swatch_view(k: &Kit, swatch: ThemeSwatch, width: f32, height: f32) -> El {
    let r = if height >= 16.0 { 4.0 } else { 3.0 };
    let outer_border = if k.dark {
        k.c.border_base
    } else {
        k.c.border_strong
    };
    let inner_divider = if k.dark {
        k.c.border_muted
    } else {
        k.c.border_base
    };
    row()
        .size(width, height)
        .radius(r)
        .border(1.0, outer_border)
        .border_layout()
        .clip_rounded(r)
        .child(
            el().w((width * 0.22).round())
                .h_full()
                .fill(swatch.sidebar)
                .border_sides([0.0, 1.0, 0.0, 0.0], inner_divider),
        )
        .child(el().grow(1.0).h_full().fill(swatch.stage))
        .child(
            el().w((width * 0.13).round().max(4.0))
                .h_full()
                .fill(swatch.surface),
        )
        .child(
            el().w((width * 0.13).round().max(3.5))
                .h_full()
                .fill(swatch.primary),
        )
        .child(
            el().w((width * 0.11).round().max(3.0))
                .h_full()
                .fill(swatch.accent),
        )
}

fn parse_token_color(raw: &str) -> Option<Color> {
    if let Some(pct) = raw.strip_prefix("alpha-light-") {
        let n: f32 = pct.parse().ok()?;
        return Some(Color::WHITE.alpha((n / 100.0).clamp(0.0, 1.0)));
    }
    if let Some(pct) = raw.strip_prefix("alpha-dark-") {
        let n: f32 = pct.parse().ok()?;
        return Some(Color::BLACK.alpha((n / 100.0).clamp(0.0, 1.0)));
    }
    rune::color::hex(raw)
}

fn build_kit(canonical_id: &'static str, dark: bool) -> Kit {
    let mut k = rune_theme_opencode::kit(dark).clone();

    if canonical_id == DEFAULT_THEME_ID {
        let brand = rune_theme_opencode::brand(dark);
        k.c.bg_accent = brand;
        k.c.text_accent = brand;
        k.c.icon_accent = brand;
        k.c.border_focus = rune_theme_opencode::ember(dark, 8);
    } else if let Some(info) = find_theme(canonical_id) {
        let raw_tok = |name: &str| info.token(dark, name).and_then(parse_token_color);
        let bg_base = raw_tok("background-bg-base").unwrap_or(k.c.bg_base);
        let solve = |c: Color| rune::theme::for_blend(c, bg_base);
        let tok = |name: &str| raw_tok(name).map(solve);

        k.c.bg_base = bg_base;
        k.c.bg_deep = tok("background-bg-deep").unwrap_or(k.c.bg_deep);
        k.c.page = k.c.bg_deep;
        k.c.layer_01 = tok("background-bg-layer-01").unwrap_or(k.c.layer_01);
        k.c.layer_02 = tok("background-bg-layer-02").unwrap_or(k.c.layer_02);
        k.c.layer_03 = tok("background-bg-layer-03").unwrap_or(k.c.layer_03);
        k.c.layer_04 = tok("background-bg-layer-04").unwrap_or(k.c.layer_04);

        k.c.bg_inverse = tok("background-bg-inverse").unwrap_or(k.c.bg_inverse);
        k.c.bg_contrast = tok("background-bg-contrast").unwrap_or(k.c.bg_contrast);
        k.c.bg_button_neutral = tok("background-bg-button-neutral").unwrap_or(k.c.bg_button_neutral);
        k.c.bg_icon_button_contrast =
            tok("background-bg-icon-button-contrast").unwrap_or(k.c.bg_icon_button_contrast);
        k.c.bg_accent = tok("background-bg-accent").unwrap_or(k.c.bg_accent);

        k.c.text_base = tok("text-text-base").unwrap_or(k.c.text_base);
        k.c.text_muted = tok("text-text-muted").unwrap_or(k.c.text_muted);
        k.c.text_faint = tok("text-text-faint").unwrap_or(k.c.text_faint);
        k.c.text_inverse = tok("text-text-inverse").unwrap_or(k.c.text_inverse);
        k.c.text_contrast = tok("text-text-contrast").unwrap_or(k.c.text_contrast);
        k.c.text_accent = tok("text-text-accent").unwrap_or(k.c.text_accent);

        k.c.icon_base = tok("icon-icon-base").unwrap_or(k.c.icon_base);
        k.c.icon_muted = tok("icon-icon-muted").unwrap_or(k.c.icon_muted);
        k.c.icon_faint = tok("icon-icon-faint").unwrap_or(k.c.icon_faint);
        k.c.icon_inverse = tok("icon-icon-inverse").unwrap_or(k.c.icon_inverse);
        k.c.icon_contrast = tok("icon-icon-contrast").unwrap_or(k.c.icon_contrast);
        k.c.icon_accent = tok("icon-icon-accent").unwrap_or(k.c.icon_accent);

        k.c.submit_fg = if dark {
            k.c.text_inverse
        } else {
            k.c.text_contrast
        };
        k.c.submit_icon = if dark {
            k.c.icon_inverse
        } else {
            k.c.text_contrast
        };

        k.c.border_muted = tok("border-border-muted").unwrap_or(k.c.border_muted);
        k.c.border_base = tok("border-border-base").unwrap_or(k.c.border_base);
        k.c.border_strong = tok("border-border-strong").unwrap_or(k.c.border_strong);
        k.c.border_focus = tok("border-border-focus").unwrap_or(k.c.border_focus);

        k.c.hover = tok("overlay-simple-overlay-hover").unwrap_or(k.c.hover);
        k.c.pressed = tok("overlay-simple-overlay-pressed").unwrap_or(k.c.pressed);
        k.c.scrim = tok("overlay-simple-overlay-scrim").unwrap_or(k.c.scrim);

        // Straight-alpha overlays drawn over contrasting button/pill fills rather than `bg_base`.
        k.c.contrast_hover =
            raw_tok("overlay-simple-overlay-contrast-hover").unwrap_or(k.c.contrast_hover);
        k.c.contrast_pressed =
            raw_tok("overlay-simple-overlay-contrast-pressed").unwrap_or(k.c.contrast_pressed);
        k.c.submit_hover = if dark {
            Color::BLACK.alpha(0.08)
        } else {
            k.c.contrast_hover
        };

        // Light themes keep the bright neutral knob from `rune_theme_opencode` for contrast on
        // light switch tracks (`layer_04`) and sliders; dark themes tint with `grey-300`.
        if dark && let Some(knob) = raw_tok("grey-300") {
            k.c.knob = knob;
            k.c.knob_on = knob;
        }

        let state_colors = |name: &str, fallback: StateColors| -> StateColors {
            let bg = tok(&format!("state-bg-{name}")).unwrap_or(fallback.bg);
            let fg = tok(&format!("state-fg-{name}")).unwrap_or(fallback.fg);
            let border = tok(&format!("state-border-{name}")).unwrap_or(fallback.border);
            StateColors {
                bg,
                fg,
                border,
                icon: fg,
            }
        };
        k.c.success = state_colors("success", k.c.success);
        k.c.warning = state_colors("warning", k.c.warning);
        k.c.danger = state_colors("danger", k.c.danger);
        k.c.info = state_colors("info", k.c.info);

        k.c.surface_base = k.c.layer_01;
        k.c.surface_weak = k.c.bg_deep;
        k.c.surface_hover = k.c.hover;
        k.c.surface_raised = tok("surface-raised-stronger-non-alpha").unwrap_or(k.c.layer_02);
        k.c.surface_raised_base = k.c.layer_01;
        k.c.surface_raised_hover = tok("surface-raised-base-hover").unwrap_or(k.c.layer_02);
        k.c.surface_float = k.c.bg_inverse;
        k.c.border_weak = k.c.border_muted;
        k.c.border_hover = k.c.border_strong;
        k.c.border_active = k.c.border_focus;
        k.c.border_disabled = k.c.border_muted;
        k.c.text_strong = tok("text-strong").unwrap_or(k.c.text_base);
        k.c.text_weak = tok("text-weak").unwrap_or(k.c.text_muted);
        k.c.text_invert_strong = k.c.text_inverse;
        k.c.icon_weaker = k.c.icon_faint;
        k.c.std_border = k.c.border_base;
        k.c.std_icon = tok("icon-base").unwrap_or(k.c.icon_muted);
        k.c.std_icon_invert = k.c.icon_inverse;
        k.c.std_icon_strong = k.c.icon_base;
        k.c.std_text = tok("text-base").unwrap_or(k.c.text_base);

        k.blend_over = Some(bg_base);
    }

    // In Light mode, ensure the outer L-frame (`bg_deep`) sits visibly below the borderless
    // rounded workspace stage (`bg_base`). For example, `oc-2` Light defaults to `#fafafa`
    // against `#ffffff` (only 5/255 delta), which is too faint without a stroke.
    if !dark && max_srgb_channel_delta(k.c.bg_base, k.c.bg_deep) < 10.0 / 255.0 {
        let mut deep = if k.c.layer_02.a >= 0.99 {
            k.c.bg_deep.mix(k.c.layer_02, 0.75)
        } else {
            k.c.bg_base.mix(Color::BLACK, 0.085)
        };
        if max_srgb_channel_delta(k.c.bg_base, deep) < 10.0 / 255.0 {
            deep = k.c.bg_base.mix(Color::BLACK, 0.095);
        }
        k.c.bg_deep = Color { a: 1.0, ..deep };
    }

    k.motion.control = motion::SNAPPY;
    k.motion = k
        .motion
        .hover_motion(Anim::INSTANT, HOVER_EXIT)
        .press_motion(PRESS_DOWN, PRESS_UP);
    k.metrics.dialog = Some(DialogMetrics {
        radius: radius::LG,
        padding: 20.0,
        title: Some(ty::SECTION),
    });
    k
}

fn max_srgb_channel_delta(a: Color, b: Color) -> f32 {
    let enc = rune::color::srgb_encode;
    let dr = (enc(a.r) - enc(b.r)).abs();
    let dg = (enc(a.g) - enc(b.g)).abs();
    let db = (enc(a.b) - enc(b.b)).abs();
    dr.max(dg).max(db)
}

/// Paint an elevation the way the OpenCode (Rune) app's surfaces resolve: the kit's layers with
/// the drop shadows painted over the ring and catchlight rather than under them.
///
/// At our pinned Rune revision `Kit::elevate` stacks the layers the other way round, so the
/// 0.5pt white ring stays at full strength along the bottom edge (a visible light line, +20 over
/// the stage, where OpenCode's is +6) and over busy content reads as a bright outline. With the
/// drops on top, the bottom ring sinks into its own shadow and the side rim settles, while the
/// top keeps its catchlight, matching OpenCode's measured edges.
pub fn elevate(k: &Kit, mut e: El, layers: &[rune::Shadow]) -> El {
    let resolved: Vec<rune::Shadow> = k.shadow_layers(layers).collect();
    for s in resolved.into_iter().rev() {
        e = e.box_shadow(s);
    }
    e
}

/// Surface fill for the borderless inset rounded workspace stage ("shelf").
///
/// Uses `k.c.bg_base` normally, and lifts subtly toward `k.c.layer_01` on pure-black dark themes
/// (`amoled`, `modus`, `vercel`) where `bg_base == bg_deep` so the shelf still reads cleanly
/// without any border stroke.
pub fn stage_fill(k: &Kit) -> Color {
    if k.dark && max_srgb_channel_delta(k.c.bg_base, k.c.bg_deep) < 4.0 / 255.0 {
        let lifted = k.c.bg_deep.mix(k.c.layer_01, 0.75);
        Color { a: 1.0, ..lifted }
    } else {
        k.c.bg_base
    }
}

/// Surface fill for Layer 2 instruments floating inside the stage (the player capsule).
///
/// Dark: one visible step above [`stage_fill`] (toward `layer_02`). Light: stays near-white
/// like the stage and relies on `k.elevation.floating` (OpenCode's floating recipe) for lift.
pub fn floating_fill(k: &Kit) -> Color {
    let stage = stage_fill(k);
    if k.dark {
        let mut lifted = stage.mix(k.c.layer_02, 0.6);
        if max_srgb_channel_delta(stage, lifted) < 10.0 / 255.0 {
            lifted = stage.mix(Color::WHITE, 0.07);
        }
        Color { a: 1.0, ..lifted }
    } else {
        let lifted = stage.mix(Color::WHITE, 0.6);
        Color { a: 1.0, ..lifted }
    }
}

type KitCacheKey = (&'static str, bool, bool);
type KitCache = Mutex<HashMap<KitCacheKey, &'static Kit>>;

pub fn kit_for(theme_id: &str, dark: bool) -> &'static Kit {
    static KITS: OnceLock<KitCache> = OnceLock::new();
    let canonical_id = normalize_theme_id(theme_id);
    let srgb = rune::theme::blends_srgb();
    let cache = KITS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|err| err.into_inner());
    let key = (canonical_id, dark, srgb);
    if let Some(&kit) = guard.get(&key) {
        return kit;
    }
    let built = rune::theme::with_blend(srgb, || build_kit(canonical_id, dark));
    let leaked: &'static Kit = Box::leak(Box::new(built));
    guard.insert(key, leaked);
    leaked
}

/// A variant of the app kit with clean ink fill and higher-contrast unfilled track in light mode
/// so playback scrubbers stay refined and legible against `player-bar`'s surface.
pub fn slider_kit(k: &Kit) -> Kit {
    let mut slider = k.clone();
    slider.c.bg_accent = k.c.text_base;
    if !k.dark {
        slider.c.layer_03 = k.c.layer_04;
    }
    slider
}

/// A variant of the app kit whose accent fill uses `text_muted`, for secondary sliders (volume)
/// that should stay calm and not compete with the primary playback scrubber.
pub fn neutral_slider_kit(k: &Kit) -> Kit {
    let mut neutral = slider_kit(k);
    neutral.c.bg_accent = k.c.text_muted;
    neutral
}

pub fn accent(k: &Kit) -> Color {
    k.c.bg_accent
}

pub fn accent_text(k: &Kit) -> Color {
    k.c.text_accent
}

pub fn accent_icon(k: &Kit) -> Color {
    k.c.icon_accent
}

pub fn accent_soft(k: &Kit) -> Color {
    k.alpha(k.c.text_accent, if k.dark { 0.22 } else { 0.16 })
}

pub fn accent_border(k: &Kit) -> Color {
    k.alpha(k.c.text_accent, if k.dark { 0.38 } else { 0.34 })
}

/// Shared spacing constants grounded in `rune::tok::space`.
pub mod sp {
    use super::space;

    pub const XS: f32 = space::S1;
    pub const SM: f32 = space::S2;
    pub const MD: f32 = space::S3;
    pub const LG: f32 = space::S3 + space::S1;
    pub const XL: f32 = space::S6;
    pub const PAGE_X: f32 = space::S6 + space::S1;
}

/// Shared corner radii grounded in `rune::tok::radius`.
pub mod rad {
    use super::radius;

    pub const SM: f32 = radius::SM;
    pub const LG: f32 = radius::LG;
}

/// Optical-sized typography grounded in `rune::tok::type_` and `Kit::ty`.
/// Large display/headings use tight negative tracking (~`-0.02em`); small uppercase/micro labels
/// use slightly positive tracking; timestamps enable tabular numerals (`'tnum' 1`).
pub mod ty {
    use super::{Kit, TextStyle, type_};

    pub const DISPLAY: TextStyle = TextStyle::new(28.0, 700.0).lh(34.0).tracking(-0.56);
    pub const HEADING: TextStyle = TextStyle::new(20.0, 640.0).lh(26.0).tracking(-0.40);
    pub const SECTION: TextStyle = TextStyle {
        size: 15.5,
        line_height: 21.0,
        tracking: -0.24,
        ..type_::TITLE
    };

    /// Tabular monospace style for timestamps and track durations so digits never jitter.
    pub fn mono_time(k: &Kit) -> TextStyle {
        TextStyle {
            size: 11.5,
            weight: 450.0,
            line_height: 15.0,
            features: "'tnum' 1",
            ..k.ty.mono
        }
    }
}

pub mod icons {
    use rune::Icon;

    pub static HOME: Icon = Icon {
        name: "home",
        view: 20.0,
        body: r#"<path d="M3.25 9.25L10 3.25L16.75 9.25V16.25C16.75 16.8 16.3 17.25 15.75 17.25H4.25C3.7 17.25 3.25 16.8 3.25 16.25V9.25Z" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/><path d="M8 17.25V12.25H12V17.25" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static SEARCH: Icon = Icon {
        name: "search",
        view: 20.0,
        body: r#"<circle cx="9" cy="9" r="5.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M13.2 13.2L16.75 16.75" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>"#,
    };

    pub static HEART: Icon = Icon {
        name: "heart",
        view: 20.0,
        body: r#"<path d="M10 16.6C10 16.6 3.25 12.4 3.25 7.6C3.25 5.35 4.95 3.75 7.05 3.75C8.35 3.75 9.45 4.45 10 5.45C10.55 4.45 11.65 3.75 12.95 3.75C15.05 3.75 16.75 5.35 16.75 7.6C16.75 12.4 10 16.6 10 16.6Z" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static HEART_FILLED: Icon = Icon {
        name: "heart-filled",
        view: 20.0,
        body: r#"<path d="M10 17.1C9.75 17.1 9.5 17.02 9.3 16.88C8.3 16.2 2.75 12.2 2.75 7.55C2.75 5.05 4.65 3.25 7.05 3.25C8.3 3.25 9.35 3.8 10 4.65C10.65 3.8 11.7 3.25 12.95 3.25C15.35 3.25 17.25 5.05 17.25 7.55C17.25 12.2 11.7 16.2 10.7 16.88C10.5 17.02 10.25 17.1 10 17.1Z" fill="currentColor"/>"#,
    };

    pub static PLAYLIST: Icon = Icon {
        name: "playlist",
        view: 20.0,
        body: r#"<path d="M3 5.25H13.5M3 9.25H13.5M3 13.25H9M13.75 15V9.25L17 8.25V10.5" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/><circle cx="12" cy="15.25" r="1.75" fill="none" stroke="currentColor" stroke-width="1.5"/>"#,
    };

    pub static HISTORY: Icon = Icon {
        name: "history",
        view: 20.0,
        body: r#"<circle cx="10" cy="10" r="6.75" fill="none" stroke="currentColor" stroke-width="1.55"/><path d="M10 6.1V10L12.75 11.7" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static QUEUE: Icon = Icon {
        name: "queue",
        view: 20.0,
        body: r#"<path d="M3.5 4.75L7 6.75L3.5 8.75Z" fill="currentColor"/><path d="M9.5 6.75H16.75M3.5 11.25H16.75M3.5 15.25H13.5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>"#,
    };

    pub static PLAY: Icon = Icon {
        name: "play",
        view: 20.0,
        body: r#"<path d="M6.2 4.35C6.2 3.72 6.89 3.33 7.43 3.66L16.35 9.31C16.85 9.63 16.85 10.37 16.35 10.69L7.43 16.34C6.89 16.67 6.2 16.28 6.2 15.65V4.35Z" fill="currentColor"/>"#,
    };

    pub static PAUSE: Icon = Icon {
        name: "pause",
        view: 20.0,
        body: r#"<rect x="5.25" y="4" width="3.25" height="12" rx="1.1" fill="currentColor"/><rect x="11.5" y="4" width="3.25" height="12" rx="1.1" fill="currentColor"/>"#,
    };

    pub static PREV: Icon = Icon {
        name: "prev",
        view: 20.0,
        body: r#"<rect x="4" y="4.5" width="2" height="11" rx="0.9" fill="currentColor"/><path d="M15.6 4.75C15.6 4.18 14.97 3.84 14.49 4.15L7.1 9.4C6.69 9.69 6.69 10.31 7.1 10.6L14.49 15.85C14.97 16.16 15.6 15.82 15.6 15.25V4.75Z" fill="currentColor"/>"#,
    };

    pub static NEXT: Icon = Icon {
        name: "next",
        view: 20.0,
        body: r#"<path d="M4.4 4.75C4.4 4.18 5.03 3.84 5.51 4.15L12.9 9.4C13.31 9.69 13.31 10.31 12.9 10.6L5.51 15.85C5.03 16.16 4.4 15.82 4.4 15.25V4.75Z" fill="currentColor"/><rect x="14" y="4.5" width="2" height="11" rx="0.9" fill="currentColor"/>"#,
    };

    pub static VOLUME: Icon = Icon {
        name: "volume",
        view: 20.0,
        body: r#"<path d="M3 8.25H6.25L10.5 4.75V15.25L6.25 11.75H3C2.59 11.75 2.25 11.41 2.25 11V9C2.25 8.59 2.59 8.25 3 8.25Z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M13.25 7.4C14.15 8.15 14.65 9.05 14.65 10C14.65 10.95 14.15 11.85 13.25 12.6M15.4 5.4C16.85 6.6 17.65 8.2 17.65 10C17.65 11.8 16.85 13.4 15.4 14.6" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>"#,
    };

    pub static VOLUME_MUTE: Icon = Icon {
        name: "volume-mute",
        view: 20.0,
        body: r#"<path d="M3 8.25H6.25L10.5 4.75V15.25L6.25 11.75H3C2.59 11.75 2.25 11.41 2.25 11V9C2.25 8.59 2.59 8.25 3 8.25Z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/><path d="M13.5 7.75L17.5 12.25M17.5 7.75L13.5 12.25" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/>"#,
    };

    pub static USER: Icon = Icon {
        name: "user",
        view: 20.0,
        body: r#"<circle cx="10" cy="6.75" r="3.25" fill="none" stroke="currentColor" stroke-width="1.55"/><path d="M4 16.75C4.5 13.85 6.95 12 10 12C13.05 12 15.5 13.85 16 16.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/>"#,
    };

    pub static MUSIC: Icon = Icon {
        name: "music",
        view: 20.0,
        body: r#"<path d="M7.75 14.75V5.25L16.25 3.75V13.25M7.75 8.25L16.25 6.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/><circle cx="5.75" cy="14.75" r="2" fill="none" stroke="currentColor" stroke-width="1.55"/><circle cx="14.25" cy="13.25" r="2" fill="none" stroke="currentColor" stroke-width="1.55"/>"#,
    };

    pub static BACK: Icon = Icon {
        name: "back",
        view: 20.0,
        body: r#"<path d="M12.25 4.75L6.75 10L12.25 15.25" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static CHEVRON_LEFT: Icon = Icon {
        name: "chevron-left",
        view: 20.0,
        body: r#"<path d="M12.25 4.75L6.75 10L12.25 15.25" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static CHEVRON_RIGHT: Icon = Icon {
        name: "chevron-right",
        view: 20.0,
        body: r#"<path d="M7.75 4.75L13.25 10L7.75 15.25" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static SHUFFLE: Icon = Icon {
        name: "shuffle",
        view: 20.0,
        body: r#"<path d="M14.25 4.25L16.75 6.75L14.25 9.25M14.25 10.75L16.75 13.25L14.25 15.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/><path d="M3.25 6.75H6.1C7.05 6.75 7.95 7.2 8.5 7.98L11.5 12.02C12.05 12.8 12.95 13.25 13.9 13.25H16.5M3.25 13.25H6.1C7.05 13.25 7.95 12.8 8.5 12.02L9.15 11.1M10.85 8.9L11.5 7.98C12.05 7.2 12.95 6.75 13.9 6.75H16.5" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static REPEAT: Icon = Icon {
        name: "repeat",
        view: 20.0,
        body: r#"<path d="M14 4L16.5 6.5L14 9M6 16L3.5 13.5L6 11" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/><path d="M16.25 6.5H6.5C4.84 6.5 3.5 7.84 3.5 9.5V10.25M3.75 13.5H13.5C15.16 13.5 16.5 12.16 16.5 10.5V9.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static REPEAT_ONE: Icon = Icon {
        name: "repeat-one",
        view: 20.0,
        body: r#"<path d="M14 4L16.5 6.5L14 9M6 16L3.5 13.5L6 11" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/><path d="M16.25 6.5H6.5C4.84 6.5 3.5 7.84 3.5 9.5V10.25M3.75 13.5H13.5C15.16 13.5 16.5 12.16 16.5 10.5V9.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/><path d="M9.35 8.6L10.35 7.85V12.15" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static MORE: Icon = Icon {
        name: "more",
        view: 20.0,
        body: r#"<circle cx="5.25" cy="10" r="1.35" fill="currentColor"/><circle cx="10" cy="10" r="1.35" fill="currentColor"/><circle cx="14.75" cy="10" r="1.35" fill="currentColor"/>"#,
    };

    pub static TRASH: Icon = Icon {
        name: "trash",
        view: 20.0,
        body: r#"<path d="M3.75 5.75H16.25M7.5 5.75V4.25C7.5 3.7 7.95 3.25 8.5 3.25H11.5C12.05 3.25 12.5 3.7 12.5 4.25V5.75M5.25 5.75L6 15.75C6.05 16.45 6.62 17 7.32 17H12.68C13.38 17 13.95 16.45 14 15.75L14.75 5.75M8.5 9V13.75M11.5 9V13.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static CLOSE: Icon = Icon {
        name: "close",
        view: 20.0,
        body: r#"<path d="M5.25 5.25L14.75 14.75M14.75 5.25L5.25 14.75" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round"/>"#,
    };

    pub static KEY: Icon = Icon {
        name: "key",
        view: 20.0,
        body: r#"<circle cx="7" cy="10" r="3.5" fill="none" stroke="currentColor" stroke-width="1.55"/><path d="M10.5 10H17.25M14.75 10V12.75M17.25 10V12.25" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static CHECK: Icon = Icon {
        name: "check",
        view: 20.0,
        body: r#"<path d="M4.5 10.5L8.25 14.25L15.75 6.25" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static SUN: Icon = Icon {
        name: "sun",
        view: 20.0,
        body: r#"<circle cx="10" cy="10" r="3.5" fill="none" stroke="currentColor" stroke-width="1.55"/><path d="M10 2.75V4.25M10 15.75V17.25M2.75 10H4.25M15.75 10H17.25M4.87 4.87L5.93 5.93M14.07 14.07L15.13 15.13M15.13 4.87L14.07 5.93M5.93 14.07L4.87 15.13" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/>"#,
    };

    pub static MOON: Icon = Icon {
        name: "moon",
        view: 20.0,
        body: r#"<path d="M16 11.75A6.25 6.25 0 0 1 8.25 4A6.25 6.25 0 1 0 16 11.75Z" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static MONITOR: Icon = Icon {
        name: "monitor",
        view: 20.0,
        body: r#"<rect x="2.75" y="3.75" width="14.5" height="9.75" rx="1.75" fill="none" stroke="currentColor" stroke-width="1.55"/><path d="M10 13.5V16.5M6.75 16.5H13.25" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/>"#,
    };

    pub static PLAY_NEXT: Icon = Icon {
        name: "play-next",
        view: 20.0,
        body: r#"<path d="M3.5 3.75L7.5 5.75L3.5 7.75Z" fill="currentColor"/><path d="M9.75 5.75H16.5M3.5 10.25H16.5M3.5 14.75H13.5" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static ADD_QUEUE: Icon = Icon {
        name: "add-queue",
        view: 20.0,
        body: r#"<path d="M3.5 5.75H16.5M3.5 9.75H16.5M3.5 13.75H10.25M14.25 11.25V16.25M11.75 13.75H16.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static RADIO: Icon = Icon {
        name: "radio",
        view: 20.0,
        body: r#"<circle cx="10" cy="10" r="1.5" fill="currentColor"/><path d="M7.3 7.3A3.82 3.82 0 0 0 7.3 12.7M12.7 7.3A3.82 3.82 0 0 1 12.7 12.7M5.2 5.2A6.8 6.8 0 0 0 5.2 14.8M14.8 5.2A6.8 6.8 0 0 1 14.8 14.8" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static LINK: Icon = Icon {
        name: "link",
        view: 20.0,
        body: r#"<path d="M8.56 10.72a3.6 3.6 0 0 0 5.43 0.39l2.16-2.16a3.6 3.6 0 0 0-5.09-5.09l-1.24 1.23M11.44 9.28a3.6 3.6 0 0 0-5.43-0.39l-2.16 2.16a3.6 3.6 0 0 0 5.09 5.09l1.24-1.23" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static OPEN_ITEM: Icon = Icon {
        name: "open-item",
        view: 20.0,
        body: r#"<path d="M4.5 10H15.5M10.75 5.25L15.5 10L10.75 14.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static EQUALIZER: Icon = Icon {
        name: "equalizer",
        view: 20.0,
        body: r#"<path d="M4.5 3.25V5.6M4.5 8.9V16.75M10 3.25V11.1M10 14.4V16.75M15.5 3.25V6.85M15.5 10.15V16.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/><circle cx="4.5" cy="7.25" r="1.65" fill="none" stroke="currentColor" stroke-width="1.55"/><circle cx="10" cy="12.75" r="1.65" fill="none" stroke="currentColor" stroke-width="1.55"/><circle cx="15.5" cy="8.5" r="1.65" fill="none" stroke="currentColor" stroke-width="1.55"/>"#,
    };

    pub static SIDEBAR: Icon = Icon {
        name: "sidebar",
        view: 20.0,
        body: r#"<rect x="2.75" y="3.5" width="14.5" height="13" rx="2.25" fill="none" stroke="currentColor" stroke-width="1.55"/><path d="M7.5 3.5V16.5" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/>"#,
    };

    pub static RESET: Icon = Icon {
        name: "reset",
        view: 20.0,
        body: r#"<path d="M4.25 10A5.75 5.75 0 1 0 6.3 5.6L4.65 7.25" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/><path d="M4.65 4.25V7.25H7.65" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static REFRESH: Icon = Icon {
        name: "refresh",
        view: 20.0,
        body: r#"<path d="M15.75 10A5.75 5.75 0 1 1 13.7 5.6L15.35 7.25" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/><path d="M15.35 4.25V7.25H12.35" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static ARTIST: Icon = Icon {
        name: "artist",
        view: 20.0,
        body: r#"<circle cx="10" cy="6.75" r="3.25" fill="none" stroke="currentColor" stroke-width="1.55"/><path d="M4 16.75C4.5 13.85 6.95 12 10 12C13.05 12 15.5 13.85 16 16.75" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/>"#,
    };

    pub static ALBUM: Icon = Icon {
        name: "album",
        view: 20.0,
        body: r#"<circle cx="10" cy="10" r="6.75" fill="none" stroke="currentColor" stroke-width="1.55"/><circle cx="10" cy="10" r="2.25" fill="none" stroke="currentColor" stroke-width="1.45"/><circle cx="10" cy="10" r="0.65" fill="currentColor"/>"#,
    };

    pub static PLUS: Icon = Icon {
        name: "plus",
        view: 20.0,
        body: r#"<path d="M10 4.25V15.75M4.25 10H15.75" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/>"#,
    };

    pub static PLAYLIST_ADD: Icon = Icon {
        name: "playlist-add",
        view: 20.0,
        body: r#"<path d="M3 5.5H13.5M3 9.5H13.5M3 13.5H9.25M14.25 11V16.5M11.5 13.75H17" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"/>"#,
    };

    pub static AIRPLAY: Icon = Icon {
        name: "airplay",
        view: 20.0,
        body: r#"<path d="M5.7 13.6A5.6 5.6 0 1 1 14.3 13.6" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/><path d="M7.6 11.9A3 3 0 1 1 12.4 11.9" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/><path d="M10 11.6L13.5 16.5H6.5L10 11.6Z" fill="currentColor"/>"#,
    };

    pub static HEADPHONES: Icon = Icon {
        name: "headphones",
        view: 20.0,
        body: r#"<path d="M4.25 11.5V10A5.75 5.75 0 0 1 15.75 10V11.5" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/><rect x="3.25" y="11" width="2.75" height="5" rx="1.25" fill="none" stroke="currentColor" stroke-width="1.5"/><rect x="14" y="11" width="2.75" height="5" rx="1.25" fill="none" stroke="currentColor" stroke-width="1.5"/>"#,
    };

    pub static HOMEPOD: Icon = Icon {
        name: "homepod",
        view: 20.0,
        body: r#"<rect x="4.5" y="3.5" width="11" height="13" rx="4.25" fill="none" stroke="currentColor" stroke-width="1.55"/><ellipse cx="10" cy="6.25" rx="3.25" ry="1.15" fill="none" stroke="currentColor" stroke-width="1.35"/><path d="M6.5 13.75H13.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
    };

    pub static SPEAKERS: Icon = Icon {
        name: "speakers",
        view: 20.0,
        body: r#"<rect x="4.75" y="2.75" width="10.5" height="14.5" rx="2.25" fill="none" stroke="currentColor" stroke-width="1.55"/><circle cx="10" cy="6.5" r="1.2" fill="currentColor"/><circle cx="10" cy="12.25" r="2.6" fill="none" stroke="currentColor" stroke-width="1.5"/>"#,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_fill_has_visible_separation_from_bg_deep_across_themes() {
        let cases = [
            ("oc-2", true),
            ("oc-2", false),
            ("tokyonight", true),
            ("tokyonight", false),
            ("catppuccin", true),
            ("catppuccin", false),
            ("aura", true),
            ("amoled", true),
        ];

        for (id, dark) in cases {
            let k = kit_for(id, dark);
            let deep = k.c.bg_deep;
            let stage = stage_fill(k);
            let srgb_delta = max_srgb_channel_delta(stage, deep);
            let lum_delta = stage.luminance() - deep.luminance();

            assert!(
                deep.a >= 0.99 && stage.a >= 0.99,
                "theme={id} dark={dark}: bg_deep ({deep:?}) and stage_fill ({stage:?}) must be opaque"
            );
            assert!(
                srgb_delta >= 8.0 / 255.0,
                "theme={id} dark={dark}: expected >= 8/255 sRGB separation between bg_deep ({}) and stage_fill ({}), got {:.1}/255",
                deep.hex(),
                stage.hex(),
                srgb_delta * 255.0
            );
            assert!(
                lum_delta > 0.0,
                "theme={id} dark={dark}: expected stage_fill ({}) to be lighter than bg_deep ({}), got lum_delta={lum_delta}",
                stage.hex(),
                deep.hex()
            );
        }
    }
}
