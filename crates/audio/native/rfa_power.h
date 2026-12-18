// System sleep and wake notifications through IOKit, delivered on a private dispatch queue (no
// run loop and no main thread needed). C ABI consumed by crates/audio/src/routing/power.rs.

#ifndef RFA_POWER_H
#define RFA_POWER_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    RFA_POWER_WILL_SLEEP = 1,
    RFA_POWER_DID_WAKE = 2,
};

// Called on a private serial dispatch queue. It must only record the notification and return
// quickly: the system waits for it before it goes to sleep (this shim never vetoes sleep).
typedef void (*rfa_power_cb)(int32_t kind, void *ctx);

typedef struct RfaPowerMonitor RfaPowerMonitor;

// Start the monitor. Returns NULL and sets `*status` (when non-NULL) on failure.
RfaPowerMonitor *rfa_power_start(rfa_power_cb cb, void *ctx, int32_t *status);

// Stop the monitor. When this returns no callback is running or will run, so `ctx` may be freed.
// Must not be called from inside the callback.
void rfa_power_stop(RfaPowerMonitor *monitor);

#ifdef __cplusplus
}
#endif

#endif // RFA_POWER_H
