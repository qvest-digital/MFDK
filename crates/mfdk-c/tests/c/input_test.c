/* What mfdk_harness_input feeds a data, video, audio and event input, read
 * by the rules mfdk_harness.h gives. */
#include <stddef.h>
#include <stdio.h>
#include <string.h>

#include <mfdk_harness.h>

enum { LINES = 4, CHANNELS = 2, BLOCK = 480 };

static mfdk_kind kind;
static mfdk_port IN, OUT;

static mfdk_status describe(void* user, mfdk_describer* d) {
    (void)user;
    bool audio = kind == MFDK_KIND_AUDIO, video = kind == MFDK_KIND_VIDEO;
    static const char* format[1];
    format[0] = audio ? "audio/float32" : video ? "video/v210" : "video/smpte291";
    mfdk_d_function(d, "stamped", 1);
    mfdk_d_domain(d, &(mfdk_domain_desc){.struct_size = sizeof(mfdk_domain_desc), .name = "d",
                                         .rate = {audio ? 48000 : 50, 1}, .block = audio ? BLOCK : 1,
                                         .exec = MFDK_EXEC_SOFT_RT_PULL, .compute_us = 1000});
    mfdk_d_input(d,
                 &(mfdk_input_desc){.struct_size = sizeof(mfdk_input_desc), .kind = kind, .name = "in",
                                    .formats = format, .nformats = 1, .fill = MFDK_FILL_NONE,
                                    .max_width = video ? 48 : 0, .max_height = video ? LINES : 0,
                                    .channels = audio ? CHANNELS : 0},
                 &IN);
    mfdk_d_output(d,
                  &(mfdk_output_desc){.struct_size = sizeof(mfdk_output_desc),
                                      .kind = audio ? MFDK_KIND_AUDIO : MFDK_KIND_DATA, .name = "out",
                                      .domain = "d", .format = audio ? "audio/float32" : "video/smpte291",
                                      .channels = audio ? 1 : 0},
                  &OUT);
    return mfdk_d_state(d, 1, NULL, 0, 0);
}

static mfdk_fn_result reduce(void* user, void* state, const mfdk_apply_ctx* ctx, uint32_t type,
                             const void* cmd, mfdk_buf* reason) {
    (void)user, (void)state, (void)ctx, (void)type, (void)cmd, (void)reason;
    return MFDK_FN_FAULT;
}

static mfdk_status derive(void* user, const void* state, const void* config, void* params) {
    (void)user, (void)state, (void)config, (void)params;
    return MFDK_OK;
}

static uint64_t le(const uint8_t* p, int bytes) {
    uint64_t v = 0;
    while (bytes--) v = v << 8 | p[bytes];
    return v;
}

static bool holds(mfdk_tick* t, uint64_t k) {
    mfdk_view v = {.struct_size = sizeof v};
    if (kind == MFDK_KIND_EVENT) {
        uint32_t count = 0;
        return mfdk_tick_input_events(t, IN, &count) == MFDK_OK && count == 1 &&
               mfdk_tick_input_event(t, IN, 0, &v) == MFDK_OK && v.len == 8 && le(v.data, 8) == k;
    }
    if (kind == MFDK_KIND_AUDIO) {
        for (uint32_t c = 0; c < CHANNELS; c++) {
            mfdk_samples s = {.struct_size = sizeof s};
            if (mfdk_tick_input_samples(t, IN, c, &s) != MFDK_OK || s.len0 != BLOCK * sizeof(float)) return false;
            for (uint64_t i = 0; i < BLOCK; i++) {
                float sample;
                memcpy(&sample, s.data0 + i * sizeof sample, sizeof sample);
                if (sample != (float)((k + i) * (c + 1) % 65536) / 65536 - 0.5f) return false;
            }
        }
        return true;
    }
    if (mfdk_tick_input(t, IN, &v) != MFDK_OK || v.len == 0) return false;
    bool video = kind == MFDK_KIND_VIDEO;
    if (v.width != (video ? 48 : 0) || v.height != (video ? LINES : 0)) return false;
    /* A view and a slot of the header before width: nothing past their
     * struct_size is written. */
    mfdk_view view;
    mfdk_slot slot;
    memset(&view, 0xa5, sizeof view);
    memset(&slot, 0xa5, sizeof slot);
    view.struct_size = offsetof(mfdk_view, width);
    slot.struct_size = offsetof(mfdk_slot, width);
    if (mfdk_tick_input(t, IN, &view) != MFDK_OK || view.data != v.data || view.len != v.len ||
        mfdk_tick_output(t, OUT, &slot) != MFDK_OK || slot.len == 0)
        return false;
    uint32_t kept[] = {view.width, view.height, slot.width, slot.height};
    for (int i = 0; i < 4; i++)
        if (kept[i] != 0xa5a5a5a5) return false;
    if (kind == MFDK_KIND_DATA) {
        for (size_t i = 0; i + 8 <= v.len; i += 8)
            if (le(v.data + i, 8) != k) return false;
        return true;
    }
    size_t stride = v.len / LINES;
    for (size_t i = 0; i + 4 <= v.len; i += 4) {
        uint64_t word = le(v.data + i, 4), want = (k + i / stride) % 1024;
        for (int s = 0; s < 30; s += 10)
            if ((word >> s & 1023) != want) return false;
    }
    return true;
}

static mfdk_outcome process(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)user, (void)params;
    mfdk_tick_info info = {.struct_size = sizeof info};
    if (mfdk_tick_get_info(t, &info) != MFDK_OK || !holds(t, info.index)) return MFDK_INVALID;
    return MFDK_WRITE;
}

static const mfdk_function stamped = {
    .struct_size = sizeof(mfdk_function),
    .params_size = 1,
    .describe = describe,
    .reduce = reduce,
    .derive = derive,
    .process = process,
};

int main(int argc, char** argv) {
    static const char* const kinds[] = {"", "video", "data", "audio", "event"};
    for (mfdk_kind k = MFDK_KIND_VIDEO; argc == 2 && k <= MFDK_KIND_EVENT; k++)
        if (strcmp(argv[1], kinds[k]) == 0) kind = k;
    if (kind == 0) return 2;
    mfdk_buf* error = mfdk_buf_new();
    mfdk_harness* h = NULL;
    mfdk_harness_result* run = NULL;
    /* Past where a v210 value and a sample wrap. */
    uint64_t block = kind == MFDK_KIND_AUDIO ? BLOCK : 1, end = 1100 * block;
    if (mfdk_harness_new(MFDK_ABI_MAJOR, MFDK_ABI_MINOR, &stamped, NULL, error, &h) != MFDK_OK ||
        mfdk_harness_input(h, IN) != MFDK_OK || mfdk_harness_run(h, 0, end, error, &run) != MFDK_OK) {
        size_t len = 0;
        const char* reason = (const char*)mfdk_buf_data(error, &len);
        fprintf(stderr, "%s: %.*s\n", argv[1], (int)len, reason);
        return 1;
    }
    int bad = 0;
    for (uint64_t at = 0; at < end && !bad; at += block) {
        mfdk_outcome outcome;
        bad = mfdk_harness_outcome(run, at, &outcome) != MFDK_OK || outcome != MFDK_WRITE;
        if (bad) fprintf(stderr, "%s: tick %llu reads otherwise\n", argv[1], (unsigned long long)at);
    }
    mfdk_harness_result_free(run);
    mfdk_harness_free(h);
    mfdk_buf_free(error);
    return bad;
}
