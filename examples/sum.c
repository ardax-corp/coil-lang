// sum.c — a minimal C library exposed to userland via the
// FFI mechanism. Defines a single `sum` function that adds
// two integers. Compiled to a shared library and loaded by
// the runtime at startup via `dlopen` + `dlsym`.
//
// Build:
//   cc -shared -fPIC -o libsum.so sum.c
// then put `libsum.so` somewhere the dynamic linker can find
// (e.g. the current directory) so `dlopen("sum")` resolves
// to it.

/// `int sum(int a, int b)` — return the sum of two integers.
///
/// Symbol name: `sum` (the function's identifier as it
/// appears in userland). The coil FFI declaration
/// matches by name:
///
/// ```0s
/// extern "sum" {
///     fn sum(int a, int b) -> int;
/// }
/// ```
///
/// The runtime's `dlopen("sum")` call looks for `libsum.so` on
/// the system library search path (or the current
/// directory). The `dlsym("sum")` call resolves the symbol
/// in that library. The runtime then wraps the resolved function
/// pointer in a `LibraryFn` and sends the calls
/// that name `sum` to it.
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int64_t sum(int64_t a, int64_t b) {
    return a + b;
}

/// Sum `n` elements from a C int array (for `[int]` → Ptr FFI tests).
int64_t sum_array(const int64_t *arr, int64_t n) {
    int64_t total = 0;
    for (int64_t i = 0; i < n; i++) {
        total += arr[i];
    }
    return total;
}

typedef int64_t (*int64_fn_int64)(int64_t);

/// Invoke a C callback (for FFIType::Callback tests).
int64_t apply_cb(int64_fn_int64 cb, int64_t x) {
    return cb(x);
}

/// Sum `n` bytes from a read-only buffer (for `ffi::types::ConstBytes` tests).
int64_t sum_bytes(const uint8_t *buf, int64_t n) {
    int64_t total = 0;
    for (int64_t i = 0; i < n; i++) {
        total += buf[i];
    }
    return total;
}

/// Run `cb(n)`, then sum the bytes: the callback runs (and may collect)
/// while C still holds `buf`.
int64_t sum_bytes_after_cb(const uint8_t *buf, int64_t n, int64_fn_int64 cb) {
    cb(n);
    return sum_bytes(buf, n);
}

/// Copy `n` bytes from `src` into `dst`, front to back (for `Bytes` tests;
/// `dst` and `src` may be the same buffer).
void copy_bytes(uint8_t *dst, const uint8_t *src, int64_t n) {
    for (int64_t i = 0; i < n; i++) {
        dst[i] = src[i];
    }
}

/// Write `v` into `n` bytes of `buf` (for `Bytes` tests).
void fill_bytes(uint8_t *buf, int64_t n, int64_t v) {
    for (int64_t i = 0; i < n; i++) {
        buf[i] = (uint8_t)v;
    }
}

/// Multiply `n` int64s of `xs` by `k` in place (for `Vec<int>` write-back tests).
void scale_ints(int64_t *xs, int64_t n, int64_t k) {
    for (int64_t i = 0; i < n; i++) {
        xs[i] *= k;
    }
}

typedef struct {
    int32_t x;
    int32_t y;
} Point;

/// Return a small C struct by value (for FFI struct-return tests).
Point make_point(int32_t x, int32_t y) {
    Point p;
    p.x = x;
    p.y = y;
    return p;
}

static int64_t doubler(int64_t x) {
    return x * 2;
}

/// Return a C function pointer (opaque Ptr / Callback to coil).
int64_fn_int64 get_doubler(void) {
    return &doubler;
}

static int64_t noted = 0;

/// Add `a + b` to a running total; returns nothing (for void `extern`
/// tests: each call must leave the runtime's stack as it found it).
void sum_note(void *tag, int64_t a, int64_t b) {
    (void)tag;
    noted += a + b;
}

/// Clear the running total.
void sum_reset(void) {
    noted = 0;
}

/// The running total.
int64_t sum_noted(void) {
    return noted;
}

/// C varargs: sum `n` trailing `int64_t` arguments (for extern `...` tests).
int64_t sum_n(int64_t n, ...) {
    va_list args;
    va_start(args, n);
    int64_t total = 0;
    for (int64_t i = 0; i < n; i++) {
        total += va_arg(args, int64_t);
    }
    va_end(args);
    return total;
}

/// Floating and bool scalars (direct extern call tests).
double scale(double x, int64_t k) {
    return x * (double)k;
}

_Bool is_even(int64_t x) {
    return (x & 1) == 0;
}

