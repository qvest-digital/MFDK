#include "tcgen.h"

#include <stddef.h>
#include <string.h>

typedef struct {
    mfdk_rational grain_rate;
    bool drop_frame;
    int32_t tai_utc_s;
    int32_t utc_offset_s;
} tc_config;

typedef struct {
    uint32_t mode; /* 0 time of day, 1 free-run */
    uint64_t at;
    uint32_t tc_frames;
    uint32_t user_bits;
} tc_state;

typedef struct {
    tc_state s;
    tc_config c;
} tc_params;

typedef struct {
    uint32_t tc_frames;
} cmd_jam;

typedef struct {
    uint32_t bits;
} cmd_bits;

enum { JAM, TIME_OF_DAY, SET_USER_BITS };

#define FIELD(T, S, N) .struct_size = sizeof(mfdk_field), .type = (T), .name = #N, .offset = offsetof(S, N)

static const mfdk_rational rates[] = {{25, 1}, {30000, 1001}, {30, 1}, {50, 1}, {60000, 1001}, {60, 1}};

static const mfdk_field config_fields[] = {
    {FIELD(MFDK_T_RATIONAL, tc_config, grain_rate), .default_json = "\"50/1\"",
     .change = MFDK_CHANGE_BREAKING, .rates = rates, .nrates = 6,
     .doc = "Frame rate of the timecode grid."},
    {FIELD(MFDK_T_BOOL, tc_config, drop_frame), .default_json = "false",
     .change = MFDK_CHANGE_BREAKING, .doc = "Drop-frame labels (29.97 and 59.94 only)."},
    {FIELD(MFDK_T_I32, tc_config, tai_utc_s), .default_json = "37", .change = MFDK_CHANGE_KEY,
     .doc = "TAI minus UTC in seconds, for time-of-day mode."},
    {FIELD(MFDK_T_I32, tc_config, utc_offset_s), .default_json = "0", .change = MFDK_CHANGE_KEY,
     .doc = "Local offset from UTC in seconds, for time-of-day mode."},
};

static const mfdk_field state_fields[] = {
    {FIELD(MFDK_T_U32, tc_state, mode)},
    {FIELD(MFDK_T_IDX, tc_state, at)},
    {FIELD(MFDK_T_U32, tc_state, tc_frames)},
    {FIELD(MFDK_T_U32, tc_state, user_bits)},
};

static const mfdk_field jam_args[] = {{FIELD(MFDK_T_U32, cmd_jam, tc_frames)}};
static const mfdk_field bits_args[] = {{FIELD(MFDK_T_U32, cmd_bits, bits)}};
static const char* const tc_affects[] = {"timecode"};
static const char* const jam_keys[] = {"/mode", "/at", "/tc_frames"};
static const char* const tod_keys[] = {"/mode"};
static const char* const bits_keys[] = {"/user_bits"};

static mfdk_port TC;

#ifdef TCGEN_HARD_RT
#define TCGEN_EXEC MFDK_EXEC_HARD_RT
#else
#define TCGEN_EXEC MFDK_EXEC_SOFT_RT_PULL
#endif

static mfdk_status describe(void* user, mfdk_describer* d) {
    (void)user;
    static const mfdk_anc anc[] = {{0x60, 0x60}};
    mfdk_d_function(d, "tcgen", 2);
    mfdk_d_profile(d, &(mfdk_profile_desc){
                          .struct_size = sizeof(mfdk_profile_desc),
                          .modes = MFDK_MODE_SINGLETON | MFDK_MODE_LOCKSTEP | MFDK_MODE_TWO_PLUS_WITNESS,
                          .replicas_default = 3, .replicas_min = 3, .replicas_max = 7});
    mfdk_d_nmos(d, MFDK_NMOS_IS04 | MFDK_NMOS_IS05 | MFDK_NMOS_IS12);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "tc",
                                         .rate_param = "grain_rate", .exec = TCGEN_EXEC,
                                         .compute_us = 1000});
    mfdk_d_domain_ahead_ms(d, "tc", 40);
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc), .kind = MFDK_KIND_DATA,
                                      .name = "timecode", .domain = "tc", .format = "video/smpte291",
                                      .identity = MFDK_L3, .nmos = true, .anc = anc, .nanc = 1},
                  &TC);
    mfdk_d_parameters(d, config_fields, 4, sizeof(tc_config));
    mfdk_d_state(d, 1, state_fields, 4, sizeof(tc_state));
    mfdk_d_command(d, &(mfdk_command_desc){
                          .struct_size = sizeof(mfdk_command_desc), .type_id = JAM, .name = "jam",
                          .args = jam_args, .nargs = 1, .args_size = sizeof(cmd_jam),
                          .keys = jam_keys, .nkeys = 3, .affects = tc_affects, .naffects = 1,
                          .doc = "Free-run from `tc_frames`, frames since midnight, at the apply\npoint."});
    mfdk_d_command(d, &(mfdk_command_desc){
                          .struct_size = sizeof(mfdk_command_desc), .type_id = TIME_OF_DAY,
                          .name = "time_of_day", .keys = tod_keys, .nkeys = 1,
                          .affects = tc_affects, .naffects = 1, .doc = "Follow the time of day."});
    return mfdk_d_command(d, &(mfdk_command_desc){
                                 .struct_size = sizeof(mfdk_command_desc), .type_id = SET_USER_BITS,
                                 .name = "set_user_bits", .args = bits_args, .nargs = 1,
                                 .args_size = sizeof(cmd_bits), .keys = bits_keys, .nkeys = 1,
                                 .affects = tc_affects, .naffects = 1,
                                 .doc = "Set the user bits of every label."});
}

