#include <stdarg.h>
#include <stdint.h>
#include <string.h>
typedef struct { const char *name; int64_t n; } Named;
int64_t named_len(Named s) { return (int64_t)strlen(s.name) * 100 + s.n; }
typedef struct { int64_t x, y; } Pair;
typedef struct { double a, b, c; } Vec3;
typedef struct { int64_t a, b, c; } Big;
int64_t pair_late(int64_t a1, int64_t a2, int64_t a3, int64_t a4, int64_t a5, int64_t a6, int64_t a7, Pair p, int64_t z) {
return a1 + a2 + a3 + a4 + a5 + a6 + a7 + p.x * 100 + p.y * 1000 + z * 10000; }
double vec_late(double d1, double d2, double d3, double d4, double d5, double d6, double d7, Vec3 v, double w) {
return d1 + d2 + d3 + d4 + d5 + d6 + d7 + v.a * 100 + v.b * 1000 + v.c * 10000 + w * 100000; }
Big big_late(int64_t a1, int64_t a2, int64_t a3, int64_t a4, int64_t a5, int64_t a6, int64_t a7, int64_t a8, Pair p) {
Big b = { a1 + a8, p.x, p.y }; return b; }
int64_t i32_late(int32_t a1, int32_t a2, int32_t a3, int32_t a4, int32_t a5, int32_t a6, int32_t a7, int32_t a8, int32_t a9, int8_t a10, int32_t a11) {
return a1 + a2 + a3 + a4 + a5 + a6 + a7 + a8 + a9 * 100 + a10 * 1000 + (int64_t)a11 * 10000; }
double va_all(int64_t a, int64_t b, int64_t c, int64_t d, int64_t e, ...) {
va_list ap; va_start(ap, e); double t = a + b + c + d + e + va_arg(ap, int64_t);
for (int i = 0; i < 9; i++) t += va_arg(ap, double) * (i + 2);
t += va_arg(ap, int64_t) * 1000; t += va_arg(ap, int64_t) * 10000; va_end(ap); return t; }
int64_t va_sum(int64_t n, ...) {
va_list ap; va_start(ap, n); int64_t t = 0; for (int64_t i = 0; i < n; i++) t += va_arg(ap, int64_t) * (i % 2 ? -1 : 1); va_end(ap); return t; }
