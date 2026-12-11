#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#import <WebKit/WebKit.h>
#import <dispatch/dispatch.h>
#import <os/lock.h>

#include <math.h>
#include <stdbool.h>
#include <stdint.h>

typedef void (*MuzakWebKitEventCallback)(void *ctx, const char *json_utf8);
typedef void (*MuzakWebKitContextRelease)(void *ctx);

void *muzak_webkit_create(
    MuzakWebKitEventCallback callback,
    void *ctx,
    MuzakWebKitContextRelease ctx_release);
void muzak_webkit_destroy(void *handle);
void muzak_webkit_seed_cookies(
    void *handle,
    const char *cookie_header_utf8,
    bool force_overwrite);
void muzak_webkit_clear_cookies(void *handle);
void muzak_webkit_load_and_play(
    void *handle,
    uint64_t generation,
    const char *video_id_utf8,
    float volume,
    bool muted,
    const char *eq_json_utf8);
void muzak_webkit_play(void *handle);
void muzak_webkit_pause(void *handle);
void muzak_webkit_stop(void *handle);
void muzak_webkit_seek(void *handle, double seconds);
void muzak_webkit_set_volume(void *handle, float volume);
void muzak_webkit_set_muted(void *handle, bool muted);
void muzak_webkit_set_eq(void *handle, const char *eq_json_utf8);
void muzak_webkit_open_login_window(void *handle);
void muzak_webkit_prewarm(void *handle);
void muzak_webkit_prebuffer(void *handle, const char *video_id_utf8);

static NSString *const kMuzakScriptHandlerName = @"muzakPlayer";
// Must equal WEB_SAFARI_UA_SUFFIX in crates/muzak-core/src/innertube.rs so the
// WebView and Rust's cookie-bearing requests share one Safari identity
// (checked by a muzak-core test).
static NSString *const kMuzakSafariUserAgentSuffix = @"Version/27.2 Safari/605.1.15";
static NSString *const kMuzakYtmHost = @"music.youtube.com";

static inline void muzak_run_on_main(dispatch_block_t block) {
    if ([NSThread isMainThread]) {
        block();
    } else {
        dispatch_async(dispatch_get_main_queue(), block);
    }
}

static inline float muzak_clamp_volume(float volume) {
    if (!isfinite(volume)) {
        return 1.0f;
    }
    if (volume < 0.0f) {
        return 0.0f;
    }
    if (volume > 1.0f) {
        return 1.0f;
    }
    return volume;
}

static NSDictionary *muzak_default_eq_dict(void) {
    return @{
        @"enabled": @(NO),
        @"preampDb": @(0.0),
        @"bands": @[@0, @0, @0, @0, @0, @0, @0, @0, @0, @0],
    };
}

static NSDictionary *muzak_parse_eq_json(NSString *eqJson) {
    if (eqJson == nil || eqJson.length == 0) {
        return muzak_default_eq_dict();
    }
    NSData *data = [eqJson dataUsingEncoding:NSUTF8StringEncoding];
    if (data == nil) {
        return muzak_default_eq_dict();
    }
    NSError *error = nil;
    id parsed = [NSJSONSerialization JSONObjectWithData:data options:0 error:&error];
    if (error != nil || ![parsed isKindOfClass:[NSDictionary class]]) {
        return muzak_default_eq_dict();
    }
    return (NSDictionary *)parsed;
}

static NSString *muzak_serialize_js_json(NSDictionary *dict) {
    if (dict == nil || ![NSJSONSerialization isValidJSONObject:dict]) {
        return nil;
    }
    NSError *error = nil;
    NSData *data = [NSJSONSerialization dataWithJSONObject:dict options:0 error:&error];
    if (data == nil || error != nil) {
        return nil;
    }
    NSString *json = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
    if (json == nil) {
        return nil;
    }
    json = [json stringByReplacingOccurrencesOfString:@"\u2028" withString:@"\\u2028"];
    json = [json stringByReplacingOccurrencesOfString:@"\u2029" withString:@"\\u2029"];
    return json;
}

