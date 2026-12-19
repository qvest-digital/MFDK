/* A SIGPIPE action the program set before mfdk_runtime_create is its
 * own: create ignores SIGPIPE only while its action is the default. */
#include <signal.h>
#include <stdio.h>

#include "tcgen.h"

static void on_pipe(int signal) { (void)signal; }

int main(void) {
    struct sigaction set = {.sa_handler = on_pipe};
    sigemptyset(&set.sa_mask);
    if (sigaction(SIGPIPE, &set, NULL) != 0) return 2;
    mfdk_runtime_config config = {
        .struct_size = sizeof config,
        .abi_major = MFDK_ABI_MAJOR,
        .abi_minor = MFDK_ABI_MINOR,
        .function = &tcgen,
    };
    mfdk_runtime* rt = NULL;
    if (mfdk_runtime_create(&config, &rt) != MFDK_OK) {
        fprintf(stderr, "mfdk_runtime_create failed\n");
        return 1;
    }
    struct sigaction got;
    int kept = sigaction(SIGPIPE, NULL, &got) == 0 && got.sa_handler == on_pipe;
    if (!kept) fprintf(stderr, "the program's SIGPIPE action was replaced\n");
    mfdk_runtime_destroy(rt);
    return !kept;
}
