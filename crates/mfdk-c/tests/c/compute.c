/* Compute code in a shared library, which the check reads with the
 * binary that loads it. */
#include <math.h>

double compute(double x) { return sin(x); }
