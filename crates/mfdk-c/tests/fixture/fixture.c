/* C functions the Rust tests of the C ABI run: fx_copy, fx_events and
 * fx_wait through the offline harness, beside tests/c/tcgen.c, and
 * fx_audio and its pull loop on a lane over libmxl. */
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include <mfdk.h>

#define FIELD(T, S, N) .struct_size = sizeof(mfdk_field), .type = (T), .name = #N, .offset = offsetof(S, N)

/* fx_copy: writes the first eight bytes of its data input, the statuses
 * of the input calls, the input's state, and the index and sample count
 * the apply context gave its last command. */
typedef struct {
    uint64_t index;
    uint64_t samples;
} copy_state;

static const mfdk_field copy_fields[] = {
    {FIELD(MFDK_T_IDX, copy_state, index)},
    {FIELD(MFDK_T_U64, copy_state, samples)},
};
static const char* const copy_formats[] = {"video/smpte291"};
static const char* const copy_keys[] = {"/index", "/samples"};
static mfdk_port CP_IN, CP_OUT;

static mfdk_status cp_describe(void* user, mfdk_describer* d) {
    (void)user;
    mfdk_d_function(d, "fx_copy", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .exec = MFDK_EXEC_HARD_RT,
                                         .compute_us = 100});
    mfdk_d_input(d,
                 &(mfdk_input_desc){.struct_size = sizeof(mfdk_input_desc), .kind = MFDK_KIND_DATA,
                                    .name = "in", .formats = copy_formats, .nformats = 1},
                 &CP_IN);
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                      .kind = MFDK_KIND_DATA, .name = "out", .domain = "d",
                                      .format = "video/smpte291"},
                  &CP_OUT);
    mfdk_d_state(d, 1, copy_fields, 2, sizeof(copy_state));
    mfdk_d_state_max_bytes(d, 4096);
    return mfdk_d_command(d, &(mfdk_command_desc){
                                 .struct_size = sizeof(mfdk_command_desc), .type_id = 0,
                                 .name = "mark", .keys = copy_keys, .nkeys = 2,
                                 .doc = "Record the apply point."});
}

static mfdk_fn_result cp_reduce(void* user, void* state, const mfdk_apply_ctx* ctx, uint32_t type,
                                const void* cmd, mfdk_buf* reason) {
    (void)user, (void)type, (void)cmd, (void)reason;
    copy_state* s = state;
    if (mfdk_apply_index(ctx, "d", &s->index) != MFDK_OK ||
        mfdk_apply_samples(ctx, "d", 100, &s->samples) != MFDK_OK)
        return MFDK_FN_FAULT;
    return MFDK_FN_OK;
}

static mfdk_status cp_derive(void* user, const void* state, const void* config, void* params) {
    (void)user, (void)config;
    memcpy(params, state, sizeof(copy_state));
    return MFDK_OK;
}

static mfdk_outcome cp_process(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)user;
    const copy_state* p = params;
    mfdk_view in = {.struct_size = sizeof in};
    mfdk_input_state st = {.struct_size = sizeof st};
    mfdk_source src = {.struct_size = sizeof src};
    mfdk_slot out = {.struct_size = sizeof out};
    int32_t read = mfdk_tick_input(t, CP_IN, &in);
    int32_t source = mfdk_tick_input_source(t, CP_IN, &src);
    int32_t state = mfdk_tick_input_state(t, CP_IN, &st);
    if (mfdk_tick_output(t, CP_OUT, &out) != MFDK_OK || out.len < 48) return MFDK_INVALID;
    memset(out.data, 0, 48);
    if (read == MFDK_OK && in.len >= 8) memcpy(out.data, in.data, 8);
    memcpy(out.data + 8, &read, 4);
    memcpy(out.data + 12, &source, 4);
    memcpy(out.data + 16, &state, 4);
    memcpy(out.data + 20, &st.state, 4);
    memcpy(out.data + 24, &p->index, 8);
    memcpy(out.data + 32, &p->samples, 8);
    return MFDK_WRITE;
}

