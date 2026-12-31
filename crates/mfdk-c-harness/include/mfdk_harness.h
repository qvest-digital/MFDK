/*
 * mfdk_harness.h: the offline harness for a C function, in the static
 * library libmfdk_harness.a, which also holds the whole of mfdk.h and the
 * pinned libm. A test runs the function's ticks on the offline index
 * math, with commands at chosen indices, and reads what each tick wrote.
 *
 * One harness or runtime exists per process. Calls are [main].
 */
#ifndef MFDK_HARNESS_H
#define MFDK_HARNESS_H

#include <mfdk.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct mfdk_harness mfdk_harness;
typedef struct mfdk_harness_result mfdk_harness_result;

/* A harness over fn, with the parameters config_json gives and the
 * defaults for the rest; NULL for all defaults. abi_major and abi_minor
 * are MFDK_ABI_MAJOR and MFDK_ABI_MINOR: MFDK_ERR_ABI for another major
 * or a minor mfdk_runtime_create refuses. On an error, the reason is
 * in error unless it is NULL. */
mfdk_status mfdk_harness_new(uint32_t abi_major, uint32_t abi_minor, const mfdk_function* fn,
                             const char* config_json, mfdk_buf* error, mfdk_harness** out);
void mfdk_harness_free(mfdk_harness* h);

/* Feeds input with index-stamp@1, by its kind, k the tick's index:
 * - a data grain holds k as little-endian uint64_t, repeated;
 * - an event grain holds one event, k as eight little-endian bytes;
 * - every 10-bit value on line l of a v210 grain is (k + l) % 1024;
 * - sample n of audio channel c, n counted as the index is, is the float
 *   (n * (c + 1) % 65536) / 65536 - 0.5. */
mfdk_status mfdk_harness_input(mfdk_harness* h, mfdk_port input);

/* Applies the command name with the arguments args_json at index, or, where
 * that lies inside a block, at the start of the next tick. */
mfdk_status mfdk_harness_command_at(mfdk_harness* h, uint64_t index, const char* name,
                                    const char* args_json, mfdk_buf* error);

/* Runs the ticks from start to end, end excluded, and keeps what each
 * wrote in out. */
mfdk_status mfdk_harness_run(const mfdk_harness* h, uint64_t start, uint64_t end, mfdk_buf* error,
                             mfdk_harness_result** out);
void mfdk_harness_result_free(mfdk_harness_result* r);

/* The outcome of the tick starting at index; MFDK_MISSING without one. */
mfdk_status mfdk_harness_outcome(const mfdk_harness_result* r, uint64_t index, mfdk_outcome* out);

/* The bytes output held after the tick at index, up to its maxBytes;
 * MFDK_MISSING where process did not write it. They live as long as r. */
mfdk_status mfdk_harness_data(const mfdk_harness_result* r, mfdk_port output, uint64_t index,
                              mfdk_view* out);

#ifdef __cplusplus
}
#endif

#endif
