/* Wayland screen capture: xdg-desktop-portal ScreenCast + PipeWire.
   Writes raw frames at a constant rate to stdout; the first line on hdr_fd is "WIDTH HEIGHT PIXFMT". */
#include <gio/gio.h>
#include <gio/gunixfdlist.h>
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>
#include <spa/param/video/type-info.h>
#include <spa/pod/builder.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include "pwcap_linux.h"
#include "nv12.h"

#define PORTAL "org.freedesktop.portal.Desktop"
#define PPATH "/org/freedesktop/portal/desktop"

typedef struct { GMainLoop *loop; GVariant *results; guint32 response; int done; } Req;
static char *g_sender = NULL;
static int g_tok = 0;

static void on_response(GDBusConnection *c, const gchar *s, const gchar *p, const gchar *i, const gchar *sig, GVariant *params, gpointer d) {
    Req *r = d;
    g_variant_get(params, "(u@a{sv})", &r->response, &r->results);
    r->done = 1;
    g_main_loop_quit(r->loop);
}
static gboolean on_timeout(gpointer d) { Req *r = d; r->response = 99; r->done = 1; g_main_loop_quit(r->loop); return G_SOURCE_REMOVE; }

/* Calls a portal method that answers through a Request object. head is the argument list before the options dict. */
static int portal_request(GDBusConnection *conn, const char *iface, const char *method, GVariant *head, GVariantBuilder *opts, GVariant **results) {
    char tok[64]; snprintf(tok, sizeof tok, "edc%d_%d", (int)getpid(), ++g_tok);
    Req r = {0}; r.loop = g_main_loop_new(NULL, FALSE);
    char *path = g_strdup_printf("/org/freedesktop/portal/desktop/request/%s/%s", g_sender, tok);
    guint sub = g_dbus_connection_signal_subscribe(conn, PORTAL, "org.freedesktop.portal.Request", "Response", path, NULL, G_DBUS_SIGNAL_FLAGS_NONE, on_response, &r, NULL);
    g_variant_builder_add(opts, "{sv}", "handle_token", g_variant_new_string(tok));
    GVariantBuilder all; g_variant_builder_init(&all, G_VARIANT_TYPE_TUPLE);
    if (head) { GVariantIter it; g_variant_iter_init(&it, head); GVariant *c; while ((c = g_variant_iter_next_value(&it))) g_variant_builder_add_value(&all, c); }
    g_variant_builder_add_value(&all, g_variant_builder_end(opts));
    GError *err = NULL;
    GVariant *ret = g_dbus_connection_call_sync(conn, PORTAL, PPATH, iface, method, g_variant_builder_end(&all), NULL, G_DBUS_CALL_FLAGS_NONE, -1, NULL, &err);
    int ok = -1;
    if (!ret) { fprintf(stderr, "portal %s failed: %s\n", method, err ? err->message : "?"); if (err) g_error_free(err); }
    else {
        g_variant_unref(ret);
        guint to = g_timeout_add_seconds(300, on_timeout, &r);
        if (!r.done) g_main_loop_run(r.loop);
        g_source_remove(to);
        ok = (int)r.response;
        if (results) *results = r.results; else if (r.results) g_variant_unref(r.results);
    }
    g_dbus_connection_signal_unsubscribe(conn, sub);
    g_free(path); g_main_loop_unref(r.loop);
    return ok;
}

/* ---------------------------------------------------------------- PipeWire */
static struct {
    struct pw_main_loop *loop; struct pw_stream *stream; struct spa_hook listener;
    int w, h; uint32_t fmt; int have; uint8_t *frame; size_t cap;
    pthread_mutex_t mu; int fps, hdr_fd, hdr_sent, frames_left;
    /* efficient mode: frames are converted to NV12 right away (about a third of the data to move) */
    int nv12, kind, w2, h2; uint8_t *nb[3]; size_t ncap; int latest, inuse; struct timespec last_conv;
} D = { .mu = PTHREAD_MUTEX_INITIALIZER };

