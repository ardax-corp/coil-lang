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

/* Pointer fields take the target's width: 4 bytes on wasm32. */
typedef struct { int tag; const char *name; int *count; double weight; } Item;
static int seven = 7;
int *counter(void) { return &seven; }
long long item_sum(const Item *it) {
    long long n = 0;
    while (it->name[n]) n++;
    return it->tag + n + *it->count + (long long)it->weight;
}

/* Pointers C returns, read and written from Coil. */
static Point corner = { 3, 4 };
Point *origin(void) { return &corner; }
