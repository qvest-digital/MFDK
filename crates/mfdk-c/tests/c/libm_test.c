/* A C function's sin, pow and the others are the pinned libm's: the bits
 * of the libm crate's results, the same on every arch. */
#define _GNU_SOURCE
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static uint64_t bits(double x) {
    uint64_t b;
    memcpy(&b, &x, sizeof b);
    return b;
}

int main(int argc, char** argv) {
    (void)argv;
    /* From the command line, so the compiler cannot fold the calls. */
    double x = 2.5 + (argc - 1);
    double s, c;
    sincos(x, &s, &c);
    /* The libm crate's results; crates/mfdk-libm checks the same bits. */
    uint64_t want[] = {0x3fe326af0dcfcab0, 0xbfe9a2f7ef858b7d, 0x3ff50fe6c94a6e58, 0x3fe326af0dcfcab0};
    uint64_t got[] = {bits(sin(x)), bits(cos(x)), bits(pow(x, 0.3)), bits(s)};
    for (int i = 0; i < 4; i++) {
        if (got[i] != want[i]) {
            printf("%d: %016llx, want %016llx\n", i, (unsigned long long)got[i], (unsigned long long)want[i]);
            return 1;
        }
    }
    return 0;
}