int64_t pick(_Bool b, int64_t x, int64_t y) {
    return b ? x : y;
}

/// Strings (direct extern call tests): a length, the argument back, and a
/// constant.
int64_t str_len(const char *s) {
    int64_t n = 0;
    while (s[n]) {
        n++;
    }
    return n;
}

const char *echo(const char *s) {
    return s;
}

const char *greeting(void) {
    return "hello from C";
}

const char *no_string(void) {
    return 0;
}

/// Structs by value (direct extern call tests): two doubles, an int and
/// a double, three ints (passed in memory), and a nested struct.
typedef struct {
    double x;
    double y;
} Vec2;

Vec2 vec2_add(Vec2 a, Vec2 b) {
    Vec2 r = {a.x + b.x, a.y + b.y};
    return r;
}

typedef struct {
    int64_t id;
    double w;
} Tagged;

Tagged tagged_scale(Tagged t, int64_t k) {
    Tagged r = {t.id + 1, t.w * (double)k};
    return r;
}

typedef struct {
    int64_t a;
    int64_t b;
    int64_t c;
} Triple;

Triple triple_rot(Triple t) {
    Triple r = {t.b, t.c, t.a};
    return r;
}

int64_t triple_sum(int64_t k, Triple t) {
    return k * (t.a + t.b + t.c);
}

Point point_swap(Point p) {
    Point r = {p.y, p.x};
    return r;
}

typedef struct {
    Point at;
    _Bool on;
} Flag;

Flag flag_flip(Flag f) {
    Flag r = {{f.at.x + 1, f.at.y + 1}, !f.on};
    return r;
}

/* An array of structs (#3271): C gets a packed `Flag[n]`. */
int64_t flags_sum(const Flag *f, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) {
        s += f[i].at.x * 100 + f[i].at.y * 10 + f[i].on;
    }
    return s;
}

/* Changes every element but `skip`, which the caller sees after the call. */
void flags_flip(Flag *f, int64_t n, int64_t skip) {
    for (int64_t i = 0; i < n; i++) {
        if (i != skip) {
            f[i].at.x += 1;
            f[i].on = !f[i].on;
        }
    }
}

/* A struct by pointer (#3272): C fills `*f`, which goes back into the record. */
void flag_fill(Flag *f, int64_t x) {
    f->at.x = (int32_t)x;
    f->at.y = (int32_t)x + 1;
    f->on = 1;
}

/* A `const Flag *`: C only reads it. */
int64_t flag_code_at(const Flag *f) {
    return f->at.x * 100 + f->at.y * 10 + f->on;
}

Vec2 vec2_make(double x, double y) {
    Vec2 r = {x, y};
    return r;
}

Tagged tagged_make(int64_t id, double w) {
    Tagged r = {id, w};
    return r;
}

Triple triple_make(int64_t a, int64_t b, int64_t c) {
    Triple r = {a, b, c};
    return r;
}

Point point_make(int64_t x, int64_t y) {
    Point r = {(int32_t)x, (int32_t)y};
    return r;
}

Flag flag_make(int64_t x, int64_t y, _Bool on) {
    Flag r = {{(int32_t)x, (int32_t)y}, on};
    return r;
}

/// One number of each struct's fields, to check them from coil.
double vec2_code(Vec2 v) {
    return v.x * 100.0 + v.y;
}

double tagged_code(Tagged t) {
    return (double)t.id * 100.0 + t.w;
}

int64_t triple_code(Triple t) {
    return t.a * 100 + t.b * 10 + t.c;
}

int64_t point_code(Point p) {
    return p.x * 10 + p.y;
}

int64_t flag_code(Flag f) {
    return f.at.x * 100 + f.at.y * 10 + f.on;
}

/// Seven `int64_t`s, then a struct: the struct finds no registers left and
/// goes on the stack (x86-64), after the seventh.
int64_t late_vec2(int64_t a, int64_t b, int64_t c, int64_t d, int64_t e, int64_t f, int64_t g, Tagged t) {
    return a + b + c + d + e + f + g + t.id;
}

/// C varargs of each kind, named in order by `kinds`: 'i' an `int64_t`, 'd'
/// a `double`, 'b' a promoted `_Bool`, 's' a string (its length). Each
/// counts times its position, so an argument read from the wrong place
/// shows.
double va_mix(const char *kinds, ...) {
    va_list args;
    va_start(args, kinds);
    double total = 0;
    int k = 1;
    for (const char *p = kinds; *p; p++, k++) {
        switch (*p) {
        case 'i': total += k * (double)va_arg(args, int64_t); break;
        case 'd': total += k * va_arg(args, double); break;
        case 'b': total += k * (double)va_arg(args, int); break;
        case 's': total += k * (double)strlen(va_arg(args, const char *)); break;
        }
    }
    va_end(args);
    return total;
}