static const char *pixname(uint32_t f) {
    switch (f) {
    case SPA_VIDEO_FORMAT_BGRx: return "bgr0"; case SPA_VIDEO_FORMAT_BGRA: return "bgra";
    case SPA_VIDEO_FORMAT_RGBx: return "rgb0"; case SPA_VIDEO_FORMAT_RGBA: return "rgba";
    case SPA_VIDEO_FORMAT_xRGB: return "0rgb"; case SPA_VIDEO_FORMAT_ARGB: return "argb";
    case SPA_VIDEO_FORMAT_xBGR: return "0bgr"; case SPA_VIDEO_FORMAT_ABGR: return "abgr";
    }
    return NULL;
}

static int kind_of(uint32_t f) {
    switch (f) {
    case SPA_VIDEO_FORMAT_BGRx: case SPA_VIDEO_FORMAT_BGRA: return 0;
    case SPA_VIDEO_FORMAT_RGBx: case SPA_VIDEO_FORMAT_RGBA: return 1;
    case SPA_VIDEO_FORMAT_xRGB: case SPA_VIDEO_FORMAT_ARGB: return 2;
    case SPA_VIDEO_FORMAT_xBGR: case SPA_VIDEO_FORMAT_ABGR: return 3;
    }
    return -1;
}

static void on_param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    if (!param || id != SPA_PARAM_Format) return;
    struct spa_video_info_raw raw;
    uint32_t mt, st;
    if (spa_format_parse(param, &mt, &st) < 0 || mt != SPA_MEDIA_TYPE_video || st != SPA_MEDIA_SUBTYPE_raw) return;
    spa_format_video_raw_parse(param, &raw);
    pthread_mutex_lock(&D.mu);
    D.w = raw.size.width; D.h = raw.size.height; D.fmt = raw.format;
    size_t need = (size_t)D.w * D.h * 4;
    D.kind = kind_of(raw.format);
    if (D.nv12 && D.kind >= 0) {
        D.w2 = D.w & ~1; D.h2 = D.h & ~1;
        size_t nn = (size_t)D.w2 * D.h2 * 3 / 2;
        if (nn > D.ncap) { for (int i = 0; i < 3; i++) { free(D.nb[i]); D.nb[i] = malloc(nn); } D.ncap = nn; }
        D.latest = -1; D.inuse = -1;
    } else if (need > D.cap) { free(D.frame); D.frame = malloc(need); D.cap = need; }
    D.have = 0;
    int light = D.nv12 && D.kind >= 0;
    pthread_mutex_unlock(&D.mu);
    if (!D.hdr_sent && pixname(raw.format)) {
        char line[96]; int n = light ? snprintf(line, sizeof line, "%d %d nv12\n", D.w2, D.h2) : snprintf(line, sizeof line, "%d %d %s\n", D.w, D.h, pixname(raw.format));
        if (write(D.hdr_fd, line, n) < 0) {}
        D.hdr_sent = 1;
    }
    uint8_t buf[512]; struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof buf);
    const struct spa_pod *params[1];
    params[0] = spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_dataType, SPA_POD_Int((1 << SPA_DATA_MemPtr) | (1 << SPA_DATA_MemFd)));
    pw_stream_update_params(D.stream, params, 1);
}