static NSString *muzak_validate_video_id(NSString *videoId) {
    if (videoId == nil) {
        return nil;
    }
    NSString *trimmed = [videoId stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
    NSUInteger len = trimmed.length;
    if (len == 0 || len > 64) {
        return nil;
    }
    for (NSUInteger i = 0; i < len; i++) {
        unichar ch = [trimmed characterAtIndex:i];
        BOOL ok =
            (ch >= 'A' && ch <= 'Z') ||
            (ch >= 'a' && ch <= 'z') ||
            (ch >= '0' && ch <= '9') ||
            ch == '_' ||
            ch == '-';
        if (!ok) {
            return nil;
        }
    }
    return trimmed;
}

static BOOL muzak_string_is_ascii_printable(NSString *str) {
    if (str == nil) {
        return NO;
    }
    NSUInteger len = str.length;
    for (NSUInteger i = 0; i < len; i++) {
        unichar ch = [str characterAtIndex:i];
        if (ch < 0x20 || ch > 0x7E) {
            return NO;
        }
    }
    return YES;
}

static BOOL muzak_is_ytm_cookie_domain(NSString *domain) {
    if (domain == nil || domain.length == 0) {
        return NO;
    }
    NSString *lower = [domain lowercaseString];
    return [lower isEqualToString:@"music.youtube.com"] ||
           [lower isEqualToString:@".music.youtube.com"] ||
           [lower isEqualToString:@"youtube.com"] ||
           [lower isEqualToString:@".youtube.com"];
}

static BOOL muzak_is_clearable_auth_domain(NSString *domain) {
    if (domain == nil || domain.length == 0) {
        return NO;
    }
    NSString *lower = [domain lowercaseString];
    return [lower isEqualToString:@"youtube.com"] ||
           [lower hasSuffix:@".youtube.com"] ||
           [lower isEqualToString:@"google.com"] ||
           [lower hasSuffix:@".google.com"] ||
           [lower isEqualToString:@"googleusercontent.com"] ||
           [lower hasSuffix:@".googleusercontent.com"];
}

static NSInteger muzak_cookie_domain_priority(NSString *domain) {
    if (domain == nil || domain.length == 0) {
        return 0;
    }
    NSString *lower = [domain lowercaseString];
    if ([lower isEqualToString:@"music.youtube.com"]) {
        return 4;
    }
    if ([lower isEqualToString:@".music.youtube.com"]) {
        return 3;
    }
    if ([lower isEqualToString:@"youtube.com"]) {
        return 2;
    }
    if ([lower isEqualToString:@".youtube.com"]) {
        return 1;
    }
    return 0;
}

static BOOL muzak_is_ytm_cookie_path(NSString *path) {
    if (path == nil || path.length == 0) {
        return YES;
    }
    return [path isEqualToString:@"/"] ||
           [path isEqualToString:@"/youtubei"] ||
           [path hasPrefix:@"/youtubei/"];
}

static BOOL muzak_is_allowed_js_event_type(id typeValue) {
    if (![typeValue isKindOfClass:[NSString class]]) {
        return NO;
    }
    NSString *typeStr = (NSString *)typeValue;
    return [typeStr isEqualToString:@"state"] ||
           [typeStr isEqualToString:@"ended"] ||
           [typeStr isEqualToString:@"error"];
}

static NSString *muzak_format_ytm_cookies(NSArray<NSHTTPCookie *> *cookies) {
    if (cookies == nil || cookies.count == 0) {
        return nil;
    }
    NSDate *now = [NSDate date];
    NSMutableDictionary<NSString *, NSHTTPCookie *> *selected = [NSMutableDictionary dictionary];

    for (NSHTTPCookie *cookie in cookies) {
        if (!muzak_is_ytm_cookie_domain(cookie.domain)) {
            continue;
        }
        if (!muzak_is_ytm_cookie_path(cookie.path)) {
            continue;
        }
        NSString *name = cookie.name;
        NSString *value = cookie.value;
        if (name == nil || name.length == 0 || value == nil || value.length == 0) {
            continue;
        }
        if (!muzak_string_is_ascii_printable(name) || !muzak_string_is_ascii_printable(value)) {
            continue;
        }
        if ([name rangeOfString:@";"].location != NSNotFound ||
            [name rangeOfString:@"="].location != NSNotFound ||
            [value rangeOfString:@";"].location != NSNotFound) {
            continue;
        }
        if (cookie.expiresDate != nil && [cookie.expiresDate compare:now] != NSOrderedDescending) {
            continue;
        }

        NSHTTPCookie *existing = selected[name];
        if (existing == nil) {
            selected[name] = cookie;
            continue;
        }

        NSInteger newPriority = muzak_cookie_domain_priority(cookie.domain);
        NSInteger existingPriority = muzak_cookie_domain_priority(existing.domain);
        BOOL shouldReplace = NO;
        if (newPriority > existingPriority) {
            shouldReplace = YES;
        } else if (newPriority == existingPriority) {
            NSUInteger newPathLen = cookie.path != nil ? cookie.path.length : 0;
            NSUInteger existingPathLen = existing.path != nil ? existing.path.length : 0;
            if (newPathLen > existingPathLen) {
                shouldReplace = YES;
            } else if (newPathLen == existingPathLen) {
                if (cookie.expiresDate != nil && existing.expiresDate != nil) {
                    shouldReplace = ([cookie.expiresDate compare:existing.expiresDate] == NSOrderedDescending);
                } else if (cookie.expiresDate != nil && existing.expiresDate == nil) {
                    shouldReplace = YES;
                }
            }
        }
        if (shouldReplace) {
            selected[name] = cookie;
        }
    }

    BOOL hasSapisid =
        selected[@"SAPISID"] != nil ||
        selected[@"__Secure-3PAPISID"] != nil ||
        selected[@"__Secure-1PAPISID"] != nil;
    BOOL hasSid =
        selected[@"SID"] != nil ||
        selected[@"__Secure-1PSID"] != nil ||
        selected[@"__Secure-3PSID"] != nil;
    if (!hasSapisid || !hasSid) {
        return nil;
    }

    NSArray<NSString *> *sortedNames = [[selected allKeys] sortedArrayUsingSelector:@selector(compare:)];
    NSMutableArray<NSString *> *pairs = [NSMutableArray arrayWithCapacity:sortedNames.count];
    for (NSString *name in sortedNames) {
        NSHTTPCookie *cookie = selected[name];
        [pairs addObject:[NSString stringWithFormat:@"%@=%@", name, cookie.value]];
    }
    NSString *formatted = [pairs componentsJoinedByString:@"; "];
    return formatted.length > 0 ? formatted : nil;
}

static BOOL muzak_string_has_control_chars(NSString *str) {
    NSUInteger len = str.length;
    for (NSUInteger i = 0; i < len; i++) {
        unichar ch = [str characterAtIndex:i];
        if (ch < 0x20 || ch == 0x7F) {
            return YES;
        }
    }
    return NO;
}

static NSArray<NSHTTPCookie *> *muzak_parse_cookies(NSString *cookieHeader) {
    if (cookieHeader == nil || cookieHeader.length == 0) {
        return @[];
    }
    NSCharacterSet *ws = [NSCharacterSet whitespaceAndNewlineCharacterSet];
    NSArray<NSString *> *parts = [cookieHeader componentsSeparatedByString:@";"];
    NSMutableArray<NSHTTPCookie *> *cookies = [NSMutableArray arrayWithCapacity:parts.count];

    for (NSString *part in parts) {
        NSString *trimmed = [part stringByTrimmingCharactersInSet:ws];
        if (trimmed.length == 0) {
            continue;
        }
        NSRange eqRange = [trimmed rangeOfString:@"="];
        if (eqRange.location == NSNotFound || eqRange.location == 0) {
            continue;
        }
        NSString *name = [[trimmed substringToIndex:eqRange.location] stringByTrimmingCharactersInSet:ws];
        NSString *value = [[trimmed substringFromIndex:(eqRange.location + 1)] stringByTrimmingCharactersInSet:ws];
        if (name.length == 0 || value.length == 0) {
            continue;
        }
        if (muzak_string_has_control_chars(name) || muzak_string_has_control_chars(value)) {
            continue;
        }

        NSString *domain = [name hasPrefix:@"__Host-"] ? kMuzakYtmHost : @".youtube.com";
        NSDictionary<NSHTTPCookiePropertyKey, id> *props = @{
            NSHTTPCookieName: name,
            NSHTTPCookieValue: value,
            NSHTTPCookieDomain: domain,
            NSHTTPCookiePath: @"/",
            NSHTTPCookieSecure: @"TRUE",
        };
        NSHTTPCookie *cookie = [NSHTTPCookie cookieWithProperties:props];
        if (cookie != nil) {
            [cookies addObject:cookie];
        }
    }
    return cookies;
}

static NSString *muzak_media_session_neutralizer_script(void) {
    return
        @"(function() {\n"
        @"  'use strict';\n"
        @"  try {\n"
        @"    var noop = function() {};\n"
        @"    var stub = {\n"
        @"      setActionHandler: noop,\n"
        @"      setPositionState: noop,\n"
        @"      setCameraActive: noop,\n"
        @"      setMicrophoneActive: noop\n"
        @"    };\n"
        @"    Object.defineProperty(stub, 'metadata', {\n"
        @"      configurable: true,\n"
        @"      get: function() { return null; },\n"
        @"      set: noop\n"
        @"    });\n"
        @"    Object.defineProperty(stub, 'playbackState', {\n"
        @"      configurable: true,\n"
        @"      get: function() { return 'none'; },\n"
        @"      set: noop\n"
        @"    });\n"
        @"    var replaced = false;\n"
        @"    try {\n"
        @"      Object.defineProperty(navigator, 'mediaSession', {\n"
        @"        configurable: true,\n"
        @"        get: function() { return stub; }\n"
        @"      });\n"
        @"      replaced = true;\n"
        @"    } catch (_) {}\n"
        @"    if (!replaced && navigator && navigator.mediaSession) {\n"
        @"      var ms = navigator.mediaSession;\n"
        @"      try { ms.setActionHandler = noop; } catch (_) {}\n"
        @"      try { ms.setPositionState = noop; } catch (_) {}\n"
        @"      try {\n"
        @"        Object.defineProperty(ms, 'metadata', {\n"
        @"          configurable: true,\n"
        @"          get: function() { return null; },\n"
        @"          set: noop\n"
        @"        });\n"
        @"      } catch (_) {}\n"
        @"      try {\n"
        @"        Object.defineProperty(ms, 'playbackState', {\n"
        @"          configurable: true,\n"
        @"          get: function() { return 'none'; },\n"
        @"          set: noop\n"
        @"        });\n"
        @"      } catch (_) {}\n"
        @"    }\n"
        @"  } catch (_) {}\n"
        @"  try {\n"
        @"    window.__muzakAllowAudio = false;\n"
        @"    window.__muzakPrebuffering = false;\n"
        @"    if (!window.__muzakAudioGuardInstalled && typeof HTMLMediaElement !== 'undefined' && HTMLMediaElement.prototype) {\n"
        @"      window.__muzakAudioGuardInstalled = true;\n"
        @"      var mutedDesc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'muted');\n"
        @"      if (mutedDesc && typeof mutedDesc.set === 'function' && mutedDesc.configurable !== false) {\n"
        @"        var origMutedGet = mutedDesc.get;\n"
        @"        var origMutedSet = mutedDesc.set;\n"
        @"        try {\n"
        @"          Object.defineProperty(HTMLMediaElement.prototype, 'muted', {\n"
        @"            configurable: true,\n"
        @"            enumerable: !!mutedDesc.enumerable,\n"
        @"            get: function() {\n"
        @"              return origMutedGet ? origMutedGet.call(this) : true;\n"
        @"            },\n"
        @"            set: function(val) {\n"
        @"              origMutedSet.call(this, window.__muzakAllowAudio ? !!val : true);\n"
        @"            }\n"
        @"          });\n"
        @"        } catch (_) {}\n"
        @"      }\n"
        @"      var volumeDesc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'volume');\n"
        @"      if (volumeDesc && typeof volumeDesc.set === 'function' && volumeDesc.configurable !== false) {\n"
        @"        var origVolumeGet = volumeDesc.get;\n"
        @"        var origVolumeSet = volumeDesc.set;\n"
        @"        try {\n"
        @"          Object.defineProperty(HTMLMediaElement.prototype, 'volume', {\n"
        @"            configurable: true,\n"
        @"            enumerable: !!volumeDesc.enumerable,\n"
        @"            get: function() {\n"
        @"              return origVolumeGet ? origVolumeGet.call(this) : 0;\n"
        @"            },\n"
        @"            set: function(val) {\n"
        @"              origVolumeSet.call(this, window.__muzakAllowAudio ? val : 0);\n"
        @"            }\n"
        @"          });\n"
        @"        } catch (_) {}\n"
        @"      }\n"
        @"    }\n"
        @"    if (!window.__muzakAudioCaptureInstalled && typeof document !== 'undefined' && document && typeof document.addEventListener === 'function') {\n"
        @"      window.__muzakAudioCaptureInstalled = true;\n"
        @"      var enforceSilence = function(ev) {\n"
        @"        if (window.__muzakAllowAudio) return;\n"
        @"        var el = ev && ev.target;\n"
        @"        if (!el || (el.tagName !== 'VIDEO' && el.tagName !== 'AUDIO')) return;\n"
        @"        try { if (!el.muted) el.muted = true; } catch (_) {}\n"
        @"        try { if (el.volume !== 0) el.volume = 0; } catch (_) {}\n"
        @"        if (!window.__muzakPrebuffering) {\n"
        @"          var evType = ev && ev.type;\n"
        @"          if (evType === 'play' || evType === 'playing' || !el.paused) {\n"
        @"            try { if (typeof el.pause === 'function') el.pause(); } catch (_) {}\n"
        @"          }\n"
        @"        }\n"
        @"      };\n"
        @"      var guardEvents = ['play', 'playing', 'volumechange', 'loadedmetadata'];\n"
        @"      for (var gi = 0; gi < guardEvents.length; gi++) {\n"
        @"        document.addEventListener(guardEvents[gi], enforceSilence, true);\n"
        @"      }\n"
        @"    }\n"
        @"  } catch (_) {}\n"
        @"})();\n";
}

static NSString *muzak_controller_script(void) {
    return
        @"(function() {\n"
        @"  'use strict';\n"
        @"  if (window.__muzakPlayer) {\n"
        @"    return;\n"
        @"  }\n"
        @"  var EQ_FREQS = [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];\n"
        @"  var mode = 'idle';\n"
        @"  window.__muzakAllowAudio = false;\n"
        @"  window.__muzakPrebuffering = false;\n"
        @"  var currentGen = 0;\n"
        @"  var targetVideoId = '';\n"
        @"  var didEmitEnded = false;\n"
        @"  var hasStartedTarget = false;\n"
        @"  var desiredPlaying = false;\n"
        @"  var active = false;\n"
        @"  var volume = 1.0;\n"
        @"  var muted = false;\n"
        @"  var eq = { enabled: false, preampDb: 0, bands: [0,0,0,0,0,0,0,0,0,0] };\n"
        @"  var prebufferVideoId = '';\n"
        @"  var prebufferSeq = 0;\n"
        @"  var prebufferLoadIssued = false;\n"
        @"  var prebufferIssuedAt = 0;\n"
        @"  var prebufferSameTrackReload = false;\n"
        @"  var isIssuingPrebufferLoad = false;\n"
        @"  var prebufferPollTimer = null;\n"
        @"  var prebufferTimeoutTimer = null;\n"
        @"  var boundVideos = new WeakSet();\n"
        @"  var boundPlayers = new WeakSet();\n"
        @"  var retryTimer = null;\n"
        @"  var telemetryTimer = null;\n"
        @"  var playNudgeCount = 0;\n"
        @"  var lastPlayNudgeMs = 0;\n"
        @"  var audioCtx = null;\n"
        @"  var eqVideoEl = null;\n"
        @"  var mediaSource = null;\n"
        @"  var preampNode = null;\n"
        @"  var filterNodes = [];\n"
        @"\n"
        @"  function setMode(nextMode) {\n"
        @"    mode = nextMode;\n"
        @"    window.__muzakAllowAudio = (nextMode === 'active');\n"
        @"    window.__muzakPrebuffering = (nextMode === 'prebuffer');\n"
        @"  }\n"
        @"\n"
        @"  function clampVolume(v) {\n"
        @"    if (typeof v !== 'number' || !isFinite(v)) return 1.0;\n"
        @"    return Math.max(0, Math.min(1, v));\n"
        @"  }\n"
        @"\n"
        @"  function clampDb(v) {\n"
        @"    if (typeof v !== 'number' || !isFinite(v)) return 0.0;\n"
        @"    return Math.max(-12.0, Math.min(12.0, v));\n"
        @"  }\n"
        @"\n"
        @"  function getPlayer() {\n"
        @"    return document.getElementById('movie_player');\n"
        @"  }\n"
        @"\n"
        @"  function isPlayerApiReady(player) {\n"
        @"    return !!(player && typeof player.getPlayerState === 'function' && typeof player.getVideoData === 'function' && typeof player.loadVideoById === 'function');\n"
        @"  }\n"
        @"\n"
        @"  function getVideo() {\n"
        @"    var player = getPlayer();\n"
        @"    if (player) {\n"
        @"      var pv = player.querySelector('video.html5-main-video') || player.querySelector('video');\n"
        @"      if (pv) return pv;\n"
        @"    }\n"
        @"    return document.querySelector('video.html5-main-video') || document.querySelector('video');\n"
        @"  }\n"
        @"\n"
        @"  function isAdPlaying(player) {\n"
        @"    if (!player || !player.classList) return false;\n"
        @"    return player.classList.contains('ad-showing') || player.classList.contains('ad-interrupting');\n"
        @"  }\n"
        @"\n"
        @"  function getLoadedVideoId(player) {\n"
        @"    try {\n"
        @"      if (player && typeof player.getVideoData === 'function') {\n"
        @"        var data = player.getVideoData();\n"
        @"        if (data && typeof data.video_id === 'string') {\n"
        @"          return data.video_id;\n"
        @"        }\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    return '';\n"
        @"  }\n"
        @"\n"
        @"  function isTransitioning(player) {\n"
        @"    var loadedId = getLoadedVideoId(player);\n"
        @"    return !hasStartedTarget && !!loadedId && !!targetVideoId && loadedId !== targetVideoId;\n"
        @"  }\n"
        @"\n"
        @"  function getPlayerState(player) {\n"
        @"    try {\n"
        @"      if (player && typeof player.getPlayerState === 'function') {\n"
        @"        return player.getPlayerState();\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    return -99;\n"
        @"  }\n"
        @"\n"
        @"  function getCodecInfo(player, isSuppressed) {\n"
        @"    if (isSuppressed) {\n"
        @"      return { codec: null, bitrateKbps: null };\n"
        @"    }\n"
        @"    var codec = 'WebKit';\n"
        @"    var bitrateKbps = null;\n"
        @"    try {\n"
        @"      if (player && typeof player.getStatsForNerds === 'function') {\n"
        @"        var stats = player.getStatsForNerds();\n"
        @"        if (stats && typeof stats === 'object') {\n"
        @"          var raw = '';\n"
        @"          if (typeof stats.codecs === 'string') raw += ' ' + stats.codecs;\n"
        @"          if (typeof stats.afmt === 'string' || typeof stats.afmt === 'number') raw += ' ' + stats.afmt;\n"
        @"          if (typeof stats.audio_fmt === 'string' || typeof stats.audio_fmt === 'number') raw += ' ' + stats.audio_fmt;\n"
        @"          if (typeof stats.fmt === 'string' || typeof stats.fmt === 'number') raw += ' ' + stats.fmt;\n"
        @"          if (!raw) {\n"
        @"            try { raw = JSON.stringify(stats); } catch (_) {}\n"
        @"          }\n"
        @"          var lower = raw.toLowerCase();\n"
        @"          if (lower.indexOf('opus') !== -1) {\n"
        @"            codec = 'WebKit · Opus';\n"
        @"          } else if (lower.indexOf('mp4a') !== -1 || lower.indexOf('aac') !== -1) {\n"
        @"            codec = 'WebKit · AAC';\n"
        @"          }\n"
        @"          var audioFmt = String(stats.afmt || stats.audio_fmt || stats.fmt || '');\n"
        @"          if (/\\b774\\b/.test(audioFmt)) bitrateKbps = 256;\n"
        @"          else if (/\\b141\\b/.test(audioFmt)) bitrateKbps = 256;\n"
        @"          else if (/\\b251\\b/.test(audioFmt)) bitrateKbps = 160;\n"
        @"          else if (/\\b140\\b/.test(audioFmt)) bitrateKbps = 128;\n"
        @"          else if (/\\b250\\b/.test(audioFmt)) bitrateKbps = 70;\n"
        @"          else if (/\\b249\\b/.test(audioFmt)) bitrateKbps = 50;\n"
        @"          if (codec === 'WebKit' && audioFmt) {\n"
        @"            if (/\\b(249|250|251|774)\\b/.test(audioFmt)) {\n"
        @"              codec = 'WebKit · Opus';\n"
        @"            } else if (/\\b(140|141)\\b/.test(audioFmt)) {\n"
        @"              codec = 'WebKit · AAC';\n"
        @"            }\n"
        @"          }\n"
        @"        }\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    return { codec: codec, bitrateKbps: bitrateKbps };\n"
        @"  }\n"
        @"\n"
        @"  function computeTimes(player, video, isSuppressed) {\n"
        @"    if (isSuppressed) {\n"
        @"      return { pos: 0, dur: 0 };\n"
        @"    }\n"
        @"    var pos = 0;\n"
        @"    var dur = 0;\n"
        @"    try {\n"
        @"      if (player && typeof player.getCurrentTime === 'function') {\n"
        @"        var pt = player.getCurrentTime();\n"
        @"        if (typeof pt === 'number' && isFinite(pt) && pt >= 0) pos = pt;\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    if (pos === 0 && video && typeof video.currentTime === 'number' && isFinite(video.currentTime) && video.currentTime >= 0) {\n"
        @"      pos = video.currentTime;\n"
        @"    }\n"
        @"    try {\n"
        @"      if (player && typeof player.getDuration === 'function') {\n"
        @"        var pd = player.getDuration();\n"
        @"        if (typeof pd === 'number' && isFinite(pd) && pd > 0) dur = pd;\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    if (dur === 0 && video && typeof video.duration === 'number' && isFinite(video.duration) && video.duration > 0) {\n"
        @"      dur = video.duration;\n"
        @"    }\n"
        @"    return { pos: pos, dur: dur };\n"
        @"  }\n"
        @"\n"
        @"  function computeStatus(player, video, isSuppressed) {\n"
        @"    if (didEmitEnded) return 'ended';\n"
        @"    if (isSuppressed) return desiredPlaying ? 'buffering' : 'paused';\n"
        @"    if (!video) return 'buffering';\n"
        @"    if (video.error) return 'error';\n"
        @"    if (video.ended && hasStartedTarget) return 'ended';\n"
        @"    var ps = getPlayerState(player);\n"
        @"    if (ps === 1) return 'playing';\n"
        @"    if (desiredPlaying && !video.paused && !video.ended && video.readyState >= 3) {\n"
        @"      var loadedId = getLoadedVideoId(player);\n"
        @"      if (!loadedId || !targetVideoId || loadedId === targetVideoId) {\n"
        @"        return 'playing';\n"
        @"      }\n"
        @"    }\n"
        @"    if (ps === 2) return 'paused';\n"
        @"    if (ps === 3 || ps === -1 || ps === 5) return desiredPlaying ? 'buffering' : 'paused';\n"
        @"    return desiredPlaying ? 'buffering' : 'paused';\n"
        @"  }\n"
        @"\n"
        @"  function postRawMessage(payload) {\n"
        @"    try {\n"
        @"      if (window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.muzakPlayer) {\n"
        @"        window.webkit.messageHandlers.muzakPlayer.postMessage(JSON.stringify(payload));\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"  }\n"
        @"\n"
        @"  function postEvent(type, statusOverride, errorMsg) {\n"
        @"    if (mode !== 'active') return;\n"
        @"    if (currentGen === 0 && !targetVideoId) return;\n"
        @"    var player = getPlayer();\n"
        @"    var video = getVideo();\n"
        @"    var isSuppressed = isAdPlaying(player) || isTransitioning(player);\n"
        @"    var times = computeTimes(player, video, isSuppressed);\n"
        @"    var info = getCodecInfo(player, isSuppressed);\n"
        @"    var status = statusOverride || computeStatus(player, video, isSuppressed);\n"
        @"    var payload = {\n"
        @"      type: type,\n"
        @"      generation: currentGen,\n"
        @"      videoId: targetVideoId,\n"
        @"      status: status,\n"
        @"      positionSecs: times.pos,\n"
        @"      durationSecs: times.dur,\n"
        @"      codec: info.codec,\n"
        @"      bitrateKbps: info.bitrateKbps,\n"
        @"      error: errorMsg || null\n"
        @"    };\n"
        @"    postRawMessage(payload);\n"
        @"  }\n"
        @"\n"
        @"  function stopRetry() {\n"
        @"    if (retryTimer !== null) {\n"
        @"      clearInterval(retryTimer);\n"
        @"      retryTimer = null;\n"
        @"    }\n"
        @"  }\n"
        @"\n"
        @"  function stopTelemetry() {\n"
        @"    if (telemetryTimer !== null) {\n"
        @"      clearInterval(telemetryTimer);\n"
        @"      telemetryTimer = null;\n"
        @"    }\n"
        @"  }\n"
        @"\n"
        @"  function stopPrebufferTimers() {\n"
        @"    if (prebufferPollTimer !== null) {\n"
        @"      clearInterval(prebufferPollTimer);\n"
        @"      prebufferPollTimer = null;\n"
        @"    }\n"
        @"    if (prebufferTimeoutTimer !== null) {\n"
        @"      clearTimeout(prebufferTimeoutTimer);\n"
        @"      prebufferTimeoutTimer = null;\n"
        @"    }\n"
        @"  }\n"
        @"\n"
        @"  function hasBuffered(video, minSecs) {\n"
        @"    try {\n"
        @"      if (video && video.buffered && video.buffered.length > 0) {\n"
        @"        for (var i = 0; i < video.buffered.length; i++) {\n"
        @"          if (video.buffered.start(i) <= 0.1 && video.buffered.end(i) >= minSecs) {\n"
        @"            return true;\n"
        @"          }\n"
        @"        }\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    return false;\n"
        @"  }\n"
        @"\n"
        @"  function getPlayerCurrentTime(player) {\n"
        @"    try {\n"
        @"      if (player && typeof player.getCurrentTime === 'function') {\n"
        @"        var pt = player.getCurrentTime();\n"
        @"        if (typeof pt === 'number' && isFinite(pt) && pt >= 0) return pt;\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    return 0;\n"
        @"  }\n"
        @"\n"
        @"  function hardMute(player, video) {\n"
        @"    try { if (player && typeof player.mute === 'function') player.mute(); } catch (_) {}\n"
        @"    try { if (player && typeof player.setVolume === 'function') player.setVolume(0); } catch (_) {}\n"
        @"    try {\n"
        @"      if (video) {\n"
        @"        video.muted = true;\n"
        @"        video.volume = 0;\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    try {\n"
        @"      if (preampNode && audioCtx) {\n"
        @"        preampNode.gain.setValueAtTime(0.0, audioCtx.currentTime);\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    try {\n"
        @"      if (audioCtx && audioCtx.state === 'running' && typeof audioCtx.suspend === 'function') {\n"
        @"        audioCtx.suspend().catch(function() {});\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"  }\n"
        @"\n"
        @"  function stopPlaybackHard(player, video) {\n"
        @"    try { if (player && typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}\n"
        @"    try { if (player && typeof player.stopVideo === 'function') player.stopVideo(); } catch (_) {}\n"
        @"    try { if (video && typeof video.pause === 'function') video.pause(); } catch (_) {}\n"
        @"  }\n"
        @"\n"
        @"  function applyVolumeAndMute(player, video) {\n"
        @"    if (mode !== 'active') {\n"
        @"      hardMute(player, video);\n"
        @"      return;\n"
        @"    }\n"
        @"    var vol = clampVolume(volume);\n"
        @"    try {\n"
        @"      if (player && typeof player.setVolume === 'function') {\n"
        @"        player.setVolume(Math.round(vol * 100));\n"
        @"      }\n"
        @"      if (player) {\n"
        @"        if (muted && typeof player.mute === 'function') player.mute();\n"
        @"        else if (!muted && typeof player.unMute === 'function') player.unMute();\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"    try {\n"
        @"      if (video) {\n"
        @"        video.volume = vol;\n"
        @"        video.muted = !!muted;\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"  }\n"
        @"\n"
        @"  function applyEq(video) {\n"
        @"    if (!video) return;\n"
        @"    var enabled = !!(eq && eq.enabled === true);\n"
        @"    if (!enabled) {\n"
        @"      if (mediaSource && eqVideoEl === video && audioCtx) {\n"
        @"        try {\n"
        @"          var nowOff = audioCtx.currentTime;\n"
        @"          if (preampNode) preampNode.gain.setValueAtTime(1.0, nowOff);\n"
        @"          for (var i = 0; i < filterNodes.length; i++) {\n"
        @"            filterNodes[i].gain.setValueAtTime(0.0, nowOff);\n"
        @"          }\n"
        @"          if (audioCtx.state === 'suspended' && desiredPlaying && mode === 'active') {\n"
        @"            audioCtx.resume().catch(function() {});\n"
        @"          }\n"
        @"        } catch (_) {}\n"
        @"      }\n"
        @"      return;\n"
        @"    }\n"
        @"    try {\n"
        @"      if (!audioCtx) {\n"
        @"        var Ctx = window.AudioContext || window.webkitAudioContext;\n"
        @"        if (!Ctx) return;\n"
        @"        audioCtx = new Ctx();\n"
        @"      }\n"
        @"      if (eqVideoEl !== video) {\n"
        @"        try { if (mediaSource) mediaSource.disconnect(); } catch (_) {}\n"
        @"        try { if (preampNode) preampNode.disconnect(); } catch (_) {}\n"
        @"        for (var j = 0; j < filterNodes.length; j++) {\n"
        @"          try { filterNodes[j].disconnect(); } catch (_) {}\n"
        @"        }\n"
        @"        mediaSource = audioCtx.createMediaElementSource(video);\n"
        @"        preampNode = audioCtx.createGain();\n"
        @"        filterNodes = [];\n"
        @"        mediaSource.connect(preampNode);\n"
        @"        var prev = preampNode;\n"
        @"        for (var k = 0; k < EQ_FREQS.length; k++) {\n"
        @"          var filter = audioCtx.createBiquadFilter();\n"
        @"          filter.type = 'peaking';\n"
        @"          filter.frequency.value = EQ_FREQS[k];\n"
        @"          filter.Q.value = 1.41;\n"
        @"          filter.gain.value = 0.0;\n"
        @"          prev.connect(filter);\n"
        @"          prev = filter;\n"
        @"          filterNodes.push(filter);\n"
        @"        }\n"
        @"        prev.connect(audioCtx.destination);\n"
        @"        eqVideoEl = video;\n"
        @"      }\n"
        @"      var now = audioCtx.currentTime;\n"
        @"      var preampDb = clampDb(eq.preampDb);\n"
        @"      preampNode.gain.setValueAtTime(Math.pow(10, preampDb / 20), now);\n"
        @"      var bands = Array.isArray(eq.bands) ? eq.bands : [];\n"
        @"      for (var m = 0; m < filterNodes.length; m++) {\n"
        @"        var db = m < bands.length ? clampDb(bands[m]) : 0.0;\n"
        @"        filterNodes[m].gain.setValueAtTime(db, now);\n"
        @"      }\n"
        @"      if (audioCtx.state === 'suspended' && desiredPlaying && mode === 'active') {\n"
        @"        audioCtx.resume().catch(function() {});\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"  }\n"
        @"\n"
        @"  function resumeAudioCtxIfNeeded() {\n"
        @"    if (mode !== 'active') return;\n"
        @"    try {\n"
        @"      if (audioCtx && audioCtx.state === 'suspended') {\n"
        @"        audioCtx.resume().catch(function() {});\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"  }\n"
        @"\n"
        @"  function emitEndedAndStop(player, video) {\n"
        @"    if (didEmitEnded || !active) return;\n"
        @"    didEmitEnded = true;\n"
        @"    desiredPlaying = false;\n"
        @"    active = false;\n"
        @"    window.__muzakAllowAudio = false;\n"
        @"    window.__muzakPrebuffering = false;\n"
        @"    stopRetry();\n"
        @"    stopTelemetry();\n"
        @"    hardMute(player, video);\n"
        @"    stopPlaybackHard(player, video);\n"
        @"    postEvent('ended', 'ended', null);\n"
        @"    setMode('idle');\n"
        @"  }\n"
        @"\n"
        @"  function checkEndedOrAutoAdvance(player, video, stateArg) {\n"
        @"    if (!active || didEmitEnded) return false;\n"
        @"    var isAd = isAdPlaying(player);\n"
        @"    var loadedId = getLoadedVideoId(player);\n"
        @"    var ps = (typeof stateArg === 'number' && stateArg !== -99) ? stateArg : getPlayerState(player);\n"
        @"    var matchesTarget = !!(targetVideoId && (!loadedId || loadedId === targetVideoId));\n"
        @"    var videoTime = (video && typeof video.currentTime === 'number' && isFinite(video.currentTime)) ? video.currentTime : 0;\n"
        @"    if (!isAd && matchesTarget && !(video && video.ended) && ps !== 0 && (ps === 1 || (video && !video.paused && videoTime > 0.05))) {\n"
        @"      hasStartedTarget = true;\n"
        @"    }\n"
        @"    if (hasStartedTarget && !didEmitEnded && !isAd && loadedId && targetVideoId && loadedId !== targetVideoId) {\n"
        @"      emitEndedAndStop(player, video);\n"
        @"      return true;\n"
        @"    }\n"
        @"    if (hasStartedTarget && !isAd && matchesTarget && ((video && video.ended) || ps === 0)) {\n"
        @"      emitEndedAndStop(player, video);\n"
        @"      return true;\n"
        @"    }\n"
        @"    return false;\n"
        @"  }\n"
        @"\n"
        @"  function finishPrebufferError(reason, player, video) {\n"
        @"    var vid = prebufferVideoId;\n"
        @"    var seq = prebufferSeq;\n"
        @"    stopPrebufferTimers();\n"
        @"    setMode('idle');\n"
        @"    active = false;\n"
        @"    desiredPlaying = false;\n"
        @"    prebufferVideoId = '';\n"
        @"    prebufferLoadIssued = false;\n"
        @"    prebufferIssuedAt = 0;\n"
        @"    prebufferSameTrackReload = false;\n"
        @"    hardMute(player, video);\n"
        @"    stopPlaybackHard(player, video);\n"
        @"    if (vid && seq > 0) {\n"
        @"      postRawMessage({\n"
        @"        type: 'prebufferError',\n"
        @"        videoId: vid,\n"
        @"        seq: seq,\n"
        @"        reason: reason || 'error'\n"
        @"      });\n"
        @"    }\n"
        @"  }\n"
        @"\n"
        @"  function checkPrebufferProgress(player, video) {\n"
        @"    if (mode !== 'prebuffer') return;\n"
        @"    hardMute(player, video);\n"
        @"    if (isIssuingPrebufferLoad) return;\n"
        @"    if (!isPlayerApiReady(player) || !video) return;\n"
        @"    bindElements(player, video);\n"
        @"    hardMute(player, video);\n"
        @"    if (!prebufferLoadIssued) {\n"
        @"      prebufferSameTrackReload = (getLoadedVideoId(player) === prebufferVideoId);\n"
        @"      isIssuingPrebufferLoad = true;\n"
        @"      try {\n"
        @"        player.loadVideoById({ videoId: prebufferVideoId, startSeconds: 0 });\n"
        @"        prebufferLoadIssued = true;\n"
        @"        prebufferIssuedAt = Date.now();\n"
        @"      } catch (_) {\n"
        @"        prebufferLoadIssued = false;\n"
        @"        prebufferIssuedAt = 0;\n"
        @"      } finally {\n"
        @"        isIssuingPrebufferLoad = false;\n"
        @"      }\n"
        @"      hardMute(player, video);\n"
        @"      return;\n"
        @"    }\n"
        @"    if (video.error) {\n"
        @"      var errCode = video.error.code ? video.error.code : 0;\n"
        @"      finishPrebufferError('media_error_' + errCode, player, video);\n"
        @"      return;\n"
        @"    }\n"
        @"    var loadedId = getLoadedVideoId(player);\n"
        @"    var ps = getPlayerState(player);\n"
        @"    var curVideoTime = (typeof video.currentTime === 'number' && isFinite(video.currentTime)) ? video.currentTime : 0;\n"
        @"    var elapsedSinceLoad = prebufferIssuedAt > 0 ? (Date.now() - prebufferIssuedAt) : 0;\n"
        @"    var hasValidBuffer = (video.readyState >= 2 && hasBuffered(video, 0.35));\n"
        @"    var isReady = false;\n"
        @"    if (!isAdPlaying(player) && loadedId === prebufferVideoId && !video.error) {\n"
        @"      if (prebufferSameTrackReload) {\n"
        @"        isReady = (elapsedSinceLoad >= 120 && hasValidBuffer && curVideoTime < 2.0);\n"
        @"      } else {\n"
        @"        isReady = (hasValidBuffer || (video.readyState >= 2 && curVideoTime < 2.0 && (ps === 1 || curVideoTime > 0.01)));\n"
        @"      }\n"
        @"    }\n"
        @"    if (isReady) {\n"
        @"      var readyVid = prebufferVideoId;\n"
        @"      var readySeq = prebufferSeq;\n"
        @"      setMode('prebuffered');\n"
        @"      stopPrebufferTimers();\n"
        @"      hardMute(player, video);\n"
        @"      try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}\n"
        @"      try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}\n"
        @"      if (curVideoTime > 0.02 || getPlayerCurrentTime(player) > 0.02) {\n"
        @"        try { if (typeof player.seekTo === 'function') player.seekTo(0, true); } catch (_) {}\n"
        @"        hardMute(player, video);\n"
        @"        try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}\n"
        @"        try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}\n"
        @"      }\n"
        @"      postRawMessage({\n"
        @"        type: 'prebufferReady',\n"
        @"        videoId: readyVid,\n"
        @"        seq: readySeq\n"
        @"      });\n"
        @"    }\n"
        @"  }\n"
        @"\n"
        @"  function bindElements(player, video) {\n"
        @"    if (video && !boundVideos.has(video)) {\n"
        @"      boundVideos.add(video);\n"
        @"      applyVolumeAndMute(player, video);\n"
        @"      if (mode === 'active') {\n"
        @"        applyEq(video);\n"
        @"      }\n"
        @"      var events = [\n"
        @"        'play', 'playing', 'pause', 'waiting', 'stalled', 'seeking', 'seeked',\n"
        @"        'ended', 'error', 'loadedmetadata', 'durationchange',\n"
        @"        'loadeddata', 'canplay', 'progress', 'timeupdate', 'volumechange'\n"
        @"      ];\n"
        @"      for (var i = 0; i < events.length; i++) {\n"
        @"        (function(evName) {\n"
        @"          video.addEventListener(evName, function() {\n"
        @"            var p = getPlayer();\n"
        @"            if (mode === 'prebuffer') {\n"
        @"              hardMute(p, video);\n"
        @"              if (evName === 'error') {\n"
        @"                if (!prebufferLoadIssued) return;\n"
        @"                var pbCode = (video.error && video.error.code) ? video.error.code : 0;\n"
        @"                finishPrebufferError('media_error_' + pbCode, p, video);\n"
        @"                return;\n"
        @"              }\n"
        @"              if (evName === 'loadeddata' || evName === 'canplay' || evName === 'progress' ||\n"
        @"                  evName === 'timeupdate' || evName === 'play' || evName === 'playing' ||\n"
        @"                  evName === 'volumechange') {\n"
        @"                checkPrebufferProgress(p, video);\n"
        @"              }\n"
        @"              return;\n"
        @"            }\n"
        @"            if (mode === 'prebuffered') {\n"
        @"              hardMute(p, video);\n"
        @"              if (evName === 'error') {\n"
        @"                var pbdCode = (video.error && video.error.code) ? video.error.code : 0;\n"
        @"                finishPrebufferError('media_error_' + pbdCode, p, video);\n"
        @"                return;\n"
        @"              }\n"
        @"              if (evName === 'play' || evName === 'playing' || evName === 'volumechange' ||\n"
        @"                  (evName === 'timeupdate' && (!video.paused || video.currentTime > 0.05))) {\n"
        @"                try { if (p && typeof p.pauseVideo === 'function') p.pauseVideo(); } catch (_) {}\n"
        @"                try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}\n"
        @"              }\n"
        @"              return;\n"
        @"            }\n"
        @"            if (mode !== 'active') {\n"
        @"              hardMute(p, video);\n"
        @"              if (evName === 'play' || evName === 'playing') {\n"
        @"                stopPlaybackHard(p, video);\n"
        @"              }\n"
        @"              return;\n"
        @"            }\n"
        @"            if (evName === 'loadeddata' || evName === 'canplay' || evName === 'progress' ||\n"
        @"                evName === 'timeupdate' || evName === 'volumechange') {\n"
        @"              return;\n"
        @"            }\n"
        @"            if (!active || didEmitEnded) return;\n"
        @"            if (evName === 'error') {\n"
        @"              var code = (video.error && video.error.code) ? video.error.code : 0;\n"
        @"              postEvent('error', 'error', 'HTMLMediaElement error code ' + code);\n"
        @"              return;\n"
        @"            }\n"
        @"            if (evName === 'play' || evName === 'playing') {\n"
        @"              resumeAudioCtxIfNeeded();\n"
        @"            }\n"
        @"            if (checkEndedOrAutoAdvance(p, video, -99)) return;\n"
        @"            postEvent('state', null, null);\n"
        @"          });\n"
        @"        })(events[i]);\n"
        @"      }\n"
        @"    }\n"
        @"    if (isPlayerApiReady(player) && !boundPlayers.has(player) && typeof player.addEventListener === 'function') {\n"
        @"      boundPlayers.add(player);\n"
        @"      try {\n"
        @"        player.addEventListener('onStateChange', function(state) {\n"
        @"          var v = getVideo();\n"
        @"          if (mode === 'prebuffer') {\n"
        @"            hardMute(player, v);\n"
        @"            checkPrebufferProgress(player, v);\n"
        @"            return;\n"
        @"          }\n"
        @"          if (mode === 'prebuffered') {\n"
        @"            hardMute(player, v);\n"
        @"            if (state === 1) {\n"
        @"              try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}\n"
        @"              try { if (v && typeof v.pause === 'function') v.pause(); } catch (_) {}\n"
        @"            }\n"
        @"            return;\n"
        @"          }\n"
        @"          if (mode !== 'active') {\n"
        @"            hardMute(player, v);\n"
        @"            if (state === 1) {\n"
        @"              stopPlaybackHard(player, v);\n"
        @"            }\n"
        @"            return;\n"
        @"          }\n"
        @"          if (!active || didEmitEnded) return;\n"
        @"          if (state === 1) {\n"
        @"            resumeAudioCtxIfNeeded();\n"
        @"          }\n"
        @"          if (checkEndedOrAutoAdvance(player, v, state)) return;\n"
        @"          postEvent('state', null, null);\n"
        @"        });\n"
        @"        player.addEventListener('onError', function(errCode) {\n"
        @"          var v = getVideo();\n"
        @"          if (mode === 'prebuffer') {\n"
        @"            if (!prebufferLoadIssued) return;\n"
        @"            finishPrebufferError('player_error_' + String(errCode), player, v);\n"
        @"            return;\n"
        @"          }\n"
        @"          if (mode === 'prebuffered') {\n"
        @"            finishPrebufferError('player_error_' + String(errCode), player, v);\n"
        @"            return;\n"
        @"          }\n"
        @"          if (mode !== 'active') {\n"
        @"            hardMute(player, v);\n"
        @"            return;\n"
        @"          }\n"
        @"          if (!active || didEmitEnded) return;\n"
        @"          postEvent('error', 'error', 'YouTube player error code ' + String(errCode));\n"
        @"        });\n"
        @"      } catch (_) {}\n"
        @"    }\n"
        @"  }\n"
        @"\n"
        @"  function startTelemetry() {\n"
        @"    stopTelemetry();\n"
        @"    telemetryTimer = setInterval(function() {\n"
        @"      if (mode !== 'active' || !active || didEmitEnded) {\n"
        @"        stopTelemetry();\n"
        @"        return;\n"
        @"      }\n"
        @"      var player = getPlayer();\n"
        @"      var video = getVideo();\n"
        @"      bindElements(player, video);\n"
        @"      if (checkEndedOrAutoAdvance(player, video, -99)) return;\n"
        @"      if (video && desiredPlaying && !hasStartedTarget && video.paused && !video.ended && !isAdPlaying(player) && !isTransitioning(player)) {\n"
        @"        var ps = getPlayerState(player);\n"
        @"        var nowMs = Date.now();\n"
        @"        if (ps !== 1 && ps !== 3 && playNudgeCount < 6 && (nowMs - lastPlayNudgeMs) >= 600) {\n"
        @"          playNudgeCount += 1;\n"
        @"          lastPlayNudgeMs = nowMs;\n"
        @"          try { if (player && typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}\n"
        @"          try { var pr = video.play(); if (pr && typeof pr.catch === 'function') pr.catch(function() {}); } catch (_) {}\n"
        @"        }\n"
        @"      }\n"
        @"      postEvent('state', null, null);\n"
        @"    }, 150);\n"
        @"  }\n"
        @"\n"
        @"  function enterStandbyIdle(player, video) {\n"
        @"    stopRetry();\n"
        @"    stopTelemetry();\n"
        @"    stopPrebufferTimers();\n"
        @"    setMode('idle');\n"
        @"    active = false;\n"
        @"    desiredPlaying = false;\n"
        @"    didEmitEnded = false;\n"
        @"    hasStartedTarget = false;\n"
        @"    targetVideoId = '';\n"
        @"    currentGen = 0;\n"
        @"    prebufferVideoId = '';\n"
        @"    prebufferLoadIssued = false;\n"
        @"    prebufferIssuedAt = 0;\n"
        @"    prebufferSameTrackReload = false;\n"
        @"    if (player || video) {\n"
        @"      bindElements(player, video);\n"
        @"    }\n"
        @"    hardMute(player, video);\n"
        @"    stopPlaybackHard(player, video);\n"
        @"  }\n"
        @"\n"
        @"  function startPrebuffer(cmd) {\n"
        @"    stopRetry();\n"
        @"    stopTelemetry();\n"
        @"    stopPrebufferTimers();\n"
        @"    var vid = typeof cmd.videoId === 'string' ? cmd.videoId : '';\n"
        @"    var seq = typeof cmd.seq === 'number' ? cmd.seq : 0;\n"
        @"    setMode('prebuffer');\n"
        @"    active = false;\n"
        @"    desiredPlaying = false;\n"
        @"    didEmitEnded = false;\n"
        @"    hasStartedTarget = false;\n"
        @"    targetVideoId = '';\n"
        @"    currentGen = 0;\n"
        @"    prebufferVideoId = vid;\n"
        @"    prebufferSeq = seq;\n"
        @"    prebufferLoadIssued = false;\n"
        @"    prebufferIssuedAt = 0;\n"
        @"    prebufferSameTrackReload = false;\n"
        @"\n"
        @"    var player = getPlayer();\n"
        @"    var video = getVideo();\n"
        @"    hardMute(player, video);\n"
        @"\n"
        @"    if (!vid) {\n"
        @"      finishPrebufferError('empty_video_id', player, video);\n"
        @"      return;\n"
        @"    }\n"
        @"\n"
        @"    prebufferTimeoutTimer = setTimeout(function() {\n"
        @"      if (mode !== 'prebuffer' || prebufferSeq !== seq) return;\n"
        @"      finishPrebufferError('timeout', getPlayer(), getVideo());\n"
        @"    }, 6000);\n"
        @"\n"
        @"    checkPrebufferProgress(player, video);\n"
        @"    if (mode === 'prebuffer' && prebufferSeq === seq) {\n"
        @"      prebufferPollTimer = setInterval(function() {\n"
        @"        if (mode !== 'prebuffer' || prebufferSeq !== seq) {\n"
        @"          stopPrebufferTimers();\n"
        @"          return;\n"
        @"        }\n"
        @"        checkPrebufferProgress(getPlayer(), getVideo());\n"
        @"      }, 60);\n"
        @"    }\n"
        @"  }\n"
        @"\n"
        @"  function loadTrack(cmd) {\n"
        @"    stopRetry();\n"
        @"    stopTelemetry();\n"
        @"    stopPrebufferTimers();\n"
        @"    setMode('active');\n"
        @"    prebufferVideoId = '';\n"
        @"    prebufferLoadIssued = false;\n"
        @"    prebufferIssuedAt = 0;\n"
        @"    prebufferSameTrackReload = false;\n"
        @"    currentGen = typeof cmd.generation === 'number' ? cmd.generation : 0;\n"
        @"    targetVideoId = typeof cmd.videoId === 'string' ? cmd.videoId : '';\n"
        @"    didEmitEnded = false;\n"
        @"    hasStartedTarget = false;\n"
        @"    desiredPlaying = cmd.desiredPlaying !== false;\n"
        @"    active = true;\n"
        @"    playNudgeCount = 0;\n"
        @"    lastPlayNudgeMs = 0;\n"
        @"    if (typeof cmd.volume === 'number') volume = clampVolume(cmd.volume);\n"
        @"    if (typeof cmd.muted === 'boolean') muted = cmd.muted;\n"
        @"    if (cmd.eq && typeof cmd.eq === 'object') eq = cmd.eq;\n"
        @"    var alreadyNavigated = !!cmd.alreadyNavigated;\n"
        @"    var startedAt = Date.now();\n"
        @"    var issuedLoad = false;\n"
        @"\n"
        @"    function attemptAttachAndStart() {\n"
        @"      if (mode !== 'active' || !active || didEmitEnded) {\n"
        @"        stopRetry();\n"
        @"        return true;\n"
        @"      }\n"
        @"      var player = getPlayer();\n"
        @"      var video = getVideo();\n"
        @"      if (!isPlayerApiReady(player) || !video) {\n"
        @"        if (Date.now() - startedAt > 15000) {\n"
        @"          stopRetry();\n"
        @"          active = false;\n"
        @"          postEvent('error', 'error', 'Timed out waiting for YouTube Music player');\n"
        @"          setMode('idle');\n"
        @"          return true;\n"
        @"        }\n"
        @"        return false;\n"
        @"      }\n"
        @"      bindElements(player, video);\n"
        @"      applyVolumeAndMute(player, video);\n"
        @"      applyEq(video);\n"
        @"      if (!issuedLoad) {\n"
        @"        issuedLoad = true;\n"
        @"        var loadedId = getLoadedVideoId(player);\n"
        @"        var needsLoad = !alreadyNavigated || (loadedId && loadedId !== targetVideoId);\n"
        @"        if (needsLoad) {\n"
        @"          if (!desiredPlaying && typeof player.cueVideoById === 'function') {\n"
        @"            try { player.cueVideoById({ videoId: targetVideoId, startSeconds: 0 }); } catch (_) {}\n"
        @"          } else if (typeof player.loadVideoById === 'function') {\n"
        @"            try { player.loadVideoById({ videoId: targetVideoId, startSeconds: 0 }); } catch (_) {}\n"
        @"          }\n"
        @"        }\n"
        @"      }\n"
        @"      if (desiredPlaying) {\n"
        @"        resumeAudioCtxIfNeeded();\n"
        @"        try { if (typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}\n"
        @"        try { var pr = video.play(); if (pr && typeof pr.catch === 'function') pr.catch(function() {}); } catch (_) {}\n"
        @"      } else {\n"
        @"        try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}\n"
        @"        try { video.pause(); } catch (_) {}\n"
        @"      }\n"
        @"      stopRetry();\n"
        @"      if (desiredPlaying) {\n"
        @"        startTelemetry();\n"
        @"      } else {\n"
        @"        stopTelemetry();\n"
        @"      }\n"
        @"      postEvent('state', desiredPlaying ? 'buffering' : 'paused', null);\n"
        @"      return true;\n"
        @"    }\n"
        @"\n"
        @"    if (!attemptAttachAndStart()) {\n"
        @"      retryTimer = setInterval(attemptAttachAndStart, 100);\n"
        @"    }\n"
        @"  }\n"
        @"\n"
        @"  function activateTrack(cmd) {\n"
        @"    var vid = typeof cmd.videoId === 'string' ? cmd.videoId : '';\n"
        @"    var wasPrebuffered = (mode === 'prebuffered' && prebufferVideoId === vid);\n"
        @"    var wasPrebuffering = (mode === 'prebuffer' && prebufferVideoId === vid && prebufferLoadIssued);\n"
        @"    stopRetry();\n"
        @"    stopTelemetry();\n"
        @"    stopPrebufferTimers();\n"
        @"    prebufferVideoId = '';\n"
        @"    prebufferLoadIssued = false;\n"
        @"    prebufferIssuedAt = 0;\n"
        @"    prebufferSameTrackReload = false;\n"
        @"    setMode('active');\n"
        @"    currentGen = typeof cmd.generation === 'number' ? cmd.generation : 0;\n"
        @"    targetVideoId = vid;\n"
        @"    didEmitEnded = false;\n"
        @"    hasStartedTarget = false;\n"
        @"    desiredPlaying = cmd.desiredPlaying !== false;\n"
        @"    active = true;\n"
        @"    playNudgeCount = 0;\n"
        @"    lastPlayNudgeMs = 0;\n"
        @"    if (typeof cmd.volume === 'number') volume = clampVolume(cmd.volume);\n"
        @"    if (typeof cmd.muted === 'boolean') muted = cmd.muted;\n"
        @"    if (cmd.eq && typeof cmd.eq === 'object') eq = cmd.eq;\n"
        @"\n"
        @"    var player = getPlayer();\n"
        @"    var video = getVideo();\n"
        @"    if (wasPrebuffered && isPlayerApiReady(player) && video && !video.error && getLoadedVideoId(player) === vid) {\n"
        @"      bindElements(player, video);\n"
        @"      if (computeTimes(player, video, false).pos > 0.05) {\n"
        @"        try { if (typeof player.seekTo === 'function') player.seekTo(0, true); } catch (_) {}\n"
        @"      }\n"
        @"      applyVolumeAndMute(player, video);\n"
        @"      applyEq(video);\n"
        @"      if (desiredPlaying) {\n"
        @"        resumeAudioCtxIfNeeded();\n"
        @"        try { var pr1 = video.play(); if (pr1 && typeof pr1.catch === 'function') pr1.catch(function() {}); } catch (_) {}\n"
        @"        try { if (typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}\n"
        @"        startTelemetry();\n"
        @"      } else {\n"
        @"        try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}\n"
        @"        try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}\n"
        @"        stopTelemetry();\n"
        @"      }\n"
        @"      postEvent('state', null, null);\n"
        @"      return;\n"
        @"    }\n"
        @"    if (wasPrebuffering && isPlayerApiReady(player) && video && !video.error) {\n"
        @"      bindElements(player, video);\n"
        @"      if (getLoadedVideoId(player) === targetVideoId && computeTimes(player, video, false).pos > 0.05) {\n"
        @"        try { if (typeof player.seekTo === 'function') player.seekTo(0, true); } catch (_) {}\n"
        @"      }\n"
        @"      applyVolumeAndMute(player, video);\n"
        @"      applyEq(video);\n"
        @"      if (desiredPlaying) {\n"
        @"        resumeAudioCtxIfNeeded();\n"
        @"        try { if (typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}\n"
        @"        try { var pr2 = video.play(); if (pr2 && typeof pr2.catch === 'function') pr2.catch(function() {}); } catch (_) {}\n"
        @"        startTelemetry();\n"
        @"      } else {\n"
        @"        try { if (typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}\n"
        @"        try { if (typeof video.pause === 'function') video.pause(); } catch (_) {}\n"
        @"        stopTelemetry();\n"
        @"      }\n"
        @"      postEvent('state', desiredPlaying ? 'buffering' : 'paused', null);\n"
        @"      return;\n"
        @"    }\n"
        @"    loadTrack({\n"
        @"      generation: currentGen,\n"
        @"      videoId: targetVideoId,\n"
        @"      volume: volume,\n"
        @"      muted: muted,\n"
        @"      eq: eq,\n"
        @"      desiredPlaying: desiredPlaying,\n"
        @"      alreadyNavigated: false\n"
        @"    });\n"
        @"  }\n"
        @"\n"
        @"  function dispatch(cmd) {\n"
        @"    if (!cmd || typeof cmd !== 'object') return;\n"
        @"    var action = cmd.action;\n"
        @"    if (action === 'loadTrack') {\n"
        @"      loadTrack(cmd);\n"
        @"      return;\n"
        @"    }\n"
        @"    if (action === 'prebuffer') {\n"
        @"      startPrebuffer(cmd);\n"
        @"      return;\n"
        @"    }\n"
        @"    if (action === 'activate') {\n"
        @"      activateTrack(cmd);\n"
        @"      return;\n"
        @"    }\n"
        @"    var player = getPlayer();\n"
        @"    var video = getVideo();\n"
        @"    if (action === 'standbyIdle') {\n"
        @"      enterStandbyIdle(player, video);\n"
        @"      return;\n"
        @"    }\n"
        @"    if (action === 'play') {\n"
        @"      if ((didEmitEnded || !active) && (currentGen !== 0 || targetVideoId)) {\n"
        @"        setMode('active');\n"
        @"        didEmitEnded = false;\n"
        @"        active = true;\n"
        @"        hasStartedTarget = false;\n"
        @"        playNudgeCount = 0;\n"
        @"        lastPlayNudgeMs = 0;\n"
        @"        desiredPlaying = true;\n"
        @"        applyVolumeAndMute(player, video);\n"
        @"        applyEq(video);\n"
        @"      }\n"
        @"      if (mode !== 'active') {\n"
        @"        return;\n"
        @"      }\n"
        @"      desiredPlaying = true;\n"
        @"      resumeAudioCtxIfNeeded();\n"
        @"      if (active && !didEmitEnded) {\n"
        @"        startTelemetry();\n"
        @"      }\n"
        @"      try { if (player && typeof player.playVideo === 'function') player.playVideo(); } catch (_) {}\n"
        @"      try { if (video) { var p = video.play(); if (p && typeof p.catch === 'function') p.catch(function() {}); } } catch (_) {}\n"
        @"    } else if (action === 'pause') {\n"
        @"      desiredPlaying = false;\n"
        @"      stopTelemetry();\n"
        @"      try { if (player && typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}\n"
        @"      try { if (video && typeof video.pause === 'function') video.pause(); } catch (_) {}\n"
        @"      if (mode === 'active' && active && !didEmitEnded) {\n"
        @"        postEvent('state', 'paused', null);\n"
        @"      }\n"
        @"    } else if (action === 'stop') {\n"
        @"      stopRetry();\n"
        @"      stopTelemetry();\n"
        @"      stopPrebufferTimers();\n"
        @"      setMode('idle');\n"
        @"      desiredPlaying = false;\n"
        @"      active = false;\n"
        @"      didEmitEnded = false;\n"
        @"      hasStartedTarget = false;\n"
        @"      currentGen = 0;\n"
        @"      targetVideoId = '';\n"
        @"      prebufferVideoId = '';\n"
        @"      prebufferLoadIssued = false;\n"
        @"      prebufferIssuedAt = 0;\n"
        @"      prebufferSameTrackReload = false;\n"
        @"      hardMute(player, video);\n"
        @"      stopPlaybackHard(player, video);\n"
        @"    } else if (action === 'seek') {\n"
        @"      var secs = (typeof cmd.seconds === 'number' && isFinite(cmd.seconds) && cmd.seconds >= 0) ? cmd.seconds : 0;\n"
        @"      if ((didEmitEnded || !active) && (currentGen !== 0 || targetVideoId)) {\n"
        @"        setMode('active');\n"
        @"        didEmitEnded = false;\n"
        @"        active = true;\n"
        @"        applyVolumeAndMute(player, video);\n"
        @"        applyEq(video);\n"
        @"        if (desiredPlaying) {\n"
        @"          startTelemetry();\n"
        @"        }\n"
        @"      }\n"
        @"      if (mode !== 'active') {\n"
        @"        return;\n"
        @"      }\n"
        @"      try {\n"
        @"        if (player && typeof player.seekTo === 'function') {\n"
        @"          player.seekTo(secs, true);\n"
        @"        } else if (video) {\n"
        @"          video.currentTime = secs;\n"
        @"        }\n"
        @"      } catch (_) {}\n"
        @"      if (active && !didEmitEnded) {\n"
        @"        postEvent('state', null, null);\n"
        @"      }\n"
        @"    } else if (action === 'setVolume') {\n"
        @"      if (typeof cmd.volume === 'number') {\n"
        @"        volume = clampVolume(cmd.volume);\n"
        @"        applyVolumeAndMute(player, video);\n"
        @"      }\n"
        @"    } else if (action === 'setMuted') {\n"
        @"      muted = !!cmd.muted;\n"
        @"      applyVolumeAndMute(player, video);\n"
        @"    } else if (action === 'setEq') {\n"
        @"      if (cmd.eq && typeof cmd.eq === 'object') {\n"
        @"        eq = cmd.eq;\n"
        @"        if (mode === 'active') applyEq(video);\n"
        @"      }\n"
        @"    } else if (action === 'teardown') {\n"
        @"      stopRetry();\n"
        @"      stopTelemetry();\n"
        @"      stopPrebufferTimers();\n"
        @"      setMode('idle');\n"
        @"      desiredPlaying = false;\n"
        @"      active = false;\n"
        @"      didEmitEnded = false;\n"
        @"      hasStartedTarget = false;\n"
        @"      currentGen = 0;\n"
        @"      targetVideoId = '';\n"
        @"      prebufferVideoId = '';\n"
        @"      prebufferLoadIssued = false;\n"
        @"      prebufferIssuedAt = 0;\n"
        @"      prebufferSameTrackReload = false;\n"
        @"      hardMute(player, video);\n"
        @"      stopPlaybackHard(player, video);\n"
        @"      try { if (audioCtx && typeof audioCtx.close === 'function') audioCtx.close(); } catch (_) {}\n"
        @"      audioCtx = null;\n"
        @"      eqVideoEl = null;\n"
        @"      mediaSource = null;\n"
        @"      preampNode = null;\n"
        @"      filterNodes = [];\n"
        @"    }\n"
        @"  }\n"
        @"\n"
        @"  window.__muzakPlayer = { dispatch: dispatch };\n"
        @"})();\n";
}