const mfdk_function fx_copy = {
    .struct_size = sizeof(mfdk_function),
    .params_size = sizeof(copy_state),
    .describe = cp_describe,
    .reduce = cp_reduce,
    .derive = cp_derive,
    .process = cp_process,
};

static const mfdk_field no_fields[] = {{0}};

static mfdk_fn_result reduce(void* u, void* s, const mfdk_apply_ctx* c, uint32_t t, const void* a,
                             mfdk_buf* r) {
    (void)u, (void)s, (void)c, (void)t, (void)a, (void)r;
    return MFDK_FN_OK;
}

static mfdk_status derive(void* u, const void* s, const void* c, void* p) {
    (void)u, (void)s, (void)c, (void)p;
    return MFDK_OK;
}

/* fx_events: copies the index each input event carries and a tick count
 * kept in the signal state into an output event, adds a second event,
 * calls every fifth tick suspect and writes no event at tick 4. */
static mfdk_port EV_IN, EV_OUT;
static const char* const EV_FORMATS[] = {"video/smpte291"};

static mfdk_status ev_describe(void* user, mfdk_describer* d) {
    (void)user;
    mfdk_d_function(d, "fx_events", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .exec = MFDK_EXEC_HARD_RT,
                                         .compute_us = 100});
    mfdk_d_input(d, &(mfdk_input_desc){.struct_size = sizeof(mfdk_input_desc), .kind = MFDK_KIND_EVENT,
                                       .name = "in", .formats = EV_FORMATS, .nformats = 1},
                 &EV_IN);
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                      .kind = MFDK_KIND_EVENT, .name = "out", .domain = "d",
                                      .format = "video/smpte291", .capacity = 4, .max_event_bytes = 16},
                  &EV_OUT);
    mfdk_d_signal_state(d, sizeof(uint64_t));
    mfdk_d_state_class(d, MFDK_STATE_UNBOUNDED);
    return mfdk_d_state(d, 1, no_fields, 0, 0);
}

static mfdk_outcome ev_process(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)user, (void)params;
    uint64_t* count = mfdk_tick_signal(t);
    uint32_t n = 0;
    mfdk_view ev = {.struct_size = sizeof ev};
    if (count == NULL || mfdk_tick_input_events(t, EV_IN, &n) != MFDK_OK || n != 1 ||
        mfdk_tick_input_event(t, EV_IN, 0, &ev) != MFDK_OK || ev.len != 8 ||
        mfdk_tick_input_event(t, EV_IN, 1, &ev) != MFDK_ERR_ARG)
        return MFDK_INVALID;
    *count += 1;
    mfdk_tick_info info = {.struct_size = sizeof info};
    mfdk_tick_get_info(t, &info);
    if (info.index == 4) return MFDK_WRITE;
    uint8_t out[16];
    memcpy(out, ev.data, 8);
    memcpy(out + 8, count, 8);
    if (mfdk_tick_output_event(t, EV_OUT, out, sizeof out) != MFDK_OK ||
        mfdk_tick_output_event(t, EV_OUT, (const uint8_t*)"x", 1) != MFDK_OK)
        return MFDK_INVALID;
    uint8_t big[17] = {0};
    if (mfdk_tick_output_event(t, EV_OUT, big, sizeof big) != MFDK_ERR_EVENT) return MFDK_INVALID;
    if (info.index % 5 == 3) {
        mfdk_tick_suspect(t, "every fifth");
        return MFDK_SUSPECT;
    }
    return MFDK_WRITE;
}

const mfdk_function fx_events = {
    .struct_size = sizeof(mfdk_function),
    .describe = ev_describe,
    .reduce = reduce,
    .derive = derive,
    .process = ev_process,
};

/* fx_wait: a pull function whose tick waits 1 ms, as one waiting for a
 * device does, then writes the tick's index. fx_wait_hard is the same
 * function on a hard-rt domain. fx_wait_old is a minor-5 table, sized to
 * end before process_pull: the process_pull past its end, which refuses
 * every tick, is not the caller's, and process writes the index. */
