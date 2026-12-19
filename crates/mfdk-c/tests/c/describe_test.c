/* The C timecode generator's descriptor is the Rust one's, byte for
 * byte: the file examples/timecode commits. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "tcgen.h"

int main(int argc, char** argv) {
    if (argc != 2) return 2;
    FILE* f = fopen(argv[1], "rb");
    if (!f) return 2;
    static char want[1 << 16];
    size_t n = fread(want, 1, sizeof want, f);
    fclose(f);
    mfdk_buf* buf = mfdk_buf_new();
    mfdk_status st = mfdk_describe_json(&tcgen, buf);
    size_t len = 0;
    const uint8_t* got = mfdk_buf_data(buf, &len);
    if (st != MFDK_OK) {
        fprintf(stderr, "describe: %d: %.*s\n", st, (int)len, (const char*)got);
        return 1;
    }
    if (len != n || memcmp(got, want, n) != 0) {
        fprintf(stderr, "differs:\n%.*s\n", (int)len, (const char*)got);
        return 1;
    }
    mfdk_buf_free(buf);
    return 0;
}
