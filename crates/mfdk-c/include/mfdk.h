/*
 * mfdk.h: the C ABI of the Media Function Development Kit.
 *
 * A C function fills one mfdk_function: its describe callback declares
 * what the function is, reduce applies a command to the state, derive
 * turns the state into the parameters each tick reads, and process
 * computes one tick. main creates a runtime over it and runs it.
 *
 * Rules:
 * - Every struct starts with struct_size, which the caller sets to
 *   sizeof the struct it was compiled with. The header grows only by
 *   adding members at the end of a struct and by adding functions; the
 *   library reads the members struct_size covers and takes the rest as
 *   zero. A member added later starts at or after the struct's sizeof
 *   in the release before it, with explicit padding where needed, so it
 *   never lies in an older caller's tail padding; zero is its earlier
 *   behaviour. In an array of mfdk_field, each element is struct_size
 *   bytes long.
 * - Handles are opaque and only the library creates and frees them.
 * - The library frees what it allocates and never the caller's memory.
 *   Strings are NUL-terminated UTF-8.
 * - Thread tags say where a call may be made: [init] on the main thread
 *   before mfdk_runtime_run or mfdk_runtime_run_pull and before any other
 *   thread exists; [main] on the main thread; [pull] on the thread a pull
 *   body runs on, with the mfdk_pull it was given, while it runs; [any]
 *   anywhere; [signal-safe] also from a signal handler; [apply] in reduce
 *   or derive; [tick] in process or process_pull. A [tick]
 *   call never blocks, allocates or locks, and is declared
 *   MFDK_NONBLOCKING, as process is; process_pull is not.
 * - A negative mfdk_status is an error, a positive one an outcome.
 */
#ifndef MFDK_H
#define MFDK_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/* Fast math reorders and approximates floating point and sends libm
 * calls to the CPU-dispatched vector library, so the bits of a function
 * built with it differ between compilers and nodes. */
#if defined(__FAST_MATH__)
#error "mfdk.h: a function is not built with fast math (-ffast-math, -Ofast)"
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* The ABI this header declares. mfdk_runtime_create refuses another major,
 * a newer minor than the library's and one older than MFDK_ABI_MINOR_MIN,
 * the last minor that changed a struct in place. */
#define MFDK_ABI_MAJOR 0
#define MFDK_ABI_MINOR 13
#define MFDK_ABI_MINOR_MIN 12

/* Clang's nonblocking function effect where the compiler has it. With
 * -Wfunction-effects, clang warns where a function declared with it
 * calls one without it. */
#if defined(__has_attribute)
#if __has_attribute(nonblocking)
#define MFDK_NONBLOCKING __attribute__((nonblocking))
#endif
#endif
#ifndef MFDK_NONBLOCKING
#define MFDK_NONBLOCKING
#endif

typedef int32_t mfdk_status;
#define MFDK_OK 0
#define MFDK_FILLED 1 /* the read failed; the view is the input's fill */
#define MFDK_MISSING 2 /* no view: the read failed or nothing is there */
#define MFDK_STOPPED 3 /* the pull host stops: the loop returns */
#define MFDK_ABSENT_LATER 4 /* provision: the device may appear later; exit 75 */
#define MFDK_ABSENT_UNMET 5 /* provision: the node cannot meet the declaration; exit 78 */
#define MFDK_ERR_ARG (-1) /* a NULL pointer, a short struct_size, a bad value */
#define MFDK_ERR_ABI (-2) /* another ABI major, or a minor the library does not take */
#define MFDK_ERR_PANIC (-3) /* the library failed internally; the handle is dead */
#define MFDK_ERR_DESCRIBE (-4) /* the declaration is refused; see the buffer or the log */
#define MFDK_ERR_STATE (-5) /* not in this state, such as a second runtime */
#define MFDK_ERR_PORT (-6) /* no such port of this direction and kind */
#define MFDK_ERR_EVENT (-7) /* the envelope is full or the event too long */
#define MFDK_ERR_SHORT (-8) /* the buffer is shorter than the value; from minor 7 */

typedef struct mfdk_runtime mfdk_runtime;
typedef struct mfdk_describer mfdk_describer;
typedef struct mfdk_apply_ctx mfdk_apply_ctx;
typedef struct mfdk_tick mfdk_tick;
typedef struct mfdk_buf mfdk_buf;

/* A port: the number mfdk_d_input or mfdk_d_output gives it, counted per
 * direction from 0 in declaration order. */
