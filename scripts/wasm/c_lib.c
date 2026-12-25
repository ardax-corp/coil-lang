/* The static library scripts/wasm/c_calls.coil links (#3515). */
typedef struct { int x; int y; } Point;
typedef struct { double v; } Wrap;

int twice(int x) { return 2 * x; }
Point add(Point a, Point b) { Point r = { a.x + b.x, a.y + b.y }; return r; }
Wrap twice_wrap(Wrap w) { Wrap r = { w.v * 2 }; return r; }
