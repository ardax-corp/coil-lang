/* The C side of calls.coil and panics.coil (tests/coil_runtime_cli.rs). */
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    int32_t x;
    int32_t y;
} Point;

typedef struct {
    const char *name;
    Point at;
    float w[3];
    uint8_t on;
} Tag;

int64_t points_sum(const Point *p, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) s += p[i].x * 2 + p[i].y;
    return s;
}

void points_shift(Point *p, int64_t n, int32_t d) {
    for (int64_t i = 0; i < n; i += 2) p[i].x += d;
}

void point_flip(Point *p) {
    int32_t t = p->x;
    p->x = p->y;
    p->y = t;
}

Tag tag_make(Tag t, int32_t k) {
    t.at.x += k;
    t.w[1] *= 2;
    t.on = !t.on;
    return t;
}

void tag_fill(Tag *t) {
    t->name = "filled";
    t->at.y = -9;
    t->w[2] = 0.5f;
    t->on = 1;
}

int64_t tags_len(const Tag *t, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) s += strlen(t[i].name) * (i + 1) + t[i].at.x;
    return s;
}

void negate16(int16_t *x, int64_t n) {
    for (int64_t i = 0; i < n; i++) x[i] = -x[i];
}

int64_t sum32(const uint32_t *x, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) s += x[i];
    return s;
}

void scalef(float *x, int64_t n, float k) {
    for (int64_t i = 0; i < n; i++) x[i] *= k;
}

int64_t names(const char *const *v, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) s += strlen(v[i]) * (i + 1);
    return s;
}

char *describe(int64_t n) {
    char *b = malloc(64);
    snprintf(b, 64, "number %ld of these things", (long)n);
    return b;
}

static int64_t freed;

void geom_free(void *p) {
    freed++;
    free(p);
}

int64_t freed_count(void) {
    return freed;
}

const char *null_text(void) {
    return 0;
}

void flip_case(uint8_t *p, int64_t n) {
    for (int64_t i = 0; i < n; i++) p[i] ^= 0x20;
}

int64_t each(int64_t (*cb)(int64_t, void *), void *ud, int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) s += cb(i, ud);
    return s;
}

int64_t with_text(int64_t (*cb)(const char *, double), int64_t n) {
    int64_t s = 0;
    for (int64_t i = 0; i < n; i++) {
        char b[40];
        snprintf(b, sizeof b, "text number %ld is long", (long)i);
        s += cb(b, i * 0.5);
    }
    return s;
}

int64_t call_pair(int64_t (*cb)(int64_t), int64_t x) {
    return cb(x) + cb(x + 1);
}

/* Structs after `...`, read by value as `va_arg` reads them (#3709). */
int64_t points_rest(int32_t n, ...) {
    va_list rest;
    va_start(rest, n);
    int64_t sum = 0;
    for (int32_t i = 0; i < n; i++) {
        Point p = va_arg(rest, Point);
        sum += p.x * 100 + p.y;
    }
    va_end(rest);
    return sum;
}
