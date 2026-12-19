/* C functions the Rust tests of the C ABI run through the offline
 * harness, beside tests/c/tcgen.c. */
#include <stddef.h>
#include <string.h>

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
static const char* const copy_affects[] = {"out"};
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
    return mfdk_d_command(d, &(mfdk_command_desc){
                                 .struct_size = sizeof(mfdk_command_desc), .type_id = 0,
                                 .name = "mark", .keys = copy_keys, .nkeys = 2,
                                 .affects = copy_affects, .naffects = 1,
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
