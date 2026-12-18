// Core Audio input-device enumeration shim — C ABI surface consumed by Rust FFI.
//
// cpal exposes neither the device UID nor the transport type, which the
// input-device policy needs. See crates/audio/src/core_audio_devices.rs for the
// Rust side.

#ifndef RFA_DEVICES_H
#define RFA_DEVICES_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Transport classification, mirrored by `InputTransport` in Rust.
enum {
    RFA_TRANSPORT_UNKNOWN = 0,
    RFA_TRANSPORT_BUILT_IN = 1,
    RFA_TRANSPORT_USB = 2,
    RFA_TRANSPORT_BLUETOOTH = 3,
    RFA_TRANSPORT_VIRTUAL = 4,
    RFA_TRANSPORT_AGGREGATE = 5,
    RFA_TRANSPORT_OTHER = 6,
};

#define RFA_DEVICE_STRING_LEN 256

// One input-capable device. Strings are NUL-terminated UTF-8, truncated to fit.
typedef struct {
    uint32_t device_id;
    char uid[RFA_DEVICE_STRING_LEN];
    char name[RFA_DEVICE_STRING_LEN];
    uint32_t transport;
    int32_t is_default; // non-zero for the system default input
} RfaInputDevice;

// Fill `out` with up to `capacity` input-capable devices (devices with at least
// one input channel). Returns the number written, or a negative Core Audio
// OSStatus on failure. Not for use on an audio IO thread.
int32_t rfa_list_input_devices(RfaInputDevice *out, int32_t capacity);

// One device of either direction, hidden devices included (a hidden device,
// such as the virtual microphone's sink, is still listed by Core Audio).
typedef struct {
    uint32_t device_id;
    char uid[RFA_DEVICE_STRING_LEN];
    char name[RFA_DEVICE_STRING_LEN];
    uint32_t transport;
    int32_t has_input;  // at least one input channel
    int32_t has_output; // at least one output channel
    int32_t is_alive;   // kAudioDevicePropertyDeviceIsAlive
    int32_t is_hidden;  // kAudioDevicePropertyIsHidden
    int32_t is_default_input;
} RfaDevice;

// Fill `out` with up to `capacity` devices. Returns the number written, or a
// negative Core Audio OSStatus on failure. Not for use on an audio IO thread.
int32_t rfa_list_devices(RfaDevice *out, int32_t capacity);

// Look a device up by UID, hidden devices included (Core Audio omits hidden
// devices from the device list but still resolves their UID). Returns 0 and
// fills `out`, or -1 when no device has that UID.
int32_t rfa_device_by_uid(const char *uid, RfaDevice *out);

// Whether any process on the system currently has active IO on the device
// identified by `uid` (`kAudioDevicePropertyDeviceIsRunningSomewhere`).
// Returns 1 when running, 0 when idle, or -1 when the device is not found.
int32_t rfa_device_is_running_somewhere(const char *uid);

#ifdef __cplusplus
}
#endif

#endif // RFA_DEVICES_H