@interface MuzakWeakScriptMessageHandler : NSObject <WKScriptMessageHandler>
@property (nonatomic, weak) id<WKScriptMessageHandler> delegate;
- (instancetype)initWithDelegate:(id<WKScriptMessageHandler>)delegate;
@end

@implementation MuzakWeakScriptMessageHandler

- (instancetype)initWithDelegate:(id<WKScriptMessageHandler>)delegate {
    self = [super init];
    if (self != nil) {
        _delegate = delegate;
    }
    return self;
}

- (void)userContentController:(WKUserContentController *)userContentController
      didReceiveScriptMessage:(WKScriptMessage *)message {
    id<WKScriptMessageHandler> strongDelegate = self.delegate;
    if (strongDelegate != nil) {
        [strongDelegate userContentController:userContentController didReceiveScriptMessage:message];
    }
}

@end

@interface MuzakWeakCookieStoreObserver : NSObject <WKHTTPCookieStoreObserver>
@property (nonatomic, weak) id<WKHTTPCookieStoreObserver> delegate;
- (instancetype)initWithDelegate:(id<WKHTTPCookieStoreObserver>)delegate;
@end

@implementation MuzakWeakCookieStoreObserver

- (instancetype)initWithDelegate:(id<WKHTTPCookieStoreObserver>)delegate {
    self = [super init];
    if (self != nil) {
        _delegate = delegate;
    }
    return self;
}

