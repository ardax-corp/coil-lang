#include <stdint.h>
typedef struct {
    uint8_t label[3];
    uint32_t version;
    uint8_t data[7];
} Packet;

int64_t fill(int64_t n, Packet *rows) {
    for (int i = 0; i < n; ++i) {
        if (rows[i].version != 5 || rows[i].label[0] || rows[i].data[6]) return -1;
        rows[i].version = 0x10000 + i;
        rows[i].label[0] = 255;
        rows[i].data[6] = 2;
    }
    return 0;
}
