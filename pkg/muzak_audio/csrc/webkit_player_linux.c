#define _GNU_SOURCE

#include <ctype.h>
#include <errno.h>
#include <glib-unix.h>
#include <gtk/gtk.h>
#include <jsc/jsc.h>
#include <json-glib/json-glib.h>
#include <libsoup/soup.h>
#include <math.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <unistd.h>
#include <webkit2/webkit2.h>
#ifdef HAVE_GTK_LAYER_SHELL
#include <gtk-layer-shell.h>
#endif

static const char *kMuzakScriptHandlerName = "muzakPlayer";
static const char *kMuzakYtmHost = "music.youtube.com";
static const int kMuzakSeedCookieMaxAgeSecs = 365 * 24 * 3600;

typedef enum {
    MUZAK_DECK_PREBUFFER_IDLE = 0,
    MUZAK_DECK_PREBUFFER_BOOTING = 1,
    MUZAK_DECK_PREBUFFER_PREBUFFERING = 2,
    MUZAK_DECK_PREBUFFER_READY = 3,
} MuzakDeckPrebufferState;

typedef struct MuzakLinuxPlayer MuzakLinuxPlayer;

typedef struct {
    MuzakLinuxPlayer *owner;
    char *name;
    WebKitWebView *web_view;
    WebKitUserContentManager *ucm;
    bool page_loaded;
    bool is_navigating_to_home;
    MuzakDeckPrebufferState prebuffer_state;
    char *prebuffer_video_id;
    uint64_t prebuffer_seq;
    char *pending_prebuffer_video_id;
} MuzakWebKitDeck;

typedef struct {
    uint64_t generation;
    char *video_id;
    double volume;
    bool muted;
    bool desired_playing;
    bool already_navigated;
    char *eq_json;
} MuzakPendingLoad;

struct MuzakLinuxPlayer {
    bool is_destroyed;
    char *user_agent;
    char *data_dir;
    char *guard_script;
    char *controller_script;

    WebKitWebsiteDataManager *data_manager;
    WebKitWebContext *web_context;
    WebKitCookieManager *cookie_manager;
    WebKitWebsitePolicies *deck_policies;
    gulong cookie_changed_handler_id;

    GtkWidget *host_window;
    GtkWidget *host_box;
    MuzakWebKitDeck *active_deck;
    MuzakWebKitDeck *standby_deck;

    GtkWidget *login_window;
    WebKitWebView *login_web_view;

    bool wants_prewarm;
    uint64_t cookie_sync_debounce_seq;
    char *last_emitted_cookie_header;
    bool last_emitted_from_login;
    bool login_saw_non_ytm_navigation;

    bool is_clearing_cookies;
    uint64_t clear_cookies_seq;
    int cookie_seed_pending_count;
    uint64_t cookie_seed_generation;
    uint64_t cookie_seed_timed_out_generation;

    bool needs_navigation_after_cookies;
    MuzakPendingLoad *pending_load;
    uint64_t current_generation;
    uint64_t load_sequence;
    char *current_video_id;

    double latest_volume;
    bool latest_muted;
    bool latest_desired_playing;
    char *latest_eq_json;

    GString *stdin_buf;
    guint stdin_watch_id;
};

static const char *kDefaultEqJson =
    "{\"enabled\":false,\"preampDb\":0.0,\"bands\":[0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0,0.0]}";

static double clamp_volume(double v) {
    if (!isfinite(v)) return 1.0;
    if (v < 0.0) return 0.0;
    if (v > 1.0) return 1.0;
    return v;
}

static double sanitize_non_negative_secs(double v) {
    if (isfinite(v) && v >= 0.0) return v;
    return 0.0;
}

static void replace_string(char **slot, const char *value) {
    g_free(*slot);
    *slot = value ? g_strdup(value) : NULL;
}

static char *validate_video_id(const char *raw) {
    if (!raw) return NULL;
    while (*raw && isspace((unsigned char)*raw)) raw++;
    size_t len = strlen(raw);
    while (len > 0 && isspace((unsigned char)raw[len - 1])) len--;
    if (len == 0 || len > 64) return NULL;
    for (size_t i = 0; i < len; i++) {
        unsigned char c = (unsigned char)raw[i];
        bool ok = (c >= 'A' && c <= 'Z') ||
                  (c >= 'a' && c <= 'z') ||
                  (c >= '0' && c <= '9') ||
                  c == '_' || c == '-';
        if (!ok) return NULL;
    }
    return g_strndup(raw, len);
}

static bool str_is_ascii_printable(const char *s) {
    if (!s) return false;
    for (const unsigned char *p = (const unsigned char *)s; *p; p++) {
        if (*p < 0x20 || *p > 0x7E) return false;
    }
    return true;
}

static bool str_has_control_chars(const char *s) {
    if (!s) return false;
    for (const unsigned char *p = (const unsigned char *)s; *p; p++) {
        if (*p < 0x20 || *p == 0x7F) return true;
    }
    return false;
}

static bool is_ytm_cookie_domain(const char *domain) {
    if (!domain || !*domain) return false;
    return g_ascii_strcasecmp(domain, "music.youtube.com") == 0 ||
           g_ascii_strcasecmp(domain, ".music.youtube.com") == 0 ||
           g_ascii_strcasecmp(domain, "youtube.com") == 0 ||
           g_ascii_strcasecmp(domain, ".youtube.com") == 0;
}

static bool has_suffix_ci(const char *str, const char *suffix) {
    size_t slen = strlen(str);
    size_t suflen = strlen(suffix);
    if (slen < suflen) return false;
    return g_ascii_strcasecmp(str + (slen - suflen), suffix) == 0;
}

static bool is_clearable_auth_domain(const char *domain) {
    if (!domain || !*domain) return false;
    return g_ascii_strcasecmp(domain, "youtube.com") == 0 ||
           has_suffix_ci(domain, ".youtube.com") ||
           g_ascii_strcasecmp(domain, "google.com") == 0 ||
           has_suffix_ci(domain, ".google.com") ||
           g_ascii_strcasecmp(domain, "googleusercontent.com") == 0 ||
           has_suffix_ci(domain, ".googleusercontent.com");
}

static int cookie_domain_priority(const char *domain) {
    if (!domain || !*domain) return 0;
    if (g_ascii_strcasecmp(domain, "music.youtube.com") == 0) return 4;
    if (g_ascii_strcasecmp(domain, ".music.youtube.com") == 0) return 3;
    if (g_ascii_strcasecmp(domain, "youtube.com") == 0) return 2;
    if (g_ascii_strcasecmp(domain, ".youtube.com") == 0) return 1;
    return 0;
}

static bool is_ytm_cookie_path(const char *path) {
    if (!path || !*path) return true;
    return strcmp(path, "/") == 0 ||
           strcmp(path, "/youtubei") == 0 ||
           g_str_has_prefix(path, "/youtubei/");
}

static bool is_allowed_js_event_type(const char *t) {
    if (!t) return false;
    return strcmp(t, "state") == 0 ||
           strcmp(t, "ended") == 0 ||
           strcmp(t, "error") == 0;
}

static char *extract_host_from_uri(const char *uri) {
    if (!uri || !*uri) return NULL;
    GUri *parsed = g_uri_parse(uri, G_URI_FLAGS_NONE, NULL);
    if (!parsed) return NULL;
    const char *host = g_uri_get_host(parsed);
    char *copy = (host && *host) ? g_strdup(host) : NULL;
    g_uri_unref(parsed);
    return copy;
}

static bool is_deck_on_ytm_host(const MuzakWebKitDeck *deck) {
    if (!deck || !deck->web_view) return false;
    const char *uri = webkit_web_view_get_uri(deck->web_view);
    char *host = extract_host_from_uri(uri);
    bool match = host && g_ascii_strcasecmp(host, kMuzakYtmHost) == 0;
    g_free(host);
    return match;
}

static void emit_json_line(MuzakLinuxPlayer *p, const char *json_str) {
    if (!p || p->is_destroyed || !json_str || !*json_str) return;
    /* Strip any accidental embedded newlines so framing stays 1 JSON object per line */
    size_t len = strlen(json_str);
    bool has_nl = (strchr(json_str, '\n') != NULL || strchr(json_str, '\r') != NULL);
    if (!has_nl) {
        fwrite(json_str, 1, len, stdout);
        fputc('\n', stdout);
        fflush(stdout);
        return;
    }
    GString *clean = g_string_sized_new(len + 1);
    for (size_t i = 0; i < len; i++) {
        char c = json_str[i];
        if (c == '\n' || c == '\r') {
            g_string_append_c(clean, ' ');
        } else {
            g_string_append_c(clean, c);
        }
    }
    fwrite(clean->str, 1, clean->len, stdout);
    fputc('\n', stdout);
    fflush(stdout);
    g_string_free(clean, TRUE);
}

static char *node_to_json_string(JsonNode *node) {
    if (!node) return NULL;
    JsonGenerator *gen = json_generator_new();
    json_generator_set_pretty(gen, FALSE);
    json_generator_set_root(gen, node);
    gchar *out = json_generator_to_data(gen, NULL);
    g_object_unref(gen);
    return out;
}

static char *escape_js_line_separators(const char *json_str) {
    if (!json_str) return NULL;
    /* Replace UTF-8 U+2028 (E2 80 A8) and U+2029 (E2 80 A9) for JS safety */
    GString *out = g_string_sized_new(strlen(json_str));
    for (const unsigned char *s = (const unsigned char *)json_str; *s; ) {
        if (s[0] == 0xE2 && s[1] == 0x80 && (s[2] == 0xA8 || s[2] == 0xA9)) {
            g_string_append(out, s[2] == 0xA8 ? "\\u2028" : "\\u2029");
            s += 3;
        } else {
            g_string_append_c(out, (char)*s);
            s++;
        }
    }
    return g_string_free(out, FALSE);
}

static void emit_error_event(
    MuzakLinuxPlayer *p,
    uint64_t generation,
    const char *video_id,
    const char *message
) {
    JsonBuilder *b = json_builder_new();
    json_builder_begin_object(b);
    json_builder_set_member_name(b, "type");
    json_builder_add_string_value(b, "error");
    json_builder_set_member_name(b, "generation");
    json_builder_add_int_value(b, (gint64)generation);
    json_builder_set_member_name(b, "videoId");
    json_builder_add_string_value(b, video_id ? video_id : "");
    json_builder_set_member_name(b, "status");
    json_builder_add_string_value(b, "error");
    json_builder_set_member_name(b, "positionSecs");
    json_builder_add_double_value(b, 0.0);
    json_builder_set_member_name(b, "durationSecs");
    json_builder_add_double_value(b, 0.0);
    json_builder_set_member_name(b, "codec");
    json_builder_add_null_value(b);
    json_builder_set_member_name(b, "bitrateKbps");
    json_builder_add_null_value(b);
    json_builder_set_member_name(b, "error");
    json_builder_add_string_value(b, message ? message : "Unknown WebKit error");
    json_builder_end_object(b);

    JsonNode *root = json_builder_get_root(b);
    char *json = node_to_json_string(root);
    emit_json_line(p, json);
    g_free(json);
    json_node_unref(root);
    g_object_unref(b);
}

