#ifndef ELECTRIC_EEL_TESLA_BLE_H
#define ELECTRIC_EEL_TESLA_BLE_H
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* The one ABI version: ee_abi_version answers it and ee_config.version
 * carries it. Rust's tesla_ble.rs checks its own copy against this line. */
#define EE_ABI_VERSION 5u

/* Rust owns the radio too: vehicle messages cross as EE_LINK_SEND
 * and ee_link_receive. Rust owns policy, queuing, key files and callback context.
 * Input bytes are copied before calls return. Callback bytes are borrowed only
 * during that callback. No Go pointers cross this ABI. Callbacks are serialized
 * per session, run on Go threads, and must not block or re-enter the library.
 * A completion can run before submit returns: register pending state first.
 * Library must remain loaded for the application's lifetime. */
enum ee_status {
    EE_OK = 0, EE_INVALID = 1, EE_BUSY = 2, EE_STOPPING = 3,
    EE_INVALID_HANDLE = 4, EE_FAILED = 5, EE_CANCELLED = 6,
    EE_TIMED_OUT = 7, EE_INTERNAL_BUG = 8, EE_UNCERTAIN = 9,
    EE_NOT_CONNECTED = 10, EE_BLUETOOTH_OFF = 11, EE_AUTHENTICATION_FAILED = 12
};
enum ee_operation {
    EE_CONNECT = 1, EE_DISCONNECT = 2, EE_BODY_CONTROLLER_STATE = 3,
    EE_NAVIGATE_GPS = 4, EE_NAVIGATE_ADDRESS = 5, /* 6, 7: retired */
    EE_PASSIVE_ENTRY = 8, EE_ENROLLMENT_STATUS = 9,
    EE_VEHICLE_COMMAND = 10, EE_PUBLIC_KEY = 11
};
enum ee_domain { EE_VCSEC = 1, EE_INFOTAINMENT = 2 };
/* Stable command IDs. Typed parameter layouts are documented by commandSchema
 * in library/commands.go and parsed by Rust protocol_commands.rs. */
enum ee_command {
    EE_CMD_VALET_ON=1, EE_CMD_VALET_OFF, EE_CMD_UNLOCK, EE_CMD_LOCK,
    EE_CMD_DRIVE, EE_CMD_CLIMATE_ON, EE_CMD_CLIMATE_OFF, EE_CMD_CLIMATE_TEMP,
    EE_CMD_ADD_KEY, EE_CMD_ADD_KEY_REQUEST, EE_CMD_REMOVE_KEY, EE_CMD_RENAME_KEY,
    EE_CMD_LIST_KEYS, EE_CMD_HONK, EE_CMD_PING, EE_CMD_FLASH_LIGHTS,
    EE_CMD_ACCESSORY_POWER, EE_CMD_LOW_POWER, EE_CMD_CHARGE_LIMIT, EE_CMD_CHARGE_AMPS,
    EE_CMD_CHARGE_START, EE_CMD_CHARGE_STOP, EE_CMD_CHARGE_SCHEDULE,
    EE_CMD_CHARGE_SCHEDULE_CANCEL, EE_CMD_CHARGE_SCHEDULE_ADD,
    EE_CMD_CHARGE_SCHEDULE_REMOVE, EE_CMD_VOLUME, EE_CMD_VOLUME_UP,
    EE_CMD_VOLUME_DOWN, EE_CMD_NEXT_FAVORITE, EE_CMD_NEXT_TRACK,
    EE_CMD_PREVIOUS_TRACK, EE_CMD_PREVIOUS_FAVORITE, EE_CMD_PLAYBACK,
    EE_CMD_SOFTWARE_START, EE_CMD_SOFTWARE_CANCEL, EE_CMD_SENTRY, EE_CMD_WAKE,
    EE_CMD_TONNEAU_OPEN, EE_CMD_TONNEAU_CLOSE, EE_CMD_TONNEAU_STOP,
    EE_CMD_TRUNK_OPEN, EE_CMD_TRUNK_MOVE, EE_CMD_TRUNK_CLOSE, EE_CMD_FRUNK_OPEN,
    EE_CMD_CHARGE_PORT_OPEN, EE_CMD_CHARGE_PORT_CLOSE, EE_CMD_AUTOSECURE,
    EE_CMD_SESSION_INFO, EE_CMD_SEAT_HEATER, EE_CMD_STEERING_HEATER,
    EE_CMD_AUTO_SEAT, EE_CMD_WINDOWS_VENT, EE_CMD_WINDOWS_CLOSE,
    EE_CMD_BODY_STATE, EE_CMD_GUEST_ON, EE_CMD_GUEST_OFF, EE_CMD_ERASE_GUEST,
    EE_CMD_PRECONDITION_ADD, EE_CMD_PRECONDITION_REMOVE, EE_CMD_PRODUCT_INFO,
    EE_CMD_STATE, EE_CMD_VEHICLE_NAME, EE_CMD_SET_VEHICLE_NAME
};
/* 1, 2, 5, 7 and 8 are used inside Rust, which owns the radio. */
enum ee_observation { EE_AUTHENTICATED=3, EE_AUTH_FAILED=4, EE_LOG=6 };
enum ee_notification {
    EE_COMPLETE = 1, EE_DIAGNOSTIC = 2, EE_STOPPED = 3, EE_OBSERVATION = 4,
    /* Send payload over link; answer with ee_link_sent(link, request). */
    EE_LINK_SEND = 5,
    /* End link. value 0: the library is done with it; 1: its stream can no
     * longer be trusted. */
    EE_LINK_CLOSE = 6
};
enum ee_send_result {
    EE_SENT = 0,
    EE_NOT_SENT = 1,      /* the vehicle cannot have received the message */
    EE_SEND_UNCERTAIN = 2 /* it may have: never repeated blindly */
};

