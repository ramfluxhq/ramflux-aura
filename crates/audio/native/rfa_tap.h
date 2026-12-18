// Core Audio process-tap shim — C ABI surface consumed by Rust FFI.
//
// Captures the audio *rendered by a specific application* on macOS 14.4+ via
// the Core Audio process-tap API and hands the raw buffers of every IO cycle to
// a C callback. All format interpretation happens on the Rust side. See
// crates/audio/src/core_audio_tap.rs for the Rust side.
//
// Lifecycle: rfa_tap_create -> rfa_tap_start -> rfa_tap_stop ->
// rfa_tap_destroy. create does not start IO, so the caller can validate the
// stream format before any audio is delivered.

#ifndef RFA_TAP_H
#define RFA_TAP_H

#include <stdint.h>
#include <sys/types.h> // pid_t

#ifdef __cplusplus
extern "C" {
#endif

// Opaque handle to a tap. Created by rfa_tap_create, freed by
// rfa_tap_destroy.
typedef struct RfaTap RfaTap;

// Mute behaviour; values equal CATapMuteBehavior.
enum {
    RFA_TAP_UNMUTED = 0,
    RFA_TAP_MUTED = 1,
    RFA_TAP_MUTED_WHEN_TAPPED = 2,
};

// Result codes of rfa_tap_create.
enum {
    RFA_TAP_OK = 0,
    RFA_TAP_ERR_UNSUPPORTED_OS = 1,
    RFA_TAP_ERR_PROCESS_NOT_FOUND = 2,
    RFA_TAP_ERR_CORE_AUDIO = 3, // see RfaTapResult.os_status / .step
    RFA_TAP_ERR_INTERNAL = 4,
};

// Result of rfa_tap_permission_status.
enum {
    RFA_PERMISSION_GRANTED = 0,
    RFA_PERMISSION_DENIED = 1,
    RFA_PERMISSION_UNDETERMINED = 2,
    RFA_PERMISSION_UNKNOWN = -1, // the system gives no answer
};

// What to tap and how.
typedef struct {
    pid_t pid;               // target when bundle_id is NULL and exclude_self is 0
    const char *bundle_id;   // target application by bundle ID, or NULL
    int32_t prefer_bundle_form; // non-zero: use the bundle-ID form with process
                                // restore when the OS provides it (macOS 26+)
    int32_t mute;            // RFA_TAP_*
    int32_t exclude_self;    // non-zero: global tap of all processes except this process
} RfaTapConfig;

// Stream format of the tap (the fields of AudioStreamBasicDescription that
// matter).
typedef struct {
    double sample_rate;
    uint32_t format_id;
    uint32_t format_flags;
    uint32_t channels;
    uint32_t bits_per_channel;
    uint32_t bytes_per_frame;
} RfaTapFormat;

// Outcome of rfa_tap_create.
typedef struct {
    int32_t status;          // RFA_TAP_*
    int32_t os_status;       // Core Audio OSStatus when status is CORE_AUDIO
    char step[48];           // failing step, NUL-terminated
    int32_t used_bundle_form; // non-zero when the bundle-ID form is in use
} RfaTapResult;

// One buffer of an IO cycle. `data` holds `byte_size` bytes of float32 samples
// with `channels` interleaved channels.
typedef struct {
    uint32_t channels;
    uint32_t byte_size;
    const void *data;
} RfaTapBuffer;

// Largest number of buffers passed to the callback; extra ones are dropped.
#define RFA_TAP_MAX_BUFFERS 8

// Audio delivery callback.
//
// Invoked from the Core Audio IO (HAL) thread, a real-time thread: the
// implementation must not allocate, lock, log or block.
//   ctx          : opaque pointer passed to rfa_tap_create.
//   buffer_count : number of valid entries in `buffers` (1..RFA_TAP_MAX_BUFFERS).
//   buffers      : valid only for the duration of the call.
//   host_time_ns : capture time of the first frame of the buffers in nanoseconds
//                  of the Core Audio host clock (the clock behind
//                  rfa_tap_host_time_now_ns), 0 if the system gave none.
typedef void (*RfaTapAudioCb)(void *ctx, uint32_t buffer_count,
                                const RfaTapBuffer *buffers, uint64_t host_time_ns);

// Create the process tap and its private aggregate device, without starting IO.
// On success returns a handle and fills *format; on failure returns NULL and
// describes the failure in *result. Never called from an IO thread.
RfaTap *rfa_tap_create(const RfaTapConfig *config, RfaTapAudioCb cb, void *ctx,
                           RfaTapFormat *format, RfaTapResult *result);

// Start IO. Returns 0 or a Core Audio OSStatus.
int32_t rfa_tap_start(RfaTap *tap);

// Stop IO. After this returns, `cb` is not invoked again. Safe with NULL.
void rfa_tap_stop(RfaTap *tap);

// Stop (if running) and release all Core Audio resources. Safe with NULL.
void rfa_tap_destroy(RfaTap *tap);

// Whether the target application has a Core Audio process object (is running
// and known to the audio system). With a bundle_id (non-NULL) matches by bundle
// ID and writes the pid to *pid_out when non-NULL; otherwise checks `pid`.
int32_t rfa_tap_target_running(const char *bundle_id, pid_t pid, pid_t *pid_out);

// Whether the OS provides the bundle-ID tap form with process restore (macOS 26+).
int32_t rfa_tap_bundle_form_available(void);

// The user's answer for "System Audio Recording" (RFA_PERMISSION_*), from the
// system's permission preflight. Does not prompt.
int32_t rfa_tap_permission_status(void);

// Result of rfa_tap_request_consent.
enum {
    RFA_CONSENT_GRANTED = 1,
    RFA_CONSENT_REFUSED = 0,
    RFA_CONSENT_NO_ANSWER = -1,   // no answer within the timeout
    RFA_CONSENT_UNAVAILABLE = -2, // the system request function is missing
};

// Non-zero when the main bundle's Info.plist declares
// NSAudioCaptureUsageDescription. Without it the system refuses the consent
// request without showing a prompt and a tap delivers exact zeros.
int32_t rfa_tap_bundle_declares_audio_capture(void);

// Ask the system to show the System Audio Recording prompt (RFA_CONSENT_*).
// Blocks until the user answers or `timeout_ms` passes: never call it from the
// UI thread. Shows a prompt only from a bundle that declares the usage key and
// only while the status is undetermined.
int32_t rfa_tap_request_consent(int32_t timeout_ms);

// The Core Audio host clock now, in nanoseconds (the clock of the host times
// the tap callback reports).
uint64_t rfa_tap_host_time_now_ns(void);

#ifdef __cplusplus
}
#endif

#endif // RFA_TAP_H
