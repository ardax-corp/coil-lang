#include <stdint.h>
#include <string.h>
typedef struct {int32_t z; const char *name; uint32_t a;} Detail;
typedef struct {uint32_t count; const Detail *detail; const char *const *labels; int32_t negative; uint32_t version;} Config;
int64_t inspect(const Config *c) {
    const Detail *d=c->detail;
    if (c->negative!=-2 || c->version!=11 || !d || d->a!=31 || d->z!=-7 || !d->name || strcmp(d->name,"π")) return -1;
    if (!c->count) return !c->labels;
    return c->count==2 && c->labels && !strcmp(c->labels[0],"abc") && !strcmp(c->labels[1]," xyz ") ? 2 : -1;
}
