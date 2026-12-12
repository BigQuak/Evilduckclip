/* 32-bit RGB-ish frames -> NV12 (BT.709, limited range, chroma = 2x2 average).
   ro/go/bo are the byte offsets of R, G and B inside a pixel. A scalar version and an AVX2 version (picked at run time). */
#ifndef NV12_H
#define NV12_H
#include <stdint.h>
#include <stddef.h>
#include <immintrin.h>

static inline void nv12_scalar_px(const uint8_t *a, const uint8_t *b, int ro, int go, int bo, uint8_t *y0, uint8_t *y1, uint8_t *uv, int i) {
    y0[i]     = (uint8_t)((47 * a[ro] + 157 * a[go] + 16 * a[bo] + 4224) >> 8);
    y0[i + 1] = (uint8_t)((47 * a[4 + ro] + 157 * a[4 + go] + 16 * a[4 + bo] + 4224) >> 8);
    y1[i]     = (uint8_t)((47 * b[ro] + 157 * b[go] + 16 * b[bo] + 4224) >> 8);
    y1[i + 1] = (uint8_t)((47 * b[4 + ro] + 157 * b[4 + go] + 16 * b[4 + bo] + 4224) >> 8);
    int r = a[ro] + a[4 + ro] + b[ro] + b[4 + ro];
    int g = a[go] + a[4 + go] + b[go] + b[4 + go];
    int bl = a[bo] + a[4 + bo] + b[bo] + b[4 + bo];
    uv[i]     = (uint8_t)(((-26 * r - 87 * g + 112 * bl + 512) >> 10) + 128);
    uv[i + 1] = (uint8_t)((( 112 * r - 102 * g - 10 * bl + 512) >> 10) + 128);
}

static void nv12_scalar(const uint8_t *src, size_t ss, int w, int h, int ro, int go, int bo, uint8_t *dy, uint8_t *duv) {
    for (int j = 0; j + 1 < h; j += 2) {
        const uint8_t *r0 = src + (size_t)j * ss, *r1 = r0 + ss;
        uint8_t *y0 = dy + (size_t)j * w, *y1 = y0 + w, *uv = duv + (size_t)(j / 2) * w;
        for (int i = 0; i + 1 < w; i += 2) nv12_scalar_px(r0 + (size_t)i * 4, r1 + (size_t)i * 4, ro, go, bo, y0, y1, uv, i);
    }
}

#define CH(v, o) _mm256_and_si256(_mm256_srli_epi32((v), 8 * (o)), m255)

/* 16 pixels of one row as 16-bit lanes (order: px0-3, px8-11, px4-7, px12-15) */
#define LOAD3(p, RO, GO, BO, R, G, B) do { \
    __m256i v0 = _mm256_loadu_si256((const __m256i *)(p)), v1 = _mm256_loadu_si256((const __m256i *)((p) + 32)); \
    R = _mm256_packus_epi32(CH(v0, RO), CH(v1, RO)); G = _mm256_packus_epi32(CH(v0, GO), CH(v1, GO)); B = _mm256_packus_epi32(CH(v0, BO), CH(v1, BO)); } while (0)