/// A declared `double` and count, then that many `double`s, scaled.
double va_scaled(double k, int64_t n, ...) {
    va_list args;
    va_start(args, n);
    double total = 0;
    for (int64_t i = 0; i < n; i++) {
        total += va_arg(args, double);
    }
    va_end(args);
    return total * k;
}

/// Callbacks of each kind: C calls the coil function it is given.
double apply_fcb(double (*cb)(double, int64_t), double x, int64_t k) {
    return cb(x, k);
}

int64_t count_if(_Bool (*pred)(int64_t), int64_t n) {
    int64_t count = 0;
    for (int64_t i = 0; i < n; i++) {
        if (pred(i)) {
            count++;
        }
    }
    return count;
}

int64_t name_len(int64_t (*cb)(const char *)) {
    return cb("callback");
}

int64_t call0(int64_t (*cb)(void)) {
    return cb() + 1;
}

void each_up_to(void (*cb)(int64_t), int64_t n) {
    for (int64_t i = 1; i <= n; i++) {
        cb(i);
    }
}

/// Sized integers (#2886): narrowed on the way in, widened on the way out.
int32_t trunc32(int64_t x) {
    return (int32_t)x;
}

int64_t widen32(int32_t x) {
    return x;
}

uint8_t low_byte(int64_t x) {
    return (uint8_t)x;
}

int64_t widen_u16(uint16_t x) {
    return x;
}

int64_t sized_mix(int8_t a, uint32_t b, int16_t c) {
    return (int64_t)a * 1000000 + (int64_t)b + (int64_t)c;
}

/// 32-bit floats (#2997): a coil `float` narrowed to C `float` on the way
/// in and widened back on the way out, alone and as struct fields.
float half32(float x) {
    return x * 0.5f;
}

double widen_f32(float x) {
    return x;
}

typedef struct {
    float x;
    float y;
} V2f;

typedef struct {
    float x;
    float y;
    float z;
} V3f;

typedef struct {
    float r;
    int32_t n;
} Scaled;

float v2f_sum(V2f v) {
    return v.x + v.y;
}

V2f v2f_scale(V2f v, float k) {
    V2f r = {v.x * k, v.y * k};
    return r;
}

V3f v3f_add(V3f a, V3f b) {
    V3f r = {a.x + b.x, a.y + b.y, a.z + b.z};
    return r;
}

float scaled_value(Scaled s) {
    return s.r * (float)s.n;
}

/* Structs with fixed-size array fields: a 4x4 matrix passed in memory, a
 * byte array beside an int in one register, a float pair in registers. */
typedef struct {
    float m[16];
} Mat4;

typedef struct {
    uint8_t c[4];
    int32_t id;
} Rgba;

typedef struct {
    float xy[2];
} P2;

Mat4 mat4_scale(Mat4 a, float k) {
    for (int i = 0; i < 16; i++) a.m[i] *= k;
    return a;
}

float mat4_trace(Mat4 a) {
    return a.m[0] + a.m[5] + a.m[10] + a.m[15];
}

Rgba rgba_bump(Rgba p) {
    for (int i = 0; i < 4; i++) p.c[i] += 1;
    p.id *= 2;
    return p;
}

P2 p2_swap(P2 p) {
    P2 r = {{p.xy[1], p.xy[0]}};
    return r;
}

/* Scale `n` doubles in place (a Vec<float> lent as double*). */
void scale_doubles(double *xs, int64_t n, double k) {
    for (int64_t i = 0; i < n; i++) xs[i] *= k;
}

/* A Float32Buf's elements as float*: scale in place, and sum. */
void scale_floats(float *xs, int64_t n, float k) {
    for (int64_t i = 0; i < n; i++) xs[i] *= k;
}

double sum_floats(const float *xs, int64_t n) {
    double s = 0;
    for (int64_t i = 0; i < n; i++) s += xs[i];
    return s;
}

/* Strings the caller owns (`#[owned]`): one freed with the library's own
   `sum_free`, which counts its calls, and one with plain `free`. */
static int64_t sum_freed = 0;

char *owned_greeting(const char *name) {
    size_t n = strlen(name) + 8;
    char *s = malloc(n);
    snprintf(s, n, "hello, %s", name);
    return s;
}

char *owned_plain(const char *name) {
    size_t n = strlen(name) + 7;
    char *s = malloc(n);
    snprintf(s, n, "plain %s", name);
    return s;
}

