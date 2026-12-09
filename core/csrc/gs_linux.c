/* Global shortcuts through xdg-desktop-portal (Wayland). Best effort: every failure is silent. */
#include <gio/gio.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "gs_linux.h"

extern void goShortcut(int id);

static const char *IDS[5] = {"overlay", "record", "save", "shot", "replay"};
static const char *DESC[5] = {"Show or hide EvilDuckClip", "Start or stop recording", "Save the instant replay", "Take a screenshot", "Turn instant replay on or off"};
static GDBusConnection *conn = NULL;
static char *sender = NULL, *session = NULL;
static char *trig[5] = {0};
static int state = 0; /* 0 idle, 1 creating, 2 ready */
static int tokn = 0;
static char status[256] = "";
static gint64 lastfire[5];
static char *kde_comp = NULL;
static guint kde_sub = 0;

const char *gs_status(void) { return status; }

static void fire(int k) {
    gint64 now = g_get_monotonic_time();
    if (now - lastfire[k] < 400000) return; /* two routes can deliver the same key press */
    lastfire[k] = now;
    goShortcut(k + 1);
}

typedef void (*RespCb)(guint32 response, GVariant *results);
typedef struct { guint sub; RespCb cb; } Pending;

static void on_resp(GDBusConnection *c, const gchar *s, const gchar *p, const gchar *i, const gchar *sig, GVariant *params, gpointer d) {
    Pending *pd = d; guint32 resp; GVariant *res;
    g_variant_get(params, "(u@a{sv})", &resp, &res);
    guint sub = pd->sub; RespCb cb = pd->cb; free(pd);
    g_dbus_connection_signal_unsubscribe(c, sub);
    cb(resp, res);
    g_variant_unref(res);
}

static void on_activated(GDBusConnection *c, const gchar *s, const gchar *p, const gchar *i, const gchar *sig, GVariant *params, gpointer d) {
    const char *sess, *id; guint64 ts; GVariant *opts;
    g_variant_get(params, "(&o&st@a{sv})", &sess, &id, &ts, &opts);
    for (int k = 0; k < 5; k++) if (!strcmp(id, IDS[k])) fire(k);
    g_variant_unref(opts);
}

static void bound(guint32 resp, GVariant *results) {
    if (resp == 0) snprintf(status, sizeof status, "portal");
    else snprintf(status, sizeof status, "portal-refused");
}

static void bind_now(void) {
    GVariantBuilder sb; g_variant_builder_init(&sb, G_VARIANT_TYPE("a(sa{sv})"));
    for (int k = 0; k < 5; k++) {
        GVariantBuilder d; g_variant_builder_init(&d, G_VARIANT_TYPE_VARDICT);
        g_variant_builder_add(&d, "{sv}", "description", g_variant_new_string(DESC[k]));
        if (trig[k] && *trig[k]) g_variant_builder_add(&d, "{sv}", "preferred_trigger", g_variant_new_string(trig[k]));
        g_variant_builder_add(&sb, "(s@a{sv})", IDS[k], g_variant_builder_end(&d));
    }
    char tok[64]; snprintf(tok, sizeof tok, "edcb%d_%d", (int)getpid(), ++tokn);
    GVariantBuilder o; g_variant_builder_init(&o, G_VARIANT_TYPE_VARDICT);
    g_variant_builder_add(&o, "{sv}", "handle_token", g_variant_new_string(tok));
    {
        Pending *pd = calloc(1, sizeof *pd); pd->cb = bound;
        char *path = g_strdup_printf("/org/freedesktop/portal/desktop/request/%s/%s", sender, tok);
        pd->sub = g_dbus_connection_signal_subscribe(conn, "org.freedesktop.portal.Desktop", "org.freedesktop.portal.Request", "Response", path,
            NULL, G_DBUS_SIGNAL_FLAGS_NONE, on_resp, pd, NULL);
        g_free(path);
    }
    g_dbus_connection_call(conn, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.GlobalShortcuts",
        "BindShortcuts", g_variant_new("(o@a(sa{sv})s@a{sv})", session, g_variant_builder_end(&sb), "", g_variant_builder_end(&o)),
        NULL, G_DBUS_CALL_FLAGS_NONE, -1, NULL, NULL, NULL);
}