static void on_process(void *data) {
    struct pw_buffer *b = NULL, *n;
    while ((n = pw_stream_dequeue_buffer(D.stream))) { if (b) pw_stream_queue_buffer(D.stream, b); b = n; }
    if (!b) return;
    struct spa_buffer *sb = b->buffer;
    struct spa_data *d0 = &sb->datas[0];
    if (D.nv12 && D.kind >= 0) {
        /* convert straight from PipeWire's buffer into a free NV12 buffer (no full-frame copies), at most about fps times a second */
        struct timespec nowt; clock_gettime(CLOCK_MONOTONIC, &nowt);
        long long since = (nowt.tv_sec - D.last_conv.tv_sec) * 1000000000LL + (nowt.tv_nsec - D.last_conv.tv_nsec);
        if (since >= (1000000000LL / D.fps) * 3 / 4 && d0->data && d0->chunk && d0->chunk->size > 0 && !(d0->chunk->flags & SPA_CHUNK_FLAG_CORRUPTED)) {
            int w = D.w2, h = D.h2;
            size_t stride = d0->chunk->stride > 0 ? (size_t)d0->chunk->stride : (size_t)D.w * 4;
            if (w >= 2 && h >= 2 && D.nb[0] && (size_t)d0->chunk->offset + stride * (D.h - 1) + (size_t)D.w * 4 <= d0->maxsize) {
                pthread_mutex_lock(&D.mu);
                int idx = 0; while (idx == D.latest || idx == D.inuse) idx++;
                pthread_mutex_unlock(&D.mu);
                nv12_convert(D.kind, (const uint8_t *)d0->data + d0->chunk->offset, stride, w, h, D.nb[idx], D.nb[idx] + (size_t)w * h);
                D.last_conv = nowt;
                pthread_mutex_lock(&D.mu); D.latest = idx; D.have = 1; pthread_mutex_unlock(&D.mu);
            }
        }
        pw_stream_queue_buffer(D.stream, b);
        return;
    }
    if (d0->data && d0->chunk && d0->chunk->size > 0 && !(d0->chunk->flags & SPA_CHUNK_FLAG_CORRUPTED)) {
        pthread_mutex_lock(&D.mu);
        int w = D.w, h = D.h;
        int stride = d0->chunk->stride > 0 ? d0->chunk->stride : w * 4;
        if (D.frame && (size_t)d0->chunk->offset + (size_t)stride * (h - 1) + (size_t)w * 4 <= d0->maxsize) {
            for (int y = 0; y < h; y++)
                memcpy(D.frame + (size_t)y * w * 4, (uint8_t *)d0->data + d0->chunk->offset + (size_t)y * stride, (size_t)w * 4);
            D.have = 1;
        }
        pthread_mutex_unlock(&D.mu);
    }
    pw_stream_queue_buffer(D.stream, b);
}
static const struct pw_stream_events stream_events = { PW_VERSION_STREAM_EVENTS, .param_changed = on_param_changed, .process = on_process };

static int write_all(int fd, const uint8_t *p, size_t n) {
    while (n) { ssize_t k = write(fd, p, n); if (k <= 0) return -1; p += k; n -= k; }
    return 0;
}

static void *pacer(void *arg) {
    struct timespec next; clock_gettime(CLOCK_MONOTONIC, &next);
    long step = 1000000000L / D.fps;
    uint8_t *copy = NULL; size_t ccap = 0;
    for (;;) {
        if (D.nv12 && D.kind >= 0) {
            next.tv_nsec += step; while (next.tv_nsec >= 1000000000L) { next.tv_nsec -= 1000000000L; next.tv_sec++; }
            clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &next, NULL);
            pthread_mutex_lock(&D.mu);
            int li = D.have ? D.latest : -1; size_t nn = (size_t)D.w2 * D.h2 * 3 / 2;
            D.inuse = li;
            pthread_mutex_unlock(&D.mu);
            if (li < 0) continue;
            int wr = write_all(1, D.nb[li], nn);
            pthread_mutex_lock(&D.mu); D.inuse = -1; pthread_mutex_unlock(&D.mu);
            if (wr < 0) _exit(0);
            if (D.frames_left > 0 && --D.frames_left == 0) _exit(0);
            continue;
        }
        next.tv_nsec += step; while (next.tv_nsec >= 1000000000L) { next.tv_nsec -= 1000000000L; next.tv_sec++; }
        clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &next, NULL);
        pthread_mutex_lock(&D.mu);
        size_t n = (size_t)D.w * D.h * 4; int have = D.have;
        if (have) { if (n > ccap) { free(copy); copy = malloc(n); ccap = n; } memcpy(copy, D.frame, n); }
        pthread_mutex_unlock(&D.mu);
        if (!have) continue;
        if (write_all(1, copy, n) < 0) _exit(0);
        if (D.frames_left > 0 && --D.frames_left == 0) _exit(0);
    }
    return NULL;
}