char *owned_none(void) {
    return NULL;
}

void sum_free(void *p) {
    if (p) sum_freed++;
    free(p);
}

int64_t sum_free_count(void) {
    return sum_freed;
}

/* Run `cb(n)`, then fill `buf` with `v`: `cb` may make extern calls of
   its own, with buffers of its own, while this call holds `buf`. */
int64_t fill_after_cb(uint8_t *buf, int64_t n, int64_t v, int64_fn_int64 cb) {
    int64_t r = cb(n);
    for (int64_t i = 0; i < n; i++) buf[i] = (uint8_t)v;
    return r;
}

/* Callbacks of up to eight parameters, and C `float` ones. */
typedef double (*cb8_t)(int64_t, double, float, int64_t, _Bool, int64_t, int64_t, int64_t);
double apply_cb8(cb8_t cb) {
    return cb(1, 2.5, 0.5f, 3, 1, 5, 6, 7);
}

typedef float (*fcb_t)(float, float);
float apply_f32_cb(fcb_t cb, float a, float b) {
    return cb(a, b);
}

/* Callbacks with a `void *` userdata, which C passes back on each call:
   one run during the call, and one kept for later calls. */
typedef int64_t (*ud_cb_t)(int64_t x, void *ud);

int64_t sum_with(ud_cb_t cb, void *ud, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 1; i <= n; i++) s += cb(i, ud);
    return s;
}

static ud_cb_t kept_cb;
static void *kept_ud;

void keep_ud_cb(void *ud, ud_cb_t cb) {
    kept_cb = cb;
    kept_ud = ud;
}

int64_t run_kept(int64_t x) {
    return kept_cb(x, kept_ud);
}

/* #3272: `Vec<uint32>` / `Vec<int16>` / `Vec<uint8>` as packed C arrays. */
int64_t ints_sum_u32(const uint32_t *w, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) s += w[i];
    return s;
}

void ints_neg_i16(int16_t *w, int64_t n) {
    for (int64_t i = 0; i < n; i++) w[i] = (int16_t)-w[i];
}

void ints_bump_u8(uint8_t *w, int64_t n) {
    for (int64_t i = 0; i < n; i++) w[i] = (uint8_t)(w[i] + 1);
}

/* #3272: struct fields that lend coil data for the call. */
typedef struct {
    int32_t k;
} Tail;

typedef struct {
    const Point *origin;
    const Point *pts;
    int64_t npts;
    const uint32_t *code;
    int64_t ncode;
    const char *const *names;
    int64_t nnames;
    const uint8_t *bytes;
    int64_t nbytes;
    const float *fl;
    int64_t nfl;
    const Tail *next;
} Info;

int64_t info_digest(const Info *info) {
    int64_t s = info->origin->x + info->origin->y;
    for (int64_t i = 0; i < info->npts; i++) s += info->pts[i].x + info->pts[i].y;
    for (int64_t i = 0; i < info->ncode; i++) s += info->code[i];
    for (int64_t i = 0; i < info->nnames; i++) s += (int64_t)strlen(info->names[i]);
    for (int64_t i = 0; i < info->nbytes; i++) s += info->bytes[i];
    float f = 0;
    for (int64_t i = 0; i < info->nfl; i++) f += info->fl[i];
    s += (int64_t)f;
    s += info->next ? info->next->k : -1;
    return s;
}

int64_t info_digest_val(Info info) { return info_digest(&info); }

int64_t info_sum(const Info *infos, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) s += info_digest(&infos[i]);
    return s;
}

void info_touch(Info *info) { info->npts += 100; }

/* #3272: C function pointers called from coil. */
static int64_t fp_add3(int64_t a, int32_t b, int32_t c) { return a + b + c; }
static double fp_half(double x) { return x / 2; }
static int64_t fp_hits = 0;
static void fp_hit(void) { fp_hits++; }
static int64_t fp_area(Point p) { return (int64_t)p.x * p.y; }
static int64_t fp_names(const char *const *names, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) s += (int64_t)strlen(names[i]);
    return s;
}

void *fp_lookup(const char *name) {
    if (strcmp(name, "add3") == 0) return (void *)fp_add3;
    if (strcmp(name, "half") == 0) return (void *)fp_half;
    if (strcmp(name, "hit") == 0) return (void *)fp_hit;
    if (strcmp(name, "area") == 0) return (void *)fp_area;
    if (strcmp(name, "names") == 0) return (void *)fp_names;
    return NULL;
}

int64_t fp_hit_count(void) { return fp_hits; }
