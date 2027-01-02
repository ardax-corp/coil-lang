/* The C side of calls.coil: what the runtime does in a program, the functions that are
   called, and a `main` that calls the code made for each and says what is wrong. */
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct { int32_t x, y; } Ints;                /* one word */
typedef struct { double x, y; } Doubles;              /* two floats */
typedef struct { float x, y, z; } Singles;            /* two floats, the last a half */
typedef struct { double x; int32_t n; } Mixed;        /* a float and a word */
typedef struct { int64_t n; float x; } Turned;        /* a word and a float */
typedef struct { uint8_t a, b, c; } Small;            /* three bytes */
typedef struct { int64_t a, b; } Two;                 /* two words */
typedef struct { int64_t a; double b; int32_t c; } Big; /* on the stack */
typedef struct { double a, b, c, d; } Quad;           /* the same, or four floats */

static const int64_t sizes[] = {8, 16, 12, 16, 16, 3, 16, 24, 32};

/* The runtime. A word is what C gets, or where the bytes of a struct are. */
static int64_t ctx[80];
static int64_t kinds[8], asked, done, entered, left_, bails;

int64_t coil_native_ffi_arg(int64_t *c, int64_t kind, int64_t word, int64_t *out) {
    kinds[asked++ & 7] = kind;
    *out = word;
    if (word == -5) c[0] = 1;
    return 1;
}
int64_t coil_native_ffi_done(int64_t *c) { done++; return 0; }
int64_t coil_native_ffi_str(int64_t *c, const char *p) { return p ? strlen(p) : -1; }
int64_t coil_native_ffi_struct_in(int64_t *c, int64_t id, void *word, void *buf) {
    memcpy(buf, word, sizes[id]);
    return 1;
}
int64_t coil_native_ffi_struct_out(int64_t *c, int64_t id, void *buf) {
    void *p = malloc(40);
    memcpy(p, buf, sizes[id]);
    return (int64_t)p;
}
static int64_t twice(int64_t x) { return 2 * x; }
int64_t coil_native_cb_fn(int64_t *c, int64_t f, int64_t aux) { return f == 77 ? (int64_t)twice : 0; }
int64_t coil_native_cb_enter(int64_t *c) { entered++; return 42; }
int64_t coil_native_cb_leave(int64_t *c, int64_t saved) {
    left_ += saved == 42;
    if (bails) c[0] = 1;
    return 0;
}
static double of(int64_t w) { double d; memcpy(&d, &w, 8); return d; }
static int64_t bits(double d) { int64_t w; memcpy(&w, &d, 8); return w; }
static int64_t last_body, last_sig;
/* The sum of the words; those the test knows as floats are given by `floats`. */
static int64_t floats;
static int64_t summed(int64_t *w, int64_t n) {
    double s = 0;
    for (int64_t i = 0; i < n; i++) s += (i + 1) * (floats >> i & 1 ? of(w[i]) : (double)w[i]);
    return floats >> 31 & 1 ? bits(s) : (int64_t)s;
}
int64_t coil_native_callback(int64_t body, int64_t aux, int64_t *w, int64_t n) {
    last_body = body;
    last_sig = aux;
    return summed(w, n);
}
int64_t coil_native_export(int64_t body, int64_t sig, int64_t *w, int64_t n) {
    last_body = body;
    last_sig = sig;
    return summed(w, n);
}

/* What is called. */
int64_t c_words(int64_t a, int64_t b, int64_t c, int64_t d, int64_t e, int64_t f, int64_t g, int64_t h) {
    return a + 2 * b + 3 * c + 4 * d + 5 * e + 6 * f + 7 * g + 8 * h;
}
double c_floats(double a, double b, double c, double d, double e, double f, double g, double h, double i, float j) {
    return a + 2 * b + 3 * c + 4 * d + 5 * e + 6 * f + 7 * g + 8 * h + 9 * i + 10 * j;
}
float c_singles(float a, int64_t n, float b) { return a * 2 + b * n; }
int64_t c_sized(int8_t a, int16_t b, int32_t c, uint8_t d, uint16_t e, uint32_t f, _Bool g, int8_t h, uint32_t i) {
    return a + 2 * b + 3 * (int64_t)c + 4 * d + 5 * e + 6 * (int64_t)f + 7 * g + 8 * h + 9 * (int64_t)i;
}
int8_t c_int8(int64_t x) { return x; }
uint8_t c_uint8(int64_t x) { return x; }
int16_t c_int16(int64_t x) { return x; }
uint16_t c_uint16(int64_t x) { return x; }
int32_t c_int32(int64_t x) { return x; }
uint32_t c_uint32(int64_t x) { return x; }
_Bool c_bool(int64_t x) { return x > 3; }
const char *c_text(const char *s, int64_t n) { return n < 0 ? NULL : s + n; }
static int64_t noted;
void c_void(int64_t x) { noted = x; }