static void created(guint32 resp, GVariant *res) {
    const char *s = NULL;
    if (resp != 0 || !g_variant_lookup(res, "session_handle", "&s", &s) || !s) { state = 0; snprintf(status, sizeof status, "portal-unavailable"); return; }
    session = g_strdup(s); state = 2;
    g_dbus_connection_signal_subscribe(conn, "org.freedesktop.portal.Desktop", "org.freedesktop.portal.GlobalShortcuts", "Activated",
        NULL, NULL, G_DBUS_SIGNAL_FLAGS_NONE, on_activated, NULL, NULL);
    bind_now();
}

static void create_session(void) {
    char tok[64]; snprintf(tok, sizeof tok, "edcg%d_%d", (int)getpid(), ++tokn);
    char stok[64]; snprintf(stok, sizeof stok, "edcgs%d", (int)getpid());
    GVariantBuilder o; g_variant_builder_init(&o, G_VARIANT_TYPE_VARDICT);
    g_variant_builder_add(&o, "{sv}", "handle_token", g_variant_new_string(tok));
    g_variant_builder_add(&o, "{sv}", "session_handle_token", g_variant_new_string(stok));
    Pending *pd = calloc(1, sizeof *pd); pd->cb = created;
    char *path = g_strdup_printf("/org/freedesktop/portal/desktop/request/%s/%s", sender, tok);
    pd->sub = g_dbus_connection_signal_subscribe(conn, "org.freedesktop.portal.Desktop", "org.freedesktop.portal.Request", "Response", path,
        NULL, G_DBUS_SIGNAL_FLAGS_NONE, on_resp, pd, NULL);
    g_free(path);
    state = 1;
    /* unsandboxed apps must introduce themselves to the portal (xdg-desktop-portal 1.19+); older portals just say no */
    {
        GVariantBuilder ro; g_variant_builder_init(&ro, G_VARIANT_TYPE_VARDICT);
        g_dbus_connection_call_sync(conn, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.host.portal.Registry",
            "Register", g_variant_new("(s@a{sv})", "io.github.evilduckclip", g_variant_builder_end(&ro)), NULL, G_DBUS_CALL_FLAGS_NONE, 2000, NULL, NULL);
    }
    g_dbus_connection_call(conn, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.GlobalShortcuts",
        "CreateSession", g_variant_new("(@a{sv})", g_variant_builder_end(&o)), NULL, G_DBUS_CALL_FLAGS_NONE, -1, NULL, NULL, NULL);
}

static void on_kde(GDBusConnection *c, const gchar *s, const gchar *p, const gchar *i, const gchar *sig, GVariant *params, gpointer d) {
    const char *comp, *act; gint64 ts;
    g_variant_get(params, "(&s&sx)", &comp, &act, &ts);
    for (int k = 0; k < 5; k++) if (!strcmp(act, IDS[k])) fire(k);
}

