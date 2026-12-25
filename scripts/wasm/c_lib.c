/* The static library scripts/wasm/c_calls.coil links (#3515). */
typedef struct { int x; int y; } Point;
typedef struct { double v; } Wrap;

int twice(int x) { return 2 * x; }
Point add(Point a, Point b) { Point r = { a.x + b.x, a.y + b.y }; return r; }
Wrap twice_wrap(Wrap w) { Wrap r = { w.v * 2 }; return r; }

/* Callbacks into Coil: an `int` is an long long, a `userdata` the closure. */
long long apply(long long (*cb)(long long), long long x) { return cb(x) + cb(x + 1); }
long long each(long long (*cb)(long long, void *), void *ud, long long n) {
    long long s = 0;
    for (long long i = 0; i < n; i++) s += cb(i, ud);
    return s;
}
long long with_text(long long (*cb)(const char *, double), double f) { return cb("eleven", f); }
float halve(float (*cb)(float), float x) { return cb(x) / 2; }