static char *normalize_eq_json(const char *eq_json) {
    if (!eq_json || !*eq_json) return g_strdup(kDefaultEqJson);
    JsonParser *parser = json_parser_new();
    if (!json_parser_load_from_data(parser, eq_json, -1, NULL)) {
        g_object_unref(parser);
        return g_strdup(kDefaultEqJson);
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        g_object_unref(parser);
        return g_strdup(kDefaultEqJson);
    }
    char *compact = node_to_json_string(root);
    g_object_unref(parser);
    return compact ? compact : g_strdup(kDefaultEqJson);
}

static void add_parsed_eq_member(JsonBuilder *b, const char *eq_json) {
    json_builder_set_member_name(b, "eq");
    JsonParser *parser = json_parser_new();
    const char *src = (eq_json && *eq_json) ? eq_json : kDefaultEqJson;
    if (json_parser_load_from_data(parser, src, -1, NULL)) {
        JsonNode *root = json_parser_get_root(parser);
        if (root && JSON_NODE_HOLDS_OBJECT(root)) {
            json_builder_add_value(b, json_node_copy(root));
            g_object_unref(parser);
            return;
        }
    }
    g_object_unref(parser);
    JsonParser *fb = json_parser_new();
    json_parser_load_from_data(fb, kDefaultEqJson, -1, NULL);
    json_builder_add_value(b, json_node_copy(json_parser_get_root(fb)));
    g_object_unref(fb);
}

static void free_pending_load(MuzakPendingLoad *pl) {
    if (!pl) return;
    g_free(pl->video_id);
    g_free(pl->eq_json);
    g_free(pl);
}

static void eval_js_ignore_cb(GObject *src, GAsyncResult *res, gpointer user_data) {
    (void)user_data;
    GError *err = NULL;
    JSCValue *val = webkit_web_view_evaluate_javascript_finish(WEBKIT_WEB_VIEW(src), res, &err);
    if (val) g_object_unref(val);
    if (err) g_error_free(err);
}

static void eval_js_on_deck(MuzakWebKitDeck *deck, const char *js) {
    if (!deck || !deck->web_view || !js || !*js) return;
    webkit_web_view_evaluate_javascript(
        deck->web_view,
        js,
        -1,
        NULL,
        NULL,
        NULL,
        eval_js_ignore_cb,
        NULL
    );
}

static void dispatch_json_cmd_to_deck(MuzakLinuxPlayer *p, MuzakWebKitDeck *deck, const char *cmd_json) {
    if (!p || p->is_destroyed || !deck || !deck->web_view || !cmd_json) return;
    char *safe = escape_js_line_separators(cmd_json);
    char *js = g_strdup_printf("window.__muzakPlayer && window.__muzakPlayer.dispatch(%s);", safe);
    eval_js_on_deck(deck, js);
    g_free(js);
    g_free(safe);
}

static void dispatch_simple_action(MuzakLinuxPlayer *p, MuzakWebKitDeck *deck, const char *action) {
    char *cmd = g_strdup_printf("{\"action\":\"%s\"}", action);
    dispatch_json_cmd_to_deck(p, deck, cmd);
    g_free(cmd);
}

static char *build_load_or_activate_cmd_json(
    const char *action,
    uint64_t generation,
    const char *video_id,
    double volume,
    bool muted,
    const char *eq_json,
    bool desired_playing,
    bool include_already_navigated,
    bool already_navigated
) {
    JsonBuilder *b = json_builder_new();
    json_builder_begin_object(b);
    json_builder_set_member_name(b, "action");
    json_builder_add_string_value(b, action);
    json_builder_set_member_name(b, "generation");
    json_builder_add_int_value(b, (gint64)generation);
    json_builder_set_member_name(b, "videoId");
    json_builder_add_string_value(b, video_id ? video_id : "");
    json_builder_set_member_name(b, "volume");
    json_builder_add_double_value(b, clamp_volume(volume));
    json_builder_set_member_name(b, "muted");
    json_builder_add_boolean_value(b, muted);
    add_parsed_eq_member(b, eq_json);
    json_builder_set_member_name(b, "desiredPlaying");
    json_builder_add_boolean_value(b, desired_playing);
    if (include_already_navigated) {
        json_builder_set_member_name(b, "alreadyNavigated");
        json_builder_add_boolean_value(b, already_navigated);
    }
    json_builder_end_object(b);

    JsonNode *root = json_builder_get_root(b);
    char *json = node_to_json_string(root);
    json_node_unref(root);
    g_object_unref(b);
    return json;
}

/* Cookie formatting & parsing */

static int cmp_str_ptr(const void *a, const void *b) {
    const char *sa = *(const char *const *)a;
    const char *sb = *(const char *const *)b;
    return strcmp(sa, sb);
}

static char *format_ytm_cookies(GList *cookies) {
    if (!cookies) return NULL;
    GDateTime *now = g_date_time_new_now_utc();
    GHashTable *selected = g_hash_table_new(g_str_hash, g_str_equal);

    for (GList *l = cookies; l != NULL; l = l->next) {
        SoupCookie *c = (SoupCookie *)l->data;
        if (!c) continue;
        const char *domain = soup_cookie_get_domain(c);
        const char *path = soup_cookie_get_path(c);
        const char *name = soup_cookie_get_name(c);
        const char *value = soup_cookie_get_value(c);
        if (!is_ytm_cookie_domain(domain) || !is_ytm_cookie_path(path)) continue;
        if (!name || !*name || !value || !*value) continue;
        if (!str_is_ascii_printable(name) || !str_is_ascii_printable(value)) continue;
        if (strchr(name, ';') || strchr(name, '=') || strchr(value, ';')) continue;

        GDateTime *exp = soup_cookie_get_expires(c);
        if (exp && g_date_time_compare(exp, now) <= 0) continue;

        SoupCookie *existing = g_hash_table_lookup(selected, name);
        if (!existing) {
            g_hash_table_insert(selected, (gpointer)name, c);
            continue;
        }
        int new_prio = cookie_domain_priority(domain);
        int old_prio = cookie_domain_priority(soup_cookie_get_domain(existing));
        bool replace = false;
        if (new_prio > old_prio) {
            replace = true;
        } else if (new_prio == old_prio) {
            const char *old_path = soup_cookie_get_path(existing);
            size_t new_plen = path ? strlen(path) : 0;
            size_t old_plen = old_path ? strlen(old_path) : 0;
            if (new_plen > old_plen) {
                replace = true;
            } else if (new_plen == old_plen) {
                GDateTime *old_exp = soup_cookie_get_expires(existing);
                if (exp && old_exp) {
                    replace = (g_date_time_compare(exp, old_exp) > 0);
                } else if (exp && !old_exp) {
                    replace = true;
                }
            }
        }
        if (replace) {
            g_hash_table_insert(selected, (gpointer)name, c);
        }
    }

    bool has_sapisid =
        g_hash_table_lookup(selected, "SAPISID") != NULL ||
        g_hash_table_lookup(selected, "__Secure-3PAPISID") != NULL ||
        g_hash_table_lookup(selected, "__Secure-1PAPISID") != NULL;
    bool has_sid =
        g_hash_table_lookup(selected, "SID") != NULL ||
        g_hash_table_lookup(selected, "__Secure-1PSID") != NULL ||
        g_hash_table_lookup(selected, "__Secure-3PSID") != NULL;

    char *result = NULL;
    if (has_sapisid && has_sid) {
        guint n = g_hash_table_size(selected);
        if (n > 0) {
            GPtrArray *keys = g_ptr_array_sized_new(n);
            GHashTableIter iter;
            gpointer k, v;
            g_hash_table_iter_init(&iter, selected);
            while (g_hash_table_iter_next(&iter, &k, &v)) {
                g_ptr_array_add(keys, k);
            }
            qsort(keys->pdata, keys->len, sizeof(gpointer), cmp_str_ptr);
            GString *buf = g_string_new(NULL);
            for (guint i = 0; i < keys->len; i++) {
                const char *cname = (const char *)keys->pdata[i];
                SoupCookie *cookie = g_hash_table_lookup(selected, cname);
                if (i > 0) g_string_append(buf, "; ");
                g_string_append_printf(buf, "%s=%s", cname, soup_cookie_get_value(cookie));
            }
            result = g_string_free(buf, FALSE);
            if (!result || !*result) {
                g_free(result);
                result = NULL;
            }
            g_ptr_array_unref(keys);
        }
    }

    g_hash_table_destroy(selected);
    g_date_time_unref(now);
    return result;
}

static GPtrArray *parse_cookie_header_to_soup(const char *cookie_header) {
    GPtrArray *arr = g_ptr_array_new_with_free_func((GDestroyNotify)soup_cookie_free);
    if (!cookie_header || !*cookie_header) return arr;

    gchar **parts = g_strsplit(cookie_header, ";", -1);
    for (int i = 0; parts && parts[i]; i++) {
        char *part = g_strstrip(parts[i]);
        if (!*part) continue;
        char *eq = strchr(part, '=');
        if (!eq || eq == part) continue;
        *eq = '\0';
        char *name = g_strstrip(part);
        char *value = g_strstrip(eq + 1);
        if (!*name || !*value) continue;
        if (str_has_control_chars(name) || str_has_control_chars(value)) continue;

        const char *domain = g_str_has_prefix(name, "__Host-") ? kMuzakYtmHost : ".youtube.com";
        SoupCookie *cookie = soup_cookie_new(name, value, domain, "/", kMuzakSeedCookieMaxAgeSecs);
        if (cookie) {
            soup_cookie_set_secure(cookie, TRUE);
            g_ptr_array_add(arr, cookie);
        }
    }
    g_strfreev(parts);
    return arr;
}

/* Forward declarations */
static void ensure_deck_web_view(MuzakLinuxPlayer *p, MuzakWebKitDeck *deck);
static void ensure_standby_deck_booted(MuzakLinuxPlayer *p);
static void start_prewarm_if_needed(MuzakLinuxPlayer *p);
static void start_prebuffer_on_standby(MuzakLinuxPlayer *p, const char *valid_video_id);
static void flush_pending_load_after_cookies(MuzakLinuxPlayer *p);
static void export_cookies_from_store(MuzakLinuxPlayer *p, bool from_login, bool allow_unchanged);

/* Cookie emission & export */

static void emit_formatted_cookies_if_changed(
    MuzakLinuxPlayer *p,
    const char *header,
    bool from_login,
    bool allow_unchanged
) {
    if (!p || p->is_destroyed || p->is_clearing_cookies || p->cookie_seed_pending_count > 0) {
        return;
    }
    if (!header || !*header) return;

    bool is_same = p->last_emitted_cookie_header && strcmp(p->last_emitted_cookie_header, header) == 0;
    if (is_same) {
        if (!from_login || !allow_unchanged || p->last_emitted_from_login) {
            return;
        }
    }

    replace_string(&p->last_emitted_cookie_header, header);
    p->last_emitted_from_login = from_login;

    JsonBuilder *b = json_builder_new();
    json_builder_begin_object(b);
    json_builder_set_member_name(b, "type");
    json_builder_add_string_value(b, "cookies");
    json_builder_set_member_name(b, "cookieHeader");
    json_builder_add_string_value(b, header);
    json_builder_set_member_name(b, "fromLogin");
    json_builder_add_boolean_value(b, from_login);
    json_builder_end_object(b);

    JsonNode *root = json_builder_get_root(b);
    char *json = node_to_json_string(root);
    emit_json_line(p, json);
    g_free(json);
    json_node_unref(root);
    g_object_unref(b);
}

