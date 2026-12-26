/* The timecode generator under the C harness: a jam at index 100 labels
 * index 105 with the jammed frame count plus five, and the user bits set
 * at index 40 hold. */
#include <stdio.h>
#include <string.h>

#include <mfdk_harness.h>

#include "tcgen.h"

static uint32_t u32_at(const uint8_t* p) {
    return (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24;
}

/* Prints what failed and the reason in error. */
static int fail(const char* what, mfdk_buf* error) {
    size_t len = 0;
    const uint8_t* reason = mfdk_buf_data(error, &len);
    fprintf(stderr, "%s: %.*s\n", what, (int)len, (const char*)reason);
    return 1;
}

int main(void) {
    mfdk_buf* error = mfdk_buf_new();
    mfdk_harness* h = NULL;
    /* Another ABI is refused, as mfdk_runtime_create refuses it. */
    if (mfdk_harness_new(MFDK_ABI_MAJOR + 1, 0, &tcgen, NULL, error, &h) != MFDK_ERR_ABI ||
        mfdk_harness_new(MFDK_ABI_MAJOR, MFDK_ABI_MINOR + 1, &tcgen, NULL, error, &h) != MFDK_ERR_ABI)
        return fail("abi", error);
    if (mfdk_harness_new(MFDK_ABI_MAJOR, 11, &tcgen, NULL, error, &h) != MFDK_ERR_ABI)
        return fail("minor 11", error);
    size_t len = 0;
    const char* why = (const char*)mfdk_buf_data(error, &len);
    if (len < 27 || memcmp(why + len - 27, "rebuild against this mfdk.h", 27) != 0)
        return fail("minor 11's reason", error);
    if (mfdk_harness_new(MFDK_ABI_MAJOR, MFDK_ABI_MINOR, &tcgen,
                         "{\"grain_rate\":{\"numerator\":25,\"denominator\":1}}", error, &h) != MFDK_OK)
        return fail("new", error);
    if (mfdk_harness_command_at(h, 40, "set_user_bits", "{\"bits\":165}", error) != MFDK_OK)
        return fail("set_user_bits", error);
    if (mfdk_harness_command_at(h, 100, "jam", "{\"tc_frames\":180000}", error) != MFDK_OK)
        return fail("jam", error);
    if (mfdk_harness_command_at(h, 1, "nope", NULL, error) != MFDK_ERR_ARG) return fail("nope", error);
    len = 0;
    const uint8_t* reason = mfdk_buf_data(error, &len);
    if (len != 15 || memcmp(reason, "no command nope", 15) != 0) return fail("nope's reason", error);

    mfdk_harness_result* run = NULL;
    if (mfdk_harness_run(h, 0, 110, error, &run) != MFDK_OK) return fail("run", error);
    mfdk_outcome outcome;
    mfdk_view view = {.struct_size = sizeof view};
    int bad = mfdk_harness_outcome(run, 105, &outcome) != MFDK_OK || outcome != MFDK_WRITE ||
              mfdk_harness_data(run, 0, 105, &view) != MFDK_OK || view.len < 8 ||
              u32_at(view.data) != 180005 || u32_at(view.data + 4) != 165 ||
              mfdk_harness_outcome(run, 200, &outcome) != MFDK_MISSING;
    mfdk_harness_result_free(run);
    mfdk_harness_free(h);
    mfdk_buf_free(error);
    return bad;
}