- (void)cookiesDidChangeInCookieStore:(WKHTTPCookieStore *)cookieStore {
    id<WKHTTPCookieStoreObserver> strongDelegate = self.delegate;
    if (strongDelegate != nil) {
        [strongDelegate cookiesDidChangeInCookieStore:cookieStore];
    }
}

@end

@interface MuzakSilentWebWindow : NSWindow
@end

@implementation MuzakSilentWebWindow

- (BOOL)canBecomeKeyWindow {
    return NO;
}

- (BOOL)canBecomeMainWindow {
    return NO;
}

@end

typedef NS_ENUM(NSInteger, MuzakDeckPrebufferState) {
    MuzakDeckPrebufferStateIdle = 0,
    MuzakDeckPrebufferStateBooting = 1,
    MuzakDeckPrebufferStatePrebuffering = 2,
    MuzakDeckPrebufferStateReady = 3,
};

@interface MuzakWebKitDeck : NSObject
@property (nonatomic, copy) NSString *name;
@property (nonatomic, strong, nullable) WKWebView *webView;
@property (nonatomic, assign) BOOL pageLoaded;
@property (nonatomic, assign) BOOL isNavigatingToHome;
@property (nonatomic, assign) MuzakDeckPrebufferState prebufferState;
@property (nonatomic, copy, nullable) NSString *prebufferVideoId;
@property (nonatomic, assign) uint64_t prebufferSeq;
@property (nonatomic, copy, nullable) NSString *pendingPrebufferVideoId;
- (instancetype)initWithName:(NSString *)name;
@end