typedef uint32_t mfdk_port;

typedef struct mfdk_rational {
    int64_t numerator;
    int64_t denominator;
} mfdk_rational;

/* ---- Buffers ---------------------------------------------------------- */

/* [any] An empty buffer, or NULL without memory. */
mfdk_buf* mfdk_buf_new(void);
/* [any] */
void mfdk_buf_free(mfdk_buf* buf);
/* [any] The bytes, valid until the buffer changes or is freed. */
const uint8_t* mfdk_buf_data(const mfdk_buf* buf, size_t* len);
/* [apply][any] Replaces the content with len bytes of text. */
mfdk_status mfdk_buf_set(mfdk_buf* buf, const char* text, size_t len);

/* ---- Declaration ------------------------------------------------------ */

/* Field types: the fixed-size part of the declaration vocabulary. */
typedef uint32_t mfdk_type;
#define MFDK_T_BOOL 1 /* bool */
#define MFDK_T_U8 2
#define MFDK_T_U16 3
#define MFDK_T_U32 4
#define MFDK_T_U64 5
#define MFDK_T_I8 6
#define MFDK_T_I16 7
#define MFDK_T_I32 8
#define MFDK_T_I64 9
#define MFDK_T_IDX 10 /* uint64_t, a media index */
#define MFDK_T_RATIONAL 11 /* mfdk_rational */
#define MFDK_T_STRUCT 12 /* a nested struct: fields, nfields, type_name */

/* A parameter's change class. */
typedef uint32_t mfdk_change;
#define MFDK_CHANGE_ROLL 1
#define MFDK_CHANGE_KEY 2
#define MFDK_CHANGE_BREAKING 3

/* One member of a C struct that crosses the ABI: parameters, state,
 * command arguments. The core encodes it canonically, so a C struct and a
 * Rust struct of the same declaration encode alike. */
typedef struct mfdk_field {
    uint32_t struct_size;
    mfdk_type type;
    const char* name;
    size_t offset; /* offsetof the member */
    /* The default as JSON, a rational also as "n/d"; NULL: required for
     * an argument, the type's zero for a state field. A parameter needs
     * one. */
    const char* default_json;
    mfdk_change change; /* parameters only */
    bool has_range; /* integers: the values range_min to range_max */
    int64_t range_min;
    int64_t range_max;
    const mfdk_rational* rates; /* a rational parameter's allowed rates */
    uint32_t nrates;
    bool provisional; /* the default is not decided yet */
    bool view_skip; /* state: left out of the view a client reads */
    const struct mfdk_field* fields; /* MFDK_T_STRUCT */
    uint32_t nfields;
    const char* type_name; /* MFDK_T_STRUCT: the name of the nested type */
    const char* doc;
} mfdk_field;

/* Modes an instance can run in. */
#define MFDK_MODE_SINGLETON 1u
#define MFDK_MODE_LOCKSTEP 2u
#define MFDK_MODE_TWO_PLUS_WITNESS 4u

typedef struct mfdk_profile_desc {
    uint32_t struct_size;
    uint32_t modes; /* MFDK_MODE_* bits; 0: the singleton */
    uint32_t default_mode; /* one MFDK_MODE_* bit; 0: the MFDK's default */
    bool persistent; /* a singleton keeps its state across restarts */
    uint32_t replicas_default; /* lockstep N; all three 0: the MFDK's */
    uint32_t replicas_min;
    uint32_t replicas_max;
} mfdk_profile_desc;

/* Execution classes. mfdk_runtime_run runs a hard-rt domain and
 * mfdk_runtime_run_pull a soft-rt-pull one; no runtime call runs a
 * control domain. Every class describes and runs golden mode. */
typedef uint32_t mfdk_exec;
#define MFDK_EXEC_DEFAULT 0 /* soft-rt pull for a tick of 10 ms or more, else hard-rt */
#define MFDK_EXEC_HARD_RT 1
#define MFDK_EXEC_SOFT_RT_PULL 2
#define MFDK_EXEC_CONTROL 3

typedef struct mfdk_domain_desc {
    uint32_t struct_size;
    const char* name;
    const char* rate_param; /* a top-level rational parameter, or NULL */
    mfdk_rational rate; /* the rate when rate_param is NULL */
    uint32_t block; /* grains or samples per tick; 0: 1 */
    mfdk_exec exec;
    uint32_t depth; /* ticks in flight, 1 or 2; 0: 1 */
    uint32_t compute_us; /* p99.99 compute per tick */
    uint64_t params_pool_max_bytes; /* reserved: 0, another value is refused */
} mfdk_domain_desc;