/* KDE Plasma: register the keys with KGlobalAccel directly (it needs no portal and no dialog). Returns 1 on success. */
static int kde_set(const int *qt) {
    GError *err = NULL;
    GVariant *r = g_dbus_connection_call_sync(conn, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner",
        g_variant_new("(s)", "org.kde.kglobalaccel"), G_VARIANT_TYPE("(b)"), G_DBUS_CALL_FLAGS_NONE, 2000, NULL, &err);
    if (!r) { if (err) { fprintf(stderr, "kde: NameHasOwner: %s\n", err->message); g_error_free(err); } return 0; }
    gboolean has; g_variant_get(r, "(b)", &has); g_variant_unref(r);
    if (!has) return 0;
    int okc = 0;
    for (int k = 0; k < 5; k++) {
        const char *aid[5] = {"evilduckclip", IDS[k], "EvilDuckClip", DESC[k], NULL};
        GVariant *ids = g_variant_new_strv(aid, 4);
        r = g_dbus_connection_call_sync(conn, "org.kde.kglobalaccel", "/kglobalaccel", "org.kde.KGlobalAccel", "doRegister",
            g_variant_new("(@as)", ids), NULL, G_DBUS_CALL_FLAGS_NONE, 3000, NULL, &err);
        if (!r) { if (err) { fprintf(stderr, "kde: doRegister: %s\n", err->message); g_error_free(err); err = NULL; } continue; }
        g_variant_unref(r);
        /* Plasma 6 only has setShortcutKeys (key sequences); Plasma 5 has both. Try the new one first. */
        GVariantBuilder seqs, ks;
        g_variant_builder_init(&seqs, G_VARIANT_TYPE("a(ai)"));
        if (qt[k]) {
            g_variant_builder_init(&ks, G_VARIANT_TYPE("ai"));
            g_variant_builder_add(&ks, "i", qt[k]);
            for (int z = 0; z < 3; z++) g_variant_builder_add(&ks, "i", 0); /* a Qt key sequence always carries four slots */
            g_variant_builder_add(&seqs, "(@ai)", g_variant_builder_end(&ks));
        }
        ids = g_variant_new_strv(aid, 4);
        r = g_dbus_connection_call_sync(conn, "org.kde.kglobalaccel", "/kglobalaccel", "org.kde.KGlobalAccel", "setShortcutKeys",
            g_variant_new("(@as@a(ai)u)", ids, g_variant_builder_end(&seqs), 2u), NULL, G_DBUS_CALL_FLAGS_NONE, 3000, NULL, &err);
        if (!r) {
            if (err) { fprintf(stderr, "kde: setShortcutKeys: %s\n", err->message); g_error_free(err); err = NULL; }
            GVariantBuilder kb; g_variant_builder_init(&kb, G_VARIANT_TYPE("ai"));
            if (qt[k]) g_variant_builder_add(&kb, "i", qt[k]);
            ids = g_variant_new_strv(aid, 4);
            r = g_dbus_connection_call_sync(conn, "org.kde.kglobalaccel", "/kglobalaccel", "org.kde.KGlobalAccel", "setShortcut",
                g_variant_new("(@as@aiu)", ids, g_variant_builder_end(&kb), 2u), NULL, G_DBUS_CALL_FLAGS_NONE, 3000, NULL, &err);
        }
        if (!r) { if (err) { fprintf(stderr, "kde: setShortcut: %s\n", err->message); g_error_free(err); err = NULL; } continue; }
        g_variant_unref(r); okc++;
    }
    if (!okc) return 0;
    if (!kde_comp) {
        r = g_dbus_connection_call_sync(conn, "org.kde.kglobalaccel", "/kglobalaccel", "org.kde.KGlobalAccel", "getComponent",
            g_variant_new("(s)", "evilduckclip"), G_VARIANT_TYPE("(o)"), G_DBUS_CALL_FLAGS_NONE, 3000, NULL, &err);
        if (!r) { if (err) { fprintf(stderr, "kde: getComponent: %s\n", err->message); g_error_free(err); } return 0; }
        const char *p; g_variant_get(r, "(&o)", &p); kde_comp = g_strdup(p); g_variant_unref(r);
        kde_sub = g_dbus_connection_signal_subscribe(conn, "org.kde.kglobalaccel", "org.kde.kglobalaccel.Component", "globalShortcutPressed",
            kde_comp, NULL, G_DBUS_SIGNAL_FLAGS_NONE, on_kde, NULL, NULL);
    }
    return 1;
}

/* triggers: five portal strings (empty = no preferred key) and five Qt key codes for KDE; kde=0 skips KDE, portal=0 skips the portal. */
void gs_set(const char **t, const int *qt, int try_kde, int try_portal) {
    for (int k = 0; k < 5; k++) { free(trig[k]); trig[k] = strdup(t[k] ? t[k] : ""); }
    if (!conn) {
        conn = g_bus_get_sync(G_BUS_TYPE_SESSION, NULL, NULL);
        if (!conn) { snprintf(status, sizeof status, "no-dbus"); return; }
        sender = g_strdup(g_dbus_connection_get_unique_name(conn) + 1);
        for (char *p = sender; *p; p++) if (*p == '.') *p = '_';
    }
    if (try_kde && kde_set(qt)) { snprintf(status, sizeof status, "kde"); return; }
    if (!try_portal) return;
    snprintf(status, sizeof status, "portal-pending");
    if (state == 0) create_session();
    else if (state == 2) bind_now();
}