@implementation MuzakWebKitDeck

- (instancetype)initWithName:(NSString *)name {
    self = [super init];
    if (self != nil) {
        _name = [name copy];
        _pageLoaded = NO;
        _isNavigatingToHome = NO;
        _prebufferState = MuzakDeckPrebufferStateIdle;
        _prebufferSeq = 0;
    }
    return self;
}

@end

@interface MuzakWebKitPlayer : NSObject <WKScriptMessageHandler, WKNavigationDelegate, NSWindowDelegate, WKHTTPCookieStoreObserver> {
@public
    os_unfair_lock _cbLock;
    MuzakWebKitEventCallback _callback;
    void *_ctx;
    MuzakWebKitContextRelease _ctxRelease;
    BOOL _isDestroyed;
}
@property (nonatomic, strong, nullable) MuzakSilentWebWindow *hostWindow;
@property (nonatomic, strong) MuzakWebKitDeck *activeDeck;
@property (nonatomic, strong) MuzakWebKitDeck *standbyDeck;
@property (nonatomic, assign) BOOL wantsPrewarm;
@property (nonatomic, strong, nullable) NSWindow *loginWindow;
@property (nonatomic, strong, nullable) WKWebView *loginWebView;
@property (nonatomic, strong, nullable) MuzakWeakCookieStoreObserver *cookieObserver;
@property (nonatomic, weak, nullable) WKHTTPCookieStore *observedCookieStore;
@property (nonatomic, assign) uint64_t cookieSyncDebounceSeq;
@property (nonatomic, copy, nullable) NSString *lastEmittedCookieHeader;
@property (nonatomic, assign) BOOL lastEmittedFromLogin;
@property (nonatomic, assign) BOOL loginSawNonYtmNavigation;
@property (nonatomic, assign) BOOL isClearingCookies;
@property (nonatomic, assign) uint64_t clearCookiesSeq;
@property (nonatomic, assign) NSInteger cookieSeedPendingCount;
@property (nonatomic, assign) uint64_t cookieSeedGeneration;
@property (nonatomic, assign) uint64_t cookieSeedTimedOutGeneration;
@property (nonatomic, assign) BOOL needsNavigationAfterCookies;
@property (nonatomic, strong, nullable) NSMutableDictionary *pendingLoad;
@property (nonatomic, assign) uint64_t currentGeneration;
@property (nonatomic, assign) uint64_t loadSequence;
@property (nonatomic, copy, nullable) NSString *currentVideoId;
@property (nonatomic, assign) float latestVolume;
@property (nonatomic, assign) BOOL latestMuted;
@property (nonatomic, assign) BOOL latestDesiredPlaying;
@property (nonatomic, strong) NSDictionary *latestEq;
@end

@implementation MuzakWebKitPlayer

- (instancetype)initWithCallback:(MuzakWebKitEventCallback)callback
                             ctx:(void *)ctx
                      ctxRelease:(MuzakWebKitContextRelease)ctxRelease {
    self = [super init];
    if (self != nil) {
        _cbLock = OS_UNFAIR_LOCK_INIT;
        _callback = callback;
        _ctx = ctx;
        _ctxRelease = ctxRelease;
        _isDestroyed = NO;
        _activeDeck = [[MuzakWebKitDeck alloc] initWithName:@"DeckA"];
        _standbyDeck = [[MuzakWebKitDeck alloc] initWithName:@"DeckB"];
        _wantsPrewarm = NO;
        _cookieSyncDebounceSeq = 0;
        _lastEmittedFromLogin = NO;
        _loginSawNonYtmNavigation = NO;
        _isClearingCookies = NO;
        _clearCookiesSeq = 0;
        _cookieSeedPendingCount = 0;
        _cookieSeedGeneration = 0;
        _cookieSeedTimedOutGeneration = 0;
        _needsNavigationAfterCookies = NO;
        _currentGeneration = 0;
        _loadSequence = 0;
        _latestVolume = 1.0f;
        _latestMuted = NO;
        _latestDesiredPlaying = NO;
        _latestEq = muzak_default_eq_dict();
    }
    return self;
}

- (void)dealloc {
    if (_ctx != NULL && _ctxRelease != NULL) {
        _ctxRelease(_ctx);
        _ctx = NULL;
        _ctxRelease = NULL;
    }
}

- (BOOL)isDestroyed {
    os_unfair_lock_lock(&_cbLock);
    BOOL destroyed = _isDestroyed;
    os_unfair_lock_unlock(&_cbLock);
    return destroyed;
}

- (void)invalidateCallback {
    os_unfair_lock_lock(&_cbLock);
    _isDestroyed = YES;
    _callback = NULL;
    os_unfair_lock_unlock(&_cbLock);
}

- (void)emitJsonString:(NSString *)jsonString {
    if (jsonString == nil || jsonString.length == 0) {
        return;
    }
    const char *utf8 = [jsonString UTF8String];
    if (utf8 == NULL) {
        return;
    }
    os_unfair_lock_lock(&_cbLock);
    BOOL destroyed = _isDestroyed;
    MuzakWebKitEventCallback cb = _callback;
    void *ctx = _ctx;
    os_unfair_lock_unlock(&_cbLock);
    if (!destroyed && cb != NULL) {
        cb(ctx, utf8);
    }
}

- (void)emitErrorForGeneration:(uint64_t)generation
                       videoId:(NSString *)videoId
                       message:(NSString *)message {
    NSDictionary *payload = @{
        @"type": @"error",
        @"generation": @(generation),
        @"videoId": videoId != nil ? videoId : @"",
        @"status": @"error",
        @"positionSecs": @(0.0),
        @"durationSecs": @(0.0),
        @"codec": [NSNull null],
        @"bitrateKbps": [NSNull null],
        @"error": message != nil ? message : @"Unknown WebKit error",
    };
    NSString *json = muzak_serialize_js_json(payload);
    [self emitJsonString:json];
}

- (WKHTTPCookieStore *)activeCookieStoreOnMain {
    if (self.activeDeck.webView != nil) {
        return self.activeDeck.webView.configuration.websiteDataStore.httpCookieStore;
    }
    if (self.standbyDeck.webView != nil) {
        return self.standbyDeck.webView.configuration.websiteDataStore.httpCookieStore;
    }
    return [WKWebsiteDataStore defaultDataStore].httpCookieStore;
}

- (void)ensureCookieObserverOnMain {
    if ([self isDestroyed]) {
        return;
    }
    WKHTTPCookieStore *cookieStore = [self activeCookieStoreOnMain];
    if (cookieStore == nil) {
        return;
    }
    if (self.cookieObserver != nil && self.observedCookieStore == cookieStore) {
        return;
    }
    if (self.cookieObserver != nil && self.observedCookieStore != nil) {
        [self.observedCookieStore removeObserver:self.cookieObserver];
    }
    if (self.cookieObserver == nil) {
        self.cookieObserver = [[MuzakWeakCookieStoreObserver alloc] initWithDelegate:self];
    }
    [cookieStore addObserver:self.cookieObserver];
    self.observedCookieStore = cookieStore;
}

- (void)emitFormattedCookiesIfChangedOnMain:(NSString *)header
                                  fromLogin:(BOOL)fromLogin
                             allowUnchanged:(BOOL)allowUnchanged {
    if ([self isDestroyed] ||
        self.isClearingCookies ||
        self.cookieSeedPendingCount > 0 ||
        header == nil ||
        header.length == 0) {
        return;
    }
    BOOL isSameHeader = (self.lastEmittedCookieHeader != nil &&
                         [self.lastEmittedCookieHeader isEqualToString:header]);
    if (isSameHeader) {
        if (!fromLogin || !allowUnchanged || self.lastEmittedFromLogin) {
            return;
        }
    }
    self.lastEmittedCookieHeader = header;
    self.lastEmittedFromLogin = fromLogin;
    NSDictionary *payload = @{
        @"type": @"cookies",
        @"cookieHeader": header,
        @"fromLogin": @(fromLogin),
    };
    NSString *json = muzak_serialize_js_json(payload);
    [self emitJsonString:json];
}

- (void)exportCookiesFromStoreOnMainWithFromLogin:(BOOL)fromLogin
                                   allowUnchanged:(BOOL)allowUnchanged {
    if ([self isDestroyed] || self.isClearingCookies || self.cookieSeedPendingCount > 0) {
        return;
    }
    [self ensureCookieObserverOnMain];
    WKHTTPCookieStore *cookieStore = [self activeCookieStoreOnMain];
    if (cookieStore == nil) {
        return;
    }
    uint64_t clearSeq = self.clearCookiesSeq;
    uint64_t seedGen = self.cookieSeedGeneration;
    [cookieStore getAllCookies:^(NSArray<NSHTTPCookie *> *cookies) {
        muzak_run_on_main(^{
            if ([self isDestroyed] ||
                self.isClearingCookies ||
                self.cookieSeedPendingCount > 0 ||
                self.clearCookiesSeq != clearSeq ||
                self.cookieSeedGeneration != seedGen) {
                return;
            }
            NSString *header = muzak_format_ytm_cookies(cookies);
            [self emitFormattedCookiesIfChangedOnMain:header
                                            fromLogin:fromLogin
                                       allowUnchanged:allowUnchanged];
        });
    }];
}

- (void)ensureHostWindowOnMain {
    if ([self isDestroyed] || self.hostWindow != nil) {
        return;
    }
    NSRect winFrame = NSMakeRect(-10000.0, -10000.0, 320.0, 180.0);
    MuzakSilentWebWindow *hostWindow =
        [[MuzakSilentWebWindow alloc] initWithContentRect:winFrame
                                                styleMask:NSWindowStyleMaskBorderless
                                                  backing:NSBackingStoreBuffered
                                                    defer:NO];
    hostWindow.alphaValue = 0.0;
    hostWindow.ignoresMouseEvents = YES;
    hostWindow.opaque = NO;
    hostWindow.releasedWhenClosed = NO;
    hostWindow.hasShadow = NO;
    hostWindow.excludedFromWindowsMenu = YES;
    hostWindow.collectionBehavior =
        NSWindowCollectionBehaviorIgnoresCycle |
        NSWindowCollectionBehaviorTransient |
        NSWindowCollectionBehaviorStationary;

    NSView *container = [[NSView alloc] initWithFrame:NSMakeRect(0.0, 0.0, 320.0, 180.0)];
    hostWindow.contentView = container;
    [hostWindow orderBack:nil];
    self.hostWindow = hostWindow;
}

- (void)ensureDeckWebViewOnMain:(MuzakWebKitDeck *)deck {
    if ([self isDestroyed] || deck == nil) {
        return;
    }
    if (deck.webView != nil) {
        [self ensureCookieObserverOnMain];
        return;
    }
    [self ensureHostWindowOnMain];
    if (self.hostWindow == nil || self.hostWindow.contentView == nil) {
        return;
    }

    WKWebViewConfiguration *config = [[WKWebViewConfiguration alloc] init];
    config.websiteDataStore = [WKWebsiteDataStore defaultDataStore];
    config.mediaTypesRequiringUserActionForPlayback = WKAudiovisualMediaTypeNone;
    config.applicationNameForUserAgent = kMuzakSafariUserAgentSuffix;

    WKUserContentController *ucc = config.userContentController;
    MuzakWeakScriptMessageHandler *weakHandler = [[MuzakWeakScriptMessageHandler alloc] initWithDelegate:self];
    [ucc addScriptMessageHandler:weakHandler name:kMuzakScriptHandlerName];

    WKUserScript *mediaSessionScript =
        [[WKUserScript alloc] initWithSource:muzak_media_session_neutralizer_script()
                               injectionTime:WKUserScriptInjectionTimeAtDocumentStart
                            forMainFrameOnly:YES];
    [ucc addUserScript:mediaSessionScript];

    WKUserScript *controllerScript =
        [[WKUserScript alloc] initWithSource:muzak_controller_script()
                               injectionTime:WKUserScriptInjectionTimeAtDocumentEnd
                            forMainFrameOnly:YES];
    [ucc addUserScript:controllerScript];

    NSRect webFrame = NSMakeRect(0.0, 0.0, 320.0, 180.0);
    WKWebView *webView = [[WKWebView alloc] initWithFrame:webFrame configuration:config];
    webView.navigationDelegate = self;
    [self.hostWindow.contentView addSubview:webView];

    deck.webView = webView;
    [self ensureCookieObserverOnMain];
}

- (BOOL)isDeckOnYtmHost:(MuzakWebKitDeck *)deck {
    if (deck == nil || deck.webView == nil || deck.webView.URL == nil || deck.webView.URL.host == nil) {
        return NO;
    }
    return [deck.webView.URL.host caseInsensitiveCompare:kMuzakYtmHost] == NSOrderedSame;
}

- (void)dispatchCommandOnMain:(NSDictionary *)command toDeck:(MuzakWebKitDeck *)deck {
    if ([self isDestroyed] || deck == nil || deck.webView == nil) {
        return;
    }
    NSString *json = muzak_serialize_js_json(command);
    if (json == nil) {
        return;
    }
    NSString *js = [NSString stringWithFormat:@"window.__muzakPlayer && window.__muzakPlayer.dispatch(%@);", json];
    [deck.webView evaluateJavaScript:js completionHandler:nil];
}

- (void)dispatchCommandToActiveOnMain:(NSDictionary *)command {
    [self dispatchCommandOnMain:command toDeck:self.activeDeck];
}