Ints c_ints(Ints a, int32_t k) { return (Ints){a.y + k, a.x - k}; }
Doubles c_doubles(Doubles a, double k) { return (Doubles){a.y + k, a.x - k}; }
Singles c_three(Singles a, float k) { return (Singles){a.z + k, a.x - k, a.y}; }
Mixed c_mixed(Mixed a, int64_t k) { return (Mixed){a.x + k, a.n - k}; }
Turned c_turned(Turned a, double k) { return (Turned){a.n + k, a.x - k}; }
Small c_small(Small a) { return (Small){a.c, a.a, a.b}; }
Two c_two(Two a) { return (Two){a.b, a.a}; }
Big c_big(Big a, int64_t k) { return (Big){a.a + k, a.b * k, a.c - k}; }
/* A struct on the stack with registers left behind it, one of two words that no longer
   fits, and a word that does. */
Quad c_quads(Quad a, Quad b, Quad c, double d) {
    return (Quad){a.a + b.b, b.c * d, c.a - c.d, a.d + c.c};
}
int64_t c_places(int64_t a, Big b, int64_t c, double d, Big e, int64_t f, int64_t g, int64_t h, Two i, int64_t j, Two k, int64_t l, Doubles m) {
    return a + 2 * (b.a + (int64_t)b.b + b.c) + 3 * c + 4 * (int64_t)d + 5 * (e.a + (int64_t)e.b + e.c) + 6 * f + 7 * g + 8 * h
        + 9 * (i.a + 2 * i.b) + 10 * j + 11 * (k.a + 2 * k.b) + 12 * l + 13 * (int64_t)(m.x + 2 * m.y);
}
/* `how` says what comes: i a word, d a float, B and D structs. */
int64_t c_rest(const char *how, ...) {
    va_list v;
    va_start(v, how);
    double s = 0;
    for (int64_t k = 1; *how; how++, k++) {
        if (*how == 'i') s += k * (double)va_arg(v, int64_t);
        if (*how == 'w') s += k * (double)va_arg(v, int);
        if (*how == 'd') s += k * va_arg(v, double);
        if (*how == 'B') { Big b = va_arg(v, Big); s += k * (b.a + b.b + b.c); }
        if (*how == 'D') { Doubles d = va_arg(v, Doubles); s += k * (d.x + d.y); }
    }
    va_end(v);
    return (int64_t)(s * 100);
}
int64_t c_each(int64_t (*f)(int64_t), int64_t (*g)(int64_t), int64_t x) { return f(x) + 10 * g(x); }

/* The code that was made: the context, the address, the arguments. */
typedef int64_t *C;
int64_t t_words(C, void *, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t);
int64_t t_floats(C, void *, double, double, double, double, double, double, double, double, double, double);
int64_t t_singles(C, void *, double, int64_t, double);
int64_t t_sized(C, void *, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t);
int64_t t_int8(C, void *, int64_t), t_uint8(C, void *, int64_t), t_int16(C, void *, int64_t), t_uint16(C, void *, int64_t);
int64_t t_int32(C, void *, int64_t), t_uint32(C, void *, int64_t), t_bool(C, void *, int64_t), t_void(C, void *, int64_t);
int64_t t_text(C, void *, int64_t, int64_t), t_shared(C, void *, int64_t, int64_t);
int64_t t_ints(C, void *, void *, int64_t), t_doubles(C, void *, void *, double), t_three(C, void *, void *, double);
int64_t t_mixed(C, void *, void *, int64_t), t_turned(C, void *, void *, double), t_small(C, void *, void *), t_two(C, void *, void *);
int64_t t_big(C, void *, void *, int64_t);
int64_t t_quads(C, void *, void *, void *, void *, double);
int64_t t_places(C, void *, int64_t, void *, int64_t, double, void *, int64_t, int64_t, int64_t, void *, int64_t, void *, int64_t, void *);
int64_t t_rest_few(C, void *, const char *, double, int64_t);
int64_t t_rest_words(C, void *, const char *, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, double);
int64_t t_rest_all(C, void *, const char *, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, double, double, double, double, double, double, double, double, double, void *, void *);
int64_t t_each(C, void *, int64_t, int64_t, int64_t);
/* Callbacks and exports. */
int64_t coil_cb_thunk_5_0(int64_t);
extern char coil_cb_thunk_4294967295_0[] __attribute__((weak));
float t_callback(double, _Bool, float, int64_t);
double scale(int64_t, double, _Bool);
void quiet(const char *);
double late(int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, int64_t, _Bool, _Bool, _Bool, _Bool, _Bool, int64_t, double, _Bool);