/* The desktop's answers (shortcut presses, portal replies) arrive on the GLib main loop: run one on its own thread. */
static gpointer loop_thread(gpointer d) {
    GMainLoop *l = g_main_loop_new(NULL, FALSE);
    g_main_loop_run(l);
    return NULL;
}
void gs_loop_start(void) {
    static int started = 0;
    if (started) return;
    started = 1;
    g_thread_new("edc-glib", loop_thread, NULL);
}


/* ---- System tray: a StatusNotifierItem (what KDE Plasma and most Linux trays use) with a small dbusmenu. ---- */
extern void goTray(int action);

static const char *SNI_XML =
"<node><interface name='org.kde.StatusNotifierItem'>"
"<property name='Category' type='s' access='read'/><property name='Id' type='s' access='read'/>"
"<property name='Title' type='s' access='read'/><property name='Status' type='s' access='read'/>"
"<property name='WindowId' type='i' access='read'/><property name='IconName' type='s' access='read'/>"
"<property name='IconPixmap' type='a(iiay)' access='read'/><property name='OverlayIconName' type='s' access='read'/>"
"<property name='OverlayIconPixmap' type='a(iiay)' access='read'/><property name='AttentionIconName' type='s' access='read'/>"
"<property name='AttentionIconPixmap' type='a(iiay)' access='read'/><property name='AttentionMovieName' type='s' access='read'/>"
"<property name='ToolTip' type='(sa(iiay)ss)' access='read'/><property name='ItemIsMenu' type='b' access='read'/>"
"<property name='Menu' type='o' access='read'/>"
"<method name='ContextMenu'><arg type='i' direction='in'/><arg type='i' direction='in'/></method>"
"<method name='Activate'><arg type='i' direction='in'/><arg type='i' direction='in'/></method>"
"<method name='SecondaryActivate'><arg type='i' direction='in'/><arg type='i' direction='in'/></method>"
"<method name='Scroll'><arg type='i' direction='in'/><arg type='s' direction='in'/></method>"
"<signal name='NewIcon'/><signal name='NewToolTip'/><signal name='NewStatus'><arg type='s'/></signal>"
"</interface></node>";

static const char *MENU_XML =
"<node><interface name='com.canonical.dbusmenu'>"
"<property name='Version' type='u' access='read'/><property name='TextDirection' type='s' access='read'/>"
"<property name='Status' type='s' access='read'/><property name='IconThemePath' type='as' access='read'/>"
"<method name='GetLayout'><arg type='i' name='parentId' direction='in'/><arg type='i' name='recursionDepth' direction='in'/>"
"<arg type='as' name='propertyNames' direction='in'/><arg type='u' name='revision' direction='out'/>"
"<arg type='(ia{sv}av)' name='layout' direction='out'/></method>"
"<method name='GetGroupProperties'><arg type='ai' name='ids' direction='in'/><arg type='as' name='propertyNames' direction='in'/>"
"<arg type='a(ia{sv})' name='properties' direction='out'/></method>"
"<method name='GetProperty'><arg type='i' name='id' direction='in'/><arg type='s' name='name' direction='in'/>"
"<arg type='v' name='value' direction='out'/></method>"
"<method name='Event'><arg type='i' name='id' direction='in'/><arg type='s' name='eventId' direction='in'/>"
"<arg type='v' name='data' direction='in'/><arg type='u' name='timestamp' direction='in'/></method>"
"<method name='EventGroup'><arg type='a(isvu)' name='events' direction='in'/><arg type='ai' name='idErrors' direction='out'/></method>"
"<method name='AboutToShow'><arg type='i' name='id' direction='in'/><arg type='b' name='needUpdate' direction='out'/></method>"
"<method name='AboutToShowGroup'><arg type='ai' name='ids' direction='in'/><arg type='ai' name='updatesNeeded' direction='out'/>"
"<arg type='ai' name='idErrors' direction='out'/></method>"
"<signal name='ItemsPropertiesUpdated'><arg type='a(ia{sv})'/><arg type='a(ia{sv})'/></signal>"
"<signal name='LayoutUpdated'><arg type='u'/><arg type='i'/></signal>"
"<signal name='ItemActivationRequested'><arg type='i'/><arg type='u'/></signal>"
"</interface></node>";