static mfdk_port WT_OUT;
static mfdk_exec WT_PULL = MFDK_EXEC_SOFT_RT_PULL, WT_HARD = MFDK_EXEC_HARD_RT;

static mfdk_status wt_describe(void* user, mfdk_describer* d) {
    mfdk_d_function(d, "fx_wait", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .exec = *(mfdk_exec*)user,
                                         .compute_us = 2000});
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                      .kind = MFDK_KIND_DATA, .name = "out", .domain = "d",
                                      .format = "video/smpte291"},
                  &WT_OUT);
    return mfdk_d_state(d, 1, no_fields, 0, 0);
}

static mfdk_outcome wt_write(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)user, (void)params;
    mfdk_tick_info info = {.struct_size = sizeof info};
    mfdk_slot out = {.struct_size = sizeof out};
    if (mfdk_tick_get_info(t, &info) != MFDK_OK || mfdk_tick_output(t, WT_OUT, &out) != MFDK_OK ||
        out.len < 8)
        return MFDK_INVALID;
    memcpy(out.data, &info.index, 8);
    return MFDK_WRITE;
}

static mfdk_outcome wt_process(void* user, mfdk_tick* t, const void* params) {
    nanosleep(&(struct timespec){.tv_nsec = 1000000}, NULL);
    return wt_write(user, t, params);
}

static mfdk_outcome wt_refuse(void* user, mfdk_tick* t, const void* params) {
    (void)user, (void)t, (void)params;
    return MFDK_INVALID;
}

const mfdk_function fx_wait = {
    .struct_size = sizeof(mfdk_function),
    .user = &WT_PULL,
    .describe = wt_describe,
    .reduce = reduce,
    .derive = derive,
    .process_pull = wt_process,
};

const mfdk_function fx_wait_hard = {
    .struct_size = sizeof(mfdk_function),
    .user = &WT_HARD,
    .describe = wt_describe,
    .reduce = reduce,
    .derive = derive,
    .process_pull = wt_process,
};

const mfdk_function fx_wait_old = {
    .struct_size = offsetof(mfdk_function, process_pull),
    .user = &WT_PULL,
    .describe = wt_describe,
    .reduce = reduce,
    .derive = derive,
    .process = wt_write,
    .process_pull = wt_refuse,
};

/* fx_audio: writes each sample of its one channel as the tick count its
 * signal state keeps plus the first sample of its input. */
static mfdk_port AU_IN, AU_OUT;
static const char* const AU_FORMATS[] = {"audio/float32"};

static mfdk_status au_describe(void* user, mfdk_describer* d) {
    (void)user;
    mfdk_d_function(d, "fx_audio", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "a",
                                         .rate = {48000, 1}, .block = 480,
                                         .exec = MFDK_EXEC_SOFT_RT_PULL, .compute_us = 100});
    mfdk_d_input(d,
                 &(mfdk_input_desc){.struct_size = sizeof(mfdk_input_desc), .kind = MFDK_KIND_AUDIO,
                                    .name = "in", .formats = AU_FORMATS, .nformats = 1,
                                    .group = "mix", .role = "Main", .channels = 1,
                                    .fill = MFDK_FILL_SILENCE},
                 &AU_IN);
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                      .kind = MFDK_KIND_AUDIO, .name = "out", .domain = "a",
                                      .format = "audio/float32", .channels = 1, .group = "mix"},
                  &AU_OUT);
    mfdk_d_signal_state(d, sizeof(float));
    return mfdk_d_state(d, 1, no_fields, 0, 0);
}