extern int64_t *coil_rt_structs[], coil_aot_exports[];
extern struct { const char *library, *symbol; void *address; } coil_rt_linked[];
extern struct { int64_t body, aux; int64_t (*address)(int64_t); } coil_rt_thunks[];

static int wrong;
static void same(const char *what, double got, double want) {
    if (got != want) { printf("%s: %f, not %f\n", what, got, want); wrong = 1; }
}

int main(void) {
    same("words", t_words(ctx, c_words, 1, 2, 3, 4, 5, 6, 7, 8), 204);
    same("floats", of(t_floats(ctx, c_floats, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0.5)), 290);
    same("singles", of(t_singles(ctx, c_singles, 1.5, 3, 0.1)), 1.5f * 2 + 0.1f * 3);
    same("sized", t_sized(ctx, c_sized, -1, -300, -70000, 511, 65535, 4294967295, 1, 384, -1), c_sized(-1, -300, -70000, 255, 65535, 4294967295, 1, -128, 4294967295));
    same("int8", t_int8(ctx, c_int8, 200), -56);
    same("uint8", t_uint8(ctx, c_uint8, -56), 200);
    same("int16", t_int16(ctx, c_int16, 40000), -25536);
    same("uint16", t_uint16(ctx, c_uint16, -1), 65535);
    same("int32", t_int32(ctx, c_int32, 4294967295), -1);
    same("uint32", t_uint32(ctx, c_uint32, -1), 4294967295);
    same("bool", t_bool(ctx, c_bool, 4) * 10 + t_bool(ctx, c_bool, 3), 10);
    same("void", t_void(ctx, c_void, 9), 0);
    same("void", noted, 9);
    same("text", t_text(ctx, c_text, (int64_t)"hello", 2), 3);
    same("no text", t_text(ctx, c_text, (int64_t)"hello", -1), -1);
    same("done", done, 2);
    same("a panic in an argument", t_text(ctx, c_text, -5, 0), -99);
    same("done", done, 2);
    ctx[0] = asked = 0;
    char bytes[4];
    t_shared(ctx, strcmp, (int64_t)bytes, (int64_t)bytes);
    same("shared", kinds[0], 1 | 256);
    same("shared", kinds[1], 2 | 256);
    t_shared(ctx, strcmp, (int64_t)bytes, (int64_t)(bytes + 1));
    same("not shared", kinds[2], 1);

    Ints a = {1, 2};
    Ints *ra = (void *)t_ints(ctx, c_ints, &a, 10);
    same("ints", ra->x * 100 + ra->y, 1200 - 9);
    Doubles b = {1.5, 2.5};
    Doubles *rb = (void *)t_doubles(ctx, c_doubles, &b, 10);
    same("doubles", rb->x * 100 + rb->y, 1250 - 8.5);
    Singles s = {1.5, 2.5, 3.5};
    Singles *rs = (void *)t_three(ctx, c_three, &s, 10);
    same("three", rs->x * 100 + rs->y * 10 + rs->z, 1350 - 85 + 2.5);
    Mixed m = {1.5, 7};
    Mixed *rm = (void *)t_mixed(ctx, c_mixed, &m, 3);
    same("mixed", rm->x * 100 + rm->n, 454);
    Turned t = {7, 1.5};
    Turned *rt = (void *)t_turned(ctx, c_turned, &t, 3);
    same("turned", rt->n * 100 + rt->x, 1000 - 1.5);
    Small l = {1, 2, 3};
    Small *rl = (void *)t_small(ctx, c_small, &l);
    same("small", rl->a * 100 + rl->b * 10 + rl->c, 312);
    Two w = {1, 2};
    Two *rw = (void *)t_two(ctx, c_two, &w);
    same("two", rw->a * 10 + rw->b, 21);
    Big g = {1, 2.5, 3}, h = {4, 5, 6};
    Big *rg = (void *)t_big(ctx, c_big, &g, 2);
    same("big", rg->a * 100 + rg->b * 10 + rg->c, 351);
    Two k = {5, 6};
    Quad q1 = {1, 2, 3, 4}, q2 = {5, 6, 7, 8}, q3 = {9, 10, 11, 12};
    Quad *rq = (void *)t_quads(ctx, c_quads, &q1, &q2, &q3, 2);
    same("quads", rq->a * 1000 + rq->b * 100 + rq->c * 10 + rq->d, 8385);
    same("places", t_places(ctx, c_places, 1, &g, 3, 4, &h, 6, 7, 8, &w, 10, &k, 12, &b), c_places(1, g, 3, 4, h, 6, 7, 8, w, 10, k, 12, b));

    same("rest", t_rest_few(ctx, c_rest, "di", 1.5, 7), 1550);
    same("rest", t_rest_words(ctx, c_rest, "iiiiiid", 1, 2, 3, 4, 5, 6, 0.5), 9450);
    same("rest", t_rest_all(ctx, c_rest, "iiiiiidddddddddBD", 1, 2, 3, 4, 5, 6, 1, 2, 3, 4, 5, 6, 7, 8, 9, &g, &b),
         c_rest("iiiiiidddddddddBD", 1L, 2L, 3L, 4L, 5L, 6L, 1., 2., 3., 4., 5., 6., 7., 8., 9., g, b));

    same("each", t_each(ctx, c_each, 0, 77, 3), 3 + 60);
    same("body", last_body, 5);
    same("enter and leave", entered * 10 + left_, 11);
    bails = 1;
    same("a panic in a callback", t_each(ctx, c_each, 0, 77, 3), -99);
    floats = 1 | 1 << 2 | 1LL << 31;
    same("callback", t_callback(0.5, 1, 1.5f, 4), 0.5f + 2 + 4.5f + 16);
    floats = 1 << 1 | 1LL << 31;
    same("scale", scale(3, 0.25, 1), 3 + 0.5 + 3);
    same("scale", last_sig, 2 | 3 << 3 | 1 << 8 | 2 << 11 | 3 << 14);
    /* Behind the registers. macOS on ARM has each `bool` in one byte there. */
    floats = 1 << 14 | 1LL << 31;
    same("late", late(1, 2, 3, 4, 5, 6, 7, 8, 1, 0, 1, 1, 1, 5, 0.5, 1), 204 + 9 + 11 + 12 + 13 + 70 + 7.5 + 16);
    floats = 0;
    quiet("x");
    same("quiet", last_sig, 1 << 3 | 5 << 8);

    same("exports", coil_aot_exports[0], 3);
    same("the first", strcmp((char *)coil_aot_exports[1], "scale") || (void *)coil_aot_exports[2] != (void *)scale, 0);
    same("the second", strcmp((char *)coil_aot_exports[3], "quiet") || (void *)coil_aot_exports[4] != (void *)quiet, 0);
    /* extern struct Q { y: int32, name: string, x: float } */
    static const int64_t row[] = {24, 3, 7, 0, 0, 2, 2, 0, 8, 0, 1, 0, 16, 1};
    same("structs", memcmp(coil_rt_structs[0], row, sizeof row), 0);
    same("linked", strcmp(coil_rt_linked[0].library, "c") || strcmp(coil_rt_linked[0].symbol, "strlen") || coil_rt_linked[0].address != (void *)strlen, 0);
    same("linked", strcmp(coil_rt_linked[1].library, "our") || strcmp(coil_rt_linked[1].symbol, "c_void") || coil_rt_linked[1].address != (void *)c_void, 0);
    coil_rt_thunks[0].address(1);
    same("thunks", last_body != coil_rt_thunks[0].body || last_sig != coil_rt_thunks[0].aux, 0);
    return wrong;
}
