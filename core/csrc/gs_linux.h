#ifndef GS_LINUX_H
#define GS_LINUX_H
void gs_set(const char **t, const int *qt, int try_kde, int try_portal);
const char *gs_status(void);
void gs_loop_start(void);
void gs_tray_start(const unsigned char *a32, const unsigned char *a64);
void gs_tray_stop(void);
int gs_tray_ok(void);
#endif
