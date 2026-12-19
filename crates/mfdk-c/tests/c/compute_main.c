/* Loads a shared library of compute code. */
double compute(double x);

int main(void) {
    volatile double x = 2.5;
    return compute(x) > 1;
}
