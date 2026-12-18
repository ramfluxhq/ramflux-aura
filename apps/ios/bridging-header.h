#ifndef BridgingHeader_h
#define BridgingHeader_h

// Ramflux Aura Rust FFI
const char* rfa_initialize(const char* config_json);
int rfa_shutdown(void);
const char* rfa_create_session(const char* config_json);
const char* rfa_start_session(const char* session_id);
const char* rfa_stop_session(const char* session_id);
const char* rfa_interrupt(const char* session_id);
const char* rfa_poll_events(void);
const char* rfa_get_state(const char* session_id);
void rfa_free_string(char* ptr);

#endif