static mfdk_outcome au_process(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)user, (void)params;
    float* count = mfdk_tick_signal(t);
    mfdk_samples_mut s = {.struct_size = sizeof s};
    if (mfdk_tick_output_samples(t, AU_OUT, 0, &s) != MFDK_OK || s.channels != 1) return MFDK_INVALID;
    if (mfdk_tick_output_samples(t, AU_OUT, 1, &s) != MFDK_ERR_ARG) return MFDK_INVALID;
    mfdk_tick_output_samples(t, AU_OUT, 0, &s);
    mfdk_samples in = {.struct_size = sizeof in};
    if (mfdk_tick_input_samples(t, AU_IN, 1, &in) != MFDK_ERR_ARG ||
        mfdk_tick_input_samples(t, AU_IN, 0, &in) != MFDK_OK || in.channels != 1 || in.len0 < 4)
        return MFDK_INVALID;
    float first;
    memcpy(&first, in.data0, 4);
    *count += 1;
    float value = *count + first;
    for (size_t i = 0; i + 4 <= s.len0; i += 4) memcpy(s.data0 + i, &value, 4);
    for (size_t i = 0; i + 4 <= s.len1; i += 4) memcpy(s.data1 + i, &value, 4);
    return MFDK_WRITE;
}

static mfdk_status wrong_media(void* user, mfdk_describer* d) {
    static const char* const formats[] = {"video/v210"};
    mfdk_port port;
    au_describe(user, d);
    mfdk_d_nmos(d, MFDK_NMOS_IS04);
    return mfdk_d_input(d, &(mfdk_input_desc){.struct_size = sizeof(mfdk_input_desc),
                        .kind = MFDK_KIND_AUDIO, .name = "mic", .formats = formats,
                        .nformats = 1, .nmos = true}, &port);
}

const mfdk_function fx_wrong_media = {
    .struct_size = sizeof(mfdk_function),
    .describe = wrong_media,
    .reduce = reduce,
    .derive = derive,
    .process = au_process,
};

const mfdk_function fx_audio = {
    .struct_size = sizeof(mfdk_function),
    .describe = au_describe,
    .reduce = reduce,
    .derive = derive,
    .process = au_process,
};

/* The pull loop: a call without room for the tick's index is refused and
 * takes no tick. It runs and commits the first tick, leaves the second
 * unrun for the clock thread to withhold, refuses to withhold a tick
 * that ran, and returns. *fates gets the fate of each commit. */
mfdk_status fx_audio_loop(void* user, mfdk_pull* pull) {
    mfdk_fate* fates = user;
    mfdk_pull_info info = {0};
    if (mfdk_pull_next(pull, NULL) != MFDK_ERR_ARG || mfdk_pull_next(pull, &info) != MFDK_ERR_ARG)
        return MFDK_ERR_ARG;
    info.struct_size = sizeof info;
    if (mfdk_pull_next(pull, &info) != MFDK_OK || mfdk_pull_run(pull) != MFDK_OK) return MFDK_ERR_ARG;
    if (mfdk_pull_withhold(pull) != MFDK_ERR_STATE) return MFDK_ERR_ARG;
    if (mfdk_pull_commit(pull, &fates[0]) != MFDK_OK) return MFDK_ERR_ARG;
    if (mfdk_pull_next(pull, &info) != MFDK_OK || mfdk_pull_withhold(pull) != MFDK_OK) return MFDK_ERR_ARG;
    if (mfdk_pull_commit(pull, &fates[1]) != MFDK_ERR_STATE) return MFDK_ERR_ARG;
    return MFDK_OK;
}

/* fx_dev: declares a device and the extension cext, whose hooks append
 * their names to fx_dev_log. fx_dev_mode sets what provision finds: 0
 * the device, 1 none yet, 2 none it can have. Its staging hook counts
 * what it hands out and takes back. */
char fx_dev_log[256];
int fx_dev_mode;
int fx_dev_allocs, fx_dev_releases;
mfdk_status fx_dev_bad_ext;

static void note(const char* hook) {
    strncat(fx_dev_log, hook, sizeof fx_dev_log - strlen(fx_dev_log) - 1);
    strncat(fx_dev_log, ";", sizeof fx_dev_log - strlen(fx_dev_log) - 1);
}

