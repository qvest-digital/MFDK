/* The timecode generator as a process: mfdk_runtime_run takes the
 * command line, so --mfdk-describe prints the descriptor. */
#include <stdio.h>

#include "tcgen.h"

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
    st = mfdk_runtime_run(rt, &code);
    mfdk_runtime_destroy(rt);
    return st == MFDK_OK ? code : 1;
}
