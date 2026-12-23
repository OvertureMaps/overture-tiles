// Differential test for GEOS patches: runs the GEOS operations overture-tiles uses (isValid, buffer(0),
// setPrecision to the 1/16 grid, MakeValid with the structure method, buffer(+d) then buffer(-d)) on random and
// given polygons and prints every result as WKB hex. Build it against two GEOS builds, for example one with only
// geos-jts-parity.patch and one with geos-speed.patch too, and compare the outputs.
//
//   cc -O2 geos_diff.c -I<prefix>/include -L<prefix>/lib -lgeos_c -lgeos -lc++ -o geos_diff   # -lstdc++ on Linux
//   SEED=1 ./geos_diff <count> [piece.wkb...]   # e.g. pieces written by `overture-tiles debug-piece`
#include <geos_c.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>

static GEOSContextHandle_t h;
static uint64_t rng = 0x9E3779B97F4A7C15ull;

static double rnd(void) {
    rng = rng * 6364136223846793005ull + 1442695040888963407ull;
    return (double)(rng >> 11) / 9007199254740992.0;
}

static void quiet(const char *fmt, ...) { (void)fmt; }

static void print(const char *label, GEOSGeometry *g) {
    if (!g) {
        printf("%s ERR\n", label);
        return;
    }
    GEOSWKBWriter *w = GEOSWKBWriter_create_r(h);
    size_t n;
    unsigned char *hex = GEOSWKBWriter_writeHEX_r(h, w, g, &n);
    printf("%s %.*s\n", label, (int)n, hex);
    GEOSFree_r(h, hex);
    GEOSWKBWriter_destroy_r(h, w);
}

static GEOSGeometry *ring(double *xy, int n) {
    GEOSCoordSequence *s = GEOSCoordSeq_copyFromBuffer_r(h, xy, n, 0, 0);
    return GEOSGeom_createLinearRing_r(h, s);
}

// a closed ring of n points: a star with random radii (simple) or a random walk (self-intersecting)
static double *make_ring(int n, double cx, double cy, double r, int kind) {
    double *xy = malloc(sizeof(double) * 2 * (n + 1));
    double x = cx, y = cy;
    for (int i = 0; i < n; i++) {
        if (kind == 0) {
            double a = 2 * M_PI * i / n, rr = r * (0.3 + 0.7 * rnd());
            xy[2 * i] = cx + rr * cos(a);
            xy[2 * i + 1] = cy + rr * sin(a);
        } else if (kind == 1) {
            x += (rnd() - 0.5) * r * 0.2;
            y += (rnd() - 0.5) * r * 0.2;
            xy[2 * i] = x;
            xy[2 * i + 1] = y;
        } else {
            // comb: teeth that cross a bar, giving many intersections in sorted order
            double t = (double)i / n;
            xy[2 * i] = cx + r * t + (i % 2 ? r / n * 3 : 0);
            xy[2 * i + 1] = cy + (i % 2 ? r : -r) * (0.5 + 0.5 * rnd());
        }
        if (rnd() < 0.3) {
            // snap some coordinates to the 1/16 grid, as clipped and simplified tile pieces have
            xy[2 * i] = round(xy[2 * i] * 16) / 16;
            xy[2 * i + 1] = round(xy[2 * i + 1] * 16) / 16;
        }
    }
    if (kind == 0 && n > 50 && rnd() < 0.5) {
        // a few swapped vertices: a mostly simple ring with some self-intersections, like a simplified coastline
        int swaps = 1 + (int)(rnd() * 5);
        for (int k = 0; k < swaps; k++) {
            int a = (int)(rnd() * n), b = (a + 1 + (int)(rnd() * 3)) % n;
            double tx = xy[2 * a], ty = xy[2 * a + 1];
            xy[2 * a] = xy[2 * b];
            xy[2 * a + 1] = xy[2 * b + 1];
            xy[2 * b] = tx;
            xy[2 * b + 1] = ty;
        }
    }
    xy[2 * n] = xy[0];
    xy[2 * n + 1] = xy[1];
    return xy;
}

static GEOSGeometry *make_polygon(int n, double cx, double cy, double r, int kind, int holes) {
    double *xy = make_ring(n, cx, cy, r, kind);
    GEOSGeometry *shell = ring(xy, n + 1);
    free(xy);
    GEOSGeometry **hs = malloc(sizeof(GEOSGeometry *) * (holes ? holes : 1));
    for (int i = 0; i < holes; i++) {
        int hn = 4 + (int)(rnd() * n / 4);
        double *hxy = make_ring(hn, cx + (rnd() - 0.5) * r, cy + (rnd() - 0.5) * r, r * 0.3 * rnd(), rnd() < 0.8 ? 0 : 1);
        hs[i] = ring(hxy, hn + 1);
        free(hxy);
    }
    GEOSGeometry *p = GEOSGeom_createPolygon_r(h, shell, hs, holes);
    free(hs);
    return p;
}