/* Port kinds a C function reads and writes. */
typedef uint32_t mfdk_kind;
#define MFDK_KIND_VIDEO 1
#define MFDK_KIND_DATA 2
#define MFDK_KIND_AUDIO 3
#define MFDK_KIND_EVENT 4

/* Fills. */
typedef uint32_t mfdk_fill;
#define MFDK_FILL_DEFAULT 0
#define MFDK_FILL_NONE 1
#define MFDK_FILL_REPEAT 2
#define MFDK_FILL_BLACK 3
#define MFDK_FILL_EMPTY 4
#define MFDK_FILL_SILENCE 5
#define MFDK_FILL_CONSTANT 6 /* video and data; needs constant of mfdk_function */

typedef struct mfdk_input_desc {
    uint32_t struct_size;
    mfdk_kind kind;
    const char* name;
    const char* const* formats; /* the formats it takes */
    uint32_t nformats;
    mfdk_fill fill;
    bool nmos; /* an NMOS receiver */
    /* From minor 8. NULL selects the member name and the kind's role. */
    const char* group;
    const char* role;
    /* The largest frame; zero takes any. Set both dimensions for video. */
    uint32_t max_width;
    uint32_t max_height;
    uint32_t channels; /* the exact audio channel count; zero takes any */
    const char* const* cap_formats; /* subset of formats, NULL for all */
    uint32_t ncap_formats;
} mfdk_input_desc;

typedef uint32_t mfdk_identity;
#define MFDK_L2 1 /* equal by fingerprint on every replica */
#define MFDK_L3 2 /* equal bit for bit on every replica */

typedef uint32_t mfdk_interlace;
#define MFDK_PROGRESSIVE 0
#define MFDK_TFF 1
#define MFDK_BFF 2

/* An ancillary data packet a data output carries. */
typedef struct mfdk_anc {
    uint8_t did;
    uint8_t sdid;
} mfdk_anc;

typedef struct mfdk_output_desc {
    uint32_t struct_size;
    mfdk_kind kind;
    const char* name;
    const char* domain;
    const char* format;
    mfdk_identity identity;
    /* data: the length every grain commits, zeros after a shorter payload;
     * 0: 4096 */
    uint32_t max_bytes;
    const mfdk_anc* anc; /* data: the packets written */
    uint32_t nanc;
    mfdk_fill fill;
    bool nmos; /* an NMOS sender */
    /* Video geometry: width and height, each a literal or a parameter, or
     * that of the input named follow. */
    uint32_t width;
    uint32_t height;
    const char* width_param;
    const char* height_param;
    const char* follow;
    mfdk_interlace interlace;
    /* Audio: the channels, a parameter's name or a number. */
    const char* channels_param;
    uint32_t channels;
    /* Events: at most capacity events of max_event_bytes each a tick. */
    uint32_t capacity;
    uint32_t max_event_bytes;
    /* From minor 8. NULL selects the member name and the kind's role. */
    const char* group;
    const char* role;
} mfdk_output_desc;

/* Effects, apply modes, roles, locks and late handling of a command. */
#define MFDK_EFFECT_SET 0
#define MFDK_EFFECT_STEP 1
#define MFDK_APPLY_IMMEDIATE 1u
#define MFDK_APPLY_ABSOLUTE 2u
#define MFDK_APPLY_RELATIVE 4u
#define MFDK_LATE_EARLIEST 0
#define MFDK_LATE_REJECT 1
#define MFDK_LOCK_NONE 0
#define MFDK_LOCK_SCHEDULED 1
#define MFDK_ROLE_OPERATOR 0
#define MFDK_ROLE_VIEWER 1
#define MFDK_ROLE_ADMIN 2

typedef struct mfdk_command_desc {
    uint32_t struct_size;
    uint32_t type_id; /* the cmd_type reduce receives */
    const char* name;
    const mfdk_field* args;
    uint32_t nargs;
    size_t args_size; /* sizeof the arguments struct */
    const char* const* keys; /* JSON Pointers into the state it writes */
    uint32_t nkeys;
    /* MFDK_EFFECT_SET sets what its keys name: a late one is dropped where
     * a later set overlaps it. MFDK_EFFECT_STEP changes it by a step, such
     * as "+1": late steps do not drop each other, a later overlapping set
     * drops them. */
    uint32_t effect;
    uint32_t modes; /* MFDK_APPLY_* bits; 0: every mode */
    uint64_t max_ahead_ms; /* at most 86400000; 0: 300000 */
    uint32_t late;
    uint32_t lock;
    uint32_t role;
    const char* doc;
} mfdk_command_desc;