typedef struct { int id; const char *label; } MenuItem;
static const MenuItem MENU[] = {
    {1, "Open EvilDuckClip"}, {100, NULL}, {2, "Turn Instant Replay on / off"}, {3, "Save replay now"},
    {4, "Take a screenshot"}, {5, "Start / stop recording"}, {101, NULL}, {6, "Quit"},
};
#define NMENU ((int)(sizeof MENU / sizeof MENU[0]))

static GDBusConnection *tconn = NULL;
static guchar *px32 = NULL, *px64 = NULL;
static int tray_ok = 0;
static guint tray_own = 0, tray_watch = 0;
static GDBusNodeInfo *sni_info = NULL, *menu_info = NULL;
static gboolean objs_done = FALSE;

int gs_tray_ok(void) { return tray_ok; }

static GVariant *pixmaps(void) {
    GVariantBuilder b;
    g_variant_builder_init(&b, G_VARIANT_TYPE("a(iiay)"));
    if (px32) g_variant_builder_add(&b, "(ii@ay)", 32, 32, g_variant_new_fixed_array(G_VARIANT_TYPE_BYTE, px32, 32 * 32 * 4, 1));
    if (px64) g_variant_builder_add(&b, "(ii@ay)", 64, 64, g_variant_new_fixed_array(G_VARIANT_TYPE_BYTE, px64, 64 * 64 * 4, 1));
    return g_variant_builder_end(&b);
}

static GVariant *empty_pixmaps(void) { return g_variant_new_array(G_VARIANT_TYPE("(iiay)"), NULL, 0); }

static GVariant *sni_prop(GDBusConnection *c, const gchar *sender_, const gchar *path, const gchar *iface, const gchar *name, GError **err, gpointer d) {
    if (!g_strcmp0(name, "Category")) return g_variant_new_string("ApplicationStatus");
    if (!g_strcmp0(name, "Id")) return g_variant_new_string("evilduckclip");
    if (!g_strcmp0(name, "Title")) return g_variant_new_string("EvilDuckClip");
    if (!g_strcmp0(name, "Status")) return g_variant_new_string("Active");
    if (!g_strcmp0(name, "WindowId")) return g_variant_new_int32(0);
    if (!g_strcmp0(name, "IconName") || !g_strcmp0(name, "OverlayIconName") || !g_strcmp0(name, "AttentionIconName") ||
        !g_strcmp0(name, "AttentionMovieName")) return g_variant_new_string("");
    if (!g_strcmp0(name, "IconPixmap")) return pixmaps();
    if (!g_strcmp0(name, "OverlayIconPixmap") || !g_strcmp0(name, "AttentionIconPixmap")) return empty_pixmaps();
    if (!g_strcmp0(name, "ToolTip")) return g_variant_new("(s@a(iiay)ss)", "", empty_pixmaps(), "EvilDuckClip", "Instant replay and clips");
    if (!g_strcmp0(name, "ItemIsMenu")) return g_variant_new_boolean(FALSE);
    if (!g_strcmp0(name, "Menu")) return g_variant_new_object_path("/MenuBar");
    return NULL;
}

static void sni_call(GDBusConnection *c, const gchar *sender_, const gchar *path, const gchar *iface, const gchar *method,
                     GVariant *params, GDBusMethodInvocation *inv, gpointer d) {
    if (!g_strcmp0(method, "Activate")) goTray(1);
    else if (!g_strcmp0(method, "SecondaryActivate")) goTray(3);
    /* ContextMenu: the desktop draws the menu itself from the Menu property */
    g_dbus_method_invocation_return_value(inv, NULL);
}