#define NV12_AVX2_FN(NAME, RO, GO, BO) \
__attribute__((target("avx2"))) static void NAME(const uint8_t *src, size_t ss, int w, int h, uint8_t *dy, uint8_t *duv) { \
    const __m256i m255 = _mm256_set1_epi32(255), ones = _mm256_set1_epi16(1); \
    const __m256i cy_r = _mm256_set1_epi16(47), cy_g = _mm256_set1_epi16(157), cy_b = _mm256_set1_epi16(16), cy_o = _mm256_set1_epi16(4224); \
    const __m256i perm_y = _mm256_setr_epi32(0, 4, 1, 5, 0, 0, 0, 0), perm_c = _mm256_setr_epi32(0, 1, 4, 5, 2, 3, 6, 7); \
    const __m256i k512 = _mm256_set1_epi32(512), k128 = _mm256_set1_epi32(128); \
    for (int j = 0; j + 1 < h; j += 2) { \
        const uint8_t *r0 = src + (size_t)j * ss, *r1 = r0 + ss; \
        uint8_t *y0 = dy + (size_t)j * w, *y1 = y0 + w, *uv = duv + (size_t)(j / 2) * w; \
        int i = 0; \
        for (; i + 16 <= w; i += 16) { \
            __m256i R0, G0, B0, R1, G1, B1; \
            LOAD3(r0 + (size_t)i * 4, RO, GO, BO, R0, G0, B0); LOAD3(r1 + (size_t)i * 4, RO, GO, BO, R1, G1, B1); \
            __m256i ya = _mm256_srli_epi16(_mm256_add_epi16(_mm256_add_epi16(_mm256_mullo_epi16(R0, cy_r), _mm256_mullo_epi16(G0, cy_g)), _mm256_add_epi16(_mm256_mullo_epi16(B0, cy_b), cy_o)), 8); \
            __m256i yb = _mm256_srli_epi16(_mm256_add_epi16(_mm256_add_epi16(_mm256_mullo_epi16(R1, cy_r), _mm256_mullo_epi16(G1, cy_g)), _mm256_add_epi16(_mm256_mullo_epi16(B1, cy_b), cy_o)), 8); \
            _mm_storeu_si128((__m128i *)(y0 + i), _mm256_castsi256_si128(_mm256_permutevar8x32_epi32(_mm256_packus_epi16(ya, ya), perm_y))); \
            _mm_storeu_si128((__m128i *)(y1 + i), _mm256_castsi256_si128(_mm256_permutevar8x32_epi32(_mm256_packus_epi16(yb, yb), perm_y))); \
            __m256i r = _mm256_madd_epi16(_mm256_add_epi16(R0, R1), ones), g = _mm256_madd_epi16(_mm256_add_epi16(G0, G1), ones), b = _mm256_madd_epi16(_mm256_add_epi16(B0, B1), ones); \
            __m256i u = _mm256_add_epi32(_mm256_srai_epi32(_mm256_add_epi32(_mm256_add_epi32(_mm256_mullo_epi32(r, _mm256_set1_epi32(-26)), _mm256_mullo_epi32(g, _mm256_set1_epi32(-87))), _mm256_add_epi32(_mm256_mullo_epi32(b, _mm256_set1_epi32(112)), k512)), 10), k128); \
            __m256i vv = _mm256_add_epi32(_mm256_srai_epi32(_mm256_add_epi32(_mm256_add_epi32(_mm256_mullo_epi32(r, _mm256_set1_epi32(112)), _mm256_mullo_epi32(g, _mm256_set1_epi32(-102))), _mm256_add_epi32(_mm256_mullo_epi32(b, _mm256_set1_epi32(-10)), k512)), 10), k128); \
            u = _mm256_max_epi32(_mm256_min_epi32(u, m255), _mm256_setzero_si256()); vv = _mm256_max_epi32(_mm256_min_epi32(vv, m255), _mm256_setzero_si256()); \
            __m256i uvd = _mm256_permutevar8x32_epi32(_mm256_or_si256(u, _mm256_slli_epi32(vv, 8)), perm_c); \
            __m256i pk = _mm256_permute4x64_epi64(_mm256_packus_epi32(uvd, uvd), 0x08); \
            _mm_storeu_si128((__m128i *)(uv + i), _mm256_castsi256_si128(pk)); \
        } \
        for (; i + 1 < w; i += 2) nv12_scalar_px(r0 + (size_t)i * 4, r1 + (size_t)i * 4, RO, GO, BO, y0, y1, uv, i); \
    } \
}
NV12_AVX2_FN(nv12_avx2_bgrx, 2, 1, 0)
NV12_AVX2_FN(nv12_avx2_rgbx, 0, 1, 2)
NV12_AVX2_FN(nv12_avx2_xrgb, 1, 2, 3)
NV12_AVX2_FN(nv12_avx2_xbgr, 3, 2, 1)

/* kind: 0 BGRx/BGRA, 1 RGBx/RGBA, 2 xRGB/ARGB, 3 xBGR/ABGR. w and h must be even. */
static void nv12_convert(int kind, const uint8_t *src, size_t ss, int w, int h, uint8_t *dy, uint8_t *duv) {
    static int avx2 = -1;
    if (avx2 < 0) avx2 = __builtin_cpu_supports("avx2") ? 1 : 0;
    static const int off[4][3] = {{2, 1, 0}, {0, 1, 2}, {1, 2, 3}, {3, 2, 1}};
    if (avx2) {
        switch (kind) {
        case 0: nv12_avx2_bgrx(src, ss, w, h, dy, duv); return;
        case 1: nv12_avx2_rgbx(src, ss, w, h, dy, duv); return;
        case 2: nv12_avx2_xrgb(src, ss, w, h, dy, duv); return;
        default: nv12_avx2_xbgr(src, ss, w, h, dy, duv); return;
        }
    }
    nv12_scalar(src, ss, w, h, off[kind][0], off[kind][1], off[kind][2], dy, duv);
}
#endif