typedef struct ee_bytes { const uint8_t *data; uint64_t len; } ee_bytes;
typedef struct ee_config {
    uint32_t size;
    uint32_t version;
    ee_bytes vin;
    ee_bytes private_scalar; /* 32-byte, big-endian P-256 private scalar */
} ee_config;
/* Typed command parameters: 0 omitted, 1 integer/enum/bool, 2 double, 3 bytes.
 * Numeric values are already parsed/normalized by Rust. */
typedef struct ee_value {
    uint32_t kind;
    uint32_t reserved;
    uint64_t integer;
    double number;
    ee_bytes bytes;
} ee_value;
typedef struct ee_request {
    uint32_t size;
    uint32_t operation;
    uint64_t id; /* nonzero and strictly increasing within a session */
    uint64_t timeout_ms;
    uint32_t domain; /* Connect only */
    uint32_t reserved; /* must be zero */
    double latitude;
    double longitude;
    ee_bytes text;
    uint32_t command;
    uint32_t count;
    const ee_value *values;
} ee_request;
typedef struct ee_message {
    uint32_t size;
    uint32_t kind;
    uint64_t session;
    uint64_t request;
    uint32_t status;
    uint32_t reserved;
    ee_bytes payload; /* VCSEC status: protobuf-derived JSON, defaults emitted */
    ee_bytes error;
    uint32_t event;
    uint32_t value;
    uint64_t link;
} ee_message;
typedef void (*ee_callback)(void *context, const ee_message *message);

uint32_t ee_abi_version(void);
uint32_t ee_session_create(ee_config *config, ee_callback callback,
                           void *context, uint64_t *handle);
uint32_t ee_session_submit(uint64_t handle, ee_request *request);
uint32_t ee_session_cancel(uint64_t handle, uint64_t request);
uint32_t ee_session_stop(uint64_t handle);
/* destroy requires stop first. It waits for backend teardown AND return from
 * the stopped callback before releasing the handle. Never call from a callback
 * or UI thread. After it returns, callback context may be released. A backend
 * that cannot stop intentionally blocks destruction rather than faking safety. */
uint32_t ee_session_destroy(uint64_t handle);

/* The GATT link, owned by the caller. Messages are whole: the caller frames
 * them and splits them into blocks. Links are numbered, increasing, one at a
 * time; calls and callbacks for another link are ignored. Never call these
 * from a callback. Not after destroy.
 *
 * A link whose id has EE_INTERNET_LINK set is carried over Tesla's Fleet API
 * instead (the caller posts each message to signed_command): it
 * authenticates as vehicle-command's internet connector does. Those ids
 * are numbered on their own. */
#define EE_INTERNET_LINK (UINT64_C(1) << 63)

/* A link is up: the next EE_CONNECT uses it. Call before ee_link_receive. */
uint32_t ee_link_open(uint64_t handle, uint64_t link);
/* The vehicle sent a message. In order, from one thread. */
uint32_t ee_link_receive(uint64_t handle, uint64_t link, ee_bytes message);
/* Answers EE_LINK_SEND with an ee_send_result. */
uint32_t ee_link_sent(uint64_t handle, uint64_t link, uint64_t send,
                      uint32_t result, ee_bytes detail);
/* The link is gone, whoever ended it. */
uint32_t ee_link_down(uint64_t handle, uint64_t link);

#ifdef __cplusplus
}
#endif
#endif