typedef struct {
    MuzakLinuxPlayer *player;
    bool from_login;
    bool allow_unchanged;
    uint64_t clear_seq;
    uint64_t seed_gen;
} CookieExportCtx;

static void export_cookies_cb(GObject *src, GAsyncResult *res, gpointer user_data) {
    CookieExportCtx *ctx = (CookieExportCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    GError *err = NULL;
    GList *cookies = webkit_cookie_manager_get_all_cookies_finish(WEBKIT_COOKIE_MANAGER(src), res, &err);
    if (err) {
        g_error_free(err);
        g_free(ctx);
        return;
    }
    if (!p->is_destroyed &&
        !p->is_clearing_cookies &&
        p->cookie_seed_pending_count == 0 &&
        p->clear_cookies_seq == ctx->clear_seq &&
        p->cookie_seed_generation == ctx->seed_gen) {
        char *header = format_ytm_cookies(cookies);
        emit_formatted_cookies_if_changed(p, header, ctx->from_login, ctx->allow_unchanged);
        g_free(header);
    }
    g_list_free_full(cookies, (GDestroyNotify)soup_cookie_free);
    g_free(ctx);
}

static void export_cookies_from_store(MuzakLinuxPlayer *p, bool from_login, bool allow_unchanged) {
    if (!p || p->is_destroyed || p->is_clearing_cookies || p->cookie_seed_pending_count > 0 || !p->cookie_manager) {
        return;
    }
    CookieExportCtx *ctx = g_new0(CookieExportCtx, 1);
    ctx->player = p;
    ctx->from_login = from_login;
    ctx->allow_unchanged = allow_unchanged;
    ctx->clear_seq = p->clear_cookies_seq;
    ctx->seed_gen = p->cookie_seed_generation;
    webkit_cookie_manager_get_all_cookies(p->cookie_manager, NULL, export_cookies_cb, ctx);
}

typedef struct {
    MuzakLinuxPlayer *player;
    uint64_t seq;
} CookieDebounceCtx;

static gboolean cookie_debounce_timeout(gpointer user_data) {
    CookieDebounceCtx *ctx = (CookieDebounceCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    if (!p->is_destroyed &&
        !p->is_clearing_cookies &&
        p->cookie_seed_pending_count == 0 &&
        p->cookie_sync_debounce_seq == ctx->seq) {
        export_cookies_from_store(p, false, false);
    }
    g_free(ctx);
    return G_SOURCE_REMOVE;
}

static void on_cookies_changed(WebKitCookieManager *cm, gpointer user_data) {
    (void)cm;
    MuzakLinuxPlayer *p = (MuzakLinuxPlayer *)user_data;
    if (!p || p->is_destroyed || p->is_clearing_cookies || p->cookie_seed_pending_count > 0) {
        return;
    }
    p->cookie_sync_debounce_seq += 1;
    CookieDebounceCtx *ctx = g_new0(CookieDebounceCtx, 1);
    ctx->player = p;
    ctx->seq = p->cookie_sync_debounce_seq;
    g_timeout_add(1500, cookie_debounce_timeout, ctx);
}

/* Host window & WebView construction */

static WebKitSettings *make_webkit_settings(MuzakLinuxPlayer *p) {
    WebKitSettings *settings = webkit_settings_new();
    if (p->user_agent && *p->user_agent) {
        webkit_settings_set_user_agent(settings, p->user_agent);
    }
    webkit_settings_set_enable_javascript(settings, TRUE);
    webkit_settings_set_enable_webaudio(settings, TRUE);
    webkit_settings_set_enable_mediasource(settings, TRUE);
    webkit_settings_set_media_playback_requires_user_gesture(settings, FALSE);
    webkit_settings_set_media_playback_allows_inline(settings, TRUE);
    webkit_settings_set_hardware_acceleration_policy(
        settings,
        WEBKIT_HARDWARE_ACCELERATION_POLICY_NEVER
    );
    webkit_settings_set_enable_developer_extras(settings, FALSE);
    return settings;
}

static void ensure_web_context(MuzakLinuxPlayer *p) {
    if (!p || p->is_destroyed || p->web_context) return;

    const char *base_dir = (p->data_dir && *p->data_dir) ? p->data_dir : "/tmp/muzak-webkit";
    char *data_dir = g_build_filename(base_dir, "data", NULL);
    char *cache_dir = g_build_filename(base_dir, "cache", NULL);
    char *cookies_path = g_build_filename(base_dir, "cookies.sqlite", NULL);
    g_mkdir_with_parents(data_dir, 0700);
    g_mkdir_with_parents(cache_dir, 0700);

    p->data_manager = webkit_website_data_manager_new(
        "base-data-directory", data_dir,
        "base-cache-directory", cache_dir,
        NULL
    );
    p->web_context = webkit_web_context_new_with_website_data_manager(p->data_manager);
    p->cookie_manager = webkit_website_data_manager_get_cookie_manager(p->data_manager);
    webkit_cookie_manager_set_persistent_storage(
        p->cookie_manager,
        cookies_path,
        WEBKIT_COOKIE_PERSISTENT_STORAGE_SQLITE
    );
    webkit_cookie_manager_set_accept_policy(
        p->cookie_manager,
        WEBKIT_COOKIE_POLICY_ACCEPT_ALWAYS
    );
    p->cookie_changed_handler_id = g_signal_connect(
        p->cookie_manager,
        "changed",
        G_CALLBACK(on_cookies_changed),
        p
    );

    g_free(data_dir);
    g_free(cache_dir);
    g_free(cookies_path);
}

static void apply_empty_input_region(GtkWidget *widget, gpointer user_data) {
    (void)user_data;
    GdkWindow *gdk_win = gtk_widget_get_window(widget);
    if (gdk_win) {
        cairo_region_t *empty = cairo_region_create();
        gdk_window_input_shape_combine_region(gdk_win, empty, 0, 0);
        cairo_region_destroy(empty);
    }
}

static void ensure_host_window(MuzakLinuxPlayer *p) {
    if (!p || p->is_destroyed || p->host_window) return;
    /* Host hidden playback decks in a transparent, click-through Wayland
     * BACKGROUND layer surface (via gtk-layer-shell) when supported.
     * This keeps WebKitGTK's page visibility active ("visible") so MediaSource
     * and GStreamer playback run unthrottled without ever creating a tiled or
     * focusable Hyprland window. */
    p->host_window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_decorated(GTK_WINDOW(p->host_window), FALSE);
    gtk_window_set_accept_focus(GTK_WINDOW(p->host_window), FALSE);
    gtk_window_set_focus_on_map(GTK_WINDOW(p->host_window), FALSE);
    gtk_window_set_skip_taskbar_hint(GTK_WINDOW(p->host_window), TRUE);
    gtk_window_set_skip_pager_hint(GTK_WINDOW(p->host_window), TRUE);
    gtk_widget_set_app_paintable(p->host_window, TRUE);
    GdkScreen *screen = gtk_widget_get_screen(p->host_window);
    GdkVisual *visual = screen ? gdk_screen_get_rgba_visual(screen) : NULL;
    if (visual) {
        gtk_widget_set_visual(p->host_window, visual);
    }
    gtk_widget_set_opacity(p->host_window, 0.0);

    p->host_box = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 0);
    gtk_container_add(GTK_CONTAINER(p->host_window), p->host_box);
    gtk_window_set_default_size(GTK_WINDOW(p->host_window), 320, 180);
    gtk_widget_show(p->host_box);

    bool use_layer_shell = false;
#ifdef HAVE_GTK_LAYER_SHELL
    if (gtk_layer_is_supported()) {
        use_layer_shell = true;
        gtk_layer_init_for_window(GTK_WINDOW(p->host_window));
        gtk_layer_set_namespace(GTK_WINDOW(p->host_window), "muzak-webkit-audio");
        gtk_layer_set_layer(GTK_WINDOW(p->host_window), GTK_LAYER_SHELL_LAYER_BACKGROUND);
        gtk_layer_set_exclusive_zone(GTK_WINDOW(p->host_window), -1);
        gtk_layer_set_keyboard_mode(GTK_WINDOW(p->host_window), GTK_LAYER_SHELL_KEYBOARD_MODE_NONE);
    }
#endif
    g_signal_connect(p->host_window, "realize", G_CALLBACK(apply_empty_input_region), NULL);
    g_signal_connect(p->host_window, "map-event", G_CALLBACK(apply_empty_input_region), NULL);

    if (use_layer_shell) {
        gtk_widget_show(p->host_window);
    } else {
        gtk_widget_realize(p->host_window);
    }
}

static gboolean on_deck_decide_policy(
    WebKitWebView *web_view,
    WebKitPolicyDecision *decision,
    WebKitPolicyDecisionType decision_type,
    gpointer user_data
) {
    (void)web_view;
    MuzakLinuxPlayer *p = (MuzakLinuxPlayer *)user_data;
    if (!p || p->is_destroyed || !p->deck_policies) return FALSE;
    if (decision_type == WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION) {
        webkit_policy_decision_use_with_policies(decision, p->deck_policies);
        return TRUE;
    }
    return FALSE;
}

static void on_deck_script_message(
    WebKitUserContentManager *ucm,
    WebKitJavascriptResult *js_result,
    gpointer user_data
) {
    (void)ucm;
    MuzakWebKitDeck *deck = (MuzakWebKitDeck *)user_data;
    if (!deck || !deck->owner || deck->owner->is_destroyed || !js_result) return;
    MuzakLinuxPlayer *p = deck->owner;

    JSCValue *val = webkit_javascript_result_get_js_value(js_result);
    if (!val) return;
    char *raw = NULL;
    if (jsc_value_is_string(val)) {
        raw = jsc_value_to_string(val);
    } else if (jsc_value_is_object(val)) {
        raw = jsc_value_to_json(val, 0);
    }
    if (!raw || !*raw) {
        g_free(raw);
        return;
    }

    JsonParser *parser = json_parser_new();
    if (!json_parser_load_from_data(parser, raw, -1, NULL)) {
        g_object_unref(parser);
        g_free(raw);
        return;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        g_object_unref(parser);
        g_free(raw);
        return;
    }
    JsonObject *obj = json_node_get_object(root);
    const char *ev_type = json_object_has_member(obj, "type")
        ? json_object_get_string_member_with_default(obj, "type", NULL)
        : NULL;

    if (deck == p->active_deck) {
        if (is_allowed_js_event_type(ev_type) && json_object_has_member(obj, "generation")) {
            gint64 gen_val = json_object_get_int_member_with_default(obj, "generation", 0);
            if (p->current_generation != 0 && gen_val > 0 && (uint64_t)gen_val == p->current_generation) {
                char *compact = node_to_json_string(root);
                emit_json_line(p, compact);
                g_free(compact);
            }
        }
    } else if (deck == p->standby_deck && ev_type) {
        gint64 seq_val = json_object_has_member(obj, "seq")
            ? json_object_get_int_member_with_default(obj, "seq", 0)
            : 0;
        if (seq_val > 0 && (uint64_t)seq_val == deck->prebuffer_seq) {
            if (strcmp(ev_type, "prebufferReady") == 0) {
                const char *vid = json_object_has_member(obj, "videoId")
                    ? json_object_get_string_member_with_default(obj, "videoId", NULL)
                    : NULL;
                if (deck->prebuffer_state == MUZAK_DECK_PREBUFFER_PREBUFFERING &&
                    vid && deck->prebuffer_video_id &&
                    strcmp(deck->prebuffer_video_id, vid) == 0) {
                    deck->prebuffer_state = MUZAK_DECK_PREBUFFER_READY;
                }
            } else if (strcmp(ev_type, "prebufferError") == 0) {
                deck->prebuffer_state = MUZAK_DECK_PREBUFFER_IDLE;
                replace_string(&deck->prebuffer_video_id, NULL);
            }
        }
    }

    g_object_unref(parser);
    g_free(raw);
}

static bool is_video_id_active_or_pending(MuzakLinuxPlayer *p, const char *valid_vid) {
    if (!valid_vid || !*valid_vid) return false;
    if (p->pending_load && p->pending_load->video_id &&
        strcmp(p->pending_load->video_id, valid_vid) == 0) {
        return true;
    }
    if (p->latest_desired_playing && p->current_video_id &&
        strcmp(p->current_video_id, valid_vid) == 0) {
        return true;
    }
    return false;
}

static void on_deck_load_changed(
    WebKitWebView *web_view,
    WebKitLoadEvent load_event,
    gpointer user_data
) {
    MuzakWebKitDeck *deck = (MuzakWebKitDeck *)user_data;
    if (!deck || !deck->owner || deck->owner->is_destroyed) return;
    if (load_event != WEBKIT_LOAD_FINISHED) return;
    MuzakLinuxPlayer *p = deck->owner;

    if (deck == p->standby_deck) {
        deck->is_navigating_to_home = false;
        if (!is_deck_on_ytm_host(deck)) {
            deck->page_loaded = false;
            deck->prebuffer_state = MUZAK_DECK_PREBUFFER_IDLE;
            replace_string(&deck->prebuffer_video_id, NULL);
            replace_string(&deck->pending_prebuffer_video_id, NULL);
            deck->prebuffer_seq += 1;
            return;
        }
        deck->page_loaded = true;
        deck->prebuffer_state = MUZAK_DECK_PREBUFFER_IDLE;
        replace_string(&deck->prebuffer_video_id, NULL);
        if (p->controller_script) {
            eval_js_on_deck(deck, p->controller_script);
        }
        dispatch_simple_action(p, deck, "standbyIdle");

        if (deck->pending_prebuffer_video_id &&
            p->cookie_seed_pending_count == 0 &&
            !p->is_clearing_cookies) {
            char *pending_vid = g_strdup(deck->pending_prebuffer_video_id);
            if (is_video_id_active_or_pending(p, pending_vid)) {
                replace_string(&deck->pending_prebuffer_video_id, NULL);
            } else {
                start_prebuffer_on_standby(p, pending_vid);
            }
            g_free(pending_vid);
        }
        return;
    }

    if (deck != p->active_deck) return;

    deck->is_navigating_to_home = false;
    if (!is_deck_on_ytm_host(deck)) {
        deck->page_loaded = false;
        if (p->pending_load) {
            uint64_t gen = p->pending_load->generation;
            char *vid = g_strdup(p->pending_load->video_id ? p->pending_load->video_id : "");
            char *host = extract_host_from_uri(webkit_web_view_get_uri(web_view));
            char *msg = g_strdup_printf(
                "YouTube Music redirected to %s; please sign in or update cookies.",
                (host && *host) ? host : "an unexpected host"
            );
            free_pending_load(p->pending_load);
            p->pending_load = NULL;
            p->needs_navigation_after_cookies = false;
            emit_error_event(p, gen, vid, msg);
            g_free(msg);
            g_free(host);
            g_free(vid);
        }
        return;
    }

    deck->page_loaded = true;
    export_cookies_from_store(p, false, false);

    MuzakPendingLoad *pending = NULL;
    if (p->pending_load && p->cookie_seed_pending_count == 0 && !p->is_clearing_cookies) {
        pending = p->pending_load;
        p->pending_load = NULL;
    }
    bool unrequested_load = (!pending && !p->pending_load && !p->needs_navigation_after_cookies);

    if (p->controller_script) {
        eval_js_on_deck(deck, p->controller_script);
    }
    if (pending) {
        char *cmd = build_load_or_activate_cmd_json(
            "loadTrack",
            pending->generation,
            pending->video_id,
            p->latest_volume,
            p->latest_muted,
            p->latest_eq_json,
            p->latest_desired_playing,
            true,
            pending->already_navigated
        );
        dispatch_json_cmd_to_deck(p, deck, cmd);
        g_free(cmd);
        free_pending_load(pending);
    } else if (unrequested_load) {
        dispatch_simple_action(p, deck, "standbyIdle");
    }

    if (p->wants_prewarm && !p->is_clearing_cookies && p->cookie_seed_pending_count == 0) {
        ensure_standby_deck_booted(p);
    }
}

static gboolean on_deck_load_failed(
    WebKitWebView *web_view,
    WebKitLoadEvent load_event,
    const gchar *failing_uri,
    GError *error,
    gpointer user_data
) {
    (void)web_view;
    (void)load_event;
    (void)failing_uri;
    MuzakWebKitDeck *deck = (MuzakWebKitDeck *)user_data;
    if (!deck || !deck->owner || deck->owner->is_destroyed) return TRUE;
    MuzakLinuxPlayer *p = deck->owner;

    if (error) {
        if ((error->domain == WEBKIT_NETWORK_ERROR && error->code == WEBKIT_NETWORK_ERROR_CANCELLED) ||
            (error->domain == WEBKIT_POLICY_ERROR && error->code == WEBKIT_POLICY_ERROR_FRAME_LOAD_INTERRUPTED_BY_POLICY_CHANGE) ||
            (error->domain == G_IO_ERROR && error->code == G_IO_ERROR_CANCELLED)) {
            return TRUE;
        }
    }

    if (deck == p->standby_deck) {
        deck->is_navigating_to_home = false;
        deck->page_loaded = false;
        deck->prebuffer_state = MUZAK_DECK_PREBUFFER_IDLE;
        replace_string(&deck->prebuffer_video_id, NULL);
        replace_string(&deck->pending_prebuffer_video_id, NULL);
        deck->prebuffer_seq += 1;
        return TRUE;
    }

    if (deck != p->active_deck) return TRUE;

    deck->is_navigating_to_home = false;
    if (!p->pending_load && p->current_generation == 0) {
        deck->page_loaded = false;
        return TRUE;
    }
    uint64_t gen = p->pending_load ? p->pending_load->generation : p->current_generation;
    char *vid = g_strdup(
        p->pending_load && p->pending_load->video_id
            ? p->pending_load->video_id
            : (p->current_video_id ? p->current_video_id : "")
    );
    deck->page_loaded = false;
    free_pending_load(p->pending_load);
    p->pending_load = NULL;
    p->needs_navigation_after_cookies = false;
    emit_error_event(p, gen, vid, (error && error->message) ? error->message : "WebKit navigation failed");
    g_free(vid);
    return TRUE;
}

static void ensure_deck_web_view(MuzakLinuxPlayer *p, MuzakWebKitDeck *deck) {
    if (!p || p->is_destroyed || !deck) return;
    ensure_web_context(p);
    if (deck->web_view) return;
    ensure_host_window(p);
    if (!p->host_box) return;

    WebKitUserContentManager *ucm = webkit_user_content_manager_new();
    webkit_user_content_manager_register_script_message_handler(ucm, kMuzakScriptHandlerName);
    g_signal_connect(
        ucm,
        "script-message-received::muzakPlayer",
        G_CALLBACK(on_deck_script_message),
        deck
    );

    if (p->guard_script && *p->guard_script) {
        WebKitUserScript *guard = webkit_user_script_new(
            p->guard_script,
            WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
            WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START,
            NULL,
            NULL
        );
        webkit_user_content_manager_add_script(ucm, guard);
        webkit_user_script_unref(guard);
    }
    if (p->controller_script && *p->controller_script) {
        WebKitUserScript *ctrl = webkit_user_script_new(
            p->controller_script,
            WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
            WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_END,
            NULL,
            NULL
        );
        webkit_user_content_manager_add_script(ucm, ctrl);
        webkit_user_script_unref(ctrl);
    }

    WebKitSettings *settings = make_webkit_settings(p);
    if (!p->deck_policies) {
        p->deck_policies = webkit_website_policies_new_with_policies(
            "autoplay", WEBKIT_AUTOPLAY_ALLOW,
            NULL
        );
    }

    GtkWidget *wv = GTK_WIDGET(g_object_new(
        WEBKIT_TYPE_WEB_VIEW,
        "web-context", p->web_context,
        "user-content-manager", ucm,
        "settings", settings,
        "website-policies", p->deck_policies,
        NULL
    ));
    g_object_unref(settings);

    g_signal_connect(wv, "decide-policy", G_CALLBACK(on_deck_decide_policy), p);
    g_signal_connect(wv, "load-changed", G_CALLBACK(on_deck_load_changed), deck);
    g_signal_connect(wv, "load-failed", G_CALLBACK(on_deck_load_failed), deck);

    gtk_widget_set_size_request(wv, 320, 180);
    gtk_box_pack_start(GTK_BOX(p->host_box), wv, FALSE, FALSE, 0);
    gtk_widget_show(wv);
    gtk_widget_realize(wv);

    deck->ucm = ucm;
    deck->web_view = WEBKIT_WEB_VIEW(wv);
}

/* Silencing & deck flips */

typedef void (*SilenceCompletionFn)(gpointer user_data);

typedef struct {
    SilenceCompletionFn cb;
    gpointer user_data;
} SilenceEvalCtx;

static void silence_eval_cb(GObject *src, GAsyncResult *res, gpointer user_data) {
    SilenceEvalCtx *ctx = (SilenceEvalCtx *)user_data;
    GError *err = NULL;
    JSCValue *val = webkit_web_view_evaluate_javascript_finish(WEBKIT_WEB_VIEW(src), res, &err);
    if (val) g_object_unref(val);
    if (err) g_error_free(err);
    if (ctx->cb) ctx->cb(ctx->user_data);
    g_free(ctx);
}

static void silence_deck(
    MuzakWebKitDeck *deck,
    const char *action,
    SilenceCompletionFn cb,
    gpointer user_data
) {
    if (!deck || !deck->web_view) {
        if (cb) cb(user_data);
        return;
    }
    char *js = g_strdup_printf(
        "(function(){"
        "try{window.__muzakAllowAudio=false;window.__muzakPrebuffering=false;}catch(_){}"
        "try{if(window.__muzakPlayer){window.__muzakPlayer.dispatch({\"action\":\"%s\"});}}catch(_){}"
        "try{var p=document.getElementById('movie_player');if(p){"
        "try{if(typeof p.mute==='function')p.mute();}catch(_){}"
        "try{if(typeof p.setVolume==='function')p.setVolume(0);}catch(_){}"
        "try{if(typeof p.pauseVideo==='function')p.pauseVideo();}catch(_){}"
        "try{if(typeof p.stopVideo==='function')p.stopVideo();}catch(_){}"
        "}}catch(_){}"
        "try{var els=document.querySelectorAll('video,audio');for(var i=0;i<els.length;i++){"
        "try{els[i].muted=true;els[i].volume=0;if(typeof els[i].pause==='function')els[i].pause();}catch(_){}"
        "}}catch(_){}"
        "})();",
        action ? action : "standbyIdle"
    );
    SilenceEvalCtx *ctx = g_new0(SilenceEvalCtx, 1);
    ctx->cb = cb;
    ctx->user_data = user_data;
    webkit_web_view_evaluate_javascript(
        deck->web_view,
        js,
        -1,
        NULL,
        NULL,
        NULL,
        silence_eval_cb,
        ctx
    );
    g_free(js);
}

static void reset_standby_deck(MuzakLinuxPlayer *p, bool clear_pending_prebuffer) {
    MuzakWebKitDeck *deck = p->standby_deck;
    if (!deck) return;
    deck->prebuffer_seq += 1;
    deck->prebuffer_state = MUZAK_DECK_PREBUFFER_IDLE;
    replace_string(&deck->prebuffer_video_id, NULL);
    if (clear_pending_prebuffer) {
        replace_string(&deck->pending_prebuffer_video_id, NULL);
    }
    if (deck->page_loaded && deck->web_view) {
        dispatch_simple_action(p, deck, "standbyIdle");
    }
}

static void start_prebuffer_on_standby(MuzakLinuxPlayer *p, const char *valid_video_id) {
    if (!p || p->is_destroyed || !valid_video_id || !*valid_video_id) return;
    MuzakWebKitDeck *standby = p->standby_deck;
    if (!standby) return;

    if (!standby->page_loaded || !is_deck_on_ytm_host(standby)) {
        replace_string(&standby->pending_prebuffer_video_id, valid_video_id);
        ensure_standby_deck_booted(p);
        return;
    }

    standby->prebuffer_seq += 1;
    standby->prebuffer_state = MUZAK_DECK_PREBUFFER_PREBUFFERING;
    replace_string(&standby->prebuffer_video_id, valid_video_id);
    replace_string(&standby->pending_prebuffer_video_id, NULL);

    JsonBuilder *b = json_builder_new();
    json_builder_begin_object(b);
    json_builder_set_member_name(b, "action");
    json_builder_add_string_value(b, "prebuffer");
    json_builder_set_member_name(b, "videoId");
    json_builder_add_string_value(b, valid_video_id);
    json_builder_set_member_name(b, "seq");
    json_builder_add_int_value(b, (gint64)standby->prebuffer_seq);
    json_builder_end_object(b);
    JsonNode *root = json_builder_get_root(b);
    char *cmd = node_to_json_string(root);
    dispatch_json_cmd_to_deck(p, standby, cmd);
    g_free(cmd);
    json_node_unref(root);
    g_object_unref(b);
}

static void ensure_standby_deck_booted(MuzakLinuxPlayer *p) {
    if (!p || p->is_destroyed || p->cookie_seed_pending_count > 0 || p->is_clearing_cookies) {
        return;
    }
    MuzakWebKitDeck *standby = p->standby_deck;
    if (!standby) return;
    ensure_deck_web_view(p, standby);
    if (!standby->web_view) return;

    if (standby->page_loaded && is_deck_on_ytm_host(standby)) {
        if (standby->pending_prebuffer_video_id) {
            char *pending_vid = g_strdup(standby->pending_prebuffer_video_id);
            if (is_video_id_active_or_pending(p, pending_vid)) {
                replace_string(&standby->pending_prebuffer_video_id, NULL);
            } else {
                start_prebuffer_on_standby(p, pending_vid);
            }
            g_free(pending_vid);
        }
        return;
    }
    if (standby->is_navigating_to_home) return;

    standby->is_navigating_to_home = true;
    standby->page_loaded = false;
    standby->prebuffer_state = MUZAK_DECK_PREBUFFER_BOOTING;
    replace_string(&standby->prebuffer_video_id, NULL);
    webkit_web_view_load_uri(standby->web_view, "https://music.youtube.com");
}

static void start_prewarm_if_needed(MuzakLinuxPlayer *p) {
    if (!p || p->is_destroyed || p->cookie_seed_pending_count > 0 || p->is_clearing_cookies) {
        return;
    }
    ensure_deck_web_view(p, p->active_deck);
    if (!p->pending_load &&
        !p->active_deck->page_loaded &&
        !p->active_deck->is_navigating_to_home &&
        p->active_deck->web_view) {
        const char *uri = webkit_web_view_get_uri(p->active_deck->web_view);
        if (!uri || !*uri) {
            p->active_deck->is_navigating_to_home = true;
            p->active_deck->page_loaded = false;
            webkit_web_view_load_uri(p->active_deck->web_view, "https://music.youtube.com");
        }
    }
    if (p->active_deck->page_loaded && is_deck_on_ytm_host(p->active_deck)) {
        ensure_standby_deck_booted(p);
    }
}

static void navigate_active_deck_to_video(MuzakLinuxPlayer *p, const char *video_id, uint64_t generation) {
    if (!p || p->is_destroyed) return;
    ensure_deck_web_view(p, p->active_deck);
    char *valid_vid = validate_video_id(video_id);
    if (!valid_vid) {
        emit_error_event(p, generation, video_id ? video_id : "", "Invalid video ID");
        return;
    }
    char *url = g_strdup_printf("https://music.youtube.com/watch?v=%s", valid_vid);
    p->active_deck->page_loaded = false;
    p->active_deck->is_navigating_to_home = false;
    webkit_web_view_load_uri(p->active_deck->web_view, url);
    g_free(url);
    g_free(valid_vid);
}

static void flush_pending_load_after_cookies(MuzakLinuxPlayer *p) {
    if (!p || p->is_destroyed || p->cookie_seed_pending_count > 0 || p->is_clearing_cookies) {
        return;
    }
    if (p->pending_load) {
        if (p->needs_navigation_after_cookies) {
            p->needs_navigation_after_cookies = false;
            navigate_active_deck_to_video(p, p->pending_load->video_id, p->pending_load->generation);
        } else if (p->active_deck->page_loaded && is_deck_on_ytm_host(p->active_deck)) {
            MuzakPendingLoad *pl = p->pending_load;
            p->pending_load = NULL;
            p->load_sequence += 1;
            char *cmd = build_load_or_activate_cmd_json(
                "loadTrack",
                pl->generation,
                pl->video_id,
                p->latest_volume,
                p->latest_muted,
                p->latest_eq_json,
                p->latest_desired_playing,
                true,
                pl->already_navigated
            );
            dispatch_json_cmd_to_deck(p, p->active_deck, cmd);
            g_free(cmd);
            free_pending_load(pl);
        }
    }
    if (p->wants_prewarm) {
        start_prewarm_if_needed(p);
    }
    if (p->standby_deck->pending_prebuffer_video_id) {
        char *pending_vid = g_strdup(p->standby_deck->pending_prebuffer_video_id);
        if (is_video_id_active_or_pending(p, pending_vid)) {
            replace_string(&p->standby_deck->pending_prebuffer_video_id, NULL);
        } else if (p->standby_deck->page_loaded && is_deck_on_ytm_host(p->standby_deck)) {
            start_prebuffer_on_standby(p, pending_vid);
        } else {
            ensure_standby_deck_booted(p);
        }
        g_free(pending_vid);
    }
}

/* Cookie seeding & clearing */

typedef struct {
    MuzakLinuxPlayer *player;
    uint64_t seed_gen;
    GPtrArray *new_cookies;
    int remaining_deletes;
} SeedCookiesCtx;

static void seed_ctx_unref(SeedCookiesCtx *ctx) {
    if (!ctx) return;
    if (ctx->new_cookies) g_ptr_array_unref(ctx->new_cookies);
    g_free(ctx);
}

static gboolean cookie_seed_timeout_cb(gpointer user_data) {
    SeedCookiesCtx *ctx = (SeedCookiesCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    if (!p->is_destroyed && p->cookie_seed_generation == ctx->seed_gen && p->cookie_seed_pending_count > 0) {
        p->cookie_seed_timed_out_generation = ctx->seed_gen;
        p->cookie_seed_pending_count = 0;
        flush_pending_load_after_cookies(p);
    }
    seed_ctx_unref(ctx);
    return G_SOURCE_REMOVE;
}

typedef struct {
    MuzakLinuxPlayer *player;
    uint64_t seed_gen;
} AddCookieItemCtx;

static void add_cookie_done_cb(GObject *src, GAsyncResult *res, gpointer user_data) {
    AddCookieItemCtx *ctx = (AddCookieItemCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    GError *err = NULL;
    webkit_cookie_manager_add_cookie_finish(WEBKIT_COOKIE_MANAGER(src), res, &err);
    if (err) g_error_free(err);

    if (!p->is_destroyed &&
        !p->is_clearing_cookies &&
        ctx->seed_gen == p->cookie_seed_generation &&
        ctx->seed_gen > p->cookie_seed_timed_out_generation) {
        if (p->cookie_seed_pending_count > 0) {
            p->cookie_seed_pending_count -= 1;
        }
        if (p->cookie_seed_pending_count <= 0) {
            p->cookie_seed_pending_count = 0;
            flush_pending_load_after_cookies(p);
        }
    }
    g_free(ctx);
}

static void apply_new_cookies(MuzakLinuxPlayer *p, uint64_t seed_gen, GPtrArray *cookies) {
    if (p->is_destroyed ||
        p->is_clearing_cookies ||
        seed_gen != p->cookie_seed_generation ||
        seed_gen <= p->cookie_seed_timed_out_generation) {
        return;
    }
    if (!cookies || cookies->len == 0) {
        p->cookie_seed_pending_count = 0;
        flush_pending_load_after_cookies(p);
        return;
    }
    p->cookie_seed_pending_count = (int)cookies->len;
    for (guint i = 0; i < cookies->len; i++) {
        SoupCookie *c = (SoupCookie *)cookies->pdata[i];
        AddCookieItemCtx *ictx = g_new0(AddCookieItemCtx, 1);
        ictx->player = p;
        ictx->seed_gen = seed_gen;
        webkit_cookie_manager_add_cookie(p->cookie_manager, c, NULL, add_cookie_done_cb, ictx);
    }
}

static void force_delete_cookie_cb(GObject *src, GAsyncResult *res, gpointer user_data) {
    SeedCookiesCtx *ctx = (SeedCookiesCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    GError *err = NULL;
    webkit_cookie_manager_delete_cookie_finish(WEBKIT_COOKIE_MANAGER(src), res, &err);
    if (err) g_error_free(err);

    ctx->remaining_deletes -= 1;
    if (!p->is_destroyed &&
        !p->is_clearing_cookies &&
        ctx->seed_gen == p->cookie_seed_generation &&
        ctx->seed_gen > p->cookie_seed_timed_out_generation) {
        if (p->cookie_seed_pending_count > 0) {
            p->cookie_seed_pending_count -= 1;
        }
        if (ctx->remaining_deletes <= 0) {
            apply_new_cookies(p, ctx->seed_gen, ctx->new_cookies);
        }
    }
    if (ctx->remaining_deletes <= 0) {
        seed_ctx_unref(ctx);
    }
}

static void force_seed_get_all_cb(GObject *src, GAsyncResult *res, gpointer user_data) {
    SeedCookiesCtx *ctx = (SeedCookiesCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    GError *err = NULL;
    GList *existing = webkit_cookie_manager_get_all_cookies_finish(WEBKIT_COOKIE_MANAGER(src), res, &err);
    if (err) g_error_free(err);

    if (p->is_destroyed ||
        p->is_clearing_cookies ||
        ctx->seed_gen != p->cookie_seed_generation ||
        ctx->seed_gen <= p->cookie_seed_timed_out_generation) {
        g_list_free_full(existing, (GDestroyNotify)soup_cookie_free);
        seed_ctx_unref(ctx);
        return;
    }

    GPtrArray *to_del = g_ptr_array_new();
    for (GList *l = existing; l != NULL; l = l->next) {
        SoupCookie *c = (SoupCookie *)l->data;
        if (c && is_clearable_auth_domain(soup_cookie_get_domain(c))) {
            g_ptr_array_add(to_del, soup_cookie_copy(c));
        }
    }
    g_list_free_full(existing, (GDestroyNotify)soup_cookie_free);

    if (to_del->len == 0) {
        g_ptr_array_unref(to_del);
        apply_new_cookies(p, ctx->seed_gen, ctx->new_cookies);
        seed_ctx_unref(ctx);
        return;
    }

    p->cookie_seed_pending_count = (int)to_del->len + (int)ctx->new_cookies->len;
    ctx->remaining_deletes = (int)to_del->len;
    for (guint i = 0; i < to_del->len; i++) {
        SoupCookie *c = (SoupCookie *)to_del->pdata[i];
        webkit_cookie_manager_delete_cookie(p->cookie_manager, c, NULL, force_delete_cookie_cb, ctx);
        soup_cookie_free(c);
    }
    g_ptr_array_unref(to_del);
}

static void soft_seed_get_all_cb(GObject *src, GAsyncResult *res, gpointer user_data) {
    SeedCookiesCtx *ctx = (SeedCookiesCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    GError *err = NULL;
    GList *existing = webkit_cookie_manager_get_all_cookies_finish(WEBKIT_COOKIE_MANAGER(src), res, &err);
    if (err) g_error_free(err);

    if (p->is_destroyed ||
        p->is_clearing_cookies ||
        ctx->seed_gen != p->cookie_seed_generation ||
        ctx->seed_gen <= p->cookie_seed_timed_out_generation) {
        g_list_free_full(existing, (GDestroyNotify)soup_cookie_free);
        seed_ctx_unref(ctx);
        return;
    }

    char *live_header = format_ytm_cookies(existing);
    g_list_free_full(existing, (GDestroyNotify)soup_cookie_free);

    if (live_header && *live_header) {
        p->cookie_seed_pending_count = 0;
        flush_pending_load_after_cookies(p);
        emit_formatted_cookies_if_changed(p, live_header, false, false);
        g_free(live_header);
        seed_ctx_unref(ctx);
        return;
    }
    g_free(live_header);

    apply_new_cookies(p, ctx->seed_gen, ctx->new_cookies);
    seed_ctx_unref(ctx);
}

static void handle_seed_cookies(MuzakLinuxPlayer *p, const char *cookie_header, bool force_overwrite) {
    if (!p || p->is_destroyed) return;
    ensure_web_context(p);
    if (!p->cookie_manager) return;

    if (force_overwrite) {
        GPtrArray *cookies = parse_cookie_header_to_soup(cookie_header);
        if (cookies->len == 0) {
            g_ptr_array_unref(cookies);
            return;
        }
        reset_standby_deck(p, true);
        p->clear_cookies_seq += 1;
        p->is_clearing_cookies = false;
        p->cookie_sync_debounce_seq += 1;
        p->cookie_seed_timed_out_generation = p->cookie_seed_generation;
        p->cookie_seed_generation += 1;
        uint64_t seed_gen = p->cookie_seed_generation;
        replace_string(&p->last_emitted_cookie_header, NULL);
        p->last_emitted_from_login = false;
        p->cookie_seed_pending_count = 1;

        SeedCookiesCtx *tctx = g_new0(SeedCookiesCtx, 1);
        tctx->player = p;
        tctx->seed_gen = seed_gen;
        g_timeout_add(2500, cookie_seed_timeout_cb, tctx);

        SeedCookiesCtx *ctx = g_new0(SeedCookiesCtx, 1);
        ctx->player = p;
        ctx->seed_gen = seed_gen;
        ctx->new_cookies = cookies;
        webkit_cookie_manager_get_all_cookies(p->cookie_manager, NULL, force_seed_get_all_cb, ctx);
        return;
    }

    if (p->is_clearing_cookies) return;

    p->cookie_seed_timed_out_generation = p->cookie_seed_generation;
    p->cookie_seed_generation += 1;
    uint64_t seed_gen = p->cookie_seed_generation;
    p->cookie_seed_pending_count = 1;

    SeedCookiesCtx *tctx = g_new0(SeedCookiesCtx, 1);
    tctx->player = p;
    tctx->seed_gen = seed_gen;
    g_timeout_add(2500, cookie_seed_timeout_cb, tctx);

    SeedCookiesCtx *ctx = g_new0(SeedCookiesCtx, 1);
    ctx->player = p;
    ctx->seed_gen = seed_gen;
    ctx->new_cookies = parse_cookie_header_to_soup(cookie_header);
    webkit_cookie_manager_get_all_cookies(p->cookie_manager, NULL, soft_seed_get_all_cb, ctx);
}

typedef struct {
    MuzakLinuxPlayer *player;
    uint64_t clear_seq;
    int remaining;
} ClearCookiesCtx;

static gboolean clear_cookies_timeout_cb(gpointer user_data) {
    ClearCookiesCtx *ctx = (ClearCookiesCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    if (!p->is_destroyed && p->clear_cookies_seq == ctx->clear_seq && p->is_clearing_cookies) {
        p->is_clearing_cookies = false;
        flush_pending_load_after_cookies(p);
    }
    g_free(ctx);
    return G_SOURCE_REMOVE;
}

static void clear_delete_cookie_cb(GObject *src, GAsyncResult *res, gpointer user_data) {
    ClearCookiesCtx *ctx = (ClearCookiesCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    GError *err = NULL;
    webkit_cookie_manager_delete_cookie_finish(WEBKIT_COOKIE_MANAGER(src), res, &err);
    if (err) g_error_free(err);

    ctx->remaining -= 1;
    if (!p->is_destroyed && p->clear_cookies_seq == ctx->clear_seq && ctx->remaining <= 0) {
        p->is_clearing_cookies = false;
        flush_pending_load_after_cookies(p);
    }
    if (ctx->remaining <= 0) {
        g_free(ctx);
    }
}

static void clear_get_all_cb(GObject *src, GAsyncResult *res, gpointer user_data) {
    ClearCookiesCtx *ctx = (ClearCookiesCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    GError *err = NULL;
    GList *existing = webkit_cookie_manager_get_all_cookies_finish(WEBKIT_COOKIE_MANAGER(src), res, &err);
    if (err) g_error_free(err);

    if (p->is_destroyed || p->clear_cookies_seq != ctx->clear_seq) {
        g_list_free_full(existing, (GDestroyNotify)soup_cookie_free);
        g_free(ctx);
        return;
    }

    GPtrArray *to_del = g_ptr_array_new();
    for (GList *l = existing; l != NULL; l = l->next) {
        SoupCookie *c = (SoupCookie *)l->data;
        if (c && is_clearable_auth_domain(soup_cookie_get_domain(c))) {
            g_ptr_array_add(to_del, soup_cookie_copy(c));
        }
    }
    g_list_free_full(existing, (GDestroyNotify)soup_cookie_free);

    if (to_del->len == 0) {
        g_ptr_array_unref(to_del);
        p->is_clearing_cookies = false;
        flush_pending_load_after_cookies(p);
        g_free(ctx);
        return;
    }

    ctx->remaining = (int)to_del->len;
    for (guint i = 0; i < to_del->len; i++) {
        SoupCookie *c = (SoupCookie *)to_del->pdata[i];
        webkit_cookie_manager_delete_cookie(p->cookie_manager, c, NULL, clear_delete_cookie_cb, ctx);
        soup_cookie_free(c);
    }
    g_ptr_array_unref(to_del);
}

static void handle_clear_cookies(MuzakLinuxPlayer *p) {
    if (!p || p->is_destroyed) return;
    ensure_web_context(p);
    reset_standby_deck(p, true);
    p->is_clearing_cookies = true;
    p->clear_cookies_seq += 1;
    uint64_t clear_seq = p->clear_cookies_seq;
    p->cookie_sync_debounce_seq += 1;
    replace_string(&p->last_emitted_cookie_header, NULL);
    p->last_emitted_from_login = false;
    p->cookie_seed_generation += 1;
    p->cookie_seed_timed_out_generation = p->cookie_seed_generation;
    p->cookie_seed_pending_count = 0;

    if (!p->cookie_manager) {
        p->is_clearing_cookies = false;
        flush_pending_load_after_cookies(p);
        return;
    }

    ClearCookiesCtx *tctx = g_new0(ClearCookiesCtx, 1);
    tctx->player = p;
    tctx->clear_seq = clear_seq;
    g_timeout_add(2500, clear_cookies_timeout_cb, tctx);

    ClearCookiesCtx *ctx = g_new0(ClearCookiesCtx, 1);
    ctx->player = p;
    ctx->clear_seq = clear_seq;
    webkit_cookie_manager_get_all_cookies(p->cookie_manager, NULL, clear_get_all_cb, ctx);
}

/* Playback commands */

typedef struct {
    MuzakLinuxPlayer *player;
    MuzakWebKitDeck *old_active;
    MuzakWebKitDeck *promoted;
    uint64_t expected_seq;
    uint64_t generation;
    char *video_id;
    bool dispatched;
    int refcount;
} FlipActivateCtx;

static void flip_ctx_unref(FlipActivateCtx *ctx) {
    if (!ctx) return;
    ctx->refcount -= 1;
    if (ctx->refcount <= 0) {
        g_free(ctx->video_id);
        g_free(ctx);
    }
}

static void flip_dispatch_activate(FlipActivateCtx *ctx) {
    MuzakLinuxPlayer *p = ctx->player;
    if (ctx->dispatched ||
        p->is_destroyed ||
        p->load_sequence != ctx->expected_seq ||
        p->active_deck != ctx->promoted) {
        return;
    }
    ctx->dispatched = true;
    char *cmd = build_load_or_activate_cmd_json(
        "activate",
        ctx->generation,
        ctx->video_id,
        p->latest_volume,
        p->latest_muted,
        p->latest_eq_json,
        p->latest_desired_playing,
        false,
        false
    );
    dispatch_json_cmd_to_deck(p, ctx->promoted, cmd);
    g_free(cmd);
}

static void flip_silence_done(gpointer user_data) {
    FlipActivateCtx *ctx = (FlipActivateCtx *)user_data;
    MuzakLinuxPlayer *p = ctx->player;
    if (!p->is_destroyed && ctx->old_active == p->standby_deck) {
        if (!ctx->old_active->page_loaded && !ctx->old_active->is_navigating_to_home && ctx->old_active->web_view) {
            webkit_web_view_stop_loading(ctx->old_active->web_view);
        }
        if (!ctx->old_active->page_loaded || !is_deck_on_ytm_host(ctx->old_active)) {
            ensure_standby_deck_booted(p);
        }
    }
    flip_dispatch_activate(ctx);
    flip_ctx_unref(ctx);
}

static gboolean flip_timeout_cb(gpointer user_data) {
    FlipActivateCtx *ctx = (FlipActivateCtx *)user_data;
    flip_dispatch_activate(ctx);
    flip_ctx_unref(ctx);
    return G_SOURCE_REMOVE;
}

static void handle_load_and_play(
    MuzakLinuxPlayer *p,
    uint64_t generation,
    const char *video_id,
    double volume,
    bool muted,
    const char *eq_json
) {
    if (!p || p->is_destroyed) return;
    double clamped_vol = clamp_volume(volume);
    char *norm_eq = normalize_eq_json(eq_json);
    char *valid_vid = validate_video_id(video_id);

    if (!valid_vid) {
        free_pending_load(p->pending_load);
        p->pending_load = NULL;
        p->needs_navigation_after_cookies = false;
        emit_error_event(p, generation, video_id ? video_id : "", "Invalid video ID");
        g_free(norm_eq);
        return;
    }

    p->current_generation = generation;
    p->load_sequence += 1;
    replace_string(&p->current_video_id, valid_vid);
    p->latest_volume = clamped_vol;
    p->latest_muted = muted;
    p->latest_desired_playing = true;
    replace_string(&p->latest_eq_json, norm_eq);
    g_free(norm_eq);

    bool can_flip =
        p->cookie_seed_pending_count == 0 &&
        !p->is_clearing_cookies &&
        p->standby_deck->page_loaded &&
        is_deck_on_ytm_host(p->standby_deck) &&
        (p->standby_deck->prebuffer_state == MUZAK_DECK_PREBUFFER_READY ||
         p->standby_deck->prebuffer_state == MUZAK_DECK_PREBUFFER_PREBUFFERING) &&
        p->standby_deck->prebuffer_video_id &&
        strcmp(p->standby_deck->prebuffer_video_id, valid_vid) == 0;

    if (can_flip) {
        free_pending_load(p->pending_load);
        p->pending_load = NULL;
        p->needs_navigation_after_cookies = false;

        MuzakWebKitDeck *old_active = p->active_deck;
        MuzakWebKitDeck *promoted = p->standby_deck;

        old_active->is_navigating_to_home = false;
        old_active->prebuffer_seq += 1;
        old_active->prebuffer_state = MUZAK_DECK_PREBUFFER_IDLE;
        replace_string(&old_active->prebuffer_video_id, NULL);
        replace_string(&old_active->pending_prebuffer_video_id, NULL);

        p->active_deck = promoted;
        p->standby_deck = old_active;

        promoted->prebuffer_seq += 1;
        promoted->prebuffer_state = MUZAK_DECK_PREBUFFER_IDLE;
        replace_string(&promoted->prebuffer_video_id, NULL);
        replace_string(&promoted->pending_prebuffer_video_id, NULL);

        FlipActivateCtx *fctx = g_new0(FlipActivateCtx, 1);
        fctx->player = p;
        fctx->old_active = old_active;
        fctx->promoted = promoted;
        fctx->expected_seq = p->load_sequence;
        fctx->generation = generation;
        fctx->video_id = valid_vid;
        fctx->dispatched = false;
        fctx->refcount = 2;

        silence_deck(old_active, "standbyIdle", flip_silence_done, fctx);
        g_timeout_add(80, flip_timeout_cb, fctx);
        return;
    }

    bool standby_matches =
        (p->standby_deck->prebuffer_video_id && strcmp(p->standby_deck->prebuffer_video_id, valid_vid) == 0) ||
        (p->standby_deck->pending_prebuffer_video_id && strcmp(p->standby_deck->pending_prebuffer_video_id, valid_vid) == 0);
    if (standby_matches) {
        reset_standby_deck(p, true);
    }

    ensure_deck_web_view(p, p->active_deck);

    bool can_spa = p->active_deck->page_loaded && is_deck_on_ytm_host(p->active_deck);
    if (can_spa) {
        if (p->cookie_seed_pending_count > 0 || p->is_clearing_cookies) {
            free_pending_load(p->pending_load);
            MuzakPendingLoad *pl = g_new0(MuzakPendingLoad, 1);
            pl->generation = generation;
            pl->video_id = valid_vid;
            pl->volume = clamped_vol;
            pl->muted = muted;
            pl->desired_playing = true;
            pl->already_navigated = false;
            pl->eq_json = g_strdup(p->latest_eq_json);
            p->pending_load = pl;
            p->needs_navigation_after_cookies = false;
        } else {
            free_pending_load(p->pending_load);
            p->pending_load = NULL;
            p->needs_navigation_after_cookies = false;
            char *cmd = build_load_or_activate_cmd_json(
                "loadTrack",
                generation,
                valid_vid,
                clamped_vol,
                muted,
                p->latest_eq_json,
                true,
                true,
                false
            );
            dispatch_json_cmd_to_deck(p, p->active_deck, cmd);
            g_free(cmd);
            g_free(valid_vid);
        }
    } else if (p->active_deck->is_navigating_to_home) {
        free_pending_load(p->pending_load);
        MuzakPendingLoad *pl = g_new0(MuzakPendingLoad, 1);
        pl->generation = generation;
        pl->video_id = valid_vid;
        pl->volume = clamped_vol;
        pl->muted = muted;
        pl->desired_playing = true;
        pl->already_navigated = false;
        pl->eq_json = g_strdup(p->latest_eq_json);
        p->pending_load = pl;
        p->needs_navigation_after_cookies = false;
    } else {
        free_pending_load(p->pending_load);
        MuzakPendingLoad *pl = g_new0(MuzakPendingLoad, 1);
        pl->generation = generation;
        pl->video_id = valid_vid;
        pl->volume = clamped_vol;
        pl->muted = muted;
        pl->desired_playing = true;
        pl->already_navigated = true;
        pl->eq_json = g_strdup(p->latest_eq_json);
        p->pending_load = pl;
        if (p->cookie_seed_pending_count > 0 || p->is_clearing_cookies) {
            p->needs_navigation_after_cookies = true;
        } else {
            p->needs_navigation_after_cookies = false;
            navigate_active_deck_to_video(p, valid_vid, generation);
        }
    }
}

/* Login window */

static void on_login_load_changed(
    WebKitWebView *web_view,
    WebKitLoadEvent load_event,
    gpointer user_data
) {
    MuzakLinuxPlayer *p = (MuzakLinuxPlayer *)user_data;
    if (!p || p->is_destroyed || load_event != WEBKIT_LOAD_FINISHED) return;
    char *host = extract_host_from_uri(webkit_web_view_get_uri(web_view));
    if (host && *host) {
        if (g_ascii_strcasecmp(host, kMuzakYtmHost) == 0) {
            export_cookies_from_store(p, true, p->login_saw_non_ytm_navigation);
        } else {
            p->login_saw_non_ytm_navigation = true;
        }
    }
    g_free(host);
}

static gboolean on_login_window_delete(GtkWidget *widget, GdkEvent *event, gpointer user_data) {
    (void)widget;
    (void)event;
    MuzakLinuxPlayer *p = (MuzakLinuxPlayer *)user_data;
    if (p && !p->is_destroyed) {
        export_cookies_from_store(p, true, p->login_saw_non_ytm_navigation);
        p->login_saw_non_ytm_navigation = false;
        if (p->login_web_view) {
            webkit_web_view_stop_loading(p->login_web_view);
            p->login_web_view = NULL;
        }
        p->login_window = NULL;
    }
    return FALSE;
}

static void handle_open_login_window(MuzakLinuxPlayer *p) {
    if (!p || p->is_destroyed) return;
    ensure_web_context(p);
    if (p->login_window) {
        gtk_window_present(GTK_WINDOW(p->login_window));
        return;
    }
    p->last_emitted_from_login = false;
    p->login_saw_non_ytm_navigation = false;

    WebKitSettings *settings = make_webkit_settings(p);
    GtkWidget *wv = GTK_WIDGET(g_object_new(
        WEBKIT_TYPE_WEB_VIEW,
        "web-context", p->web_context,
        "settings", settings,
        NULL
    ));
    g_object_unref(settings);

    GtkWidget *win = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(win), "Sign in to YouTube Music");
    gtk_window_set_default_size(GTK_WINDOW(win), 1024, 720);
    gtk_container_add(GTK_CONTAINER(win), wv);

    g_signal_connect(wv, "load-changed", G_CALLBACK(on_login_load_changed), p);
    g_signal_connect(win, "delete-event", G_CALLBACK(on_login_window_delete), p);

    p->login_window = win;
    p->login_web_view = WEBKIT_WEB_VIEW(wv);
    gtk_widget_show_all(win);
    gtk_window_present(GTK_WINDOW(win));
    webkit_web_view_load_uri(p->login_web_view, "https://music.youtube.com");
}

/* Teardown */

static void teardown_deck(MuzakLinuxPlayer *p, MuzakWebKitDeck *deck) {
    if (!deck) return;
    deck->page_loaded = false;
    deck->is_navigating_to_home = false;
    deck->prebuffer_state = MUZAK_DECK_PREBUFFER_IDLE;
    replace_string(&deck->prebuffer_video_id, NULL);
    replace_string(&deck->pending_prebuffer_video_id, NULL);
    deck->prebuffer_seq += 1;

    if (deck->web_view) {
        dispatch_simple_action(p, deck, "teardown");
        webkit_web_view_stop_loading(deck->web_view);
        gtk_widget_destroy(GTK_WIDGET(deck->web_view));
        deck->web_view = NULL;
    }
    if (deck->ucm) {
        webkit_user_content_manager_unregister_script_message_handler(deck->ucm, kMuzakScriptHandlerName);
        g_object_unref(deck->ucm);
        deck->ucm = NULL;
    }
}

static void teardown_player(MuzakLinuxPlayer *p) {
    if (!p || p->is_destroyed) return;
    p->is_destroyed = true;
    p->wants_prewarm = false;
    free_pending_load(p->pending_load);
    p->pending_load = NULL;
    p->needs_navigation_after_cookies = false;

    if (p->cookie_manager && p->cookie_changed_handler_id) {
        g_signal_handler_disconnect(p->cookie_manager, p->cookie_changed_handler_id);
        p->cookie_changed_handler_id = 0;
    }

    teardown_deck(p, p->active_deck);
    teardown_deck(p, p->standby_deck);

    if (p->login_window) {
        gtk_widget_destroy(p->login_window);
        p->login_window = NULL;
        p->login_web_view = NULL;
    }
    if (p->host_window) {
        gtk_widget_destroy(p->host_window);
        p->host_window = NULL;
        p->host_box = NULL;
    }
    if (p->deck_policies) {
        g_object_unref(p->deck_policies);
        p->deck_policies = NULL;
    }
    if (p->web_context) {
        g_object_unref(p->web_context);
        p->web_context = NULL;
    }
    if (p->data_manager) {
        g_object_unref(p->data_manager);
        p->data_manager = NULL;
    }
    p->cookie_manager = NULL;
}

/* Command dispatch from Rust stdin */

static void handle_command_line(MuzakLinuxPlayer *p, const char *line, size_t len) {
    if (!p || p->is_destroyed || !line || len == 0) return;

    JsonParser *parser = json_parser_new();
    if (!json_parser_load_from_data(parser, line, (gssize)len, NULL)) {
        g_object_unref(parser);
        return;
    }
    JsonNode *root = json_parser_get_root(parser);
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
        g_object_unref(parser);
        return;
    }
    JsonObject *obj = json_node_get_object(root);
    const char *cmd = json_object_has_member(obj, "cmd")
        ? json_object_get_string_member_with_default(obj, "cmd", NULL)
        : NULL;
    if (!cmd) {
        g_object_unref(parser);
        return;
    }

    if (strcmp(cmd, "init") == 0) {
        replace_string(&p->user_agent, json_object_get_string_member_with_default(obj, "userAgent", NULL));
        replace_string(&p->data_dir, json_object_get_string_member_with_default(obj, "dataDir", NULL));
        replace_string(&p->guard_script, json_object_get_string_member_with_default(obj, "guardScript", NULL));
        replace_string(&p->controller_script, json_object_get_string_member_with_default(obj, "controllerScript", NULL));
        ensure_web_context(p);
    } else if (strcmp(cmd, "seedCookies") == 0) {
        const char *hdr = json_object_has_member(obj, "cookieHeader")
            ? json_object_get_string_member_with_default(obj, "cookieHeader", "")
            : "";
        bool force = json_object_has_member(obj, "forceOverwrite")
            ? json_object_get_boolean_member_with_default(obj, "forceOverwrite", FALSE)
            : false;
        handle_seed_cookies(p, hdr, force);
    } else if (strcmp(cmd, "clearCookies") == 0) {
        handle_clear_cookies(p);
    } else if (strcmp(cmd, "loadAndPlay") == 0) {
        uint64_t gen = (uint64_t)json_object_get_int_member_with_default(obj, "generation", 0);
        const char *vid = json_object_get_string_member_with_default(obj, "videoId", "");
        double vol = json_object_get_double_member_with_default(obj, "volume", 1.0);
        bool muted = json_object_get_boolean_member_with_default(obj, "muted", FALSE);
        const char *eq = json_object_get_string_member_with_default(obj, "eqJson", kDefaultEqJson);
        handle_load_and_play(p, gen, vid, vol, muted, eq);
    } else if (strcmp(cmd, "play") == 0) {
        p->latest_desired_playing = true;
        if (p->pending_load) p->pending_load->desired_playing = true;
        if (p->active_deck->page_loaded) {
            dispatch_simple_action(p, p->active_deck, "play");
        }
    } else if (strcmp(cmd, "pause") == 0) {
        p->latest_desired_playing = false;
        if (p->pending_load) p->pending_load->desired_playing = false;
        if (p->active_deck->page_loaded) {
            dispatch_simple_action(p, p->active_deck, "pause");
        }
    } else if (strcmp(cmd, "stop") == 0) {
        p->latest_desired_playing = false;
        p->load_sequence += 1;
        p->current_generation = 0;
        replace_string(&p->current_video_id, NULL);
        free_pending_load(p->pending_load);
        p->pending_load = NULL;
        p->needs_navigation_after_cookies = false;
        if (!p->active_deck->page_loaded && p->active_deck->is_navigating_to_home) {
            /* Keep launch prewarm intact */
        } else {
            silence_deck(p->active_deck, "stop", NULL, NULL);
            if (!p->active_deck->page_loaded && p->active_deck->web_view) {
                webkit_web_view_stop_loading(p->active_deck->web_view);
            }
        }
        reset_standby_deck(p, true);
    } else if (strcmp(cmd, "seek") == 0) {
        double secs = sanitize_non_negative_secs(
            json_object_get_double_member_with_default(obj, "seconds", 0.0)
        );
        if (p->active_deck->page_loaded) {
            char *js_cmd = g_strdup_printf("{\"action\":\"seek\",\"seconds\":%.6f}", secs);
            dispatch_json_cmd_to_deck(p, p->active_deck, js_cmd);
            g_free(js_cmd);
        }
    } else if (strcmp(cmd, "setVolume") == 0) {
        double vol = clamp_volume(json_object_get_double_member_with_default(obj, "volume", 1.0));
        p->latest_volume = vol;
        if (p->pending_load) p->pending_load->volume = vol;
        if (p->active_deck->page_loaded) {
            char *js_cmd = g_strdup_printf("{\"action\":\"setVolume\",\"volume\":%.6f}", vol);
            dispatch_json_cmd_to_deck(p, p->active_deck, js_cmd);
            g_free(js_cmd);
        }
    } else if (strcmp(cmd, "setMuted") == 0) {
        bool muted = json_object_get_boolean_member_with_default(obj, "muted", FALSE);
        p->latest_muted = muted;
        if (p->pending_load) p->pending_load->muted = muted;
        if (p->active_deck->page_loaded) {
            char *js_cmd = g_strdup_printf("{\"action\":\"setMuted\",\"muted\":%s}", muted ? "true" : "false");
            dispatch_json_cmd_to_deck(p, p->active_deck, js_cmd);
            g_free(js_cmd);
        }
    } else if (strcmp(cmd, "setEq") == 0) {
        const char *eq = json_object_get_string_member_with_default(obj, "eqJson", kDefaultEqJson);
        char *norm = normalize_eq_json(eq);
        replace_string(&p->latest_eq_json, norm);
        if (p->pending_load) replace_string(&p->pending_load->eq_json, norm);
        if (p->active_deck->page_loaded) {
            JsonBuilder *b = json_builder_new();
            json_builder_begin_object(b);
            json_builder_set_member_name(b, "action");
            json_builder_add_string_value(b, "setEq");
            add_parsed_eq_member(b, norm);
            json_builder_end_object(b);
            JsonNode *n = json_builder_get_root(b);
            char *js_cmd = node_to_json_string(n);
            dispatch_json_cmd_to_deck(p, p->active_deck, js_cmd);
            g_free(js_cmd);
            json_node_unref(n);
            g_object_unref(b);
        }
        g_free(norm);
    } else if (strcmp(cmd, "openLoginWindow") == 0) {
        handle_open_login_window(p);
    } else if (strcmp(cmd, "prewarm") == 0) {
        p->wants_prewarm = true;
        ensure_web_context(p);
        if (p->cookie_seed_pending_count == 0 && !p->is_clearing_cookies) {
            start_prewarm_if_needed(p);
        }
    } else if (strcmp(cmd, "prebuffer") == 0) {
        const char *vid = json_object_get_string_member_with_default(obj, "videoId", "");
        char *valid_vid = validate_video_id(vid);
        if (valid_vid) {
            MuzakWebKitDeck *standby = p->standby_deck;
            bool skip =
                is_video_id_active_or_pending(p, valid_vid) ||
                ((standby->prebuffer_state == MUZAK_DECK_PREBUFFER_PREBUFFERING ||
                  standby->prebuffer_state == MUZAK_DECK_PREBUFFER_READY) &&
                 standby->prebuffer_video_id &&
                 strcmp(standby->prebuffer_video_id, valid_vid) == 0) ||
                (standby->pending_prebuffer_video_id &&
                 strcmp(standby->pending_prebuffer_video_id, valid_vid) == 0);
            if (!skip) {
                if (p->cookie_seed_pending_count > 0 || p->is_clearing_cookies) {
                    replace_string(&standby->pending_prebuffer_video_id, valid_vid);
                } else if (standby->page_loaded && is_deck_on_ytm_host(standby)) {
                    start_prebuffer_on_standby(p, valid_vid);
                } else {
                    replace_string(&standby->pending_prebuffer_video_id, valid_vid);
                    ensure_standby_deck_booted(p);
                }
            }
            g_free(valid_vid);
        }
    } else if (strcmp(cmd, "shutdown") == 0) {
        teardown_player(p);
        gtk_main_quit();
    }

    g_object_unref(parser);
}

static gboolean on_stdin_ready(gint fd, GIOCondition cond, gpointer user_data) {
    MuzakLinuxPlayer *p = (MuzakLinuxPlayer *)user_data;
    if (cond & (G_IO_ERR | G_IO_NVAL)) {
        teardown_player(p);
        gtk_main_quit();
        return G_SOURCE_REMOVE;
    }

    char buf[8192];
    ssize_t n = read(fd, buf, sizeof(buf));
    if (n <= 0) {
        if (n < 0 && (errno == EINTR || errno == EAGAIN)) {
            return G_SOURCE_CONTINUE;
        }
        teardown_player(p);
        gtk_main_quit();
        return G_SOURCE_REMOVE;
    }

    g_string_append_len(p->stdin_buf, buf, n);
    for (;;) {
        char *nl = memchr(p->stdin_buf->str, '\n', p->stdin_buf->len);
        if (!nl) break;
        size_t line_len = (size_t)(nl - p->stdin_buf->str);
        char *line = g_strndup(p->stdin_buf->str, line_len);
        g_string_erase(p->stdin_buf, 0, (gssize)(line_len + 1));
        if (line_len > 0) {
            handle_command_line(p, line, line_len);
        }
        g_free(line);
        if (p->is_destroyed) {
            return G_SOURCE_REMOVE;
        }
    }

    if (cond & G_IO_HUP) {
        teardown_player(p);
        gtk_main_quit();
        return G_SOURCE_REMOVE;
    }
    return G_SOURCE_CONTINUE;
}

static gboolean on_term_signal(gpointer user_data) {
    MuzakLinuxPlayer *p = (MuzakLinuxPlayer *)user_data;
    teardown_player(p);
    gtk_main_quit();
    return G_SOURCE_REMOVE;
}

static MuzakWebKitDeck *deck_new(MuzakLinuxPlayer *owner, const char *name) {
    MuzakWebKitDeck *d = g_new0(MuzakWebKitDeck, 1);
    d->owner = owner;
    d->name = g_strdup(name);
    d->prebuffer_state = MUZAK_DECK_PREBUFFER_IDLE;
    return d;
}

static void deck_free(MuzakWebKitDeck *d) {
    if (!d) return;
    g_free(d->name);
    g_free(d->prebuffer_video_id);
    g_free(d->pending_prebuffer_video_id);
    g_free(d);
}

int main(int argc, char **argv) {
    pid_t orig_ppid = getppid();
    prctl(PR_SET_PDEATHSIG, SIGTERM);
    if (getppid() != orig_ppid) {
        return 0;
    }
    signal(SIGPIPE, SIG_IGN);
    setvbuf(stdout, NULL, _IOLBF, 0);

    if (!gtk_init_check(&argc, &argv)) {
        fprintf(stderr, "muzak-webkit-helper: failed to initialize GTK display\n");
        return 1;
    }

    MuzakLinuxPlayer *p = g_new0(MuzakLinuxPlayer, 1);
    p->active_deck = deck_new(p, "DeckA");
    p->standby_deck = deck_new(p, "DeckB");
    p->latest_volume = 1.0;
    p->latest_eq_json = g_strdup(kDefaultEqJson);
    p->stdin_buf = g_string_sized_new(4096);

    g_unix_set_fd_nonblocking(STDIN_FILENO, TRUE, NULL);
    p->stdin_watch_id = g_unix_fd_add(
        STDIN_FILENO,
        G_IO_IN | G_IO_HUP | G_IO_ERR,
        on_stdin_ready,
        p
    );
    g_unix_signal_add(SIGTERM, on_term_signal, p);
    g_unix_signal_add(SIGINT, on_term_signal, p);

    gtk_main();

    teardown_player(p);
    if (p->stdin_buf) g_string_free(p->stdin_buf, TRUE);
    deck_free(p->active_deck);
    deck_free(p->standby_deck);
    g_free(p->user_agent);
    g_free(p->data_dir);
    g_free(p->guard_script);
    g_free(p->controller_script);
    g_free(p->last_emitted_cookie_header);
    g_free(p->current_video_id);
    g_free(p->latest_eq_json);
    g_free(p);
    return 0;
}