static GVariant *menu_item_props(const MenuItem *m) {
    GVariantBuilder b;
    g_variant_builder_init(&b, G_VARIANT_TYPE("a{sv}"));
    if (!m->label) {
        g_variant_builder_add(&b, "{sv}", "type", g_variant_new_string("separator"));
    } else {
        g_variant_builder_add(&b, "{sv}", "label", g_variant_new_string(m->label));
        g_variant_builder_add(&b, "{sv}", "enabled", g_variant_new_boolean(TRUE));
        g_variant_builder_add(&b, "{sv}", "visible", g_variant_new_boolean(TRUE));
    }
    return g_variant_builder_end(&b);
}

static GVariant *layout_for(int parent, int depth) {
    GVariantBuilder kids;
    g_variant_builder_init(&kids, G_VARIANT_TYPE("av"));
    if (parent == 0 && depth != 0) {
        for (int i = 0; i < NMENU; i++)
            g_variant_builder_add(&kids, "v", g_variant_new("(i@a{sv}@av)", MENU[i].id, menu_item_props(&MENU[i]),
                                  g_variant_new_array(G_VARIANT_TYPE("v"), NULL, 0)));
    }
    GVariantBuilder rp;
    g_variant_builder_init(&rp, G_VARIANT_TYPE("a{sv}"));
    if (parent == 0) g_variant_builder_add(&rp, "{sv}", "children-display", g_variant_new_string("submenu"));
    return g_variant_new("(i@a{sv}@av)", parent, g_variant_builder_end(&rp), g_variant_builder_end(&kids));
}

static GVariant *menu_prop(GDBusConnection *c, const gchar *sender_, const gchar *path, const gchar *iface, const gchar *name, GError **err, gpointer d) {
    if (!g_strcmp0(name, "Version")) return g_variant_new_uint32(3);
    if (!g_strcmp0(name, "TextDirection")) return g_variant_new_string("ltr");
    if (!g_strcmp0(name, "Status")) return g_variant_new_string("normal");
    if (!g_strcmp0(name, "IconThemePath")) return g_variant_new_strv(NULL, 0);
    return NULL;
}

static void menu_event(int id, const char *ev) {
    if (!g_strcmp0(ev, "clicked") && id >= 1 && id <= 6) goTray(id);
}

static void menu_call(GDBusConnection *c, const gchar *sender_, const gchar *path, const gchar *iface, const gchar *method,
                      GVariant *params, GDBusMethodInvocation *inv, gpointer d) {
    if (!g_strcmp0(method, "GetLayout")) {
        gint32 parent, depth; g_variant_get(params, "(ii^as)", &parent, &depth, NULL);
        g_dbus_method_invocation_return_value(inv, g_variant_new("(u@(ia{sv}av))", 1u, layout_for(parent, depth)));
    } else if (!g_strcmp0(method, "GetGroupProperties")) {
        GVariantBuilder b; g_variant_builder_init(&b, G_VARIANT_TYPE("a(ia{sv})"));
        for (int i = 0; i < NMENU; i++) g_variant_builder_add(&b, "(i@a{sv})", MENU[i].id, menu_item_props(&MENU[i]));
        g_dbus_method_invocation_return_value(inv, g_variant_new("(@a(ia{sv}))", g_variant_builder_end(&b)));
    } else if (!g_strcmp0(method, "GetProperty")) {
        g_dbus_method_invocation_return_value(inv, g_variant_new("(v)", g_variant_new_string("")));
    } else if (!g_strcmp0(method, "Event")) {
        gint32 id; const gchar *ev; GVariant *data; guint32 ts;
        g_variant_get(params, "(i&svu)", &id, &ev, &data, &ts);
        menu_event(id, ev);
        g_variant_unref(data);
        g_dbus_method_invocation_return_value(inv, NULL);
    } else if (!g_strcmp0(method, "EventGroup")) {
        GVariantIter *it; gint32 id; const gchar *ev; GVariant *data; guint32 ts;
        g_variant_get(params, "(a(isvu))", &it);
        while (g_variant_iter_next(it, "(i&svu)", &id, &ev, &data, &ts)) { menu_event(id, ev); g_variant_unref(data); }
        g_variant_iter_free(it);
        g_dbus_method_invocation_return_value(inv, g_variant_new("(@ai)", g_variant_new_array(G_VARIANT_TYPE_INT32, NULL, 0)));
    } else if (!g_strcmp0(method, "AboutToShow")) {
        g_dbus_method_invocation_return_value(inv, g_variant_new("(b)", FALSE));
    } else if (!g_strcmp0(method, "AboutToShowGroup")) {
        g_dbus_method_invocation_return_value(inv, g_variant_new("(@ai@ai)", g_variant_new_array(G_VARIANT_TYPE_INT32, NULL, 0),
                                                                g_variant_new_array(G_VARIANT_TYPE_INT32, NULL, 0)));
    } else g_dbus_method_invocation_return_value(inv, NULL);
}