/* returns an exit code; 0 only when it ended normally */
int pwcap_run(int fps, int cursor, int types, int hdr_fd, const char *token_file, int frames, int nv12) {
    D.fps = fps > 0 ? fps : 30; D.hdr_fd = hdr_fd; D.frames_left = frames; D.nv12 = nv12; D.latest = -1; D.inuse = -1;
    GError *err = NULL;
    const char *testnode = getenv("EDC_PW_TEST_NODE"); /* developer hook: skip the portal, read this PipeWire node */
    guint32 node = 0; int pwfd = -1;
    GDBusConnection *conn = testnode ? NULL : g_bus_get_sync(G_BUS_TYPE_SESSION, NULL, &err);
    if (testnode) node = (guint32)atoi(testnode);
    else {
    if (!conn) { fprintf(stderr, "no D-Bus session bus: %s\n", err ? err->message : "?"); return 2; }
    const char *un = g_dbus_connection_get_unique_name(conn);
    g_sender = g_strdup(un + 1); for (char *p = g_sender; *p; p++) if (*p == '.') *p = '_';

    GVariantBuilder o; GVariant *res = NULL;
    char stok[64]; snprintf(stok, sizeof stok, "edcs%d", (int)getpid());
    g_variant_builder_init(&o, G_VARIANT_TYPE_VARDICT);
    g_variant_builder_add(&o, "{sv}", "session_handle_token", g_variant_new_string(stok));
    if (portal_request(conn, "org.freedesktop.portal.ScreenCast", "CreateSession", NULL, &o, &res) != 0 || !res) { fprintf(stderr, "could not start a screen-share session (is xdg-desktop-portal running?)\n"); return 2; }
    const char *session = NULL;
    if (!g_variant_lookup(res, "session_handle", "&s", &session)) { fprintf(stderr, "portal gave no session\n"); return 2; }
    char *sess = g_strdup(session); g_variant_unref(res); res = NULL;

    char *restore = NULL;
    if (token_file && *token_file && types == 1) { gchar *c = NULL; if (g_file_get_contents(token_file, &c, NULL, NULL)) { restore = g_strstrip(c); } }
    g_variant_builder_init(&o, G_VARIANT_TYPE_VARDICT);
    g_variant_builder_add(&o, "{sv}", "types", g_variant_new_uint32(types));
    g_variant_builder_add(&o, "{sv}", "multiple", g_variant_new_boolean(FALSE));
    g_variant_builder_add(&o, "{sv}", "cursor_mode", g_variant_new_uint32(cursor ? 2 : 1));
    if (types == 1) {
        g_variant_builder_add(&o, "{sv}", "persist_mode", g_variant_new_uint32(2));
        if (restore && *restore) g_variant_builder_add(&o, "{sv}", "restore_token", g_variant_new_string(restore));
    }
    int rc = portal_request(conn, "org.freedesktop.portal.ScreenCast", "SelectSources", g_variant_new("(o)", sess), &o, NULL);
    if (rc != 0) { fprintf(stderr, "could not choose a screen to share\n"); return 2; }

    g_variant_builder_init(&o, G_VARIANT_TYPE_VARDICT);
    rc = portal_request(conn, "org.freedesktop.portal.ScreenCast", "Start", g_variant_new("(os)", sess, ""), &o, &res);
    if (rc != 0 || !res) { fprintf(stderr, rc == 1 ? "screen sharing was cancelled\n" : "could not start screen sharing\n"); return 3; }
    const char *newtok = NULL;
    if (token_file && *token_file && types == 1 && g_variant_lookup(res, "restore_token", "&s", &newtok) && newtok && *newtok)
        g_file_set_contents(token_file, newtok, -1, NULL);
    GVariant *streams = g_variant_lookup_value(res, "streams", G_VARIANT_TYPE("a(ua{sv})"));
    int have_node = 0;
    if (streams && g_variant_n_children(streams) > 0) { GVariant *s0 = g_variant_get_child_value(streams, 0); g_variant_get_child(s0, 0, "u", &node); have_node = 1; }
    if (!have_node) { fprintf(stderr, "the portal returned no video stream\n"); return 3; }

    GUnixFDList *fdl = NULL; GVariantBuilder eo; g_variant_builder_init(&eo, G_VARIANT_TYPE_VARDICT);
    GVariant *fr = g_dbus_connection_call_with_unix_fd_list_sync(conn, PORTAL, PPATH, "org.freedesktop.portal.ScreenCast", "OpenPipeWireRemote",
        g_variant_new("(oa{sv})", sess, &eo), G_VARIANT_TYPE("(h)"), G_DBUS_CALL_FLAGS_NONE, -1, NULL, &fdl, NULL, &err);
    if (!fr) { fprintf(stderr, "could not open PipeWire: %s\n", err ? err->message : "?"); return 2; }
    gint32 idx; g_variant_get(fr, "(h)", &idx);
    pwfd = g_unix_fd_list_get(fdl, idx, &err);
    if (pwfd < 0) { fprintf(stderr, "no PipeWire fd\n"); return 2; }

    }
    pw_init(NULL, NULL);
    D.loop = pw_main_loop_new(NULL);
    struct pw_context *ctx = pw_context_new(pw_main_loop_get_loop(D.loop), NULL, 0);
    struct pw_core *core = pwfd >= 0 ? pw_context_connect_fd(ctx, pwfd, NULL, 0) : pw_context_connect(ctx, NULL, 0);
    if (!core) { fprintf(stderr, "could not connect to PipeWire\n"); return 2; }
    D.stream = pw_stream_new(core, "EvilDuckClip", pw_properties_new(PW_KEY_MEDIA_TYPE, "Video", PW_KEY_MEDIA_CATEGORY, "Capture", PW_KEY_MEDIA_ROLE, "Screen", NULL));
    pw_stream_add_listener(D.stream, &D.listener, &stream_events, NULL);
    uint8_t buf[1024]; struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof buf);
    const struct spa_pod *params[1];
    struct spa_rectangle rdef = SPA_RECTANGLE(1920, 1080), rmin = SPA_RECTANGLE(1, 1), rmax = SPA_RECTANGLE(16384, 16384);
    struct spa_fraction fdef = SPA_FRACTION(60, 1), fmin = SPA_FRACTION(0, 1), fmax = SPA_FRACTION(1000, 1);
    params[0] = spa_pod_builder_add_object(&b, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(9, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBx, SPA_VIDEO_FORMAT_RGBA, SPA_VIDEO_FORMAT_xRGB, SPA_VIDEO_FORMAT_ARGB, SPA_VIDEO_FORMAT_xBGR, SPA_VIDEO_FORMAT_ABGR),
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(&rdef, &rmin, &rmax),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(&fdef, &fmin, &fmax));
    if (pw_stream_connect(D.stream, PW_DIRECTION_INPUT, node, (testnode ? 0 : PW_STREAM_FLAG_AUTOCONNECT) | PW_STREAM_FLAG_MAP_BUFFERS, params, 1) < 0) {
        fprintf(stderr, "could not connect to the screen stream\n"); return 2;
    }
    pthread_t th; pthread_create(&th, NULL, pacer, NULL);
    pw_main_loop_run(D.loop);
    return 0;
}
