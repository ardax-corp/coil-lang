#include <stdint.h>
typedef struct { const char *name; int64_t k; } Txt;
Txt txt(Txt t) { t.k++; return t; }
Txt txt_named(int64_t k) { Txt t = { k ? "lit" : 0, k }; return t; }
