/* A process that allocates: MFDK_NONBLOCKING makes clang refuse it. */
#include <stdlib.h>

#include <mfdk.h>

static mfdk_outcome process(void* user, mfdk_tick* t, const void* params) MFDK_NONBLOCKING {
    (void)user, (void)t, (void)params;
    free(malloc(1));
    return MFDK_WRITE;
}

const mfdk_function blocking = {.struct_size = sizeof(mfdk_function), .process = process};