/* The frame numbers of a second, and how many of them each minute but
 * every tenth skips. */
static void numbering(const tc_config* c, int64_t* fps, int64_t* drop) {
    int64_t n = c->grain_rate.numerator;
    int64_t d = c->grain_rate.denominator > 1 ? c->grain_rate.denominator : 1;
    *fps = (n + d - 1) / d;
    *drop = c->drop_frame && d == 1001 ? *fps / 15 : 0;
}

/* The labels from 00:00:00:00 to 23:59:59 and its last frame number. */
static int64_t frames_per_day(const tc_config* c) {
    int64_t fps, drop;
    numbering(c, &fps, &drop);
    return 86400 * fps - (1440 - 144) * drop;
}

static mfdk_fn_result reduce(void* user, void* state, const mfdk_apply_ctx* ctx, uint32_t type,
                             const void* cmd, mfdk_buf* reason) {
    (void)user;
    tc_state* s = state;
    switch (type) {
    case JAM: {
        const cmd_jam* j = cmd;
        if ((int64_t)j->tc_frames >= frames_per_day(mfdk_apply_config(ctx))) {
            mfdk_buf_set(reason, "tc_out_of_range", 15);
            return MFDK_FN_REJECT;
        }
        uint64_t at;
        if (mfdk_apply_index(ctx, "tc", &at) != MFDK_OK) return MFDK_FN_FAULT;
        s->mode = 1;
        s->at = at;
        s->tc_frames = j->tc_frames;
        return MFDK_FN_OK;
    }
    case TIME_OF_DAY:
        s->mode = 0;
        return MFDK_FN_OK;
    case SET_USER_BITS:
        s->user_bits = ((const cmd_bits*)cmd)->bits;
        return MFDK_FN_OK;
    }
    return MFDK_FN_FAULT;
}

static mfdk_status derive(void* user, const void* state, const void* config, void* params) {
    (void)user;
    tc_params* p = params;
    p->s = *(const tc_state*)state;
    p->c = *(const tc_config*)config;
    return MFDK_OK;
}

/* The label of grain index as the number of its HH:MM:SS:FF, counted from
 * the jam in free-run, else from local midnight, above 30 from its first
 * pair of grains, as the Rust function computes it. */
static uint32_t label(const tc_params* p, uint64_t index) {
    int64_t fps, drop;
    numbering(&p->c, &fps, &drop);
    int64_t per_day = frames_per_day(&p->c);
    __int128 frames;
    if (p->s.mode == 1) {
        frames = (__int128)p->s.tc_frames + (__int128)index - (__int128)p->s.at;
    } else {
        __int128 n = p->c.grain_rate.numerator;
        __int128 d = p->c.grain_rate.denominator > 1 ? p->c.grain_rate.denominator : 1;
        __int128 shift = (__int128)p->c.tai_utc_s - p->c.utc_offset_s;
        int64_t unit = fps > 30 ? 2 : 1, second = (int64_t)(index % (uint64_t)unit);
        __int128 r = (((__int128)index - second) * d - shift * n) % (86400 * n);
        if (r < 0) r += 86400 * n;
        frames = r / (unit * d) * unit + second;
    }
    frames %= per_day;
    if (frames < 0) frames += per_day;
    int64_t f = (int64_t)frames, ten = 600 * fps - 9 * drop;
    return (uint32_t)(f + drop * (9 * (f / ten) + (f % ten - drop) / (60 * fps - drop)));
}

static mfdk_outcome process(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)user;
    const tc_params* p = params;
    mfdk_tick_info info = {.struct_size = sizeof info};
    mfdk_slot out = {.struct_size = sizeof out};
    if (mfdk_tick_get_info(t, &info) != MFDK_OK || mfdk_tick_output(t, TC, &out) != MFDK_OK || out.len < 8)
        return MFDK_SUSPECT;
    uint32_t tc = label(p, info.index);
    uint32_t bits = p->s.user_bits;
    for (int i = 0; i < 4; i++) {
        out.data[i] = (uint8_t)(tc >> (8 * i));
        out.data[4 + i] = (uint8_t)(bits >> (8 * i));
    }
    return MFDK_WRITE;
}

const mfdk_function tcgen = {
    .struct_size = sizeof(mfdk_function),
    .params_size = sizeof(tc_params),
    .describe = describe,
    .reduce = reduce,
    .derive = derive,
    .process = process,
};
