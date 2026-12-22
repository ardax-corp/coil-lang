// Linux x86-64. Link the private Coil object with no Rust runtime.
#include <assert.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint64_t word;
typedef word (*provider)(word, word, word, word);
extern word coil_bootstrap_vector_edit(const provider *, word, word);
extern word coil_bootstrap_vector_convert(const provider *, word, word);
extern int64_t coil_bootstrap_vector_method(const provider *, word, word);
extern word coil_bootstrap_vector_edge(const provider *, word, word);
extern word coil_bootstrap_vector_run(const provider *, word, word);
extern word coil_bootstrap_rc_vector_release(const provider *, word, word);
extern word coil_bootstrap_system_alloc(word);
extern word coil_bootstrap_system_resize(word, word, word);
extern word coil_bootstrap_system_free(word, word);

static int decline, relocate;
static word bytes(word op, word a, word b, word c) {
    switch (op) {
    case 280: memmove((void *)a, (void *)b, c); return 0;
    case 299: return coil_bootstrap_system_alloc(a);
    case 300:
        if (decline) return 0;
        if (relocate) {
            word fresh = coil_bootstrap_system_alloc(c);
            if (!fresh) return 0;
            memcpy((void *)fresh, (void *)a, b);
            coil_bootstrap_system_free(a, b);
            return fresh;
        }
        return coil_bootstrap_system_resize(a, b, c);
    case 301: return coil_bootstrap_system_free(a, b);
    default: abort();
    }
}

enum { RESERVE, EXACT, SPLICE, FILL, WORD_PUSH, ROTATE, RELEASE, RETAIN, READ, REMOVE, POP, CLEAR, STORE };

static word edit(word *v, word shift, word op, word at, word remove, word add, void *p) {
    const provider services[2] = {bytes, NULL};
    word request[] = {shift, op, at, remove, add, (word)p, INT64_MAX >> shift};
    return coil_bootstrap_vector_edit(services, (word)v, (word)request);
}

// A tiny object service. One address can occur in several tagged slots.
// The final owner goes through cleanup individually.
static void managed(void) {
    word v[3] = {0}, owners = 0, drops = 0;
    word tagged[] = {(word)&owners, 1, (word)&owners, 0, (word)&owners, 1};
    assert(edit(v, 3, SPLICE, 0, 0, 6, tagged));
    word shape[] = {v[0], v[1], 2, 1 << 1, 0};
    for (word i = 0; (i = coil_bootstrap_vector_edge(NULL, (word)shape, i)) < v[1]; ++i) {
        ++*(word *)((word *)v[0])[i];
    }
    assert(owners == 2);
    // Resume after the payload, skip an immediate and find the next owner.
    assert(coil_bootstrap_vector_edge(NULL, (word)shape, 1) == 4);
    word wide[] = {v[0], v[1], 3, 5, 1};
    assert(coil_bootstrap_vector_edge(NULL, (word)wide, 1) == 2);
    wide[4] = 0;
    assert(coil_bootstrap_vector_edge(NULL, (word)wide, 3) == 3);
    wide[4] = 1;
    assert(coil_bootstrap_vector_edge(NULL, (word)wide, 4) == 5);
    assert(coil_bootstrap_vector_edge(NULL, (word)wide, 6) == 6);
    word old = v[0];
    relocate = 1;
    assert(edit(v, 3, RESERVE, v[1], 0, 64, NULL));
    relocate = 0;
    assert(v[0] != old && v[1] == 6 && owners == 2);
    assert(!memcmp((void *)v[0], tagged, sizeof tagged));
    word pair[2];
    assert(edit(v, 3, REMOVE, 2, 2, 0, pair));
    assert(pair[1] == 0 && owners == 2);
    assert(edit(v, 3, POP, 0, 2, 0, pair));
    assert(pair[0] == (word)&owners && pair[1] == 1);
    assert(edit(v, 3, CLEAR, 0, 0, 0, NULL));
    assert(--owners == 1);
    if (--*(word *)pair[0] == 0) ++drops;
    assert(drops == 1);
    assert(edit(v, 3, FILL, 0, 0, 65, tagged));
    owners = 65;
    word run = coil_bootstrap_vector_run(NULL, v[0], v[1]);
    assert(run == 65);
    owners -= coil_bootstrap_rc_vector_release(NULL, owners, run);
    assert(owners == 1);
    if (--owners == 0) ++drops;
    assert(drops == 2);
    assert(edit(v, 3, RELEASE, 0, 0, 0, NULL));
}