/* [init] Each call declares as its Rust builder counterpart does. A
 * refusal is MFDK_ERR_ARG; the declaration as a whole is checked when the
 * describe callback returns. */
mfdk_status mfdk_d_function(mfdk_describer* d, const char* name, uint32_t compute_version);
#define MFDK_NMOS_IS04 1u
#define MFDK_NMOS_IS05 2u
#define MFDK_NMOS_IS12 4u
mfdk_status mfdk_d_nmos(mfdk_describer* d, uint32_t interfaces);
/* An IS-12 worker of the role named in the device model, after those
 * declared before it; needs IS-04 and IS-12. From minor 9. */
mfdk_status mfdk_d_nmos_worker(mfdk_describer* d, const char* role);
mfdk_status mfdk_d_profile(mfdk_describer* d, const mfdk_profile_desc* profile);
mfdk_status mfdk_d_domain(mfdk_describer* d, const mfdk_domain_desc* domain);
/* The domain named, declared by mfdk_d_domain first, may write ahead of
 * the clock by up to max_ms, at least 1; an instance sets how far with its
 * timing key aheadMs. From minor 5. */
mfdk_status mfdk_d_domain_ahead_ms(mfdk_describer* d, const char* domain, uint32_t max_ms);
/* The function's web UI, the files of the image's directory dir, served at /
 * on the API's listener under the Content-Security-Policy csp; NULL is
 * "default-src 'self'; frame-ancestors 'self'; base-uri 'self'". From
 * minor 11. */
mfdk_status mfdk_d_ui(mfdk_describer* d, const char* dir, const char* csp);
mfdk_status mfdk_d_input(mfdk_describer* d, const mfdk_input_desc* input, mfdk_port* out);
mfdk_status mfdk_d_output(mfdk_describer* d, const mfdk_output_desc* output, mfdk_port* out);
mfdk_status mfdk_d_parameters(mfdk_describer* d, const mfdk_field* fields, uint32_t n, size_t size);
mfdk_status mfdk_d_state(mfdk_describer* d, uint32_t version, const mfdk_field* fields, uint32_t n,
                         size_t size);
mfdk_status mfdk_d_state_max_bytes(mfdk_describer* d, uint64_t max_bytes);
/* The signal state: size bytes, zero at start, that process keeps across
 * ticks through mfdk_tick_signal; at most the state's bound,
 * mfdk_d_state_max_bytes or 1 MiB. Only MFDK_STATE_UNBOUNDED hands it to
 * a joining replica: a stateless function's joiner starts it at zero, so
 * its output depends on it only under MFDK_STATE_UNBOUNDED. */
mfdk_status mfdk_d_signal_state(mfdk_describer* d, size_t size);
/* How a joining replica catches up: from a snapshot at the next tick, or
 * by replaying the log after it is handed the signal state of one in the
 * set, which therefore holds no pointers. An unbounded function has no
 * soft-rt pull domain. */
typedef uint32_t mfdk_state_class;
#define MFDK_STATE_STATELESS 0
#define MFDK_STATE_UNBOUNDED 1
mfdk_status mfdk_d_state_class(mfdk_describer* d, mfdk_state_class class_);
mfdk_status mfdk_d_command(mfdk_describer* d, const mfdk_command_desc* command);

/* ---- The function ----------------------------------------------------- */

typedef uint32_t mfdk_fn_result;
#define MFDK_FN_OK 0
#define MFDK_FN_REJECT 1 /* the command is refused alike on every replica */
#define MFDK_FN_FAULT 2 /* a failure of this replica: nothing is applied */

typedef uint32_t mfdk_outcome;
#define MFDK_WRITE 0 /* valid content */
#define MFDK_INVALID 1 /* invalid by the function's own rule, alike on every replica */
#define MFDK_SUSPECT 2 /* a failure only this replica sees */
/* Any other value is MFDK_SUSPECT. A SUSPECT tick's reason is the one
 * mfdk_tick_suspect gave, or "suspect". */

/* The state, parameters and arguments are the C structs their field
 * tables describe, in buffers the library allocates aligned to 16 bytes. */
