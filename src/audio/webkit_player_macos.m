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

static NSString *const kMuzakScriptHandlerName = @"muzakPlayer";
static NSString *const kMuzakSafariUserAgentSuffix = @"Version/17.6 Safari/605.1.15";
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
        @"  var currentGen = 0;\n"
        @"  var targetVideoId = '';\n"
        @"  var didEmitEnded = false;\n"
        @"  var hasStartedTarget = false;\n"
        @"  var desiredPlaying = false;\n"
        @"  var active = false;\n"
        @"  var volume = 1.0;\n"
        @"  var muted = false;\n"
        @"  var eq = { enabled: false, preampDb: 0, bands: [0,0,0,0,0,0,0,0,0,0] };\n"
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
        @"    if (ps === 2) return 'paused';\n"
        @"    if (ps === 3 || ps === -1 || ps === 5) return desiredPlaying ? 'buffering' : 'paused';\n"
        @"    if (!video.paused && video.readyState >= 3) return 'playing';\n"
        @"    return desiredPlaying ? 'buffering' : 'paused';\n"
        @"  }\n"
        @"\n"
        @"  function postEvent(type, statusOverride, errorMsg) {\n"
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
        @"    try {\n"
        @"      if (window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.muzakPlayer) {\n"
        @"        window.webkit.messageHandlers.muzakPlayer.postMessage(JSON.stringify(payload));\n"
        @"      }\n"
        @"    } catch (_) {}\n"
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
        @"  function stopPlaybackHard(player, video) {\n"
        @"    try { if (player && typeof player.pauseVideo === 'function') player.pauseVideo(); } catch (_) {}\n"
        @"    try { if (player && typeof player.stopVideo === 'function') player.stopVideo(); } catch (_) {}\n"
        @"    try { if (video && typeof video.pause === 'function') video.pause(); } catch (_) {}\n"
        @"  }\n"
        @"\n"
        @"  function applyVolumeAndMute(player, video) {\n"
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
        @"      if (audioCtx.state === 'suspended' && desiredPlaying) {\n"
        @"        audioCtx.resume().catch(function() {});\n"
        @"      }\n"
        @"    } catch (_) {}\n"
        @"  }\n"
        @"\n"
        @"  function resumeAudioCtxIfNeeded() {\n"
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
        @"    stopRetry();\n"
        @"    stopTelemetry();\n"
        @"    stopPlaybackHard(player, video);\n"
        @"    postEvent('ended', 'ended', null);\n"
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
        @"  function bindElements(player, video) {\n"
        @"    if (video && !boundVideos.has(video)) {\n"
        @"      boundVideos.add(video);\n"
        @"      applyVolumeAndMute(player, video);\n"
        @"      applyEq(video);\n"
        @"      var events = ['play', 'playing', 'pause', 'waiting', 'stalled', 'seeking', 'seeked', 'ended', 'error', 'loadedmetadata', 'durationchange'];\n"
        @"      for (var i = 0; i < events.length; i++) {\n"
        @"        (function(evName) {\n"
        @"          video.addEventListener(evName, function() {\n"
        @"            if (!active || didEmitEnded) return;\n"
        @"            var p = getPlayer();\n"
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
        @"          if (!active || didEmitEnded) return;\n"
        @"          var v = getVideo();\n"
        @"          if (state === 1) {\n"
        @"            resumeAudioCtxIfNeeded();\n"
        @"          }\n"
        @"          if (checkEndedOrAutoAdvance(player, v, state)) return;\n"
        @"          postEvent('state', null, null);\n"
        @"        });\n"
        @"        player.addEventListener('onError', function(errCode) {\n"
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
        @"      if (!active || didEmitEnded) {\n"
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
        @"  function loadTrack(cmd) {\n"
        @"    stopRetry();\n"
        @"    stopTelemetry();\n"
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
        @"      if (!active || didEmitEnded) {\n"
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
        @"  function dispatch(cmd) {\n"
        @"    if (!cmd || typeof cmd !== 'object') return;\n"
        @"    var action = cmd.action;\n"
        @"    if (action === 'loadTrack') {\n"
        @"      loadTrack(cmd);\n"
        @"      return;\n"
        @"    }\n"
        @"    var player = getPlayer();\n"
        @"    var video = getVideo();\n"
        @"    if (action === 'play') {\n"
        @"      desiredPlaying = true;\n"
        @"      if ((didEmitEnded || !active) && (currentGen !== 0 || targetVideoId)) {\n"
        @"        didEmitEnded = false;\n"
        @"        active = true;\n"
        @"        hasStartedTarget = false;\n"
        @"        playNudgeCount = 0;\n"
        @"        lastPlayNudgeMs = 0;\n"
        @"      }\n"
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
        @"      if (active && !didEmitEnded) {\n"
        @"        postEvent('state', 'paused', null);\n"
        @"      }\n"
        @"    } else if (action === 'stop') {\n"
        @"      desiredPlaying = false;\n"
        @"      active = false;\n"
        @"      stopRetry();\n"
        @"      stopTelemetry();\n"
        @"      stopPlaybackHard(player, video);\n"
        @"    } else if (action === 'seek') {\n"
        @"      var secs = (typeof cmd.seconds === 'number' && isFinite(cmd.seconds) && cmd.seconds >= 0) ? cmd.seconds : 0;\n"
        @"      if ((didEmitEnded || !active) && (currentGen !== 0 || targetVideoId)) {\n"
        @"        didEmitEnded = false;\n"
        @"        active = true;\n"
        @"        if (desiredPlaying) {\n"
        @"          startTelemetry();\n"
        @"        }\n"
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
        @"        applyEq(video);\n"
        @"      }\n"
        @"    } else if (action === 'teardown') {\n"
        @"      desiredPlaying = false;\n"
        @"      active = false;\n"
        @"      stopRetry();\n"
        @"      stopTelemetry();\n"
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