static void conversions(void) {
    double words[] = {0.0, -0.0, 0x1p-149, -0x1.fffffep127, 1.25, -2.0};
    float singles[6];
    double back[6];
    word narrow[] = {(word)singles, (word)words, 3, 2};
    word widen[] = {(word)back, (word)singles, 2, 3};
    assert(coil_bootstrap_vector_convert(NULL, (word)narrow, 6));
    assert(coil_bootstrap_vector_convert(NULL, (word)widen, 6));
    assert(!memcmp(words, back, sizeof words));
    words[0] = 0.1;
    assert(!coil_bootstrap_vector_convert(NULL, (word)narrow, 6));

    word span[] = {4, -1, 8};
    assert(coil_bootstrap_vector_method(NULL, 212, (word)span) == 4);
    assert(span[1] == 0);
    span[1] = 4;
    assert(coil_bootstrap_vector_method(NULL, 116, (word)span) == 4);
    assert(coil_bootstrap_vector_method(NULL, 117, (word)span) == -1);
    word stamp[] = {0, 2, 0};
    assert(coil_bootstrap_vector_method(NULL, 215, (word)stamp) == 2);
    stamp[2] = 1;
    assert(coil_bootstrap_vector_method(NULL, 215, (word)stamp) == -1);
    stamp[1] = 5;
    assert(coil_bootstrap_vector_method(NULL, 215, (word)stamp) == 5);
}

int main(void) {
    conversions();
    managed();
    word v[3] = {0};
    assert(edit(v, 0, RESERVE, 0, 0, 1, NULL));
    assert(v[1] == 0 && v[2] == 8);
    assert(edit(v, 0, SPLICE, 0, 0, 8, "abcdefgh"));
    word saved[3];
    memcpy(saved, v, sizeof v);
    decline = 1;
    assert(!edit(v, 0, SPLICE, 0, 0, 1, "x"));
    assert(!edit(v, 0, RESERVE, 0, 0, INT64_MAX, NULL));
    assert(!memcmp(saved, v, sizeof v) && !memcmp((void *)v[0], "abcdefgh", 8));
    decline = 0;
    assert(edit(v, 0, SPLICE, 1, 0, 1, "x"));
    assert(v[2] == 16 && !memcmp((void *)v[0], "axbcdefgh", 9));
    assert(edit(v, 0, SPLICE, 1, 3, 0, NULL));
    assert(v[1] == 6 && !memcmp((void *)v[0], "adefgh", 6));
    assert(edit(v, 0, RELEASE, 0, 0, 0, NULL));
    assert(!v[0] && !v[1] && !v[2]);

    word lanes[] = {1, 2, 3, 4, 5, 6}, scratch[2];
    assert(edit(v, 3, SPLICE, 0, 0, 6, lanes));
    assert(edit(v, 3, ROTATE, 0, 2, 2, scratch));
    word expected[] = {5, 6, 1, 2, 3, 4};
    assert(!memcmp((void *)v[0], expected, sizeof expected));
    assert(edit(v, 3, FILL, 6, 0, 17, lanes));
    for (int i = 6; i < 23; ++i) assert(((word *)v[0])[i] == 1);
    assert(edit(v, 3, RELEASE, 0, 0, 0, NULL));
    return 0;
}