- (void)silenceDeckOnMain:(MuzakWebKitDeck *)deck
                   action:(NSString *)action
               completion:(void (^ _Nullable)(void))completion {
    if (deck == nil || deck.webView == nil) {
        if (completion != nil) {
            completion();
        }
        return;
    }
    NSString *cmdJson = muzak_serialize_js_json(@{ @"action": action });
    NSString *dispatchPart = cmdJson != nil
        ? [NSString stringWithFormat:@"try{if(window.__muzakPlayer){window.__muzakPlayer.dispatch(%@);}}catch(_){}", cmdJson]
        : @"";
    NSString *js = [NSString stringWithFormat:
        @"(function(){"
        @"try{window.__muzakAllowAudio=false;window.__muzakPrebuffering=false;}catch(_){}"
        @"%@"
        @"try{var p=document.getElementById('movie_player');if(p){"
        @"try{if(typeof p.mute==='function')p.mute();}catch(_){}"
        @"try{if(typeof p.setVolume==='function')p.setVolume(0);}catch(_){}"
        @"try{if(typeof p.pauseVideo==='function')p.pauseVideo();}catch(_){}"
        @"try{if(typeof p.stopVideo==='function')p.stopVideo();}catch(_){}"
        @"}}catch(_){}"
        @"try{var els=document.querySelectorAll('video,audio');for(var i=0;i<els.length;i++){"
        @"try{els[i].muted=true;els[i].volume=0;if(typeof els[i].pause==='function')els[i].pause();}catch(_){}"
        @"}}catch(_){}"
        @"})();",
        dispatchPart];
    [deck.webView evaluateJavaScript:js completionHandler:^(id _Nullable result, NSError * _Nullable error) {
        (void)result;
        (void)error;
        if (completion != nil) {
            muzak_run_on_main(completion);
        }
    }];
}

- (void)silenceDeckOnMain:(MuzakWebKitDeck *)deck completion:(void (^ _Nullable)(void))completion {
    [self silenceDeckOnMain:deck action:@"standbyIdle" completion:completion];
}

- (BOOL)isVideoIdActiveOrPendingOnMain:(NSString *)validVideoId {
    if (validVideoId == nil || validVideoId.length == 0) {
        return NO;
    }
    NSString *pendingVideoId = self.pendingLoad != nil ? self.pendingLoad[@"videoId"] : nil;
    if (pendingVideoId != nil && [pendingVideoId isEqualToString:validVideoId]) {
        return YES;
    }
    if (self.latestDesiredPlaying &&
        self.currentVideoId != nil &&
        [self.currentVideoId isEqualToString:validVideoId]) {
        return YES;
    }
    return NO;
}

- (void)resetStandbyDeckOnMain:(BOOL)clearPendingPrebuffer {
    MuzakWebKitDeck *deck = self.standbyDeck;
    if (deck == nil) {
        return;
    }
    deck.prebufferSeq += 1;
    deck.prebufferState = MuzakDeckPrebufferStateIdle;
    deck.prebufferVideoId = nil;
    if (clearPendingPrebuffer) {
        deck.pendingPrebufferVideoId = nil;
    }
    if (deck.pageLoaded && deck.webView != nil) {
        [self dispatchCommandOnMain:@{ @"action": @"standbyIdle" } toDeck:deck];
    }
}

- (void)startPrebufferOnStandbyOnMain:(NSString *)validVideoId {
    if ([self isDestroyed] || validVideoId == nil || validVideoId.length == 0) {
        return;
    }
    MuzakWebKitDeck *standby = self.standbyDeck;
    if (standby == nil) {
        return;
    }
    if (!standby.pageLoaded || ![self isDeckOnYtmHost:standby]) {
        standby.pendingPrebufferVideoId = validVideoId;
        [self ensureStandbyDeckBootedOnMain];
        return;
    }
    standby.prebufferSeq += 1;
    standby.prebufferState = MuzakDeckPrebufferStatePrebuffering;
    standby.prebufferVideoId = validVideoId;
    standby.pendingPrebufferVideoId = nil;
    [self dispatchCommandOnMain:@{
        @"action": @"prebuffer",
        @"videoId": validVideoId,
        @"seq": @(standby.prebufferSeq),
    } toDeck:standby];
}

- (void)ensureStandbyDeckBootedOnMain {
    if ([self isDestroyed] || self.cookieSeedPendingCount > 0 || self.isClearingCookies) {
        return;
    }
    MuzakWebKitDeck *standby = self.standbyDeck;
    if (standby == nil) {
        return;
    }
    [self ensureDeckWebViewOnMain:standby];
    if (standby.webView == nil) {
        return;
    }
    if (standby.pageLoaded && [self isDeckOnYtmHost:standby]) {
        NSString *pendingVid = standby.pendingPrebufferVideoId;
        if (pendingVid != nil) {
            if ([self isVideoIdActiveOrPendingOnMain:pendingVid]) {
                standby.pendingPrebufferVideoId = nil;
            } else {
                [self startPrebufferOnStandbyOnMain:pendingVid];
            }
        }
        return;
    }
    if (standby.isNavigatingToHome) {
        return;
    }
    NSURL *url = [NSURL URLWithString:@"https://music.youtube.com"];
    if (url == nil) {
        return;
    }
    standby.isNavigatingToHome = YES;
    standby.pageLoaded = NO;
    standby.prebufferState = MuzakDeckPrebufferStateBooting;
    standby.prebufferVideoId = nil;
    [standby.webView loadRequest:[NSURLRequest requestWithURL:url]];
}

- (void)startPrewarmIfNeededOnMain {
    if ([self isDestroyed] || self.cookieSeedPendingCount > 0 || self.isClearingCookies) {
        return;
    }
    [self ensureDeckWebViewOnMain:self.activeDeck];
    if (self.pendingLoad == nil &&
        !self.activeDeck.pageLoaded &&
        !self.activeDeck.isNavigatingToHome &&
        self.activeDeck.webView != nil &&
        self.activeDeck.webView.URL == nil) {
        NSURL *url = [NSURL URLWithString:@"https://music.youtube.com"];
        if (url != nil) {
            self.activeDeck.isNavigatingToHome = YES;
            self.activeDeck.pageLoaded = NO;
            [self.activeDeck.webView loadRequest:[NSURLRequest requestWithURL:url]];
        }
    }
    if (self.activeDeck.pageLoaded && [self isDeckOnYtmHost:self.activeDeck]) {
        [self ensureStandbyDeckBootedOnMain];
    }
}

- (void)prewarmOnMain {
    if ([self isDestroyed]) {
        return;
    }
    self.wantsPrewarm = YES;
    [self ensureCookieObserverOnMain];
    if (self.cookieSeedPendingCount > 0 || self.isClearingCookies) {
        return;
    }
    [self startPrewarmIfNeededOnMain];
}

- (void)prebufferOnMain:(NSString *)videoId {
    if ([self isDestroyed]) {
        return;
    }
    NSString *validVideoId = muzak_validate_video_id(videoId);
    if (validVideoId == nil) {
        return;
    }
    if ([self isVideoIdActiveOrPendingOnMain:validVideoId]) {
        return;
    }
    MuzakWebKitDeck *standby = self.standbyDeck;
    if ((standby.prebufferState == MuzakDeckPrebufferStatePrebuffering ||
         standby.prebufferState == MuzakDeckPrebufferStateReady) &&
        standby.prebufferVideoId != nil &&
        [standby.prebufferVideoId isEqualToString:validVideoId]) {
        return;
    }
    if (standby.pendingPrebufferVideoId != nil &&
        [standby.pendingPrebufferVideoId isEqualToString:validVideoId]) {
        return;
    }
    if (self.cookieSeedPendingCount > 0 || self.isClearingCookies) {
        standby.pendingPrebufferVideoId = validVideoId;
        return;
    }
    if (standby.pageLoaded && [self isDeckOnYtmHost:standby]) {
        [self startPrebufferOnStandbyOnMain:validVideoId];
    } else {
        standby.pendingPrebufferVideoId = validVideoId;
        [self ensureStandbyDeckBootedOnMain];
    }
}

- (void)navigateActiveDeckToVideoOnMain:(NSString *)videoId generation:(uint64_t)generation {
    if ([self isDestroyed]) {
        return;
    }
    [self ensureDeckWebViewOnMain:self.activeDeck];
    NSString *validVideoId = muzak_validate_video_id(videoId);
    if (validVideoId == nil) {
        NSString *reportedId = videoId != nil
            ? [videoId stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]]
            : @"";
        dispatch_async(dispatch_get_main_queue(), ^{
            if (![self isDestroyed]) {
                [self emitErrorForGeneration:generation videoId:reportedId message:@"Invalid video ID"];
            }
        });
        return;
    }
    NSString *urlString = [NSString stringWithFormat:@"https://music.youtube.com/watch?v=%@", validVideoId];
    NSURL *url = [NSURL URLWithString:urlString];
    if (url == nil) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (![self isDestroyed]) {
                [self emitErrorForGeneration:generation videoId:validVideoId message:@"Failed to construct YouTube Music URL"];
            }
        });
        return;
    }
    self.activeDeck.pageLoaded = NO;
    self.activeDeck.isNavigatingToHome = NO;
    NSURLRequest *request = [NSURLRequest requestWithURL:url];
    [self.activeDeck.webView loadRequest:request];
}

- (void)flushPendingLoadAfterCookiesOnMain {
    if ([self isDestroyed]) {
        return;
    }
    if (self.cookieSeedPendingCount > 0 || self.isClearingCookies) {
        return;
    }
    if (self.pendingLoad != nil) {
        if (self.needsNavigationAfterCookies) {
            self.needsNavigationAfterCookies = NO;
            NSString *videoId = self.pendingLoad[@"videoId"];
            uint64_t gen = [self.pendingLoad[@"generation"] unsignedLongLongValue];
            [self navigateActiveDeckToVideoOnMain:videoId generation:gen];
        } else if (self.activeDeck.pageLoaded && [self isDeckOnYtmHost:self.activeDeck]) {
            NSMutableDictionary *cmd = [self.pendingLoad mutableCopy];
            cmd[@"volume"] = @(self.latestVolume);
            cmd[@"muted"] = @(self.latestMuted);
            cmd[@"eq"] = self.latestEq;
            cmd[@"desiredPlaying"] = @(self.latestDesiredPlaying);
            self.loadSequence += 1;
            self.pendingLoad = nil;
            [self dispatchCommandToActiveOnMain:cmd];
        }
    }
    if (self.wantsPrewarm) {
        [self startPrewarmIfNeededOnMain];
    }
    NSString *pendingPrebuffer = self.standbyDeck.pendingPrebufferVideoId;
    if (pendingPrebuffer != nil) {
        if ([self isVideoIdActiveOrPendingOnMain:pendingPrebuffer]) {
            self.standbyDeck.pendingPrebufferVideoId = nil;
        } else if (self.standbyDeck.pageLoaded && [self isDeckOnYtmHost:self.standbyDeck]) {
            [self startPrebufferOnStandbyOnMain:pendingPrebuffer];
        } else {
            [self ensureStandbyDeckBootedOnMain];
        }
    }
}

- (void)seedCookiesOnMain:(NSString *)cookieHeader forceOverwrite:(BOOL)forceOverwrite {
    if ([self isDestroyed]) {
        return;
    }
    [self ensureCookieObserverOnMain];
    WKHTTPCookieStore *cookieStore = [self activeCookieStoreOnMain];
    if (cookieStore == nil) {
        return;
    }

    if (forceOverwrite) {
        NSArray<NSHTTPCookie *> *cookies = muzak_parse_cookies(cookieHeader);
        if (cookies.count == 0) {
            return;
        }
        [self resetStandbyDeckOnMain:YES];
        self.clearCookiesSeq += 1;
        self.isClearingCookies = NO;
        self.cookieSyncDebounceSeq += 1;
        self.cookieSeedTimedOutGeneration = self.cookieSeedGeneration;
        self.cookieSeedPendingCount = 0;
        self.cookieSeedGeneration += 1;
        uint64_t seedGen = self.cookieSeedGeneration;
        self.lastEmittedCookieHeader = nil;
        self.lastEmittedFromLogin = NO;
        self.cookieSeedPendingCount = 1;

        dispatch_after(
            dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2.5 * NSEC_PER_SEC)),
            dispatch_get_main_queue(),
            ^{
                if ([self isDestroyed] || self.cookieSeedGeneration != seedGen) {
                    return;
                }
                if (self.cookieSeedPendingCount > 0) {
                    self.cookieSeedTimedOutGeneration = seedGen;
                    self.cookieSeedPendingCount = 0;
                    [self flushPendingLoadAfterCookiesOnMain];
                }
            });

        void (^applyNewCookies)(void) = ^{
            if ([self isDestroyed] ||
                self.isClearingCookies ||
                seedGen != self.cookieSeedGeneration ||
                seedGen <= self.cookieSeedTimedOutGeneration) {
                return;
            }
            self.cookieSeedPendingCount = (NSInteger)cookies.count;
            for (NSHTTPCookie *cookie in cookies) {
                [cookieStore setCookie:cookie completionHandler:^{
                    muzak_run_on_main(^{
                        if ([self isDestroyed] ||
                            self.isClearingCookies ||
                            seedGen != self.cookieSeedGeneration ||
                            seedGen <= self.cookieSeedTimedOutGeneration) {
                            return;
                        }
                        if (self.cookieSeedPendingCount > 0) {
                            self.cookieSeedPendingCount -= 1;
                        }
                        if (self.cookieSeedPendingCount <= 0) {
                            self.cookieSeedPendingCount = 0;
                            [self flushPendingLoadAfterCookiesOnMain];
                        }
                    });
                }];
            }
        };

        [cookieStore getAllCookies:^(NSArray<NSHTTPCookie *> *existingCookies) {
            muzak_run_on_main(^{
                if ([self isDestroyed] ||
                    self.isClearingCookies ||
                    seedGen != self.cookieSeedGeneration ||
                    seedGen <= self.cookieSeedTimedOutGeneration) {
                    return;
                }
                NSMutableArray<NSHTTPCookie *> *toDelete = [NSMutableArray array];
                for (NSHTTPCookie *cookie in existingCookies) {
                    if (muzak_is_clearable_auth_domain(cookie.domain)) {
                        [toDelete addObject:cookie];
                    }
                }
                if (toDelete.count == 0) {
                    applyNewCookies();
                    return;
                }
                self.cookieSeedPendingCount = (NSInteger)toDelete.count + (NSInteger)cookies.count;
                __block NSInteger remainingDeletes = (NSInteger)toDelete.count;
                for (NSHTTPCookie *cookie in toDelete) {
                    [cookieStore deleteCookie:cookie completionHandler:^{
                        muzak_run_on_main(^{
                            if ([self isDestroyed] ||
                                self.isClearingCookies ||
                                seedGen != self.cookieSeedGeneration ||
                                seedGen <= self.cookieSeedTimedOutGeneration) {
                                return;
                            }
                            if (self.cookieSeedPendingCount > 0) {
                                self.cookieSeedPendingCount -= 1;
                            }
                            remainingDeletes -= 1;
                            if (remainingDeletes <= 0) {
                                applyNewCookies();
                            }
                        });
                    }];
                }
            });
        }];
        return;
    }

    if (self.isClearingCookies) {
        return;
    }

    self.cookieSeedTimedOutGeneration = self.cookieSeedGeneration;
    self.cookieSeedGeneration += 1;
    uint64_t seedGen = self.cookieSeedGeneration;
    self.cookieSeedPendingCount = 1;
    dispatch_after(
        dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2.5 * NSEC_PER_SEC)),
        dispatch_get_main_queue(),
        ^{
            if ([self isDestroyed] || self.cookieSeedGeneration != seedGen) {
                return;
            }
            if (self.cookieSeedPendingCount > 0) {
                self.cookieSeedTimedOutGeneration = seedGen;
                self.cookieSeedPendingCount = 0;
                [self flushPendingLoadAfterCookiesOnMain];
            }
        });

    [cookieStore getAllCookies:^(NSArray<NSHTTPCookie *> *existingCookies) {
        muzak_run_on_main(^{
            if ([self isDestroyed] ||
                self.isClearingCookies ||
                seedGen != self.cookieSeedGeneration ||
                seedGen <= self.cookieSeedTimedOutGeneration) {
                return;
            }
            NSString *liveHeader = muzak_format_ytm_cookies(existingCookies);
            if (liveHeader != nil && liveHeader.length > 0) {
                self.cookieSeedPendingCount = 0;
                [self flushPendingLoadAfterCookiesOnMain];
                [self emitFormattedCookiesIfChangedOnMain:liveHeader fromLogin:NO allowUnchanged:NO];
                return;
            }

            NSArray<NSHTTPCookie *> *cookies = muzak_parse_cookies(cookieHeader);
            if (cookies.count == 0) {
                self.cookieSeedPendingCount = 0;
                [self flushPendingLoadAfterCookiesOnMain];
                return;
            }

            self.cookieSeedPendingCount = (NSInteger)cookies.count;
            for (NSHTTPCookie *cookie in cookies) {
                [cookieStore setCookie:cookie completionHandler:^{
                    muzak_run_on_main(^{
                        if ([self isDestroyed] ||
                            self.isClearingCookies ||
                            seedGen != self.cookieSeedGeneration ||
                            seedGen <= self.cookieSeedTimedOutGeneration) {
                            return;
                        }
                        if (self.cookieSeedPendingCount > 0) {
                            self.cookieSeedPendingCount -= 1;
                        }
                        if (self.cookieSeedPendingCount <= 0) {
                            self.cookieSeedPendingCount = 0;
                            [self flushPendingLoadAfterCookiesOnMain];
                        }
                    });
                }];
            }
        });
    }];
}

