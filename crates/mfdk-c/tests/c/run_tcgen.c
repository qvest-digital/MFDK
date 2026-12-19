/* The timecode generator as a process: mfdk_runtime_run takes the
 * command line, so --mfdk-describe prints the descriptor. Its soft-rt
 * pull domain runs this loop on the pull thread. */
#include <stdio.h>

#include "tcgen.h"

#ifndef TCGEN_HARD_RT
static mfdk_status loop(void* user, mfdk_pull* pull) {
    (void)user;
    mfdk_pull_info info = {.struct_size = sizeof info};
    mfdk_status st;
    while ((st = mfdk_pull_next(pull, &info)) == MFDK_OK) {
        if ((st = mfdk_pull_run(pull)) != MFDK_OK) break;
        if ((st = mfdk_pull_commit(pull, NULL)) != MFDK_OK) break;
    }
    /* A stop ends the loop cleanly; any other status is a fault. */
    return st == MFDK_STOPPED ? MFDK_OK : st;
}
#endif

int main(void) {
    mfdk_runtime_config config = {
        .struct_size = sizeof config,
        .abi_major = MFDK_ABI_MAJOR,
        .abi_minor = MFDK_ABI_MINOR,
        .function = &tcgen,
    };
    mfdk_runtime* rt = NULL;
    mfdk_status st = mfdk_runtime_create(&config, &rt);
    if (st != MFDK_OK) {
        fprintf(stderr, "create: %d\n", st);
        return 1;
    }
    int32_t code = 1;
#ifdef TCGEN_HARD_RT
    st = mfdk_runtime_run(rt, &code);
#else
    st = mfdk_runtime_run_pull(rt, loop, NULL, &code);
#endif
    mfdk_runtime_destroy(rt);
    return st == MFDK_OK ? code : 1;
}