static mfdk_status cx_configure(void* user, const char* section, mfdk_buf* reason) {
    (void)user, (void)reason;
    note(strcmp(section, "{}") == 0 ? "configure" : "configure?");
    return MFDK_OK;
}

static mfdk_status cx_provision(void* user, mfdk_buf* reason) {
    (void)user;
    note("provision");
    if (fx_dev_mode == 0) return MFDK_OK;
    const char* why = fx_dev_mode == 1 ? "not up yet" : "no such device";
    mfdk_buf_set(reason, why, strlen(why));
    return fx_dev_mode == 1 ? MFDK_ABSENT_LATER : MFDK_ABSENT_UNMET;
}

static void* cx_alloc(void* user, size_t len) {
    (void)user;
    fx_dev_allocs++;
    return calloc(1, len);
}

static void cx_release(void* user, void* p, size_t len) {
    (void)user, (void)len;
    fx_dev_releases++;
    free(p);
}

static void cx_contribute(void* user, mfdk_registry* r) {
    (void)user;
    note("contribute");
    mfdk_reg_staging(r, cx_alloc, cx_release, NULL);
}

static mfdk_status cx_start(void* user, mfdk_buf* reason) {
    (void)user, (void)reason;
    note("start");
    return MFDK_OK;
}

static void cx_drain(void* user, const char* reason, uint64_t budget_ns) {
    (void)user;
    note(strcmp(reason, "signal") == 0 && budget_ns > 0 ? "drain" : "drain?");
}

static void cx_stop(void* user) {
    (void)user;
    note("stop");
}

static const mfdk_ext_v1 CEXT = {
    .struct_size = sizeof(mfdk_ext_v1), .name = "cext",
    .abi_major = MFDK_ABI_MAJOR, .abi_minor = MFDK_ABI_MINOR, .configure = cx_configure,
    .provision = cx_provision, .contribute = cx_contribute, .start = cx_start,
    .drain = cx_drain, .stop = cx_stop,
};

static const mfdk_ext_v1 CEXT_NEXT = {
    .struct_size = sizeof(mfdk_ext_v1), .name = "next",
    .abi_major = MFDK_ABI_MAJOR + 1,
};

static mfdk_port DV_OUT;

static mfdk_status dv_describe(void* user, mfdk_describer* d) {
    (void)user;
    mfdk_d_function(d, "fx_dev", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .exec = MFDK_EXEC_SOFT_RT_PULL,
                                         .compute_us = 1000});
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                      .kind = MFDK_KIND_DATA, .name = "out", .domain = "d",
                                      .format = "video/smpte291"},
                  &DV_OUT);
    mfdk_d_device(d, &(mfdk_device_desc){.struct_size = sizeof(mfdk_device_desc),
                                         .resource = "example.com/fpga", .count = 1,
                                         .backend = MFDK_BACKEND_BITSTREAM, .digest = "sha256:00"});
    fx_dev_bad_ext = mfdk_d_extension(d, &CEXT_NEXT);
    mfdk_d_extension(d, &CEXT);
    return mfdk_d_state(d, 1, no_fields, 0, 0);
}

static mfdk_outcome dv_process(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)user, (void)t, (void)params;
    return MFDK_INVALID;
}

const mfdk_function fx_dev = {
    .struct_size = sizeof(mfdk_function),
    .describe = dv_describe,
    .reduce = reduce,
    .derive = derive,
    .process = dv_process,
};

/* fx_pin: an extension at the version fx_pin_version names, or none for
 * NULL; content-neutral when fx_pin_neutral is set, and when fx_pin_old is
 * set a minor-3 table, whose struct_size ends before the version. */
const char* fx_pin_version;
int fx_pin_neutral;
int fx_pin_old;
static mfdk_ext_v1 PINNED;