- (void)clearCookiesOnMain {
    if ([self isDestroyed]) {
        return;
    }
    [self resetStandbyDeckOnMain:YES];
    self.isClearingCookies = YES;
    self.clearCookiesSeq += 1;
    uint64_t clearSeq = self.clearCookiesSeq;
    self.cookieSyncDebounceSeq += 1;
    self.lastEmittedCookieHeader = nil;
    self.lastEmittedFromLogin = NO;
    self.cookieSeedGeneration += 1;
    self.cookieSeedTimedOutGeneration = self.cookieSeedGeneration;
    self.cookieSeedPendingCount = 0;

    WKHTTPCookieStore *cookieStore = [self activeCookieStoreOnMain];
    if (cookieStore == nil) {
        self.isClearingCookies = NO;
        [self flushPendingLoadAfterCookiesOnMain];
        return;
    }

    dispatch_after(
        dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2.5 * NSEC_PER_SEC)),
        dispatch_get_main_queue(),
        ^{
            if ([self isDestroyed] || self.clearCookiesSeq != clearSeq) {
                return;
            }
            if (self.isClearingCookies) {
                self.isClearingCookies = NO;
                [self flushPendingLoadAfterCookiesOnMain];
            }
        });

    [cookieStore getAllCookies:^(NSArray<NSHTTPCookie *> *cookies) {
        muzak_run_on_main(^{
            if ([self isDestroyed] || self.clearCookiesSeq != clearSeq) {
                return;
            }
            NSMutableArray<NSHTTPCookie *> *toDelete = [NSMutableArray array];
            for (NSHTTPCookie *cookie in cookies) {
                if (muzak_is_clearable_auth_domain(cookie.domain)) {
                    [toDelete addObject:cookie];
                }
            }
            if (toDelete.count == 0) {
                self.isClearingCookies = NO;
                [self flushPendingLoadAfterCookiesOnMain];
                return;
            }
            __block NSInteger remaining = (NSInteger)toDelete.count;
            for (NSHTTPCookie *cookie in toDelete) {
                [cookieStore deleteCookie:cookie completionHandler:^{
                    muzak_run_on_main(^{
                        if ([self isDestroyed] || self.clearCookiesSeq != clearSeq) {
                            return;
                        }
                        remaining -= 1;
                        if (remaining <= 0) {
                            self.isClearingCookies = NO;
                            [self flushPendingLoadAfterCookiesOnMain];
                        }
                    });
                }];
            }
        });
    }];
}

- (void)loadAndPlayOnMainWithGeneration:(uint64_t)generation
                                videoId:(NSString *)videoId
                                 volume:(float)volume
                                  muted:(BOOL)muted
                                 eqJson:(NSString *)eqJson {
    if ([self isDestroyed]) {
        return;
    }
    float clampedVol = muzak_clamp_volume(volume);
    NSDictionary *eqDict = muzak_parse_eq_json(eqJson);

    NSString *validVideoId = muzak_validate_video_id(videoId);
    if (validVideoId == nil) {
        self.pendingLoad = nil;
        self.needsNavigationAfterCookies = NO;
        NSString *reportedId = videoId != nil
            ? [videoId stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]]
            : @"";
        dispatch_async(dispatch_get_main_queue(), ^{
            if (![self isDestroyed]) {
                [self emitErrorForGeneration:generation videoId:reportedId message:@"Invalid video ID"];
            }
        });
        return;
    }

    self.currentGeneration = generation;
    self.loadSequence += 1;
    self.currentVideoId = validVideoId;
    self.latestVolume = clampedVol;
    self.latestMuted = muted;
    self.latestDesiredPlaying = YES;
    self.latestEq = eqDict;

    BOOL canFlipToStandby =
        self.cookieSeedPendingCount == 0 &&
        !self.isClearingCookies &&
        self.standbyDeck.pageLoaded &&
        [self isDeckOnYtmHost:self.standbyDeck] &&
        (self.standbyDeck.prebufferState == MuzakDeckPrebufferStateReady ||
         self.standbyDeck.prebufferState == MuzakDeckPrebufferStatePrebuffering) &&
        self.standbyDeck.prebufferVideoId != nil &&
        [self.standbyDeck.prebufferVideoId isEqualToString:validVideoId];

    if (canFlipToStandby) {
        self.pendingLoad = nil;
        self.needsNavigationAfterCookies = NO;

        uint64_t expectedSeq = self.loadSequence;
        MuzakWebKitDeck *oldActive = self.activeDeck;
        MuzakWebKitDeck *promoted = self.standbyDeck;

        oldActive.isNavigatingToHome = NO;
        oldActive.prebufferSeq += 1;
        oldActive.prebufferState = MuzakDeckPrebufferStateIdle;
        oldActive.prebufferVideoId = nil;
        oldActive.pendingPrebufferVideoId = nil;

        self.activeDeck = promoted;
        self.standbyDeck = oldActive;

        promoted.prebufferSeq += 1;
        promoted.prebufferState = MuzakDeckPrebufferStateIdle;
        promoted.prebufferVideoId = nil;
        promoted.pendingPrebufferVideoId = nil;

        __block BOOL dispatched = NO;
        void (^dispatchActivate)(void) = ^{
            if (dispatched || [self isDestroyed] || self.loadSequence != expectedSeq || self.activeDeck != promoted) {
                return;
            }
            dispatched = YES;
            NSDictionary *activateCmd = @{
                @"action": @"activate",
                @"generation": @(generation),
                @"videoId": validVideoId,
                @"volume": @(self.latestVolume),
                @"muted": @(self.latestMuted),
                @"eq": self.latestEq,
                @"desiredPlaying": @(self.latestDesiredPlaying),
            };
            [self dispatchCommandOnMain:activateCmd toDeck:promoted];
        };

        [self silenceDeckOnMain:oldActive completion:^{
            if (![self isDestroyed] && oldActive == self.standbyDeck) {
                if (!oldActive.pageLoaded && !oldActive.isNavigatingToHome && oldActive.webView != nil) {
                    [oldActive.webView stopLoading];
                }
                if (!oldActive.pageLoaded || ![self isDeckOnYtmHost:oldActive]) {
                    [self ensureStandbyDeckBootedOnMain];
                }
            }
            dispatchActivate();
        }];

        dispatch_after(
            dispatch_time(DISPATCH_TIME_NOW, (int64_t)(80 * NSEC_PER_MSEC)),
            dispatch_get_main_queue(),
            ^{
                dispatchActivate();
            });
        return;
    }

    BOOL standbyMatchesCurrent =
        (self.standbyDeck.prebufferVideoId != nil &&
         [self.standbyDeck.prebufferVideoId isEqualToString:validVideoId]) ||
        (self.standbyDeck.pendingPrebufferVideoId != nil &&
         [self.standbyDeck.pendingPrebufferVideoId isEqualToString:validVideoId]);
    if (standbyMatchesCurrent) {
        [self resetStandbyDeckOnMain:YES];
    }

    [self ensureDeckWebViewOnMain:self.activeDeck];

    BOOL canUseSpaFastPath = self.activeDeck.pageLoaded && [self isDeckOnYtmHost:self.activeDeck];
    if (canUseSpaFastPath) {
        NSMutableDictionary *cmd = [@{
            @"action": @"loadTrack",
            @"generation": @(generation),
            @"videoId": validVideoId,
            @"volume": @(clampedVol),
            @"muted": @(muted),
            @"eq": eqDict,
            @"desiredPlaying": @(YES),
            @"alreadyNavigated": @(NO),
        } mutableCopy];
        if (self.cookieSeedPendingCount > 0 || self.isClearingCookies) {
            self.pendingLoad = cmd;
            self.needsNavigationAfterCookies = NO;
        } else {
            self.pendingLoad = nil;
            self.needsNavigationAfterCookies = NO;
            [self dispatchCommandToActiveOnMain:cmd];
        }
    } else if (self.activeDeck.isNavigatingToHome) {
        NSMutableDictionary *cmd = [@{
            @"action": @"loadTrack",
            @"generation": @(generation),
            @"videoId": validVideoId,
            @"volume": @(clampedVol),
            @"muted": @(muted),
            @"eq": eqDict,
            @"desiredPlaying": @(YES),
            @"alreadyNavigated": @(NO),
        } mutableCopy];
        self.pendingLoad = cmd;
        self.needsNavigationAfterCookies = NO;
    } else {
        NSMutableDictionary *cmd = [@{
            @"action": @"loadTrack",
            @"generation": @(generation),
            @"videoId": validVideoId,
            @"volume": @(clampedVol),
            @"muted": @(muted),
            @"eq": eqDict,
            @"desiredPlaying": @(YES),
            @"alreadyNavigated": @(YES),
        } mutableCopy];
        self.pendingLoad = cmd;
        if (self.cookieSeedPendingCount > 0 || self.isClearingCookies) {
            self.needsNavigationAfterCookies = YES;
        } else {
            self.needsNavigationAfterCookies = NO;
            [self navigateActiveDeckToVideoOnMain:validVideoId generation:generation];
        }
    }
}

- (void)playOnMain {
    if ([self isDestroyed]) {
        return;
    }
    self.latestDesiredPlaying = YES;
    if (self.pendingLoad != nil) {
        self.pendingLoad[@"desiredPlaying"] = @(YES);
    }
    if (self.activeDeck.pageLoaded) {
        [self dispatchCommandToActiveOnMain:@{ @"action": @"play" }];
    }
}

- (void)pauseOnMain {
    if ([self isDestroyed]) {
        return;
    }
    self.latestDesiredPlaying = NO;
    if (self.pendingLoad != nil) {
        self.pendingLoad[@"desiredPlaying"] = @(NO);
    }
    if (self.activeDeck.pageLoaded) {
        [self dispatchCommandToActiveOnMain:@{ @"action": @"pause" }];
    }
}

- (void)stopOnMain {
    if ([self isDestroyed]) {
        return;
    }
    self.latestDesiredPlaying = NO;
    self.loadSequence += 1;
    self.currentGeneration = 0;
    self.currentVideoId = nil;
    self.pendingLoad = nil;
    self.needsNavigationAfterCookies = NO;
    if (!self.activeDeck.pageLoaded && self.activeDeck.isNavigatingToHome) {
        // Leave the launch prewarm boot of music.youtube.com intact when no track is active.
    } else {
        [self silenceDeckOnMain:self.activeDeck action:@"stop" completion:nil];
        if (!self.activeDeck.pageLoaded && self.activeDeck.webView != nil) {
            [self.activeDeck.webView stopLoading];
        }
    }
    [self resetStandbyDeckOnMain:YES];
}

- (void)seekOnMain:(double)seconds {
    if ([self isDestroyed]) {
        return;
    }
    double clamped = (isfinite(seconds) && seconds >= 0.0) ? seconds : 0.0;
    if (self.activeDeck.pageLoaded) {
        [self dispatchCommandToActiveOnMain:@{ @"action": @"seek", @"seconds": @(clamped) }];
    }
}

- (void)setVolumeOnMain:(float)volume {
    if ([self isDestroyed]) {
        return;
    }
    float clamped = muzak_clamp_volume(volume);
    self.latestVolume = clamped;
    if (self.pendingLoad != nil) {
        self.pendingLoad[@"volume"] = @(clamped);
    }
    if (self.activeDeck.pageLoaded) {
        [self dispatchCommandToActiveOnMain:@{ @"action": @"setVolume", @"volume": @(clamped) }];
    }
}

- (void)setMutedOnMain:(BOOL)muted {
    if ([self isDestroyed]) {
        return;
    }
    self.latestMuted = muted;
    if (self.pendingLoad != nil) {
        self.pendingLoad[@"muted"] = @(muted);
    }
    if (self.activeDeck.pageLoaded) {
        [self dispatchCommandToActiveOnMain:@{ @"action": @"setMuted", @"muted": @(muted) }];
    }
}

- (void)setEqOnMain:(NSString *)eqJson {
    if ([self isDestroyed]) {
        return;
    }
    NSDictionary *eqDict = muzak_parse_eq_json(eqJson);
    self.latestEq = eqDict;
    if (self.pendingLoad != nil) {
        self.pendingLoad[@"eq"] = eqDict;
    }
    if (self.activeDeck.pageLoaded) {
        [self dispatchCommandToActiveOnMain:@{ @"action": @"setEq", @"eq": eqDict }];
    }
}

- (void)openLoginWindowOnMain {
    if ([self isDestroyed]) {
        return;
    }
    [self ensureCookieObserverOnMain];
    if (self.loginWindow != nil) {
        [self.loginWindow makeKeyAndOrderFront:nil];
        if (@available(macOS 14.0, *)) {
            [NSApp activate];
        }
        return;
    }
    self.lastEmittedFromLogin = NO;
    self.loginSawNonYtmNavigation = NO;

    WKWebViewConfiguration *config = [[WKWebViewConfiguration alloc] init];
    config.websiteDataStore = [WKWebsiteDataStore defaultDataStore];
    config.applicationNameForUserAgent = kMuzakSafariUserAgentSuffix;

    NSRect frame = NSMakeRect(0.0, 0.0, 1024.0, 720.0);
    WKWebView *loginWebView = [[WKWebView alloc] initWithFrame:frame configuration:config];
    loginWebView.navigationDelegate = self;

    NSWindowStyleMask style =
        NSWindowStyleMaskTitled |
        NSWindowStyleMaskClosable |
        NSWindowStyleMaskResizable |
        NSWindowStyleMaskMiniaturizable;
    NSWindow *loginWindow = [[NSWindow alloc] initWithContentRect:frame
                                                        styleMask:style
                                                          backing:NSBackingStoreBuffered
                                                            defer:NO];
    loginWindow.title = @"Sign in to YouTube Music";
    loginWindow.releasedWhenClosed = NO;
    loginWindow.delegate = self;
    loginWindow.contentView = loginWebView;
    [loginWindow center];
    [loginWindow makeKeyAndOrderFront:nil];
    if (@available(macOS 14.0, *)) {
        [NSApp activate];
    }

    NSURL *url = [NSURL URLWithString:@"https://music.youtube.com"];
    if (url != nil) {
        [loginWebView loadRequest:[NSURLRequest requestWithURL:url]];
    }

    self.loginWebView = loginWebView;
    self.loginWindow = loginWindow;
}

- (void)teardownDeckOnMain:(MuzakWebKitDeck *)deck {
    if (deck == nil) {
        return;
    }
    deck.pageLoaded = NO;
    deck.isNavigatingToHome = NO;
    deck.prebufferState = MuzakDeckPrebufferStateIdle;
    deck.prebufferVideoId = nil;
    deck.pendingPrebufferVideoId = nil;
    deck.prebufferSeq += 1;

    if (deck.webView != nil) {
        NSString *teardownJson = muzak_serialize_js_json(@{ @"action": @"teardown" });
        if (teardownJson != nil) {
            NSString *js = [NSString stringWithFormat:@"window.__muzakPlayer && window.__muzakPlayer.dispatch(%@);", teardownJson];
            [deck.webView evaluateJavaScript:js completionHandler:nil];
        }
        [deck.webView stopLoading];
        deck.webView.navigationDelegate = nil;
        [deck.webView.configuration.userContentController removeScriptMessageHandlerForName:kMuzakScriptHandlerName];
        [deck.webView removeFromSuperview];
        deck.webView = nil;
    }
}

- (void)teardownOnMain {
    self.wantsPrewarm = NO;
    self.pendingLoad = nil;
    self.needsNavigationAfterCookies = NO;
    self.cookieSyncDebounceSeq += 1;
    self.clearCookiesSeq += 1;
    self.isClearingCookies = NO;
    self.cookieSeedGeneration += 1;
    self.cookieSeedTimedOutGeneration = self.cookieSeedGeneration;
    self.cookieSeedPendingCount = 0;
    self.lastEmittedCookieHeader = nil;
    self.lastEmittedFromLogin = NO;
    self.loginSawNonYtmNavigation = NO;

    if (self.cookieObserver != nil && self.observedCookieStore != nil) {
        [self.observedCookieStore removeObserver:self.cookieObserver];
    }
    self.observedCookieStore = nil;
    self.cookieObserver = nil;

    [self teardownDeckOnMain:self.activeDeck];
    [self teardownDeckOnMain:self.standbyDeck];

    if (self.hostWindow != nil) {
        self.hostWindow.contentView = nil;
        [self.hostWindow orderOut:nil];
        [self.hostWindow close];
        self.hostWindow = nil;
    }

    if (self.loginWebView != nil) {
        self.loginWebView.navigationDelegate = nil;
        [self.loginWebView stopLoading];
        self.loginWebView = nil;
    }

    if (self.loginWindow != nil) {
        self.loginWindow.delegate = nil;
        self.loginWindow.contentView = nil;
        [self.loginWindow orderOut:nil];
        [self.loginWindow close];
        self.loginWindow = nil;
    }
}