typedef struct mfdk_function {
    uint32_t struct_size;
    void* user; /* passed to every callback */
    size_t params_size; /* sizeof what derive writes */
    /* [init] Declares the function; pure, reads no environment. */
    mfdk_status (*describe)(void* user, mfdk_describer* d);
    /* [apply] Applies one command to the state at its apply point. Writes
     * a rejection code into reason. The codes are a fixed set: the library
     * keeps each distinct one for the life of the process. No clock, I/O or
     * randomness. */
    mfdk_fn_result (*reduce)(void* user, void* state, const mfdk_apply_ctx* ctx, uint32_t cmd_type,
                             const void* cmd, mfdk_buf* reason);
    /* [apply] The parameters each tick reads, from the state and the
     * configuration; another status than MFDK_OK is a fault. */
    mfdk_status (*derive)(void* user, const void* state, const void* config, void* params);
    /* [tick] One tick of the domain. */
    mfdk_outcome (*process)(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING;
    /* [any] Refuses a configuration that cannot run with a reason, or
     * returns MFDK_OK; NULL accepts every one. Pure. */
    mfdk_status (*plan)(void* user, const void* config, mfdk_buf* reason);
    /* [tick] From minor 6: one tick of a domain declared
     * MFDK_EXEC_SOFT_RT_PULL, run in place of process, which may wait,
     * such as for a device. Refused on a function with any other
     * domain. */
    mfdk_outcome (*process_pull)(void* user, mfdk_tick* t, const void* params);
    /* [main] From minor 10: the content of a port's constant fill, written
     * into content: a whole grain for a video output, max_bytes bytes, or
     * 4096 where that is 0, for a data output, and what process reads for
     * an input. output says whose port is, as the two are numbered apart.
     * MFDK_FILL_CONSTANT needs it. Pure: the same bytes on every replica.
     * mfdk_runtime_run or mfdk_runtime_run_pull calls it for each such
     * port before the first tick, once the extensions started, so other
     * threads may exist; for an output again each time the lane is built
     * again. Another status than MFDK_OK discards the content and is
     * logged as c_abi.refused. Without content, or with another length for
     * an output, the lane is refused: the process exits, or, where an
     * output follows an input's geometry, holds its start and builds the
     * lane again. */
    mfdk_status (*constant)(void* user, mfdk_port port, bool output, const void* config,
                            mfdk_buf* content);
} mfdk_function;

/* [any] The descriptor of fn, canonical JSON, the bytes a Rust function
 * with the same declaration produces. MFDK_ERR_DESCRIBE writes the reason
 * into out instead. MFDK_ERR_STATE while a runtime exists. */
mfdk_status mfdk_describe_json(const mfdk_function* fn, mfdk_buf* out);

/* ---- The apply context ------------------------------------------------ */

/* [apply] The configuration, the C struct of the parameters. */
const void* mfdk_apply_config(const mfdk_apply_ctx* ctx);
/* [apply] The first index of domain at or after the apply point. */
mfdk_status mfdk_apply_index(const mfdk_apply_ctx* ctx, const char* domain, uint64_t* index);
/* [apply] The indices of domain that start within ms of that index. */
mfdk_status mfdk_apply_samples(const mfdk_apply_ctx* ctx, const char* domain, uint64_t ms,
                               uint64_t* count);

/* ---- The runtime ------------------------------------------------------ */

typedef struct mfdk_version {
    uint32_t struct_size;
    uint32_t abi_major;
    uint32_t abi_minor;
    const char* version; /* the MFDK release, static */
} mfdk_version;

/* [any] */
mfdk_status mfdk_get_version(mfdk_version* out);

typedef struct mfdk_runtime_config {
    uint32_t struct_size;
    uint32_t abi_major; /* MFDK_ABI_MAJOR */
    uint32_t abi_minor; /* MFDK_ABI_MINOR */
    const mfdk_function* function; /* outlives the runtime */
} mfdk_runtime_config;

/* [init] Checks the ABI, declares the function and blocks SIGTERM,
 * SIGINT and SIGHUP, which the runtime takes. Ignores SIGPIPE unless the
 * program set an action for it, so a write to a connection a peer closed
 * fails with EPIPE instead of ending the process. One runtime per process.
 * MFDK_ERR_DESCRIBE for a declaration refused, or one with a control
 * domain; the reason is logged as c_abi.refused. */
mfdk_status mfdk_runtime_create(const mfdk_runtime_config* config, mfdk_runtime** out);
/* [main] Runs the function until a SIGTERM, or golden mode with
 * --mfdk-golden, or prints the descriptor with --mfdk-describe, or runs
 * the image self-check with --mfdk-selfcheck, reading the process's
 * arguments. Writes the code the process exits with. Runs a hard-rt
 * domain only: MFDK_ERR_STATE for another, logged as c_abi.refused with
 * the call that runs it, unless in golden mode, printing the descriptor
 * or running the self-check. */
mfdk_status mfdk_runtime_run(mfdk_runtime* rt, int32_t* exit_code);
/* The soft-rt pull host. body is the function's loop: it takes each tick
 * with mfdk_pull_next, runs process with mfdk_pull_run and commits with
 * mfdk_pull_commit, until a call returns MFDK_STOPPED, and then returns
 * MFDK_OK. Any other return ends the process as a fault at the last tick
 * it took. All [pull]: on the thread body runs on. */
typedef struct mfdk_pull mfdk_pull;
typedef mfdk_status (*mfdk_pull_body)(void* user, mfdk_pull* pull);

typedef struct mfdk_pull_info {
    uint32_t struct_size;
    uint64_t index; /* the tick's index */
    bool late; /* past its last instant: process runs into scratch */
} mfdk_pull_info;

/* What became of a committed tick. */
typedef uint32_t mfdk_fate;
#define MFDK_FATE_PENDING 0 /* the clock thread writes it and reports it */
#define MFDK_FATE_COMMITTED 1
#define MFDK_FATE_LATE 2 /* a singleton past its bound: a deadline miss */
#define MFDK_FATE_INVALID 3 /* committed INVALID by the function's rule */
#define MFDK_FATE_FILLED 4 /* written with each output's fill */
#define MFDK_FATE_WITHHELD 5

/* [main] As mfdk_runtime_run, for a function whose domain is soft-rt-pull:
 * body runs on the pull thread. MFDK_ERR_STATE for another class, as
 * mfdk_runtime_run. */
mfdk_status mfdk_runtime_run_pull(mfdk_runtime* rt, mfdk_pull_body body, void* user,
                                  int32_t* exit_code);
/* [pull] The next tick: MFDK_OK, or MFDK_STOPPED. The tick before it is
 * committed first, unless it was committed or withheld. */
mfdk_status mfdk_pull_next(mfdk_pull* p, mfdk_pull_info* out);
/* [pull] The calls below act on the tick mfdk_pull_next handed out, and
 * return MFDK_ERR_STATE once it is committed or withheld. */
/* [pull] Runs process over the tick, once: MFDK_OK, or MFDK_STOPPED. */
mfdk_status mfdk_pull_run(mfdk_pull* p);
/* [pull] Commits the tick and writes what became of it to out, if not
 * NULL. */
mfdk_status mfdk_pull_commit(mfdk_pull* p, mfdk_fate* out);
/* [pull] Leaves the tick unrun: the clock thread withholds it, and
 * reports it late. MFDK_ERR_STATE once it ran. */
mfdk_status mfdk_pull_withhold(mfdk_pull* p);

/* [signal-safe] Stops the runtime as a SIGTERM does. */
mfdk_status mfdk_runtime_request_stop(mfdk_runtime* rt);
/* [main] */
void mfdk_runtime_destroy(mfdk_runtime* rt);

/* [any] Key key of the secret name the function declares, as the runtime
 * last read it: sets *len to its length and copies it into buf.
 * MFDK_MISSING for a secret or key not declared, or not read yet;
 * MFDK_ERR_SHORT, nothing copied, when cap is below *len. Locks and
 * copies, so process must not call it; logs nothing. From minor 7. */
mfdk_status mfdk_secret(const char* name, const char* key, uint8_t* buf, size_t cap,
                        size_t* len);

/* ---- Ticks ------------------------------------------------------------ */

typedef struct mfdk_tick_info {
    uint32_t struct_size;
    uint64_t index; /* the first index of the tick */
    uint64_t count; /* the indices it covers */
    uint64_t tai_ns; /* TAI of the first index */
} mfdk_tick_info;

/* An input's bytes, valid until process returns. From minor 13 a video
 * input's width and height, in pixels, of the flow committed for the input,
 * also a refused one, else 0. A grain of an interlaced flow holds one field,
 * half the lines. A fill can be empty, data NULL and len 0, or of another
 * size, and is returned as MFDK_OK for an input that is down or refused:
 * check len, whatever the status, before indexing by width and height. */
typedef struct mfdk_view {
    uint32_t struct_size;
    const uint8_t* data;
    size_t len;
    uint32_t width;
    uint32_t height;
} mfdk_view;

/* An output's bytes, valid until process returns. A data grain arrives
 * zeroed. A video grain holds what an earlier tick left there: process
 * writes every byte of it. From minor 13 a video output's width and
 * height as in mfdk_view, else 0. */
typedef struct mfdk_slot {
    uint32_t struct_size;
    uint8_t* data;
    size_t len;
    uint32_t width;
    uint32_t height;
} mfdk_slot;

#define MFDK_INPUT_LIVE 0 /* read at the tick's index */
#define MFDK_INPUT_FILLED 1 /* taken down by the set; reads its fill */
#define MFDK_INPUT_ABSENT 2 /* its flow refused; reads its fill */

typedef struct mfdk_input_state {
    uint32_t struct_size;
    uint32_t state; /* MFDK_INPUT_* */
    mfdk_fill fill; /* the fill of MFDK_INPUT_FILLED */
} mfdk_input_state;

/* Where an input's content comes from. */
typedef struct mfdk_source {
    uint32_t struct_size;
    const char* flow; /* the flow id, len bytes, not NUL-terminated */
    size_t flow_len;
    uint64_t offset; /* the content offset, in input indices */
} mfdk_source;

/* [tick] */
mfdk_status mfdk_tick_get_info(const mfdk_tick* t, mfdk_tick_info* out) MFDK_NONBLOCKING;
/* [tick] A video or data input's grain: MFDK_OK, MFDK_FILLED or
 * MFDK_MISSING. */
mfdk_status mfdk_tick_input(mfdk_tick* t, mfdk_port input, mfdk_view* out) MFDK_NONBLOCKING;
/* [tick] A video or data output's grain, written in place. */
mfdk_status mfdk_tick_output(mfdk_tick* t, mfdk_port output, mfdk_slot* out) MFDK_NONBLOCKING;
/* [tick] The set's decision on the input for this tick. */
mfdk_status mfdk_tick_input_state(mfdk_tick* t, mfdk_port input,
                                  mfdk_input_state* out) MFDK_NONBLOCKING;
/* [tick] The input's flow and offset, or MFDK_MISSING. */
mfdk_status mfdk_tick_input_source(mfdk_tick* t, mfdk_port input,
                                   mfdk_source* out) MFDK_NONBLOCKING;

/* One channel of an audio block: 32-bit float samples as bytes, in two
 * parts, the second empty unless the block wraps around the flow's ring. */
typedef struct mfdk_samples {
    uint32_t struct_size;
    uint32_t channels; /* the port's channels */
    const uint8_t* data0;
    size_t len0;
    const uint8_t* data1;
    size_t len1;
} mfdk_samples;

typedef struct mfdk_samples_mut {
    uint32_t struct_size;
    uint32_t channels;
    uint8_t* data0;
    size_t len0;
    uint8_t* data1;
    size_t len1;
} mfdk_samples_mut;

/* [tick] A channel of an audio input's block: MFDK_OK, MFDK_FILLED or
 * MFDK_MISSING; MFDK_ERR_ARG past the port's channels. */
mfdk_status mfdk_tick_input_samples(mfdk_tick* t, mfdk_port input, uint32_t channel,
                                    mfdk_samples* out) MFDK_NONBLOCKING;
/* [tick] A channel of an audio output's block, written in place;
 * MFDK_ERR_ARG past the port's channels. */
mfdk_status mfdk_tick_output_samples(mfdk_tick* t, mfdk_port output, uint32_t channel,
                                     mfdk_samples_mut* out) MFDK_NONBLOCKING;
/* [tick] How many events an event input's grain holds: MFDK_OK,
 * MFDK_FILLED or MFDK_MISSING. */
mfdk_status mfdk_tick_input_events(mfdk_tick* t, mfdk_port input,
                                   uint32_t* count) MFDK_NONBLOCKING;
/* [tick] The event at index of an event input's grain; MFDK_ERR_ARG
 * past the count. */
mfdk_status mfdk_tick_input_event(mfdk_tick* t, mfdk_port input, uint32_t index,
                                  mfdk_view* out) MFDK_NONBLOCKING;
/* [tick] Appends an event to an event output's grain: MFDK_ERR_EVENT
 * past the output's capacity or event size. A grain without one carries
 * an empty envelope. */
mfdk_status mfdk_tick_output_event(mfdk_tick* t, mfdk_port output, const uint8_t* data,
                                   size_t len) MFDK_NONBLOCKING;
/* [tick] The signal state of mfdk_d_signal_state, or NULL without one. */
void* mfdk_tick_signal(mfdk_tick* t) MFDK_NONBLOCKING;
/* [tick] The reason process gives with MFDK_SUSPECT. reason has static
 * storage duration, such as a string literal. */
mfdk_status mfdk_tick_suspect(mfdk_tick* t, const char* reason) MFDK_NONBLOCKING;

/* ---- devices -------------------------------------------------------- */

/* What a device runs content on; the backend enters the compatibility
 * key. */
typedef uint32_t mfdk_backend;
#define MFDK_BACKEND_NONE 0
#define MFDK_BACKEND_ACCELERATOR 1 /* kind and arch */
#define MFDK_BACKEND_BITSTREAM 2 /* digest */

typedef struct mfdk_device_desc {
    uint32_t struct_size;
    const char* resource; /* the node resource */
    uint32_t count;
    uint32_t memory_mib; /* reserved: 0, another value is refused */
    mfdk_backend backend;
    const char* kind; /* accelerator */
    const char* arch; /* accelerator */
    const char* digest; /* bitstream */
} mfdk_device_desc;

/* [describe] A device the function requests. */
mfdk_status mfdk_d_device(mfdk_describer* d, const mfdk_device_desc* device);

/* ---- extensions ----------------------------------------------------- */

/* A runtime extension: hooks the runtime calls off every real-time
 * thread, one at a time, each within its deadline (past it: exit 78):
 * configure, provision, contribute and start, each phase for every
 * extension in registration order, then the ticks; drain on a SIGTERM,
 * the extensions in turn within one budget; stop in reverse registration
 * order, after the drain or its budget ends. Once the budget has ended, a
 * drain not yet called is skipped, and one still running goes on while
 * the stops run. A start that fails stops the
 * extensions it provisioned. Each call may run on a different thread, so
 * state a device API keeps per thread does not carry from one hook to the
 * next. A hook and any thread it starts keep SIGTERM, SIGINT and SIGHUP
 * blocked, which the runtime waits for itself. A NULL hook does nothing. */
typedef struct mfdk_registry mfdk_registry;

#define MFDK_EXT_CONTENT_AFFECTING 1u /* the extension changes content */

typedef struct mfdk_ext_v1 {
    uint32_t struct_size;
    const char* name;
    uint32_t flags;
    uint32_t abi_major; /* MFDK_ABI_MAJOR and MFDK_ABI_MINOR it is built at */
    uint32_t abi_minor;
    void* user;
    /* Checks the configuration section, a JSON object, changing nothing;
     * anything but MFDK_OK refuses it, the reason in reason. */
    mfdk_status (*configure)(void* user, const char* section_json, mfdk_buf* reason);
    /* Allocates and opens devices: MFDK_OK, MFDK_ABSENT_LATER or
     * MFDK_ABSENT_UNMET, the reason in reason. */
    mfdk_status (*provision)(void* user, mfdk_buf* reason);
    void (*contribute)(void* user, mfdk_registry* r);
    /* Anything but MFDK_OK refuses the start, the reason in reason. */
    mfdk_status (*start)(void* user, mfdk_buf* reason);
    void (*drain)(void* user, const char* reason, uint64_t budget_ns);
    void (*stop)(void* user);
    /* Minor 4: the extension's version, which must change whenever the
     * content it computes changes. The lock pins it and the compatibility
     * key carries it; NULL declares none, and a content-affecting
     * extension without one is refused at start, exit 78. */
    const char* version;
} mfdk_ext_v1;

/* [describe] Registers ext, which outlives the process. MFDK_ERR_ABI for
 * another ABI major or a newer minor. */
mfdk_status mfdk_d_extension(mfdk_describer* d, const mfdk_ext_v1* ext);

/* [contribute] Installs the staging-pool allocation hook: alloc returns len
 * zeroed bytes, or NULL, and release takes them back. A process has one. */
mfdk_status mfdk_reg_staging(mfdk_registry* r, void* (*alloc)(void* user, size_t len),
                             void (*release)(void* user, void* p, size_t len), void* user);

#ifdef __cplusplus
}
#endif

#endif /* MFDK_H */
