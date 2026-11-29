// apfs-usage <name>=<folder> ...: the real disk use of folders on APFS (docs/cache-overlays.md section 23).
// Per folder: apparent bytes, allocated bytes, allocated bytes counted once per APFS clone id, and private bytes
// (not shared with any other file). Then the bytes of whole-file clones that two folders share.
// Build: cc -O2 -o apfs-usage tools/apfs-usage.c
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <fts.h>
#include <sys/attr.h>
#include <sys/stat.h>
#include <unistd.h>

#ifndef ATTR_CMNEXT_PRIVATESIZE
#define ATTR_CMNEXT_PRIVATESIZE 0x00000008
#endif
#ifndef ATTR_CMNEXT_CLONEID
#define ATTR_CMNEXT_CLONEID 0x00000100
#endif

typedef struct { uint64_t clone; uint64_t alloc; int label; } Rec;
static Rec *recs; static size_t nrec, cap;

static int cmp(const void *a, const void *b) {
    const Rec *x = a, *y = b;
    if (x->clone != y->clone) return x->clone < y->clone ? -1 : 1;
    return x->label - y->label;
}

int main(int argc, char **argv) {
    int n = argc - 1;
    uint64_t app[64] = {0}, alc[64] = {0}, priv[64] = {0}, files[64] = {0};
    for (int i = 0; i < n; i++) {
        char *eq = strchr(argv[i + 1], '=');
        char *dir = eq + 1;
        char *paths[] = {dir, NULL};
        FTS *f = fts_open(paths, FTS_PHYSICAL | FTS_NOCHDIR | FTS_XDEV, NULL);
        FTSENT *e;
        while (f && (e = fts_read(f))) {
            if (e->fts_info != FTS_F) continue;
            struct attrlist al = {ATTR_BIT_MAP_COUNT, 0, ATTR_CMN_RETURNED_ATTRS, 0, 0, 0, ATTR_CMNEXT_PRIVATESIZE | ATTR_CMNEXT_CLONEID};
            struct __attribute__((packed)) { uint32_t len; attribute_set_t ret; uint64_t priv; uint64_t clone; } buf;
            memset(&buf, 0, sizeof buf);
            if (getattrlist(e->fts_accpath, &al, &buf, sizeof buf, FSOPT_NOFOLLOW | FSOPT_PACK_INVAL_ATTRS | FSOPT_ATTR_CMN_EXTENDED) != 0) continue;
            uint64_t a = (uint64_t)e->fts_statp->st_blocks * 512;
            app[i] += e->fts_statp->st_size; alc[i] += a; priv[i] += buf.priv; files[i]++;
            if (nrec == cap) { cap = cap ? cap * 2 : 1 << 16; recs = realloc(recs, cap * sizeof *recs); }
            recs[nrec++] = (Rec){buf.clone ? buf.clone : (uint64_t)e->fts_statp->st_ino | (1ULL << 63), a, i};
        }
        if (f) fts_close(f);
    }
    qsort(recs, nrec, sizeof *recs, cmp);
    uint64_t once[64] = {0}, shared[64][64] = {{0}};
    for (size_t s = 0; s < nrec;) {
        size_t t = s; int seen[64] = {0};
        while (t < nrec && recs[t].clone == recs[s].clone) { seen[recs[t].label] = 1; t++; }
        for (int i = 0; i < n; i++) if (seen[i]) { once[i] += recs[s].alloc; for (int j = 0; j < n; j++) if (j != i && seen[j]) shared[i][j] += recs[s].alloc; }
        s = t;
    }
    double G = 1024.0 * 1024 * 1024;
    printf("%-22s %9s %9s %9s %9s %9s\n", "part", "files", "apparent", "alloc", "per-clone", "private");
    for (int i = 0; i < n; i++) {
        *strchr(argv[i + 1], '=') = 0;
        printf("%-22s %9llu %8.2fG %8.2fG %8.2fG %8.2fG\n", argv[i + 1], files[i], app[i] / G, alc[i] / G, once[i] / G, priv[i] / G);
    }
    for (int i = 0; i < n; i++) for (int j = i + 1; j < n; j++) if (shared[i][j])
        printf("whole-file clones shared %s <-> %s: %.2fG\n", argv[i + 1], argv[j + 1], shared[i][j] / G);
    return 0;
}