static void run(int id, GEOSGeometry *g) {
    char label[64];
    snprintf(label, sizeof label, "%d valid %d", id, GEOSisValid_r(h, g));
    puts(label);
    GEOSGeometry *b0 = GEOSBuffer_r(h, g, 0, 8);
    snprintf(label, sizeof label, "%d buffer0", id);
    print(label, b0);
    GEOSGeometry *r1 = GEOSGeom_setPrecision_r(h, g, 1.0 / 16, 0);
    snprintf(label, sizeof label, "%d reduce", id);
    print(label, r1);
    if (b0) {
        GEOSGeometry *r2 = GEOSGeom_setPrecision_r(h, b0, 1.0 / 16, 0);
        snprintf(label, sizeof label, "%d reduce(buffer0)", id);
        print(label, r2);
        if (r2) GEOSGeom_destroy_r(h, r2);
        snprintf(label, sizeof label, "%d valid(buffer0) %d", id, GEOSisValid_r(h, b0));
        puts(label);
    }
    GEOSMakeValidParams *mp = GEOSMakeValidParams_create_r(h);
    GEOSMakeValidParams_setMethod_r(h, mp, GEOS_MAKE_VALID_STRUCTURE);
    GEOSMakeValidParams_setKeepCollapsed_r(h, mp, 0);
    GEOSGeometry *mv = GEOSMakeValidWithParams_r(h, g, mp);
    GEOSMakeValidParams_destroy_r(h, mp);
    snprintf(label, sizeof label, "%d makevalid", id);
    print(label, mv);
    GEOSGeometry *bp = GEOSBuffer_r(h, g, 1.0 / 32, 8);
    GEOSGeometry *bm = bp ? GEOSBuffer_r(h, bp, -1.0 / 32, 8) : NULL;
    snprintf(label, sizeof label, "%d buffer(+-)", id);
    print(label, bm);
    if (b0) GEOSGeom_destroy_r(h, b0);
    if (r1) GEOSGeom_destroy_r(h, r1);
    if (mv) GEOSGeom_destroy_r(h, mv);
    if (bp) GEOSGeom_destroy_r(h, bp);
    if (bm) GEOSGeom_destroy_r(h, bm);
}

int main(int argc, char **argv) {
    h = GEOS_init_r();
    GEOSContext_setErrorHandler_r(h, quiet);
    GEOSContext_setNoticeHandler_r(h, quiet);
    int count = atoi(argv[1]);
    if (getenv("SEED")) rng ^= strtoull(getenv("SEED"), NULL, 10) * 0xD1B54A32D192ED03ull;
    int id = 0;
    for (int i = 2; i < argc; i++) {
        FILE *f = fopen(argv[i], "rb");
        if (!f) continue;
        static unsigned char buf[1 << 26];
        size_t n = fread(buf, 1, sizeof buf, f);
        fclose(f);
        GEOSWKBReader *r = GEOSWKBReader_create_r(h);
        GEOSGeometry *g = GEOSWKBReader_read_r(h, r, buf, n);
        GEOSWKBReader_destroy_r(h, r);
        if (g) {
            printf("%d file %s\n", id, argv[i]);
            run(id++, g);
            GEOSGeom_destroy_r(h, g);
        }
    }
    for (int i = 0; i < count; i++) {
        int kind = (int)(rnd() * 3);
        double u = rnd();
        int n = u < 0.6 ? 4 + (int)(rnd() * 60) : u < 0.9 ? 64 + (int)(rnd() * 2000) : 2000 + (int)(rnd() * 30000);
        // random walks cross themselves about n^2 times, so keep them small
        if (kind == 1 && n > 300) n = 4 + n % 300;
        if (kind == 2 && n > 3000) n = 64 + n % 3000;
        double r = 8 + rnd() * 2000;
        double cx = rnd() * 4096, cy = rnd() * 4096;
        GEOSGeometry *g;
        if (rnd() < 0.25) {
            // multipolygon of parts that touch or overlap, like clipped tile pieces
            int parts = 2 + (int)(rnd() * 6);
            GEOSGeometry **ps = malloc(sizeof(GEOSGeometry *) * parts);
            for (int p = 0; p < parts; p++)
                ps[p] = make_polygon(4 + n / parts, cx + (rnd() - 0.5) * r, cy + (rnd() - 0.5) * r, r * 0.6, kind == 2 ? 0 : kind, rnd() < 0.3 ? 1 : 0);
            g = GEOSGeom_createCollection_r(h, GEOS_MULTIPOLYGON, ps, parts);
            free(ps);
        } else {
            g = make_polygon(n, cx, cy, r, kind, rnd() < 0.3 ? 1 + (int)(rnd() * 12) : 0);
        }
        run(id++, g);
        GEOSGeom_destroy_r(h, g);
    }
    GEOS_finish_r(h);
    return 0;
}