#pragma mark - WKScriptMessageHandler

- (void)userContentController:(WKUserContentController *)userContentController
      didReceiveScriptMessage:(WKScriptMessage *)message {
    (void)userContentController;
    if ([self isDestroyed]) {
        return;
    }
    if (![message.name isEqualToString:kMuzakScriptHandlerName]) {
        return;
    }
    if (message.frameInfo == nil || !message.frameInfo.isMainFrame) {
        return;
    }
    NSDictionary *payload = nil;
    if ([message.body isKindOfClass:[NSDictionary class]]) {
        payload = (NSDictionary *)message.body;
    } else if ([message.body isKindOfClass:[NSString class]]) {
        NSData *data = [(NSString *)message.body dataUsingEncoding:NSUTF8StringEncoding];
        if (data == nil) {
            return;
        }
        NSError *error = nil;
        id parsed = [NSJSONSerialization JSONObjectWithData:data options:0 error:&error];
        if (error != nil || ![parsed isKindOfClass:[NSDictionary class]]) {
            return;
        }
        payload = (NSDictionary *)parsed;
    } else {
        return;
    }

    if (message.webView == self.activeDeck.webView) {
        if (!muzak_is_allowed_js_event_type(payload[@"type"])) {
            return;
        }
        id genVal = payload[@"generation"];
        if (self.currentGeneration == 0 ||
            ![genVal isKindOfClass:[NSNumber class]] ||
            [((NSNumber *)genVal) unsignedLongLongValue] != self.currentGeneration) {
            return;
        }
        NSString *json = muzak_serialize_js_json(payload);
        [self emitJsonString:json];
        return;
    }

    if (message.webView == self.standbyDeck.webView) {
        id typeVal = payload[@"type"];
        if (![typeVal isKindOfClass:[NSString class]]) {
            return;
        }
        NSString *eventType = (NSString *)typeVal;
        id seqVal = payload[@"seq"];
        uint64_t seq = [seqVal isKindOfClass:[NSNumber class]]
            ? [((NSNumber *)seqVal) unsignedLongLongValue]
            : 0;
        if (seq == 0 || seq != self.standbyDeck.prebufferSeq) {
            return;
        }
        if ([eventType isEqualToString:@"prebufferReady"]) {
            id vidVal = payload[@"videoId"];
            NSString *vid = [vidVal isKindOfClass:[NSString class]] ? (NSString *)vidVal : nil;
            if (self.standbyDeck.prebufferState == MuzakDeckPrebufferStatePrebuffering &&
                vid != nil &&
                self.standbyDeck.prebufferVideoId != nil &&
                [self.standbyDeck.prebufferVideoId isEqualToString:vid]) {
                self.standbyDeck.prebufferState = MuzakDeckPrebufferStateReady;
            }
        } else if ([eventType isEqualToString:@"prebufferError"]) {
            self.standbyDeck.prebufferState = MuzakDeckPrebufferStateIdle;
            self.standbyDeck.prebufferVideoId = nil;
        }
        return;
    }
}

#pragma mark - WKNavigationDelegate

- (void)webView:(WKWebView *)webView didFinishNavigation:(WKNavigation *)navigation {
    (void)navigation;
    if ([self isDestroyed]) {
        return;
    }
    if (webView == self.loginWebView) {
        NSString *host = webView.URL.host;
        if (host != nil && host.length > 0) {
            if ([host caseInsensitiveCompare:kMuzakYtmHost] == NSOrderedSame) {
                [self exportCookiesFromStoreOnMainWithFromLogin:YES
                                                 allowUnchanged:self.loginSawNonYtmNavigation];
            } else {
                self.loginSawNonYtmNavigation = YES;
            }
        }
        return;
    }

    if (webView == self.standbyDeck.webView) {
        self.standbyDeck.isNavigatingToHome = NO;
        if (![self isDeckOnYtmHost:self.standbyDeck]) {
            self.standbyDeck.pageLoaded = NO;
            self.standbyDeck.prebufferState = MuzakDeckPrebufferStateIdle;
            self.standbyDeck.prebufferVideoId = nil;
            self.standbyDeck.pendingPrebufferVideoId = nil;
            self.standbyDeck.prebufferSeq += 1;
            return;
        }
        self.standbyDeck.pageLoaded = YES;
        self.standbyDeck.prebufferState = MuzakDeckPrebufferStateIdle;
        self.standbyDeck.prebufferVideoId = nil;
        [webView evaluateJavaScript:muzak_controller_script() completionHandler:nil];
        [self dispatchCommandOnMain:@{ @"action": @"standbyIdle" } toDeck:self.standbyDeck];

        NSString *pendingVid = self.standbyDeck.pendingPrebufferVideoId;
        if (pendingVid != nil && self.cookieSeedPendingCount == 0 && !self.isClearingCookies) {
            if ([self isVideoIdActiveOrPendingOnMain:pendingVid]) {
                self.standbyDeck.pendingPrebufferVideoId = nil;
            } else {
                [self startPrebufferOnStandbyOnMain:pendingVid];
            }
        }
        return;
    }

    if (webView != self.activeDeck.webView) {
        return;
    }
    self.activeDeck.isNavigatingToHome = NO;
    if (![self isDeckOnYtmHost:self.activeDeck]) {
        self.activeDeck.pageLoaded = NO;
        if (self.pendingLoad != nil) {
            uint64_t gen = [self.pendingLoad[@"generation"] unsignedLongLongValue];
            NSString *vid = self.pendingLoad[@"videoId"];
            NSString *host = webView.URL.host;
            NSString *hostDisplay = (host != nil && host.length > 0) ? host : @"an unexpected host";
            NSString *msg = [NSString stringWithFormat:@"YouTube Music redirected to %@; please sign in or update cookies.", hostDisplay];
            self.pendingLoad = nil;
            self.needsNavigationAfterCookies = NO;
            [self emitErrorForGeneration:gen videoId:vid message:msg];
        }
        return;
    }
    self.activeDeck.pageLoaded = YES;
    [self exportCookiesFromStoreOnMainWithFromLogin:NO allowUnchanged:NO];

    NSMutableDictionary *pending = nil;
    if (self.pendingLoad != nil && self.cookieSeedPendingCount == 0 && !self.isClearingCookies) {
        pending = [self.pendingLoad mutableCopy];
        pending[@"volume"] = @(self.latestVolume);
        pending[@"muted"] = @(self.latestMuted);
        pending[@"eq"] = self.latestEq;
        pending[@"desiredPlaying"] = @(self.latestDesiredPlaying);
        self.pendingLoad = nil;
    }
    BOOL unrequestedLoad = (pending == nil && self.pendingLoad == nil && !self.needsNavigationAfterCookies);

    [webView evaluateJavaScript:muzak_controller_script() completionHandler:nil];
    if (pending != nil) {
        [self dispatchCommandOnMain:pending toDeck:self.activeDeck];
    } else if (unrequestedLoad) {
        [self dispatchCommandOnMain:@{ @"action": @"standbyIdle" } toDeck:self.activeDeck];
    }

    if (self.wantsPrewarm && !self.isClearingCookies && self.cookieSeedPendingCount == 0) {
        [self ensureStandbyDeckBootedOnMain];
    }
}

- (void)webView:(WKWebView *)webView
    didFailNavigation:(WKNavigation *)navigation
            withError:(NSError *)error {
    (void)navigation;
    if ([self isDestroyed]) {
        return;
    }
    if (webView == self.standbyDeck.webView) {
        if (error != nil && [error.domain isEqualToString:NSURLErrorDomain] && error.code == NSURLErrorCancelled) {
            return;
        }
        self.standbyDeck.isNavigatingToHome = NO;
        self.standbyDeck.pageLoaded = NO;
        self.standbyDeck.prebufferState = MuzakDeckPrebufferStateIdle;
        self.standbyDeck.prebufferVideoId = nil;
        self.standbyDeck.pendingPrebufferVideoId = nil;
        self.standbyDeck.prebufferSeq += 1;
        return;
    }
    if (webView != self.activeDeck.webView) {
        return;
    }
    if (error != nil && [error.domain isEqualToString:NSURLErrorDomain] && error.code == NSURLErrorCancelled) {
        return;
    }
    self.activeDeck.isNavigatingToHome = NO;
    if (self.pendingLoad == nil && self.currentGeneration == 0) {
        self.activeDeck.pageLoaded = NO;
        return;
    }
    uint64_t gen = self.pendingLoad != nil
        ? [self.pendingLoad[@"generation"] unsignedLongLongValue]
        : self.currentGeneration;
    NSString *vid = self.pendingLoad != nil
        ? self.pendingLoad[@"videoId"]
        : self.currentVideoId;
    self.activeDeck.pageLoaded = NO;
    self.pendingLoad = nil;
    self.needsNavigationAfterCookies = NO;
    NSString *desc = error.localizedDescription != nil ? error.localizedDescription : @"WebKit navigation failed";
    [self emitErrorForGeneration:gen videoId:vid message:desc];
}

- (void)webView:(WKWebView *)webView
    didFailProvisionalNavigation:(WKNavigation *)navigation
                       withError:(NSError *)error {
    (void)navigation;
    if ([self isDestroyed]) {
        return;
    }
    if (webView == self.standbyDeck.webView) {
        if (error != nil && [error.domain isEqualToString:NSURLErrorDomain] && error.code == NSURLErrorCancelled) {
            return;
        }
        self.standbyDeck.isNavigatingToHome = NO;
        self.standbyDeck.pageLoaded = NO;
        self.standbyDeck.prebufferState = MuzakDeckPrebufferStateIdle;
        self.standbyDeck.prebufferVideoId = nil;
        self.standbyDeck.pendingPrebufferVideoId = nil;
        self.standbyDeck.prebufferSeq += 1;
        return;
    }
    if (webView != self.activeDeck.webView) {
        return;
    }
    if (error != nil && [error.domain isEqualToString:NSURLErrorDomain] && error.code == NSURLErrorCancelled) {
        return;
    }
    self.activeDeck.isNavigatingToHome = NO;
    if (self.pendingLoad == nil && self.currentGeneration == 0) {
        self.activeDeck.pageLoaded = NO;
        return;
    }
    uint64_t gen = self.pendingLoad != nil
        ? [self.pendingLoad[@"generation"] unsignedLongLongValue]
        : self.currentGeneration;
    NSString *vid = self.pendingLoad != nil
        ? self.pendingLoad[@"videoId"]
        : self.currentVideoId;
    self.activeDeck.pageLoaded = NO;
    self.pendingLoad = nil;
    self.needsNavigationAfterCookies = NO;
    NSString *desc = error.localizedDescription != nil ? error.localizedDescription : @"WebKit provisional navigation failed";
    [self emitErrorForGeneration:gen videoId:vid message:desc];
}

#pragma mark - WKHTTPCookieStoreObserver

- (void)cookiesDidChangeInCookieStore:(WKHTTPCookieStore *)cookieStore {
    (void)cookieStore;
    muzak_run_on_main(^{
        if ([self isDestroyed] || self.isClearingCookies || self.cookieSeedPendingCount > 0) {
            return;
        }
        self.cookieSyncDebounceSeq += 1;
        uint64_t seq = self.cookieSyncDebounceSeq;
        dispatch_after(
            dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.5 * NSEC_PER_SEC)),
            dispatch_get_main_queue(),
            ^{
                if ([self isDestroyed] ||
                    self.isClearingCookies ||
                    self.cookieSeedPendingCount > 0 ||
                    self.cookieSyncDebounceSeq != seq) {
                    return;
                }
                [self exportCookiesFromStoreOnMainWithFromLogin:NO allowUnchanged:NO];
            });
    });
}

#pragma mark - NSWindowDelegate

- (void)windowWillClose:(NSNotification *)notification {
    if (notification.object == self.loginWindow) {
        if (![self isDestroyed]) {
            [self exportCookiesFromStoreOnMainWithFromLogin:YES
                                             allowUnchanged:self.loginSawNonYtmNavigation];
        }
        self.loginSawNonYtmNavigation = NO;
        if (self.loginWebView != nil) {
            self.loginWebView.navigationDelegate = nil;
            [self.loginWebView stopLoading];
            self.loginWebView = nil;
        }
        if (self.loginWindow != nil) {
            self.loginWindow.delegate = nil;
            self.loginWindow.contentView = nil;
            self.loginWindow = nil;
        }
    }
}

@end

#pragma mark - C ABI Exports

void *muzak_webkit_create(
    MuzakWebKitEventCallback callback,
    void *ctx,
    MuzakWebKitContextRelease ctx_release) {
    @autoreleasepool {
        MuzakWebKitPlayer *player = [[MuzakWebKitPlayer alloc] initWithCallback:callback
                                                                            ctx:ctx
                                                                     ctxRelease:ctx_release];
        if (player == nil) {
            return NULL;
        }
        return (void *)CFBridgingRetain(player);
    }
}

void muzak_webkit_destroy(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (MuzakWebKitPlayer *)CFBridgingRelease(handle);
        [player invalidateCallback];
        muzak_run_on_main(^{
            [player teardownOnMain];
        });
    }
}

void muzak_webkit_seed_cookies(
    void *handle,
    const char *cookie_header_utf8,
    bool force_overwrite) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        NSString *cookieHeader = @"";
        if (cookie_header_utf8 != NULL) {
            NSString *decoded = [NSString stringWithUTF8String:cookie_header_utf8];
            if (decoded != nil) {
                cookieHeader = decoded;
            } else if (force_overwrite) {
                return;
            }
        }
        if (force_overwrite && cookieHeader.length == 0) {
            return;
        }
        BOOL forceOverwrite = force_overwrite ? YES : NO;
        muzak_run_on_main(^{
            [player seedCookiesOnMain:cookieHeader forceOverwrite:forceOverwrite];
        });
    }
}

void muzak_webkit_clear_cookies(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        muzak_run_on_main(^{
            [player clearCookiesOnMain];
        });
    }
}

void muzak_webkit_load_and_play(
    void *handle,
    uint64_t generation,
    const char *video_id_utf8,
    float volume,
    bool muted,
    const char *eq_json_utf8) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        NSString *videoId = video_id_utf8 != NULL ? [NSString stringWithUTF8String:video_id_utf8] : @"";
        NSString *eqJson = eq_json_utf8 != NULL ? [NSString stringWithUTF8String:eq_json_utf8] : @"";
        muzak_run_on_main(^{
            [player loadAndPlayOnMainWithGeneration:generation
                                            videoId:videoId
                                             volume:volume
                                              muted:muted ? YES : NO
                                             eqJson:eqJson];
        });
    }
}

void muzak_webkit_play(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        muzak_run_on_main(^{
            [player playOnMain];
        });
    }
}

void muzak_webkit_pause(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        muzak_run_on_main(^{
            [player pauseOnMain];
        });
    }
}

void muzak_webkit_stop(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        muzak_run_on_main(^{
            [player stopOnMain];
        });
    }
}

void muzak_webkit_seek(void *handle, double seconds) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        muzak_run_on_main(^{
            [player seekOnMain:seconds];
        });
    }
}

void muzak_webkit_set_volume(void *handle, float volume) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        muzak_run_on_main(^{
            [player setVolumeOnMain:volume];
        });
    }
}

void muzak_webkit_set_muted(void *handle, bool muted) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        BOOL isMuted = muted ? YES : NO;
        muzak_run_on_main(^{
            [player setMutedOnMain:isMuted];
        });
    }
}

void muzak_webkit_set_eq(void *handle, const char *eq_json_utf8) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        NSString *eqJson = eq_json_utf8 != NULL ? [NSString stringWithUTF8String:eq_json_utf8] : @"";
        muzak_run_on_main(^{
            [player setEqOnMain:eqJson];
        });
    }
}

void muzak_webkit_open_login_window(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        muzak_run_on_main(^{
            [player openLoginWindowOnMain];
        });
    }
}

void muzak_webkit_prewarm(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        muzak_run_on_main(^{
            [player prewarmOnMain];
        });
    }
}

void muzak_webkit_prebuffer(void *handle, const char *video_id_utf8) {
    if (handle == NULL || video_id_utf8 == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakWebKitPlayer *player = (__bridge MuzakWebKitPlayer *)handle;
        NSString *videoId = [NSString stringWithUTF8String:video_id_utf8];
        if (videoId == nil) {
            return;
        }
        muzak_run_on_main(^{
            [player prebufferOnMain:videoId];
        });
    }
}
