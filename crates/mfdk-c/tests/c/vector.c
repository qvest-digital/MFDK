/* Takes a vector sin from libmvec, as fast math makes a compiler do. The
 * check reads the import; the binary never runs. */
#if defined(__x86_64__)
#define VSIN _ZGVbN2v_sin
#elif defined(__aarch64__)
#define VSIN _ZGVnN2v_sin
#endif

extern double VSIN(double);

int main(void) {
    volatile double x = 1;
    return (int)VSIN(x);
}