static mfdk_status pin_describe(void* user, mfdk_describer* d) {
    (void)user;
    mfdk_d_function(d, "fx_pin", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .compute_us = 1000});
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                      .kind = MFDK_KIND_DATA, .name = "out", .domain = "d",
                                      .format = "video/smpte291"},
                  &DV_OUT);
    PINNED = (mfdk_ext_v1){
        .struct_size = fx_pin_old ? offsetof(mfdk_ext_v1, version) : sizeof(mfdk_ext_v1),
        .name = "pinned", .flags = fx_pin_neutral ? 0 : MFDK_EXT_CONTENT_AFFECTING,
        .abi_major = MFDK_ABI_MAJOR, .abi_minor = fx_pin_old ? 3 : MFDK_ABI_MINOR,
        .version = fx_pin_version};
    mfdk_d_extension(d, &PINNED);
    return mfdk_d_state(d, 1, no_fields, 0, 0);
}

const mfdk_function fx_pin = {
    .struct_size = sizeof(mfdk_function),
    .describe = pin_describe,
    .reduce = reduce,
    .derive = derive,
    .process = dv_process,
};

/* fx_commands: declares the commands of the fx_command_list its user
 * pointer names. */
typedef struct {
    const mfdk_command_desc* commands;
    uint32_t n;
} fx_command_list;

static mfdk_status cm_describe(void* user, mfdk_describer* d) {
    const fx_command_list* list = user;
    mfdk_d_function(d, "fx_commands", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .compute_us = 1000});
    for (uint32_t i = 0; i < list->n; i++) mfdk_d_command(d, &list->commands[i]);
    return mfdk_d_state(d, 1, no_fields, 0, 0);
}

const mfdk_function fx_commands = {
    .struct_size = sizeof(mfdk_function),
    .describe = cm_describe,
    .reduce = reduce,
    .derive = derive,
    .process = dv_process,
};

/* fx_output: declares the output its user pointer names. */
static mfdk_status op_describe(void* user, mfdk_describer* d) {
    mfdk_port port;
    mfdk_d_function(d, "fx_output", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .compute_us = 1000});
    mfdk_d_output(d, user, &port);
    return mfdk_d_state(d, 1, no_fields, 0, 0);
}

const mfdk_function fx_output = {
    .struct_size = sizeof(mfdk_function),
    .describe = op_describe,
    .reduce = reduce,
    .derive = derive,
    .process = dv_process,
};

/* fx_count: add, of the effect its user pointer names, adds 1 to a count
 * each output grain starts with. */
static const mfdk_field cn_fields[] = {
    {.struct_size = sizeof(mfdk_field), .type = MFDK_T_U64, .name = "count"},
};
static const char* const cn_keys[] = {"/count"};
static mfdk_port CN_OUT;

static mfdk_status cn_describe(void* user, mfdk_describer* d) {
    mfdk_d_function(d, "fx_count", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .compute_us = 1000});
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                      .kind = MFDK_KIND_DATA, .name = "out", .domain = "d",
                                      .format = "video/smpte291"},
                  &CN_OUT);
    mfdk_d_state(d, 1, cn_fields, 1, sizeof(uint64_t));
    return mfdk_d_command(d, &(mfdk_command_desc){
                                 .struct_size = sizeof(mfdk_command_desc), .name = "add",
                                 .keys = cn_keys, .nkeys = 1,
                                 .effect = *(const uint32_t*)user});
}

static mfdk_fn_result cn_reduce(void* user, void* state, const mfdk_apply_ctx* ctx, uint32_t type,
                                const void* cmd, mfdk_buf* reason) {
    (void)user, (void)ctx, (void)type, (void)cmd, (void)reason;
    *(uint64_t*)state += 1;
    return MFDK_FN_OK;
}

static mfdk_status cn_derive(void* user, const void* state, const void* config, void* params) {
    (void)user, (void)config;
    memcpy(params, state, sizeof(uint64_t));
    return MFDK_OK;
}

static mfdk_outcome cn_process(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)user;
    mfdk_slot out = {.struct_size = sizeof out};
    if (mfdk_tick_output(t, CN_OUT, &out) != MFDK_OK) return MFDK_INVALID;
    memcpy(out.data, params, sizeof(uint64_t));
    return MFDK_WRITE;
}

