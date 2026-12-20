/* A pull process that waits, as one waiting for a device does: set as
 * process_pull, which MFDK_NONBLOCKING does not mark, it compiles. */
#include <time.h>

#include <mfdk.h>

static mfdk_outcome waiting(void* user, mfdk_tick* t, const void* params) {
    (void)user, (void)t, (void)params;
    nanosleep(&(struct timespec){.tv_nsec = 1000000}, NULL);
    return MFDK_WRITE;
}

const mfdk_function waits = {.struct_size = sizeof(mfdk_function), .process_pull = waiting};