@interface MuzakWebKitPlayer : NSObject <WKScriptMessageHandler, WKNavigationDelegate, NSWindowDelegate, WKHTTPCookieStoreObserver> {
@public
    os_unfair_lock _cbLock;
    MuzakWebKitEventCallback _callback;
    void *_ctx;
    MuzakWebKitContextRelease _ctxRelease;
    BOOL _isDestroyed;
}
@property (nonatomic, strong, nullable) MuzakSilentWebWindow *hostWindow;
@property (nonatomic, strong, nullable) WKWebView *webView;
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
@property (nonatomic, assign) BOOL pageLoaded;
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
        _cookieSyncDebounceSeq = 0;
        _lastEmittedFromLogin = NO;
        _loginSawNonYtmNavigation = NO;
        _isClearingCookies = NO;
        _clearCookiesSeq = 0;
        _pageLoaded = NO;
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
    return self.webView != nil
        ? self.webView.configuration.websiteDataStore.httpCookieStore
        : [WKWebsiteDataStore defaultDataStore].httpCookieStore;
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

- (void)ensureWebViewOnMain {
    if ([self isDestroyed]) {
        return;
    }
    if (self.webView != nil) {
        [self ensureCookieObserverOnMain];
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
    hostWindow.contentView = webView;
    [hostWindow orderBack:nil];

    self.webView = webView;
    self.hostWindow = hostWindow;
    [self ensureCookieObserverOnMain];
}

- (BOOL)isWebViewOnYtmHost {
    if (self.webView == nil || self.webView.URL == nil || self.webView.URL.host == nil) {
        return NO;
    }
    return [self.webView.URL.host caseInsensitiveCompare:kMuzakYtmHost] == NSOrderedSame;
}

- (void)dispatchCommandOnMain:(NSDictionary *)command {
    if ([self isDestroyed] || self.webView == nil) {
        return;
    }
    NSString *json = muzak_serialize_js_json(command);
    if (json == nil) {
        return;
    }
    NSString *js = [NSString stringWithFormat:@"window.__muzakPlayer && window.__muzakPlayer.dispatch(%@);", json];
    [self.webView evaluateJavaScript:js completionHandler:nil];
}

- (void)navigateToVideoOnMain:(NSString *)videoId generation:(uint64_t)generation {
    if ([self isDestroyed]) {
        return;
    }
    [self ensureWebViewOnMain];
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
    self.pageLoaded = NO;
    NSURLRequest *request = [NSURLRequest requestWithURL:url];
    [self.webView loadRequest:request];
}

- (void)flushPendingLoadAfterCookiesOnMain {
    if ([self isDestroyed]) {
        return;
    }
    if (self.cookieSeedPendingCount > 0 || self.isClearingCookies || self.pendingLoad == nil) {
        return;
    }
    if (self.needsNavigationAfterCookies) {
        self.needsNavigationAfterCookies = NO;
        NSString *videoId = self.pendingLoad[@"videoId"];
        uint64_t gen = [self.pendingLoad[@"generation"] unsignedLongLongValue];
        [self navigateToVideoOnMain:videoId generation:gen];
    } else if (self.pageLoaded && [self isWebViewOnYtmHost]) {
        NSMutableDictionary *cmd = [self.pendingLoad mutableCopy];
        cmd[@"volume"] = @(self.latestVolume);
        cmd[@"muted"] = @(self.latestMuted);
        cmd[@"eq"] = self.latestEq;
        cmd[@"desiredPlaying"] = @(self.latestDesiredPlaying);
        self.loadSequence += 1;
        self.pendingLoad = nil;
        [self dispatchCommandOnMain:cmd];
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

    [self ensureWebViewOnMain];

    BOOL canUseSpaFastPath = self.pageLoaded && [self isWebViewOnYtmHost];
    NSMutableDictionary *cmd = [@{
        @"action": @"loadTrack",
        @"generation": @(generation),
        @"videoId": validVideoId,
        @"volume": @(clampedVol),
        @"muted": @(muted),
        @"eq": eqDict,
        @"desiredPlaying": @(YES),
        @"alreadyNavigated": @(!canUseSpaFastPath),
    } mutableCopy];

    if (canUseSpaFastPath) {
        if (self.cookieSeedPendingCount > 0 || self.isClearingCookies) {
            self.pendingLoad = cmd;
            self.needsNavigationAfterCookies = NO;
        } else {
            self.pendingLoad = nil;
            self.needsNavigationAfterCookies = NO;
            [self dispatchCommandOnMain:cmd];
        }
    } else {
        self.pendingLoad = cmd;
        if (self.cookieSeedPendingCount > 0 || self.isClearingCookies) {
            self.needsNavigationAfterCookies = YES;
        } else {
            self.needsNavigationAfterCookies = NO;
            [self navigateToVideoOnMain:validVideoId generation:generation];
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
    if (self.pageLoaded) {
        [self dispatchCommandOnMain:@{ @"action": @"play" }];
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
    if (self.pageLoaded) {
        [self dispatchCommandOnMain:@{ @"action": @"pause" }];
    }
}

- (void)stopOnMain {
    if ([self isDestroyed]) {
        return;
    }
    self.latestDesiredPlaying = NO;
    self.loadSequence += 1;
    self.pendingLoad = nil;
    self.needsNavigationAfterCookies = NO;
    if (self.pageLoaded) {
        [self dispatchCommandOnMain:@{ @"action": @"stop" }];
    } else {
        [self.webView stopLoading];
    }
}

- (void)seekOnMain:(double)seconds {
    if ([self isDestroyed]) {
        return;
    }
    double clamped = (isfinite(seconds) && seconds >= 0.0) ? seconds : 0.0;
    if (self.pageLoaded) {
        [self dispatchCommandOnMain:@{ @"action": @"seek", @"seconds": @(clamped) }];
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
    if (self.pageLoaded) {
        [self dispatchCommandOnMain:@{ @"action": @"setVolume", @"volume": @(clamped) }];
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
    if (self.pageLoaded) {
        [self dispatchCommandOnMain:@{ @"action": @"setMuted", @"muted": @(muted) }];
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
    if (self.pageLoaded) {
        [self dispatchCommandOnMain:@{ @"action": @"setEq", @"eq": eqDict }];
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

- (void)teardownOnMain {
    self.pendingLoad = nil;
    self.needsNavigationAfterCookies = NO;
    self.pageLoaded = NO;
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

    if (self.webView != nil) {
        NSString *teardownJson = muzak_serialize_js_json(@{ @"action": @"teardown" });
        if (teardownJson != nil) {
            NSString *js = [NSString stringWithFormat:@"window.__muzakPlayer && window.__muzakPlayer.dispatch(%@);", teardownJson];
            [self.webView evaluateJavaScript:js completionHandler:nil];
        }
        [self.webView stopLoading];
        self.webView.navigationDelegate = nil;
        [self.webView.configuration.userContentController removeScriptMessageHandlerForName:kMuzakScriptHandlerName];
        self.webView = nil;
    }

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
    if (!muzak_is_allowed_js_event_type(payload[@"type"])) {
        return;
    }
    NSString *json = muzak_serialize_js_json(payload);
    [self emitJsonString:json];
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
    if (webView != self.webView) {
        return;
    }
    if (![self isWebViewOnYtmHost]) {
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
    self.pageLoaded = YES;
    [self exportCookiesFromStoreOnMainWithFromLogin:NO allowUnchanged:NO];

    uint64_t expectedSeq = self.loadSequence;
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

    [webView evaluateJavaScript:muzak_controller_script() completionHandler:^(id _Nullable result, NSError * _Nullable error) {
        (void)result;
        (void)error;
        if ([self isDestroyed] || self.loadSequence != expectedSeq) {
            return;
        }
        if (pending != nil) {
            pending[@"volume"] = @(self.latestVolume);
            pending[@"muted"] = @(self.latestMuted);
            pending[@"eq"] = self.latestEq;
            pending[@"desiredPlaying"] = @(self.latestDesiredPlaying);
            [self dispatchCommandOnMain:pending];
        } else if (unrequestedLoad && self.pendingLoad == nil && !self.needsNavigationAfterCookies) {
            [self dispatchCommandOnMain:@{ @"action": @"stop" }];
        }
    }];
}

- (void)webView:(WKWebView *)webView
    didFailNavigation:(WKNavigation *)navigation
            withError:(NSError *)error {
    (void)navigation;
    if ([self isDestroyed] || webView != self.webView) {
        return;
    }
    if (error != nil && [error.domain isEqualToString:NSURLErrorDomain] && error.code == NSURLErrorCancelled) {
        return;
    }
    uint64_t gen = self.pendingLoad != nil
        ? [self.pendingLoad[@"generation"] unsignedLongLongValue]
        : self.currentGeneration;
    NSString *vid = self.pendingLoad != nil
        ? self.pendingLoad[@"videoId"]
        : self.currentVideoId;
    NSString *desc = error.localizedDescription != nil ? error.localizedDescription : @"WebKit navigation failed";
    [self emitErrorForGeneration:gen videoId:vid message:desc];
}

- (void)webView:(WKWebView *)webView
    didFailProvisionalNavigation:(WKNavigation *)navigation
                       withError:(NSError *)error {
    (void)navigation;
    if ([self isDestroyed] || webView != self.webView) {
        return;
    }
    if (error != nil && [error.domain isEqualToString:NSURLErrorDomain] && error.code == NSURLErrorCancelled) {
        return;
    }
    uint64_t gen = self.pendingLoad != nil
        ? [self.pendingLoad[@"generation"] unsignedLongLongValue]
        : self.currentGeneration;
    NSString *vid = self.pendingLoad != nil
        ? self.pendingLoad[@"videoId"]
        : self.currentVideoId;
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