const mfdk_function fx_count = {
    .struct_size = sizeof(mfdk_function),
    .params_size = sizeof(uint64_t),
    .describe = cn_describe,
    .reduce = cn_reduce,
    .derive = cn_derive,
    .process = cn_process,
};

/* fx_constant: an input and an output that fill with content of the
 * function's own; the output's is a grain of the configured level. process
 * writes 0x55 into its output, which it leaves alone on the tick *user. */
typedef struct {
    uint32_t level;
} ct_config;

static const mfdk_field ct_fields[] = {
    {.struct_size = sizeof(mfdk_field), .type = MFDK_T_U32, .name = "level",
     .offset = offsetof(ct_config, level), .default_json = "7", .change = MFDK_CHANGE_KEY},
};
static mfdk_port CT_FIRST, CT_IN, CT_OUT;

static mfdk_status ct_describe(void* user, mfdk_describer* d) {
    (void)user;
    mfdk_d_function(d, "fx_constant", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {50, 1}, .exec = MFDK_EXEC_SOFT_RT_PULL,
                                         .compute_us = 1000});
    mfdk_input_desc in = {.struct_size = sizeof in, .kind = MFDK_KIND_DATA, .name = "first",
                          .formats = EV_FORMATS, .nformats = 1};
    mfdk_d_input(d, &in, &CT_FIRST);
    in.name = "in";
    in.fill = MFDK_FILL_CONSTANT;
    mfdk_d_input(d, &in, &CT_IN);
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                      .kind = MFDK_KIND_DATA, .name = "out", .domain = "d",
                                      .format = "video/smpte291", .fill = MFDK_FILL_CONSTANT},
                  &CT_OUT);
    mfdk_d_parameters(d, ct_fields, 1, sizeof(ct_config));
    return mfdk_d_state(d, 1, no_fields, 0, 0);
}

static mfdk_status ct_constant(void* user, mfdk_port port, bool output, const void* config,
                               mfdk_buf* content) {
    (void)user;
    char grain[4096];
    if (!output && port == CT_IN) return mfdk_buf_set(content, "none yet", 8);
    if (!output || port != CT_OUT) {
        mfdk_buf_set(content, "part", 4);
        return MFDK_ERR_PORT;
    }
    memset(grain, (int)((const ct_config*)config)->level, sizeof grain);
    return mfdk_buf_set(content, grain, sizeof grain);
}

static mfdk_outcome ct_process(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)params;
    const uint64_t* skip = user;
    mfdk_tick_info info = {.struct_size = sizeof info};
    mfdk_slot out = {.struct_size = sizeof out};
    if (mfdk_tick_get_info(t, &info) != MFDK_OK) return MFDK_INVALID;
    if (skip && info.index == *skip) return MFDK_WRITE;
    if (mfdk_tick_output(t, CT_OUT, &out) != MFDK_OK) return MFDK_INVALID;
    memset(out.data, 0x55, out.len);
    return MFDK_WRITE;
}

/* Runs and commits two ticks and withholds a third. */
mfdk_status fx_constant_loop(void* user, mfdk_pull* pull) {
    mfdk_pull_info info = {.struct_size = sizeof info};
    mfdk_fate fate;
    (void)user;
    for (int i = 0; i < 2; i++)
        if (mfdk_pull_next(pull, &info) != MFDK_OK || mfdk_pull_run(pull) != MFDK_OK ||
            mfdk_pull_commit(pull, &fate) != MFDK_OK)
            return MFDK_ERR_ARG;
    return mfdk_pull_next(pull, &info) != MFDK_OK ? MFDK_ERR_ARG : mfdk_pull_withhold(pull);
}

const mfdk_function fx_constant = {
    .struct_size = sizeof(mfdk_function),
    .describe = ct_describe,
    .reduce = reduce,
    .derive = derive,
    .process = ct_process,
    .constant = ct_constant,
};