static const GDBusInterfaceVTable SNI_VT = {sni_call, sni_prop, NULL};
static const GDBusInterfaceVTable MENU_VT = {menu_call, menu_prop, NULL};

static void registered(GObject *src, GAsyncResult *res, gpointer d) {
    GError *e = NULL;
    GVariant *r = g_dbus_connection_call_finish(G_DBUS_CONNECTION(src), res, &e);
    if (r) { g_variant_unref(r); tray_ok = 1; } else { tray_ok = 0; if (e) g_error_free(e); }
}

static void register_with_watcher(void) {
    if (!tconn || !objs_done) return;
    static gint64 last = 0;
    gint64 now = g_get_monotonic_time();
    if (last && now - last < 1000000) return; /* our name and the watcher can both announce within the same moment */
    last = now;
    const gchar *me = g_dbus_connection_get_unique_name(tconn);
    char svc[96];
    snprintf(svc, sizeof svc, "org.kde.StatusNotifierItem-%d-1", (int)getpid());
    (void)me;
    g_dbus_connection_call(tconn, "org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher",
                           "RegisterStatusNotifierItem", g_variant_new("(s)", svc), NULL, G_DBUS_CALL_FLAGS_NONE, 3000, NULL, registered, NULL);
}

static void on_bus(GDBusConnection *c, const gchar *name, gpointer d) {
    tconn = c;
    GError *e = NULL;
    sni_info = g_dbus_node_info_new_for_xml(SNI_XML, NULL);
    menu_info = g_dbus_node_info_new_for_xml(MENU_XML, NULL);
    g_dbus_connection_register_object(c, "/StatusNotifierItem", sni_info->interfaces[0], &SNI_VT, NULL, NULL, &e);
    if (e) { g_error_free(e); e = NULL; }
    g_dbus_connection_register_object(c, "/MenuBar", menu_info->interfaces[0], &MENU_VT, NULL, NULL, &e);
    if (e) g_error_free(e);
    objs_done = TRUE;
}

static void on_name(GDBusConnection *c, const gchar *name, gpointer d) { register_with_watcher(); }
static void on_watcher_up(GDBusConnection *c, const gchar *name, const gchar *owner, gpointer d) { register_with_watcher(); }
static void on_watcher_gone(GDBusConnection *c, const gchar *name, gpointer d) { tray_ok = 0; }

void gs_tray_start(const unsigned char *a32, const unsigned char *a64) {
    if (tray_own) return;
    px32 = g_memdup2(a32, 32 * 32 * 4);
    px64 = g_memdup2(a64, 64 * 64 * 4);
    char svc[96];
    snprintf(svc, sizeof svc, "org.kde.StatusNotifierItem-%d-1", (int)getpid());
    tray_own = g_bus_own_name(G_BUS_TYPE_SESSION, svc, G_BUS_NAME_OWNER_FLAGS_NONE, on_bus, on_name, NULL, NULL, NULL);
    tray_watch = g_bus_watch_name(G_BUS_TYPE_SESSION, "org.kde.StatusNotifierWatcher", G_BUS_NAME_WATCHER_FLAGS_NONE,
                                  on_watcher_up, on_watcher_gone, NULL, NULL);
}

void gs_tray_stop(void) {
    if (tray_watch) g_bus_unwatch_name(tray_watch);
    if (tray_own) g_bus_unown_name(tray_own);
    tray_watch = tray_own = 0;
    tray_ok = 0;
}
