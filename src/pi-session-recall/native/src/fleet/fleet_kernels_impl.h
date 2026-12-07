/* Multi-versioned SIMD kernel implementation included twice by fleet_engine.c:
 *   1) FLEET_USE_ARL == 1: Arrow Lake (AVX2 + FMA + F16C + AVX-VNNI + AVX-VNNI-INT8 + AVX-NE-CONVERT)
 *   2) FLEET_USE_ARL == 0: Universal x86-64 AVX2 + FMA + F16C (bit-exact INT8 & FP16-NE fallback)
 *
 * Requires macros before #include:
 *   FLEET_FN(name)  - suffix generator (e.g. name##_arl or name##_avx2)
 *   FLEET_TARGET    - GCC __attribute__((target(...)))
 *   FLEET_USE_ARL   - 1 or 0
 */

/* ==================== Fast Exact-Accuracy AVX2 Math ==================== */

FLEET_TARGET static inline float FLEET_FN(hsum256_ps)(__m256 v) {
    __m128 lo = _mm256_castps256_ps128(v);
    __m128 hi = _mm256_extractf128_ps(v, 1);
    __m128 s = _mm_add_ps(lo, hi);
    s = _mm_add_ps(s, _mm_movehl_ps(s, s));
    s = _mm_add_ss(s, _mm_shuffle_ps(s, s, 1));
    return _mm_cvtss_f32(s);
}

FLEET_TARGET static inline float FLEET_FN(hmax256_ps)(__m256 v) {
    __m128 hi = _mm256_extractf128_ps(v, 1);
    __m128 lo = _mm256_castps256_ps128(v);
    __m128 m4 = _mm_max_ps(lo, hi);
    m4 = _mm_max_ps(m4, _mm_movehl_ps(m4, m4));
    m4 = _mm_max_ss(m4, _mm_shuffle_ps(m4, m4, 1));
    return _mm_cvtss_f32(m4);
}

FLEET_TARGET static inline __m256 FLEET_FN(fast_exp_avx2)(__m256 x) {
    const __m256 lo = _mm256_set1_ps(-88.3762626647949f);
    const __m256 hi = _mm256_set1_ps(88.3762626647949f);
    x = _mm256_max_ps(_mm256_min_ps(x, hi), lo);
    const __m256 log2e = _mm256_set1_ps(1.44269504088896341f);
    const __m256 c1 = _mm256_set1_ps(0.693359375f);
    const __m256 c2 = _mm256_set1_ps(-2.12194440e-4f);
    __m256 z = _mm256_round_ps(_mm256_mul_ps(x, log2e), _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC);
    __m256 r = _mm256_fnmadd_ps(z, c1, x);
    r = _mm256_fnmadd_ps(z, c2, r);
    __m256 p = _mm256_set1_ps(1.9875691500e-4f);
    p = _mm256_fmadd_ps(p, r, _mm256_set1_ps(1.3981999507e-3f));
    p = _mm256_fmadd_ps(p, r, _mm256_set1_ps(8.3334519073e-3f));
    p = _mm256_fmadd_ps(p, r, _mm256_set1_ps(4.1665795894e-2f));
    p = _mm256_fmadd_ps(p, r, _mm256_set1_ps(1.6666665459e-1f));
    p = _mm256_fmadd_ps(p, r, _mm256_set1_ps(5.0000001201e-1f));
    p = _mm256_fmadd_ps(p, r, _mm256_set1_ps(1.0f));
    p = _mm256_fmadd_ps(p, r, _mm256_set1_ps(1.0f));
    __m256i k = _mm256_cvtps_epi32(z);
    k = _mm256_slli_epi32(_mm256_add_epi32(k, _mm256_set1_epi32(127)), 23);
    return _mm256_mul_ps(p, _mm256_castsi256_ps(k));
}

FLEET_TARGET static inline __m256 FLEET_FN(fast_gelu_exact_avx2)(__m256 x) {
    /* Abramowitz & Stegun 7.1.27: ZERO exp(), max GELU abs err <= 8.6e-7 */
    const __m256 inv_sqrt2 = _mm256_set1_ps(0.7071067811865475244f);
    const __m256 sign_mask = _mm256_set1_ps(-0.0f);
    const __m256 one = _mm256_set1_ps(1.0f);
    __m256 z = _mm256_mul_ps(x, inv_sqrt2);
    __m256 sign = _mm256_and_ps(z, sign_mask);
    __m256 a = _mm256_min_ps(_mm256_andnot_ps(sign_mask, z), _mm256_set1_ps(6.0f));
    __m256 p = _mm256_set1_ps(0.0000430638f);
    p = _mm256_fmadd_ps(p, a, _mm256_set1_ps(0.0002765672f));
    p = _mm256_fmadd_ps(p, a, _mm256_set1_ps(0.0001520143f));
    p = _mm256_fmadd_ps(p, a, _mm256_set1_ps(0.0092705272f));
    p = _mm256_fmadd_ps(p, a, _mm256_set1_ps(0.0422820123f));
    p = _mm256_fmadd_ps(p, a, _mm256_set1_ps(0.0705230784f));
    p = _mm256_fmadd_ps(p, a, one);
    p = _mm256_mul_ps(p, p);
    p = _mm256_mul_ps(p, p);
    p = _mm256_mul_ps(p, p);
    p = _mm256_mul_ps(p, p);
    __m256 r = _mm256_rcp_ps(p);
    r = _mm256_mul_ps(r, _mm256_fnmadd_ps(p, r, _mm256_set1_ps(2.0f)));
    __m256 erf_val = _mm256_or_ps(_mm256_sub_ps(one, r), sign);
    return _mm256_mul_ps(_mm256_mul_ps(_mm256_set1_ps(0.5f), x), _mm256_add_ps(one, erf_val));
}

FLEET_TARGET static inline void FLEET_FN(pack_32_floats_to_i8)(const float *p, __m256 vinv, int8_t *qp) {
    const __m256 v_lo = _mm256_set1_ps(-127.0f);
    const __m256 v_hi = _mm256_set1_ps(127.0f);
    const __m256i perm = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
    __m256i i0 = _mm256_cvtps_epi32(_mm256_max_ps(v_lo, _mm256_min_ps(v_hi, _mm256_mul_ps(_mm256_load_ps(p + 0),  vinv))));
    __m256i i1 = _mm256_cvtps_epi32(_mm256_max_ps(v_lo, _mm256_min_ps(v_hi, _mm256_mul_ps(_mm256_load_ps(p + 8),  vinv))));
    __m256i i2 = _mm256_cvtps_epi32(_mm256_max_ps(v_lo, _mm256_min_ps(v_hi, _mm256_mul_ps(_mm256_load_ps(p + 16), vinv))));
    __m256i i3 = _mm256_cvtps_epi32(_mm256_max_ps(v_lo, _mm256_min_ps(v_hi, _mm256_mul_ps(_mm256_load_ps(p + 24), vinv))));
    __m256i b = _mm256_packs_epi16(_mm256_packs_epi32(i0, i1), _mm256_packs_epi32(i2, i3));
    _mm256_storeu_si256((__m256i *)qp, _mm256_permutevar8x32_epi32(b, perm));
}

#if FLEET_USE_ARL
FLEET_TARGET static inline void FLEET_FN(load_fp16_ne_pair)(const uint16_t *p, __m256 *b0, __m256 *b1) {
    const __m256h *bp = (const __m256h *)p;
    *b0 = _mm256_cvtneeph_ps(bp);
    *b1 = _mm256_cvtneoph_ps(bp);
}

FLEET_TARGET static inline __m256i FLEET_FN(dpbssd_acc)(__m256i acc, __m256i a, __m256i b) {
    return _mm256_dpbssd_epi32(acc, a, b);
}
#else
FLEET_TARGET static inline void FLEET_FN(load_fp16_ne_pair)(const uint16_t *p, __m256 *b0, __m256 *b1) {
    __m256 v0 = _mm256_cvtph_ps(_mm_loadu_si128((const __m128i *)p));
    __m256 v1 = _mm256_cvtph_ps(_mm_loadu_si128((const __m128i *)(p + 8)));
    __m256 ev = _mm256_shuffle_ps(v0, v1, _MM_SHUFFLE(2, 0, 2, 0));
    __m256 od = _mm256_shuffle_ps(v0, v1, _MM_SHUFFLE(3, 1, 3, 1));
    *b0 = _mm256_castsi256_ps(_mm256_permute4x64_epi64(_mm256_castps_si256(ev), _MM_SHUFFLE(3, 1, 2, 0)));
    *b1 = _mm256_castsi256_ps(_mm256_permute4x64_epi64(_mm256_castps_si256(od), _MM_SHUFFLE(3, 1, 2, 0)));
}

FLEET_TARGET static inline __m256i FLEET_FN(dpbssd_acc)(__m256i acc, __m256i a, __m256i b) {
    /* Bit-exact signed*signed dot4 for inputs in [-127, 127]: max pairwise sum = 2*127*127 = 32258 < 32767 */
    __m256i abs_a = _mm256_abs_epi8(a);
    __m256i sgn_b = _mm256_sign_epi8(b, a);
    __m256i p16 = _mm256_maddubs_epi16(abs_a, sgn_b);
    return _mm256_add_epi32(acc, _mm256_madd_epi16(p16, _mm256_set1_epi16(1)));
}
#endif

/* ==================== LayerNorm & Fused Quantization ==================== */

FLEET_TARGET static inline void FLEET_FN(ln_stats_384)(const float *x, __m256 *vmean_out, __m256 *vinv_out) {
    const float inv_n = 1.0f / (float)HIDDEN;
    __m256 s0 = _mm256_setzero_ps(), s1 = _mm256_setzero_ps();
    for (int d = 0; d < HIDDEN; d += 16) {
        s0 = _mm256_add_ps(s0, _mm256_load_ps(x + d));
        s1 = _mm256_add_ps(s1, _mm256_load_ps(x + d + 8));
    }
    __m256 vmean = _mm256_set1_ps(FLEET_FN(hsum256_ps)(_mm256_add_ps(s0, s1)) * inv_n);
    __m256 v0 = _mm256_setzero_ps(), v1 = _mm256_setzero_ps();
    for (int d = 0; d < HIDDEN; d += 16) {
        __m256 a = _mm256_sub_ps(_mm256_load_ps(x + d), vmean);
        __m256 b = _mm256_sub_ps(_mm256_load_ps(x + d + 8), vmean);
        v0 = _mm256_fmadd_ps(a, a, v0);
        v1 = _mm256_fmadd_ps(b, b, v1);
    }
    *vmean_out = vmean;
    *vinv_out = _mm256_set1_ps(1.0f / sqrtf(FLEET_FN(hsum256_ps)(_mm256_add_ps(v0, v1)) * inv_n + LN_EPS));
}

FLEET_TARGET static void FLEET_FN(layernorm_384)(
    const float *src, float *dst, const float *gamma, const float *beta, int M
) {
    for (int m = 0; m < M; m++) {
        const float *x = src + (size_t)m * HIDDEN;
        float *y = dst + (size_t)m * HIDDEN;
        __m256 vmean, vinv;
        FLEET_FN(ln_stats_384)(x, &vmean, &vinv);
        if (beta) {
            for (int d = 0; d < HIDDEN; d += 8) {
                __m256 n = _mm256_mul_ps(_mm256_sub_ps(_mm256_load_ps(x + d), vmean), vinv);
                _mm256_store_ps(y + d, _mm256_fmadd_ps(n, _mm256_loadu_ps(gamma + d), _mm256_loadu_ps(beta + d)));
            }
        } else {
            for (int d = 0; d < HIDDEN; d += 8) {
                __m256 n = _mm256_mul_ps(_mm256_sub_ps(_mm256_load_ps(x + d), vmean), vinv);
                _mm256_store_ps(y + d, _mm256_mul_ps(n, _mm256_loadu_ps(gamma + d)));
            }
        }
    }
}

FLEET_TARGET static void FLEET_FN(layernorm_384_quant)(
    const float *src, const float *gamma, int8_t *aq, float *as, int M, int G
) {
    const __m256 sign_mask = _mm256_set1_ps(-0.0f);
    const int n_groups = HIDDEN / G;
    float tmp[HIDDEN] __attribute__((aligned(32)));
    for (int m = 0; m < M; m++) {
        const float *x = src + (size_t)m * HIDDEN;
        __m256 vmean, vinv;
        FLEET_FN(ln_stats_384)(x, &vmean, &vinv);
        int8_t *qrow = aq + (size_t)m * HIDDEN;
        float *srow = as + (size_t)m * n_groups;
        for (int g = 0; g < n_groups; g++) {
            int base = g * G;
            __m256 vmax = _mm256_setzero_ps();
            for (int d = 0; d < G; d += 8) {
                __m256 y = _mm256_mul_ps(_mm256_mul_ps(_mm256_sub_ps(_mm256_load_ps(x + base + d), vmean), vinv),
                                         _mm256_loadu_ps(gamma + base + d));
                _mm256_store_ps(tmp + d, y);
                vmax = _mm256_max_ps(vmax, _mm256_andnot_ps(sign_mask, y));
            }
            float max_abs = FLEET_FN(hmax256_ps)(vmax);
            srow[g] = (max_abs > 0.0f) ? (max_abs / 127.0f) : 1.0f;
            __m256 vq = _mm256_set1_ps((max_abs > 0.0f) ? (127.0f / max_abs) : 0.0f);
            for (int d = 0; d < G; d += 32) FLEET_FN(pack_32_floats_to_i8)(tmp + d, vq, qrow + base + d);
        }
    }
}

FLEET_TARGET static void FLEET_FN(quantize_rows_i8)(
    const float *src, int8_t *aq, float *as, int M, int K, int G
) {
    const __m256 sign_mask = _mm256_set1_ps(-0.0f);
    const int n_groups = K / G;
    for (int m = 0; m < M; m++) {
        const float *row = src + (size_t)m * K;
        int8_t *qrow = aq + (size_t)m * K;
        float *srow = as + (size_t)m * n_groups;
        for (int g = 0; g < n_groups; g++) {
            const float *p = row + g * G;
            __m256 vmax = _mm256_setzero_ps();
            for (int d = 0; d < G; d += 8) {
                vmax = _mm256_max_ps(vmax, _mm256_andnot_ps(sign_mask, _mm256_load_ps(p + d)));
            }
            float max_abs = FLEET_FN(hmax256_ps)(vmax);
            srow[g] = (max_abs > 0.0f) ? (max_abs / 127.0f) : 1.0f;
            __m256 vq = _mm256_set1_ps((max_abs > 0.0f) ? (127.0f / max_abs) : 0.0f);
            for (int d = 0; d < G; d += 32) FLEET_FN(pack_32_floats_to_i8)(p + d, vq, qrow + g * G + d);
        }
    }
}

FLEET_TARGET static void FLEET_FN(geglu_576_fp32)(const float *mlp_mid, float *out, int M) {
    for (int m = 0; m < M; m++) {
        const float *u = mlp_mid + (size_t)m * (2 * INTER_DIM);
        const float *v = u + INTER_DIM;
        float *y = out + (size_t)m * INTER_DIM;
        for (int d = 0; d < INTER_DIM; d += 8) {
            _mm256_store_ps(y + d, _mm256_mul_ps(FLEET_FN(fast_gelu_exact_avx2)(_mm256_load_ps(u + d)), _mm256_load_ps(v + d)));
        }
    }
}

/* ==================== Core 6x16 Strip Microkernels ==================== */

FLEET_TARGET static inline void FLEET_FN(strip16_fp16_ne)(
    const float *A, const uint16_t *b, float *C, int M, int ldc, int K, int add_res
) {
    int m0 = 0;
    for (; m0 + 6 <= M; m0 += 6) {
        __m256 c00, c01, c10, c11, c20, c21, c30, c31, c40, c41, c50, c51;
        if (add_res) {
            c00 = _mm256_loadu_ps(C + (size_t)(m0+0)*ldc); c01 = _mm256_loadu_ps(C + (size_t)(m0+0)*ldc + 8);
            c10 = _mm256_loadu_ps(C + (size_t)(m0+1)*ldc); c11 = _mm256_loadu_ps(C + (size_t)(m0+1)*ldc + 8);
            c20 = _mm256_loadu_ps(C + (size_t)(m0+2)*ldc); c21 = _mm256_loadu_ps(C + (size_t)(m0+2)*ldc + 8);
            c30 = _mm256_loadu_ps(C + (size_t)(m0+3)*ldc); c31 = _mm256_loadu_ps(C + (size_t)(m0+3)*ldc + 8);
            c40 = _mm256_loadu_ps(C + (size_t)(m0+4)*ldc); c41 = _mm256_loadu_ps(C + (size_t)(m0+4)*ldc + 8);
            c50 = _mm256_loadu_ps(C + (size_t)(m0+5)*ldc); c51 = _mm256_loadu_ps(C + (size_t)(m0+5)*ldc + 8);
        } else {
            c00 = c01 = c10 = c11 = c20 = c21 = _mm256_setzero_ps();
            c30 = c31 = c40 = c41 = c50 = c51 = _mm256_setzero_ps();
        }
        const float *a0 = A + (size_t)(m0 + 0) * K;
        const float *a1 = A + (size_t)(m0 + 1) * K;
        const float *a2 = A + (size_t)(m0 + 2) * K;
        const float *a3 = A + (size_t)(m0 + 3) * K;
        const float *a4 = A + (size_t)(m0 + 4) * K;
        const float *a5 = A + (size_t)(m0 + 5) * K;
        for (int k = 0; k < K; k += 2) {
            __m256 b0, b1, t;
            FLEET_FN(load_fp16_ne_pair)(b + k * 16, &b0, &b1);
            t = _mm256_broadcast_ss(a0 + k); c00 = _mm256_fmadd_ps(t, b0, c00); c01 = _mm256_fmadd_ps(t, b1, c01);
            t = _mm256_broadcast_ss(a1 + k); c10 = _mm256_fmadd_ps(t, b0, c10); c11 = _mm256_fmadd_ps(t, b1, c11);
            t = _mm256_broadcast_ss(a2 + k); c20 = _mm256_fmadd_ps(t, b0, c20); c21 = _mm256_fmadd_ps(t, b1, c21);
            t = _mm256_broadcast_ss(a3 + k); c30 = _mm256_fmadd_ps(t, b0, c30); c31 = _mm256_fmadd_ps(t, b1, c31);
            t = _mm256_broadcast_ss(a4 + k); c40 = _mm256_fmadd_ps(t, b0, c40); c41 = _mm256_fmadd_ps(t, b1, c41);
            t = _mm256_broadcast_ss(a5 + k); c50 = _mm256_fmadd_ps(t, b0, c50); c51 = _mm256_fmadd_ps(t, b1, c51);

            FLEET_FN(load_fp16_ne_pair)(b + (k + 1) * 16, &b0, &b1);
            t = _mm256_broadcast_ss(a0 + k + 1); c00 = _mm256_fmadd_ps(t, b0, c00); c01 = _mm256_fmadd_ps(t, b1, c01);
            t = _mm256_broadcast_ss(a1 + k + 1); c10 = _mm256_fmadd_ps(t, b0, c10); c11 = _mm256_fmadd_ps(t, b1, c11);
            t = _mm256_broadcast_ss(a2 + k + 1); c20 = _mm256_fmadd_ps(t, b0, c20); c21 = _mm256_fmadd_ps(t, b1, c21);
            t = _mm256_broadcast_ss(a3 + k + 1); c30 = _mm256_fmadd_ps(t, b0, c30); c31 = _mm256_fmadd_ps(t, b1, c31);
            t = _mm256_broadcast_ss(a4 + k + 1); c40 = _mm256_fmadd_ps(t, b0, c40); c41 = _mm256_fmadd_ps(t, b1, c41);
            t = _mm256_broadcast_ss(a5 + k + 1); c50 = _mm256_fmadd_ps(t, b0, c50); c51 = _mm256_fmadd_ps(t, b1, c51);
        }
        _mm256_storeu_ps(C + (size_t)(m0+0)*ldc, c00); _mm256_storeu_ps(C + (size_t)(m0+0)*ldc + 8, c01);
        _mm256_storeu_ps(C + (size_t)(m0+1)*ldc, c10); _mm256_storeu_ps(C + (size_t)(m0+1)*ldc + 8, c11);
        _mm256_storeu_ps(C + (size_t)(m0+2)*ldc, c20); _mm256_storeu_ps(C + (size_t)(m0+2)*ldc + 8, c21);
        _mm256_storeu_ps(C + (size_t)(m0+3)*ldc, c30); _mm256_storeu_ps(C + (size_t)(m0+3)*ldc + 8, c31);
        _mm256_storeu_ps(C + (size_t)(m0+4)*ldc, c40); _mm256_storeu_ps(C + (size_t)(m0+4)*ldc + 8, c41);
        _mm256_storeu_ps(C + (size_t)(m0+5)*ldc, c50); _mm256_storeu_ps(C + (size_t)(m0+5)*ldc + 8, c51);
    }
    for (; m0 < M; m0++) {
        __m256 c0 = add_res ? _mm256_loadu_ps(C + (size_t)m0 * ldc) : _mm256_setzero_ps();
        __m256 c1 = add_res ? _mm256_loadu_ps(C + (size_t)m0 * ldc + 8) : _mm256_setzero_ps();
        const float *a = A + (size_t)m0 * K;
        for (int k = 0; k < K; k++) {
            __m256 b0, b1;
            FLEET_FN(load_fp16_ne_pair)(b + k * 16, &b0, &b1);
            __m256 t = _mm256_broadcast_ss(a + k);
            c0 = _mm256_fmadd_ps(t, b0, c0);
            c1 = _mm256_fmadd_ps(t, b1, c1);
        }
        _mm256_storeu_ps(C + (size_t)m0 * ldc, c0);
        _mm256_storeu_ps(C + (size_t)m0 * ldc + 8, c1);
    }
}

FLEET_TARGET static inline void FLEET_FN(strip16_vnni_grouped)(
    const int8_t *Aq, const float *As,
    const int8_t *b, const float *bs,
    float *C, int M, int ldc, int K, int G, int add_res
) {
    const int n_groups = K / G;
    const int k4_per_g = G / 4;
    float cbuf[6][16] __attribute__((aligned(32)));
    int m0 = 0;
    for (; m0 + 6 <= M; m0 += 6) {
        if (add_res) {
            for (int r = 0; r < 6; r++) {
                _mm256_store_ps(cbuf[r],     _mm256_loadu_ps(C + (size_t)(m0 + r) * ldc));
                _mm256_store_ps(cbuf[r] + 8, _mm256_loadu_ps(C + (size_t)(m0 + r) * ldc + 8));
            }
        }
        const int32_t *a0 = (const int32_t *)(Aq + (size_t)(m0 + 0) * K);
        const int32_t *a1 = (const int32_t *)(Aq + (size_t)(m0 + 1) * K);
        const int32_t *a2 = (const int32_t *)(Aq + (size_t)(m0 + 2) * K);
        const int32_t *a3 = (const int32_t *)(Aq + (size_t)(m0 + 3) * K);
        const int32_t *a4 = (const int32_t *)(Aq + (size_t)(m0 + 4) * K);
        const int32_t *a5 = (const int32_t *)(Aq + (size_t)(m0 + 5) * K);
        for (int g = 0; g < n_groups; g++) {
            __m256i i00 = _mm256_setzero_si256(), i01 = _mm256_setzero_si256();
            __m256i i10 = _mm256_setzero_si256(), i11 = _mm256_setzero_si256();
            __m256i i20 = _mm256_setzero_si256(), i21 = _mm256_setzero_si256();
            __m256i i30 = _mm256_setzero_si256(), i31 = _mm256_setzero_si256();
            __m256i i40 = _mm256_setzero_si256(), i41 = _mm256_setzero_si256();
            __m256i i50 = _mm256_setzero_si256(), i51 = _mm256_setzero_si256();
            int k4_base = g * k4_per_g;
            for (int k4 = 0; k4 < k4_per_g; k4 += 2) {
                const int8_t *bp0 = b + (size_t)(k4_base + k4) * 64;
                __m256i b0 = _mm256_load_si256((const __m256i *)bp0);
                __m256i b1 = _mm256_load_si256((const __m256i *)(bp0 + 32));
                __m256i t;
                t = _mm256_set1_epi32(a0[k4_base+k4]); i00 = FLEET_FN(dpbssd_acc)(i00, t, b0); i01 = FLEET_FN(dpbssd_acc)(i01, t, b1);
                t = _mm256_set1_epi32(a1[k4_base+k4]); i10 = FLEET_FN(dpbssd_acc)(i10, t, b0); i11 = FLEET_FN(dpbssd_acc)(i11, t, b1);
                t = _mm256_set1_epi32(a2[k4_base+k4]); i20 = FLEET_FN(dpbssd_acc)(i20, t, b0); i21 = FLEET_FN(dpbssd_acc)(i21, t, b1);
                t = _mm256_set1_epi32(a3[k4_base+k4]); i30 = FLEET_FN(dpbssd_acc)(i30, t, b0); i31 = FLEET_FN(dpbssd_acc)(i31, t, b1);
                t = _mm256_set1_epi32(a4[k4_base+k4]); i40 = FLEET_FN(dpbssd_acc)(i40, t, b0); i41 = FLEET_FN(dpbssd_acc)(i41, t, b1);
                t = _mm256_set1_epi32(a5[k4_base+k4]); i50 = FLEET_FN(dpbssd_acc)(i50, t, b0); i51 = FLEET_FN(dpbssd_acc)(i51, t, b1);

                const int8_t *bp1 = bp0 + 64;
                b0 = _mm256_load_si256((const __m256i *)bp1);
                b1 = _mm256_load_si256((const __m256i *)(bp1 + 32));
                t = _mm256_set1_epi32(a0[k4_base+k4+1]); i00 = FLEET_FN(dpbssd_acc)(i00, t, b0); i01 = FLEET_FN(dpbssd_acc)(i01, t, b1);
                t = _mm256_set1_epi32(a1[k4_base+k4+1]); i10 = FLEET_FN(dpbssd_acc)(i10, t, b0); i11 = FLEET_FN(dpbssd_acc)(i11, t, b1);
                t = _mm256_set1_epi32(a2[k4_base+k4+1]); i20 = FLEET_FN(dpbssd_acc)(i20, t, b0); i21 = FLEET_FN(dpbssd_acc)(i21, t, b1);
                t = _mm256_set1_epi32(a3[k4_base+k4+1]); i30 = FLEET_FN(dpbssd_acc)(i30, t, b0); i31 = FLEET_FN(dpbssd_acc)(i31, t, b1);
                t = _mm256_set1_epi32(a4[k4_base+k4+1]); i40 = FLEET_FN(dpbssd_acc)(i40, t, b0); i41 = FLEET_FN(dpbssd_acc)(i41, t, b1);
                t = _mm256_set1_epi32(a5[k4_base+k4+1]); i50 = FLEET_FN(dpbssd_acc)(i50, t, b0); i51 = FLEET_FN(dpbssd_acc)(i51, t, b1);
            }
            __m256 bw0 = _mm256_load_ps(bs + g * 16), bw1 = _mm256_load_ps(bs + g * 16 + 8);
            if (g == 0 && !add_res) {
                #define FLUSH_FIRST(r, lo, hi) do { \
                    __m256 sa = _mm256_broadcast_ss(As + (size_t)(m0 + (r)) * n_groups); \
                    float *dst = (n_groups == 1) ? (C + (size_t)(m0 + (r)) * ldc) : cbuf[r]; \
                    _mm256_storeu_ps(dst,     _mm256_mul_ps(_mm256_cvtepi32_ps(lo), _mm256_mul_ps(sa, bw0))); \
                    _mm256_storeu_ps(dst + 8, _mm256_mul_ps(_mm256_cvtepi32_ps(hi), _mm256_mul_ps(sa, bw1))); \
                } while (0)
                FLUSH_FIRST(0, i00, i01); FLUSH_FIRST(1, i10, i11); FLUSH_FIRST(2, i20, i21);
                FLUSH_FIRST(3, i30, i31); FLUSH_FIRST(4, i40, i41); FLUSH_FIRST(5, i50, i51);
                #undef FLUSH_FIRST
            } else if (g == n_groups - 1) {
                #define FLUSH_LAST(r, lo, hi) do { \
                    __m256 sa = _mm256_broadcast_ss(As + (size_t)(m0 + (r)) * n_groups + g); \
                    float *dst = C + (size_t)(m0 + (r)) * ldc; \
                    _mm256_storeu_ps(dst,     _mm256_fmadd_ps(_mm256_cvtepi32_ps(lo), _mm256_mul_ps(sa, bw0), _mm256_load_ps(cbuf[r]))); \
                    _mm256_storeu_ps(dst + 8, _mm256_fmadd_ps(_mm256_cvtepi32_ps(hi), _mm256_mul_ps(sa, bw1), _mm256_load_ps(cbuf[r] + 8))); \
                } while (0)
                FLUSH_LAST(0, i00, i01); FLUSH_LAST(1, i10, i11); FLUSH_LAST(2, i20, i21);
                FLUSH_LAST(3, i30, i31); FLUSH_LAST(4, i40, i41); FLUSH_LAST(5, i50, i51);
                #undef FLUSH_LAST
            } else {
                #define FLUSH_G(r, lo, hi) do { \
                    __m256 sa = _mm256_broadcast_ss(As + (size_t)(m0 + (r)) * n_groups + g); \
                    _mm256_store_ps(cbuf[r],     _mm256_fmadd_ps(_mm256_cvtepi32_ps(lo), _mm256_mul_ps(sa, bw0), _mm256_load_ps(cbuf[r]))); \
                    _mm256_store_ps(cbuf[r] + 8, _mm256_fmadd_ps(_mm256_cvtepi32_ps(hi), _mm256_mul_ps(sa, bw1), _mm256_load_ps(cbuf[r] + 8))); \
                } while (0)
                FLUSH_G(0, i00, i01); FLUSH_G(1, i10, i11); FLUSH_G(2, i20, i21);
                FLUSH_G(3, i30, i31); FLUSH_G(4, i40, i41); FLUSH_G(5, i50, i51);
                #undef FLUSH_G
            }
        }
    }
    for (; m0 < M; m0++) {
        __m256 f0 = add_res ? _mm256_loadu_ps(C + (size_t)m0 * ldc) : _mm256_setzero_ps();
        __m256 f1 = add_res ? _mm256_loadu_ps(C + (size_t)m0 * ldc + 8) : _mm256_setzero_ps();
        const int32_t *a = (const int32_t *)(Aq + (size_t)m0 * K);
        for (int g = 0; g < n_groups; g++) {
            __m256i i0 = _mm256_setzero_si256(), i1 = _mm256_setzero_si256();
            int k4_base = g * k4_per_g;
            for (int k4 = 0; k4 < k4_per_g; k4++) {
                const int8_t *bp = b + (size_t)(k4_base + k4) * 64;
                __m256i t = _mm256_set1_epi32(a[k4_base + k4]);
                i0 = FLEET_FN(dpbssd_acc)(i0, t, _mm256_load_si256((const __m256i *)bp));
                i1 = FLEET_FN(dpbssd_acc)(i1, t, _mm256_load_si256((const __m256i *)(bp + 32)));
            }
            __m256 sa = _mm256_broadcast_ss(As + (size_t)m0 * n_groups + g);
            f0 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(i0), _mm256_mul_ps(sa, _mm256_load_ps(bs + g * 16)), f0);
            f1 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(i1), _mm256_mul_ps(sa, _mm256_load_ps(bs + g * 16 + 8)), f1);
        }
        _mm256_storeu_ps(C + (size_t)m0 * ldc, f0);
        _mm256_storeu_ps(C + (size_t)m0 * ldc + 8, f1);
    }
}

FLEET_TARGET static inline void FLEET_FN(strip16_vnni_full)(
    const int8_t *Aq, const float *As,
    const int8_t *b, const float *bs,
    float *C, int M, int ldc, int K, int add_res
) {
    const int k4_end = K / 4;
    const __m256 bw0 = _mm256_load_ps(bs), bw1 = _mm256_load_ps(bs + 8);
    int m0 = 0;
    for (; m0 + 6 <= M; m0 += 6) {
        __m256i i00 = _mm256_setzero_si256(), i01 = _mm256_setzero_si256();
        __m256i i10 = _mm256_setzero_si256(), i11 = _mm256_setzero_si256();
        __m256i i20 = _mm256_setzero_si256(), i21 = _mm256_setzero_si256();
        __m256i i30 = _mm256_setzero_si256(), i31 = _mm256_setzero_si256();
        __m256i i40 = _mm256_setzero_si256(), i41 = _mm256_setzero_si256();
        __m256i i50 = _mm256_setzero_si256(), i51 = _mm256_setzero_si256();
        const int32_t *a0 = (const int32_t *)(Aq + (size_t)(m0 + 0) * K);
        const int32_t *a1 = (const int32_t *)(Aq + (size_t)(m0 + 1) * K);
        const int32_t *a2 = (const int32_t *)(Aq + (size_t)(m0 + 2) * K);
        const int32_t *a3 = (const int32_t *)(Aq + (size_t)(m0 + 3) * K);
        const int32_t *a4 = (const int32_t *)(Aq + (size_t)(m0 + 4) * K);
        const int32_t *a5 = (const int32_t *)(Aq + (size_t)(m0 + 5) * K);
        for (int k4 = 0; k4 < k4_end; k4 += 2) {
            const int8_t *bp0 = b + (size_t)k4 * 64;
            __m256i b0 = _mm256_load_si256((const __m256i *)bp0);
            __m256i b1 = _mm256_load_si256((const __m256i *)(bp0 + 32));
            __m256i t;
            t = _mm256_set1_epi32(a0[k4]); i00 = FLEET_FN(dpbssd_acc)(i00, t, b0); i01 = FLEET_FN(dpbssd_acc)(i01, t, b1);
            t = _mm256_set1_epi32(a1[k4]); i10 = FLEET_FN(dpbssd_acc)(i10, t, b0); i11 = FLEET_FN(dpbssd_acc)(i11, t, b1);
            t = _mm256_set1_epi32(a2[k4]); i20 = FLEET_FN(dpbssd_acc)(i20, t, b0); i21 = FLEET_FN(dpbssd_acc)(i21, t, b1);
            t = _mm256_set1_epi32(a3[k4]); i30 = FLEET_FN(dpbssd_acc)(i30, t, b0); i31 = FLEET_FN(dpbssd_acc)(i31, t, b1);
            t = _mm256_set1_epi32(a4[k4]); i40 = FLEET_FN(dpbssd_acc)(i40, t, b0); i41 = FLEET_FN(dpbssd_acc)(i41, t, b1);
            t = _mm256_set1_epi32(a5[k4]); i50 = FLEET_FN(dpbssd_acc)(i50, t, b0); i51 = FLEET_FN(dpbssd_acc)(i51, t, b1);

            const int8_t *bp1 = bp0 + 64;
            b0 = _mm256_load_si256((const __m256i *)bp1);
            b1 = _mm256_load_si256((const __m256i *)(bp1 + 32));
            t = _mm256_set1_epi32(a0[k4+1]); i00 = FLEET_FN(dpbssd_acc)(i00, t, b0); i01 = FLEET_FN(dpbssd_acc)(i01, t, b1);
            t = _mm256_set1_epi32(a1[k4+1]); i10 = FLEET_FN(dpbssd_acc)(i10, t, b0); i11 = FLEET_FN(dpbssd_acc)(i11, t, b1);
            t = _mm256_set1_epi32(a2[k4+1]); i20 = FLEET_FN(dpbssd_acc)(i20, t, b0); i21 = FLEET_FN(dpbssd_acc)(i21, t, b1);
            t = _mm256_set1_epi32(a3[k4+1]); i30 = FLEET_FN(dpbssd_acc)(i30, t, b0); i31 = FLEET_FN(dpbssd_acc)(i31, t, b1);
            t = _mm256_set1_epi32(a4[k4+1]); i40 = FLEET_FN(dpbssd_acc)(i40, t, b0); i41 = FLEET_FN(dpbssd_acc)(i41, t, b1);
            t = _mm256_set1_epi32(a5[k4+1]); i50 = FLEET_FN(dpbssd_acc)(i50, t, b0); i51 = FLEET_FN(dpbssd_acc)(i51, t, b1);
        }
        #define EMIT_R(r, lo, hi) do { \
            float *cp = C + (size_t)(m0 + (r)) * ldc; \
            __m256 sa = _mm256_broadcast_ss(As + m0 + (r)); \
            __m256 v0 = _mm256_mul_ps(_mm256_cvtepi32_ps(lo), _mm256_mul_ps(sa, bw0)); \
            __m256 v1 = _mm256_mul_ps(_mm256_cvtepi32_ps(hi), _mm256_mul_ps(sa, bw1)); \
            if (add_res) { v0 = _mm256_add_ps(v0, _mm256_loadu_ps(cp)); v1 = _mm256_add_ps(v1, _mm256_loadu_ps(cp + 8)); } \
            _mm256_storeu_ps(cp, v0); _mm256_storeu_ps(cp + 8, v1); \
        } while (0)
        EMIT_R(0, i00, i01); EMIT_R(1, i10, i11); EMIT_R(2, i20, i21);
        EMIT_R(3, i30, i31); EMIT_R(4, i40, i41); EMIT_R(5, i50, i51);
        #undef EMIT_R
    }
    for (; m0 < M; m0++) {
        __m256i i0 = _mm256_setzero_si256(), i1 = _mm256_setzero_si256();
        const int32_t *a = (const int32_t *)(Aq + (size_t)m0 * K);
        for (int k4 = 0; k4 < k4_end; k4++) {
            const int8_t *bp = b + (size_t)k4 * 64;
            __m256i t = _mm256_set1_epi32(a[k4]);
            i0 = FLEET_FN(dpbssd_acc)(i0, t, _mm256_load_si256((const __m256i *)bp));
            i1 = FLEET_FN(dpbssd_acc)(i1, t, _mm256_load_si256((const __m256i *)(bp + 32)));
        }
        float *cp = C + (size_t)m0 * ldc;
        __m256 sa = _mm256_broadcast_ss(As + m0);
        __m256 v0 = _mm256_mul_ps(_mm256_cvtepi32_ps(i0), _mm256_mul_ps(sa, bw0));
        __m256 v1 = _mm256_mul_ps(_mm256_cvtepi32_ps(i1), _mm256_mul_ps(sa, bw1));
        if (add_res) { v0 = _mm256_add_ps(v0, _mm256_loadu_ps(cp)); v1 = _mm256_add_ps(v1, _mm256_loadu_ps(cp + 8)); }
        _mm256_storeu_ps(cp, v0); _mm256_storeu_ps(cp + 8, v1);
    }
}

FLEET_TARGET static void FLEET_FN(gemm_fp16_ne_single)(
    const float *A, const uint16_t *Bp, float *C, int M, int N, int K, int add_res
) {
    for (int m_blk = 0; m_blk < M; m_blk += MC_TILE) {
        int mc = (m_blk + MC_TILE <= M) ? MC_TILE : (M - m_blk);
        for (int n0 = 0; n0 < N; n0 += 16) {
            FLEET_FN(strip16_fp16_ne)(A + (size_t)m_blk * K, Bp + (size_t)(n0 / 16) * K * 16,
                                      C + (size_t)m_blk * N + n0, mc, N, K, add_res);
        }
    }
}

FLEET_TARGET static void FLEET_FN(linear_from_quant)(
    const int8_t *aq, const float *as, const LinearWeight *W, float *C, int M, int add_res
) {
    const int K = W->K, N = W->N;
    const int G = vnni_group_size(W);
    const int n_groups = K / G;
    const int8_t *Bq = (const int8_t *)W->data;
    const float *Bs = W->scales;
    for (int m_blk = 0; m_blk < M; m_blk += MC_TILE) {
        int mc = (m_blk + MC_TILE <= M) ? MC_TILE : (M - m_blk);
        const int8_t *aq_b = aq + (size_t)m_blk * K;
        const float *as_b = as + (size_t)m_blk * n_groups;
        if (W->dtype == DTYPE_VNNI_FULL) {
            for (int n0 = 0; n0 < N; n0 += 16) {
                FLEET_FN(strip16_vnni_full)(aq_b, as_b, Bq + (size_t)(n0 / 16) * (K / 4) * 64,
                                            Bs + n0, C + (size_t)m_blk * N + n0, mc, N, K, add_res);
            }
        } else {
            for (int n0 = 0; n0 < N; n0 += 16) {
                FLEET_FN(strip16_vnni_grouped)(aq_b, as_b, Bq + (size_t)(n0 / 16) * (K / 4) * 64,
                                               Bs + (size_t)(n0 / 16) * n_groups * 16,
                                               C + (size_t)m_blk * N + n0, mc, N, K, G, add_res);
            }
        }
    }
}

FLEET_TARGET static inline void FLEET_FN(linear_forward)(
    const float *A, int8_t *aq, float *as, const LinearWeight *W, float *C, int M, int add_res
) {
    if (W->dtype == DTYPE_FP16_NE) {
        FLEET_FN(gemm_fp16_ne_single)(A, (const uint16_t *)W->data, C, M, W->N, W->K, add_res);
    } else {
        int G = vnni_group_size(W);
        FLEET_FN(quantize_rows_i8)(A, aq, as, M, W->K, G);
        FLEET_FN(linear_from_quant)(aq, as, W, C, M, add_res);
    }
}

/* ==================== L0/L1-Fused Wi + GeGLU (+ Quant) ==================== */

FLEET_TARGET static void FLEET_FN(fused_wi_geglu_full)(
    const int8_t *aq_in, const float *as_in, const LinearWeight *Wi,
    int8_t *aq_out, float *as_out, int T
) {
    enum { MC_FULL = 12 };
    float u_tile[MC_FULL][32] __attribute__((aligned(32)));
    float v_tile[MC_FULL][32] __attribute__((aligned(32)));
    float g_tile[MC_FULL][INTER_DIM] __attribute__((aligned(32)));
    float row_max[MC_FULL];
    const int K = HIDDEN;
    const int wi_G = vnni_group_size(Wi);
    const int wi_ng = (wi_G > 0) ? (K / wi_G) : 0;
    const __m256 sign_mask = _mm256_set1_ps(-0.0f);
    const int8_t *Bq = (const int8_t *)Wi->data;
    const float *Bs = Wi->scales;

    for (int m_blk = 0; m_blk < T; m_blk += MC_FULL) {
        int mc = (m_blk + MC_FULL <= T) ? MC_FULL : (T - m_blk);
        for (int r = 0; r < mc; r++) row_max[r] = 0.0f;
        for (int g32 = 0; g32 < INTER_DIM / 32; g32++) {
            int nu0 = g32 * 2;
            int nv0 = (INTER_DIM / 16) + nu0;
            for (int half = 0; half < 2; half++) {
                int su = nu0 + half, sv = nv0 + half, col = half * 16;
                if (Wi->dtype == DTYPE_VNNI_FULL) {
                    FLEET_FN(strip16_vnni_full)(aq_in + (size_t)m_blk * K, as_in + m_blk,
                                                Bq + (size_t)su * (K / 4) * 64, Bs + su * 16, &u_tile[0][col], mc, 32, K, 0);
                    FLEET_FN(strip16_vnni_full)(aq_in + (size_t)m_blk * K, as_in + m_blk,
                                                Bq + (size_t)sv * (K / 4) * 64, Bs + sv * 16, &v_tile[0][col], mc, 32, K, 0);
                } else {
                    FLEET_FN(strip16_vnni_grouped)(aq_in + (size_t)m_blk * K, as_in + (size_t)m_blk * wi_ng,
                                                   Bq + (size_t)su * (K / 4) * 64, Bs + (size_t)su * wi_ng * 16,
                                                   &u_tile[0][col], mc, 32, K, wi_G, 0);
                    FLEET_FN(strip16_vnni_grouped)(aq_in + (size_t)m_blk * K, as_in + (size_t)m_blk * wi_ng,
                                                   Bq + (size_t)sv * (K / 4) * 64, Bs + (size_t)sv * wi_ng * 16,
                                                   &v_tile[0][col], mc, 32, K, wi_G, 0);
                }
            }
            int col_out = g32 * 32;
            for (int r = 0; r < mc; r++) {
                __m256 vmax = _mm256_setzero_ps();
                for (int d = 0; d < 32; d += 8) {
                    __m256 y = _mm256_mul_ps(FLEET_FN(fast_gelu_exact_avx2)(_mm256_load_ps(&u_tile[r][d])),
                                             _mm256_load_ps(&v_tile[r][d]));
                    _mm256_store_ps(&g_tile[r][col_out + d], y);
                    vmax = _mm256_max_ps(vmax, _mm256_andnot_ps(sign_mask, y));
                }
                float m32 = FLEET_FN(hmax256_ps)(vmax);
                if (m32 > row_max[r]) row_max[r] = m32;
            }
        }
        for (int r = 0; r < mc; r++) {
            float max_abs = row_max[r];
            as_out[m_blk + r] = (max_abs > 0.0f) ? (max_abs / 127.0f) : 1.0f;
            __m256 vq = _mm256_set1_ps((max_abs > 0.0f) ? (127.0f / max_abs) : 0.0f);
            int8_t *dst = aq_out + (size_t)(m_blk + r) * INTER_DIM;
            for (int d = 0; d < INTER_DIM; d += 32) FLEET_FN(pack_32_floats_to_i8)(&g_tile[r][d], vq, dst + d);
        }
    }
}

FLEET_TARGET static void FLEET_FN(fused_wi_geglu)(
    const float *h_fp32, const int8_t *aq_in, const float *as_in,
    const LinearWeight *Wi, int out_quant_G,
    float *geglu_fp32, int8_t *aq_out, float *as_out, int T
) {
    if (out_quant_G == INTER_DIM) {
        FLEET_FN(fused_wi_geglu_full)(aq_in, as_in, Wi, aq_out, as_out, T);
        return;
    }
    float u_tile[MC_TILE][32] __attribute__((aligned(32)));
    float v_tile[MC_TILE][32] __attribute__((aligned(32)));
    float g64_tile[MC_TILE][64] __attribute__((aligned(32)));
    float row_max[MC_TILE];
    const int K = HIDDEN;
    const int wi_G = vnni_group_size(Wi);
    const int wi_ng = (wi_G > 0) ? (K / wi_G) : 0;
    const int out_ng = (out_quant_G > 0) ? (INTER_DIM / out_quant_G) : 0;
    const __m256 sign_mask = _mm256_set1_ps(-0.0f);

    for (int m_blk = 0; m_blk < T; m_blk += MC_TILE) {
        int mc = (m_blk + MC_TILE <= T) ? MC_TILE : (T - m_blk);
        for (int g32 = 0; g32 < INTER_DIM / 32; g32++) {
            int nu0 = g32 * 2;
            int nv0 = (INTER_DIM / 16) + nu0;
            for (int half = 0; half < 2; half++) {
                int su = nu0 + half, sv = nv0 + half, col = half * 16;
                if (Wi->dtype == DTYPE_FP16_NE) {
                    const uint16_t *Bp = (const uint16_t *)Wi->data;
                    FLEET_FN(strip16_fp16_ne)(h_fp32 + (size_t)m_blk * K, Bp + (size_t)su * K * 16, &u_tile[0][col], mc, 32, K, 0);
                    FLEET_FN(strip16_fp16_ne)(h_fp32 + (size_t)m_blk * K, Bp + (size_t)sv * K * 16, &v_tile[0][col], mc, 32, K, 0);
                } else if (Wi->dtype == DTYPE_VNNI_FULL) {
                    const int8_t *Bq = (const int8_t *)Wi->data;
                    const float *Bs = Wi->scales;
                    FLEET_FN(strip16_vnni_full)(aq_in + (size_t)m_blk * K, as_in + m_blk,
                                                Bq + (size_t)su * (K / 4) * 64, Bs + su * 16, &u_tile[0][col], mc, 32, K, 0);
                    FLEET_FN(strip16_vnni_full)(aq_in + (size_t)m_blk * K, as_in + m_blk,
                                                Bq + (size_t)sv * (K / 4) * 64, Bs + sv * 16, &v_tile[0][col], mc, 32, K, 0);
                } else {
                    const int8_t *Bq = (const int8_t *)Wi->data;
                    const float *Bs = Wi->scales;
                    FLEET_FN(strip16_vnni_grouped)(aq_in + (size_t)m_blk * K, as_in + (size_t)m_blk * wi_ng,
                                                   Bq + (size_t)su * (K / 4) * 64, Bs + (size_t)su * wi_ng * 16,
                                                   &u_tile[0][col], mc, 32, K, wi_G, 0);
                    FLEET_FN(strip16_vnni_grouped)(aq_in + (size_t)m_blk * K, as_in + (size_t)m_blk * wi_ng,
                                                   Bq + (size_t)sv * (K / 4) * 64, Bs + (size_t)sv * wi_ng * 16,
                                                   &v_tile[0][col], mc, 32, K, wi_G, 0);
                }
            }
            int col_out = g32 * 32;
            if (out_quant_G == 32) {
                for (int r = 0; r < mc; r++) {
                    float y32[32] __attribute__((aligned(32)));
                    __m256 vmax = _mm256_setzero_ps();
                    for (int d = 0; d < 32; d += 8) {
                        __m256 y = _mm256_mul_ps(FLEET_FN(fast_gelu_exact_avx2)(_mm256_load_ps(&u_tile[r][d])),
                                                 _mm256_load_ps(&v_tile[r][d]));
                        _mm256_store_ps(y32 + d, y);
                        vmax = _mm256_max_ps(vmax, _mm256_andnot_ps(sign_mask, y));
                    }
                    float max_abs = FLEET_FN(hmax256_ps)(vmax);
                    as_out[(size_t)(m_blk + r) * out_ng + g32] = (max_abs > 0.0f) ? (max_abs / 127.0f) : 1.0f;
                    __m256 vq = _mm256_set1_ps((max_abs > 0.0f) ? (127.0f / max_abs) : 0.0f);
                    FLEET_FN(pack_32_floats_to_i8)(y32, vq, aq_out + (size_t)(m_blk + r) * INTER_DIM + col_out);
                }
            } else if (out_quant_G == 64) {
                int half64 = (g32 & 1) * 32;
                for (int r = 0; r < mc; r++) {
                    __m256 vmax = _mm256_setzero_ps();
                    for (int d = 0; d < 32; d += 8) {
                        __m256 y = _mm256_mul_ps(FLEET_FN(fast_gelu_exact_avx2)(_mm256_load_ps(&u_tile[r][d])),
                                                 _mm256_load_ps(&v_tile[r][d]));
                        _mm256_store_ps(&g64_tile[r][half64 + d], y);
                        vmax = _mm256_max_ps(vmax, _mm256_andnot_ps(sign_mask, y));
                    }
                    float m32 = FLEET_FN(hmax256_ps)(vmax);
                    if (!(g32 & 1)) {
                        row_max[r] = m32;
                    } else {
                        float max_abs = (m32 > row_max[r]) ? m32 : row_max[r];
                        int g64 = g32 >> 1;
                        as_out[(size_t)(m_blk + r) * out_ng + g64] = (max_abs > 0.0f) ? (max_abs / 127.0f) : 1.0f;
                        __m256 vq = _mm256_set1_ps((max_abs > 0.0f) ? (127.0f / max_abs) : 0.0f);
                        int8_t *dst = aq_out + (size_t)(m_blk + r) * INTER_DIM + g64 * 64;
                        FLEET_FN(pack_32_floats_to_i8)(&g64_tile[r][0], vq, dst);
                        FLEET_FN(pack_32_floats_to_i8)(&g64_tile[r][32], vq, dst + 32);
                    }
                }
            } else {
                for (int r = 0; r < mc; r++) {
                    float *dst = geglu_fp32 + (size_t)(m_blk + r) * INTER_DIM + col_out;
                    for (int d = 0; d < 32; d += 8) {
                        _mm256_store_ps(dst + d, _mm256_mul_ps(FLEET_FN(fast_gelu_exact_avx2)(_mm256_load_ps(&u_tile[r][d])),
                                                               _mm256_load_ps(&v_tile[r][d])));
                    }
                }
            }
        }
    }
}

/* ==================== Per-Head L1/L2-Resident 6x16 Tiled Attention ==================== */

FLEET_TARGET static void FLEET_FN(attention_sequence)(
    const FleetModel *m, const float *qkv_seq, float *out_seq, int L, int is_local,
    float *qh, float *kh_t, float *vh_p
) {
    const int n_ktiles = (L + 15) / 16;
    float scores[6][MAX_SEQ_LEN] __attribute__((aligned(32)));

    for (int h = 0; h < NUM_HEADS; h++) {
        if (L & 15) memset(kh_t + (size_t)(n_ktiles - 1) * HEAD_DIM * 16, 0, HEAD_DIM * 16 * sizeof(float));
        for (int t = 0; t < L; t++) {
            const float *row = qkv_seq + (size_t)t * (3 * HIDDEN);
            const float *q_in = row + h * HEAD_DIM;
            const float *k_in = row + HIDDEN + h * HEAD_DIM;
            const float *v_in = row + 2 * HIDDEN + h * HEAD_DIM;
            const float *cq = m->cos_q[t], *sq = m->sin_q[t];
            const float *ck = m->cos_tab[t], *sk = m->sin_tab[t];
            float *q_out = qh + (size_t)t * HEAD_DIM;
            float *k_tile = kh_t + (size_t)(t >> 4) * HEAD_DIM * 16 + (t & 15);
            float k_rot[HEAD_DIM] __attribute__((aligned(32)));
            for (int d = 0; d < 32; d += 8) {
                __m256 q0 = _mm256_loadu_ps(q_in + d), q1 = _mm256_loadu_ps(q_in + d + 32);
                __m256 vcq = _mm256_load_ps(cq + d), vsq = _mm256_load_ps(sq + d);
                _mm256_store_ps(q_out + d,      _mm256_fnmadd_ps(q1, vsq, _mm256_mul_ps(q0, vcq)));
                _mm256_store_ps(q_out + d + 32, _mm256_fmadd_ps(q0, vsq, _mm256_mul_ps(q1, vcq)));

                __m256 k0 = _mm256_loadu_ps(k_in + d), k1 = _mm256_loadu_ps(k_in + d + 32);
                __m256 vck = _mm256_load_ps(ck + d), vsk = _mm256_load_ps(sk + d);
                _mm256_store_ps(k_rot + d,      _mm256_fnmadd_ps(k1, vsk, _mm256_mul_ps(k0, vck)));
                _mm256_store_ps(k_rot + d + 32, _mm256_fmadd_ps(k0, vsk, _mm256_mul_ps(k1, vck)));
            }
            for (int d = 0; d < HEAD_DIM; d++) k_tile[d * 16] = k_rot[d];
            for (int c = 0; c < 4; c++) {
                float *vp = vh_p + ((size_t)c * L + t) * 16;
                _mm256_store_ps(vp,     _mm256_loadu_ps(v_in + c * 16));
                _mm256_store_ps(vp + 8, _mm256_loadu_ps(v_in + c * 16 + 8));
            }
        }

        for (int i0 = 0; i0 < L; i0 += 6) {
            int mb = (i0 + 6 <= L) ? 6 : (L - i0);
            int kt_start = is_local ? ((i0 > LOCAL_WIN) ? (i0 - LOCAL_WIN) >> 4 : 0) : 0;
            int kt_end   = is_local ? (((i0 + mb - 1 + LOCAL_WIN) >> 4) + 1) : n_ktiles;
            if (kt_end > n_ktiles) kt_end = n_ktiles;

            if (mb == 6) {
                const float *q0 = qh + (size_t)(i0 + 0) * HEAD_DIM;
                const float *q1 = qh + (size_t)(i0 + 1) * HEAD_DIM;
                const float *q2 = qh + (size_t)(i0 + 2) * HEAD_DIM;
                const float *q3 = qh + (size_t)(i0 + 3) * HEAD_DIM;
                const float *q4 = qh + (size_t)(i0 + 4) * HEAD_DIM;
                const float *q5 = qh + (size_t)(i0 + 5) * HEAD_DIM;
                for (int kt = kt_start; kt < kt_end; kt++) {
                    const float *kp = kh_t + (size_t)kt * HEAD_DIM * 16;
                    __m256 c00=_mm256_setzero_ps(), c01=_mm256_setzero_ps();
                    __m256 c10=_mm256_setzero_ps(), c11=_mm256_setzero_ps();
                    __m256 c20=_mm256_setzero_ps(), c21=_mm256_setzero_ps();
                    __m256 c30=_mm256_setzero_ps(), c31=_mm256_setzero_ps();
                    __m256 c40=_mm256_setzero_ps(), c41=_mm256_setzero_ps();
                    __m256 c50=_mm256_setzero_ps(), c51=_mm256_setzero_ps();
                    for (int d = 0; d < HEAD_DIM; d++) {
                        __m256 k0 = _mm256_load_ps(kp + d * 16);
                        __m256 k1 = _mm256_load_ps(kp + d * 16 + 8);
                        __m256 t;
                        t = _mm256_broadcast_ss(q0 + d); c00 = _mm256_fmadd_ps(t, k0, c00); c01 = _mm256_fmadd_ps(t, k1, c01);
                        t = _mm256_broadcast_ss(q1 + d); c10 = _mm256_fmadd_ps(t, k0, c10); c11 = _mm256_fmadd_ps(t, k1, c11);
                        t = _mm256_broadcast_ss(q2 + d); c20 = _mm256_fmadd_ps(t, k0, c20); c21 = _mm256_fmadd_ps(t, k1, c21);
                        t = _mm256_broadcast_ss(q3 + d); c30 = _mm256_fmadd_ps(t, k0, c30); c31 = _mm256_fmadd_ps(t, k1, c31);
                        t = _mm256_broadcast_ss(q4 + d); c40 = _mm256_fmadd_ps(t, k0, c40); c41 = _mm256_fmadd_ps(t, k1, c41);
                        t = _mm256_broadcast_ss(q5 + d); c50 = _mm256_fmadd_ps(t, k0, c50); c51 = _mm256_fmadd_ps(t, k1, c51);
                    }
                    int j = kt * 16;
                    _mm256_store_ps(scores[0] + j, c00); _mm256_store_ps(scores[0] + j + 8, c01);
                    _mm256_store_ps(scores[1] + j, c10); _mm256_store_ps(scores[1] + j + 8, c11);
                    _mm256_store_ps(scores[2] + j, c20); _mm256_store_ps(scores[2] + j + 8, c21);
                    _mm256_store_ps(scores[3] + j, c30); _mm256_store_ps(scores[3] + j + 8, c31);
                    _mm256_store_ps(scores[4] + j, c40); _mm256_store_ps(scores[4] + j + 8, c41);
                    _mm256_store_ps(scores[5] + j, c50); _mm256_store_ps(scores[5] + j + 8, c51);
                }
            } else {
                for (int r = 0; r < mb; r++) {
                    const float *qr = qh + (size_t)(i0 + r) * HEAD_DIM;
                    for (int kt = kt_start; kt < kt_end; kt++) {
                        const float *kp = kh_t + (size_t)kt * HEAD_DIM * 16;
                        __m256 c0 = _mm256_setzero_ps(), c1 = _mm256_setzero_ps();
                        for (int d = 0; d < HEAD_DIM; d++) {
                            __m256 t = _mm256_broadcast_ss(qr + d);
                            c0 = _mm256_fmadd_ps(t, _mm256_load_ps(kp + d * 16), c0);
                            c1 = _mm256_fmadd_ps(t, _mm256_load_ps(kp + d * 16 + 8), c1);
                        }
                        _mm256_store_ps(scores[r] + kt * 16, c0);
                        _mm256_store_ps(scores[r] + kt * 16 + 8, c1);
                    }
                }
            }

            int span_j0 = kt_start * 16;
            int span_j1 = kt_end * 16;
            if (span_j1 > L) span_j1 = L;
            for (int r = 0; r < mb; r++) {
                int qi = i0 + r;
                int j0 = is_local ? (qi > LOCAL_WIN ? qi - LOCAL_WIN : 0) : 0;
                int j1 = is_local ? (qi + LOCAL_WIN + 1 < L ? qi + LOCAL_WIN + 1 : L) : L;
                float *sr = scores[r];
                for (int j = span_j0; j < j0; j++) sr[j] = 0.0f;
                for (int j = j1; j < span_j1; j++) sr[j] = 0.0f;

                float max_s = -1e30f;
                int j = j0;
                if (j1 - j0 >= 8) {
                    __m256 vmax = _mm256_set1_ps(-1e30f);
                    for (; j + 8 <= j1; j += 8) vmax = _mm256_max_ps(vmax, _mm256_loadu_ps(sr + j));
                    max_s = FLEET_FN(hmax256_ps)(vmax);
                }
                for (; j < j1; j++) if (sr[j] > max_s) max_s = sr[j];

                __m256 vmax = _mm256_set1_ps(max_s), vsum = _mm256_setzero_ps();
                j = j0;
                for (; j + 8 <= j1; j += 8) {
                    __m256 e = FLEET_FN(fast_exp_avx2)(_mm256_sub_ps(_mm256_loadu_ps(sr + j), vmax));
                    _mm256_storeu_ps(sr + j, e);
                    vsum = _mm256_add_ps(vsum, e);
                }
                float sum = FLEET_FN(hsum256_ps)(vsum);
                for (; j < j1; j++) { float e = expf(sr[j] - max_s); sr[j] = e; sum += e; }
                float inv = 1.0f / sum;
                __m256 vinv = _mm256_set1_ps(inv);
                j = j0;
                for (; j + 8 <= j1; j += 8) _mm256_storeu_ps(sr + j, _mm256_mul_ps(_mm256_loadu_ps(sr + j), vinv));
                for (; j < j1; j++) sr[j] *= inv;
            }

            for (int c = 0; c < 4; c++) {
                const float *vp = vh_p + (size_t)c * L * 16;
                int col = h * HEAD_DIM + c * 16;
                if (mb == 6) {
                    __m256 o00=_mm256_setzero_ps(), o01=_mm256_setzero_ps();
                    __m256 o10=_mm256_setzero_ps(), o11=_mm256_setzero_ps();
                    __m256 o20=_mm256_setzero_ps(), o21=_mm256_setzero_ps();
                    __m256 o30=_mm256_setzero_ps(), o31=_mm256_setzero_ps();
                    __m256 o40=_mm256_setzero_ps(), o41=_mm256_setzero_ps();
                    __m256 o50=_mm256_setzero_ps(), o51=_mm256_setzero_ps();
                    for (int j = span_j0; j < span_j1; j++) {
                        __m256 v0 = _mm256_load_ps(vp + (size_t)j * 16);
                        __m256 v1 = _mm256_load_ps(vp + (size_t)j * 16 + 8);
                        __m256 p;
                        p = _mm256_broadcast_ss(scores[0] + j); o00 = _mm256_fmadd_ps(p, v0, o00); o01 = _mm256_fmadd_ps(p, v1, o01);
                        p = _mm256_broadcast_ss(scores[1] + j); o10 = _mm256_fmadd_ps(p, v0, o10); o11 = _mm256_fmadd_ps(p, v1, o11);
                        p = _mm256_broadcast_ss(scores[2] + j); o20 = _mm256_fmadd_ps(p, v0, o20); o21 = _mm256_fmadd_ps(p, v1, o21);
                        p = _mm256_broadcast_ss(scores[3] + j); o30 = _mm256_fmadd_ps(p, v0, o30); o31 = _mm256_fmadd_ps(p, v1, o31);
                        p = _mm256_broadcast_ss(scores[4] + j); o40 = _mm256_fmadd_ps(p, v0, o40); o41 = _mm256_fmadd_ps(p, v1, o41);
                        p = _mm256_broadcast_ss(scores[5] + j); o50 = _mm256_fmadd_ps(p, v0, o50); o51 = _mm256_fmadd_ps(p, v1, o51);
                    }
                    _mm256_storeu_ps(out_seq + (size_t)(i0+0)*HIDDEN + col, o00); _mm256_storeu_ps(out_seq + (size_t)(i0+0)*HIDDEN + col + 8, o01);
                    _mm256_storeu_ps(out_seq + (size_t)(i0+1)*HIDDEN + col, o10); _mm256_storeu_ps(out_seq + (size_t)(i0+1)*HIDDEN + col + 8, o11);
                    _mm256_storeu_ps(out_seq + (size_t)(i0+2)*HIDDEN + col, o20); _mm256_storeu_ps(out_seq + (size_t)(i0+2)*HIDDEN + col + 8, o21);
                    _mm256_storeu_ps(out_seq + (size_t)(i0+3)*HIDDEN + col, o30); _mm256_storeu_ps(out_seq + (size_t)(i0+3)*HIDDEN + col + 8, o31);
                    _mm256_storeu_ps(out_seq + (size_t)(i0+4)*HIDDEN + col, o40); _mm256_storeu_ps(out_seq + (size_t)(i0+4)*HIDDEN + col + 8, o41);
                    _mm256_storeu_ps(out_seq + (size_t)(i0+5)*HIDDEN + col, o50); _mm256_storeu_ps(out_seq + (size_t)(i0+5)*HIDDEN + col + 8, o51);
                } else {
                    for (int r = 0; r < mb; r++) {
                        __m256 o0 = _mm256_setzero_ps(), o1 = _mm256_setzero_ps();
                        for (int j = span_j0; j < span_j1; j++) {
                            __m256 p = _mm256_broadcast_ss(scores[r] + j);
                            o0 = _mm256_fmadd_ps(p, _mm256_load_ps(vp + (size_t)j * 16), o0);
                            o1 = _mm256_fmadd_ps(p, _mm256_load_ps(vp + (size_t)j * 16 + 8), o1);
                        }
                        _mm256_storeu_ps(out_seq + (size_t)(i0 + r) * HIDDEN + col, o0);
                        _mm256_storeu_ps(out_seq + (size_t)(i0 + r) * HIDDEN + col + 8, o1);
                    }
                }
            }
        }
    }
}

#if FLEET_USE_ARL
FLEET_TARGET static inline void FLEET_FN(pack_32_floats_to_u8)(const float *p, __m256 v255, uint8_t *dst) {
    const __m256 vlo = _mm256_setzero_ps();
    const __m256i perm = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
    __m256i q0 = _mm256_cvtps_epi32(_mm256_min_ps(v255, _mm256_max_ps(vlo, _mm256_mul_ps(_mm256_loadu_ps(p + 0),  v255))));
    __m256i q1 = _mm256_cvtps_epi32(_mm256_min_ps(v255, _mm256_max_ps(vlo, _mm256_mul_ps(_mm256_loadu_ps(p + 8),  v255))));
    __m256i q2 = _mm256_cvtps_epi32(_mm256_min_ps(v255, _mm256_max_ps(vlo, _mm256_mul_ps(_mm256_loadu_ps(p + 16), v255))));
    __m256i q3 = _mm256_cvtps_epi32(_mm256_min_ps(v255, _mm256_max_ps(vlo, _mm256_mul_ps(_mm256_loadu_ps(p + 24), v255))));
    __m256i p01 = _mm256_packus_epi32(q0, q1);
    __m256i p23 = _mm256_packus_epi32(q2, q3);
    __m256i b = _mm256_packus_epi16(p01, p23);
    _mm256_storeu_si256((__m256i *)dst, _mm256_permutevar8x32_epi32(b, perm));
}

FLEET_TARGET static inline __m128i FLEET_FN(quant_16_floats_to_i8_vec)(
    const float *vp, __m256 inv0, __m256 inv1, __m256 vlo, __m256 vhi
) {
    __m256i i0 = _mm256_cvtps_epi32(_mm256_max_ps(vlo, _mm256_min_ps(vhi, _mm256_mul_ps(_mm256_loadu_ps(vp),     inv0))));
    __m256i i1 = _mm256_cvtps_epi32(_mm256_max_ps(vlo, _mm256_min_ps(vhi, _mm256_mul_ps(_mm256_loadu_ps(vp + 8), inv1))));
    __m256i p16 = _mm256_packs_epi32(i0, i1);
    __m128i lo = _mm256_castsi256_si128(p16);
    __m128i hi = _mm256_extracti128_si256(p16, 1);
    return _mm_shuffle_epi32(_mm_packs_epi16(lo, hi), _MM_SHUFFLE(3, 1, 2, 0));
}

FLEET_TARGET static void FLEET_FN(attention_sequence_vnni)(
    const FleetModel *m, const float *qkv_seq, float *out_seq, int L, int is_local,
    int8_t *qh_q, float *sq_buf, int8_t *kh_q, float *sk_buf, int8_t *vh_q, float *sv_buf
) {
    const int n_ktiles = (L + 15) / 16;
    const int n_k4 = (L + 3) / 4;
    const __m256 sign_mask = _mm256_set1_ps(-0.0f);
    const __m256 v_lo = _mm256_set1_ps(-127.0f), v_hi = _mm256_set1_ps(127.0f);
    float scores[6][MAX_SEQ_LEN] __attribute__((aligned(32)));
    uint8_t p_u8[6][MAX_SEQ_LEN + 4] __attribute__((aligned(32)));
    float sp[6];

    for (int h = 0; h < NUM_HEADS; h++) {
        if (L & 15) {
            memset(kh_q + (size_t)(n_ktiles - 1) * 16 * 64, 0, 16 * 64);
            for (int j = L; j < n_ktiles * 16; j++) sk_buf[j] = 0.0f;
        }
        __m256 vmax_v[8];
        for (int c = 0; c < 8; c++) vmax_v[c] = _mm256_setzero_ps();

        for (int t = 0; t < L; t++) {
            const float *row = qkv_seq + (size_t)t * (3 * HIDDEN);
            const float *q_in = row + h * HEAD_DIM;
            const float *k_in = row + HIDDEN + h * HEAD_DIM;
            const float *v_in = row + 2 * HIDDEN + h * HEAD_DIM;
            const float *cq = m->cos_q[t], *sq = m->sin_q[t];
            const float *ck = m->cos_tab[t], *sk = m->sin_tab[t];

            float q_rot[HEAD_DIM] __attribute__((aligned(32)));
            float k_rot[HEAD_DIM] __attribute__((aligned(32)));
            __m256 vmq = _mm256_setzero_ps(), vmk = _mm256_setzero_ps();
            for (int d = 0; d < 32; d += 8) {
                __m256 q0 = _mm256_loadu_ps(q_in + d), q1 = _mm256_loadu_ps(q_in + d + 32);
                __m256 vcq = _mm256_load_ps(cq + d), vsq = _mm256_load_ps(sq + d);
                __m256 rq0 = _mm256_fnmadd_ps(q1, vsq, _mm256_mul_ps(q0, vcq));
                __m256 rq1 = _mm256_fmadd_ps(q0, vsq, _mm256_mul_ps(q1, vcq));
                _mm256_store_ps(q_rot + d, rq0); _mm256_store_ps(q_rot + d + 32, rq1);
                vmq = _mm256_max_ps(vmq, _mm256_max_ps(_mm256_andnot_ps(sign_mask, rq0), _mm256_andnot_ps(sign_mask, rq1)));

                __m256 k0 = _mm256_loadu_ps(k_in + d), k1 = _mm256_loadu_ps(k_in + d + 32);
                __m256 vck = _mm256_load_ps(ck + d), vsk = _mm256_load_ps(sk + d);
                __m256 rk0 = _mm256_fnmadd_ps(k1, vsk, _mm256_mul_ps(k0, vck));
                __m256 rk1 = _mm256_fmadd_ps(k0, vsk, _mm256_mul_ps(k1, vck));
                _mm256_store_ps(k_rot + d, rk0); _mm256_store_ps(k_rot + d + 32, rk1);
                vmk = _mm256_max_ps(vmk, _mm256_max_ps(_mm256_andnot_ps(sign_mask, rk0), _mm256_andnot_ps(sign_mask, rk1)));
            }
            for (int c = 0; c < 8; c++) {
                vmax_v[c] = _mm256_max_ps(vmax_v[c], _mm256_andnot_ps(sign_mask, _mm256_loadu_ps(v_in + c * 8)));
            }
            float mq = FLEET_FN(hmax256_ps)(vmq), mk = FLEET_FN(hmax256_ps)(vmk);
            sq_buf[t] = (mq > 0.0f) ? (mq / 127.0f) : 1.0f;
            sk_buf[t] = (mk > 0.0f) ? (mk / 127.0f) : 1.0f;
            __m256 inv_q = _mm256_set1_ps((mq > 0.0f) ? (127.0f / mq) : 0.0f);
            __m256 inv_k = _mm256_set1_ps((mk > 0.0f) ? (127.0f / mk) : 0.0f);
            int8_t *qp = qh_q + (size_t)t * HEAD_DIM;
            FLEET_FN(pack_32_floats_to_i8)(q_rot, inv_q, qp);
            FLEET_FN(pack_32_floats_to_i8)(q_rot + 32, inv_q, qp + 32);

            int8_t k_i8[HEAD_DIM] __attribute__((aligned(32)));
            FLEET_FN(pack_32_floats_to_i8)(k_rot, inv_k, k_i8);
            FLEET_FN(pack_32_floats_to_i8)(k_rot + 32, inv_k, k_i8 + 32);
            int kt = t >> 4, kl = t & 15;
            int half = kl >> 3, lane = kl & 7;
            int8_t *kt_base = kh_q + (size_t)kt * 16 * 64 + half * 32 + lane * 4;
            const int32_t *k32 = (const int32_t *)k_i8;
            for (int d4 = 0; d4 < 16; d4++) *(int32_t *)(kt_base + d4 * 64) = k32[d4];
        }

        float inv_v[HEAD_DIM] __attribute__((aligned(32)));
        for (int c = 0; c < 8; c++) {
            float tmp[8]; _mm256_storeu_ps(tmp, vmax_v[c]);
            for (int u = 0; u < 8; u++) {
                float mv = tmp[u];
                sv_buf[c * 8 + u] = (mv > 0.0f) ? (mv / 127.0f) : 1.0f;
                inv_v[c * 8 + u] = (mv > 0.0f) ? (127.0f / mv) : 0.0f;
            }
        }
        if (L & 3) {
            for (int c = 0; c < 4; c++) memset(vh_q + ((size_t)c * n_k4 + (n_k4 - 1)) * 64, 0, 64);
        }
        int t = 0;
        for (; t + 4 <= L; t += 4) {
            int j4 = t >> 2;
            const float *v0 = qkv_seq + (size_t)(t + 0) * (3 * HIDDEN) + 2 * HIDDEN + h * HEAD_DIM;
            const float *v1 = qkv_seq + (size_t)(t + 1) * (3 * HIDDEN) + 2 * HIDDEN + h * HEAD_DIM;
            const float *v2 = qkv_seq + (size_t)(t + 2) * (3 * HIDDEN) + 2 * HIDDEN + h * HEAD_DIM;
            const float *v3 = qkv_seq + (size_t)(t + 3) * (3 * HIDDEN) + 2 * HIDDEN + h * HEAD_DIM;
            for (int c = 0; c < 4; c++) {
                __m256 iv0 = _mm256_load_ps(inv_v + c * 16);
                __m256 iv1 = _mm256_load_ps(inv_v + c * 16 + 8);
                __m128i r0 = FLEET_FN(quant_16_floats_to_i8_vec)(v0 + c * 16, iv0, iv1, v_lo, v_hi);
                __m128i r1 = FLEET_FN(quant_16_floats_to_i8_vec)(v1 + c * 16, iv0, iv1, v_lo, v_hi);
                __m128i r2 = FLEET_FN(quant_16_floats_to_i8_vec)(v2 + c * 16, iv0, iv1, v_lo, v_hi);
                __m128i r3 = FLEET_FN(quant_16_floats_to_i8_vec)(v3 + c * 16, iv0, iv1, v_lo, v_hi);
                __m128i t01_l = _mm_unpacklo_epi8(r0, r1), t23_l = _mm_unpacklo_epi8(r2, r3);
                __m128i t01_h = _mm_unpackhi_epi8(r0, r1), t23_h = _mm_unpackhi_epi8(r2, r3);
                int8_t *dst = vh_q + ((size_t)c * n_k4 + j4) * 64;
                _mm_storeu_si128((__m128i *)(dst + 0),  _mm_unpacklo_epi16(t01_l, t23_l));
                _mm_storeu_si128((__m128i *)(dst + 16), _mm_unpackhi_epi16(t01_l, t23_l));
                _mm_storeu_si128((__m128i *)(dst + 32), _mm_unpacklo_epi16(t01_h, t23_h));
                _mm_storeu_si128((__m128i *)(dst + 48), _mm_unpackhi_epi16(t01_h, t23_h));
            }
        }
        for (; t < L; t++) {
            const float *v_in = qkv_seq + (size_t)t * (3 * HIDDEN) + 2 * HIDDEN + h * HEAD_DIM;
            int j4 = t >> 2, jl = t & 3;
            for (int c = 0; c < 4; c++) {
                const float *vp = v_in + c * 16;
                __m256i i0 = _mm256_cvtps_epi32(_mm256_max_ps(v_lo, _mm256_min_ps(v_hi, _mm256_mul_ps(_mm256_loadu_ps(vp),     _mm256_load_ps(inv_v + c * 16)))));
                __m256i i1 = _mm256_cvtps_epi32(_mm256_max_ps(v_lo, _mm256_min_ps(v_hi, _mm256_mul_ps(_mm256_loadu_ps(vp + 8), _mm256_load_ps(inv_v + c * 16 + 8)))));
                int32_t qv[16];
                _mm256_storeu_si256((__m256i *)qv, i0);
                _mm256_storeu_si256((__m256i *)(qv + 8), i1);
                int8_t *dst = vh_q + ((size_t)c * n_k4 + j4) * 64 + jl;
                for (int lane = 0; lane < 8; lane++) {
                    dst[lane * 4] = (int8_t)qv[lane];
                    dst[32 + lane * 4] = (int8_t)qv[8 + lane];
                }
            }
        }

        for (int i0 = 0; i0 < L; i0 += 6) {
            int mb = (i0 + 6 <= L) ? 6 : (L - i0);
            int kt_start = is_local ? ((i0 > LOCAL_WIN) ? (i0 - LOCAL_WIN) >> 4 : 0) : 0;
            int kt_end   = is_local ? (((i0 + mb - 1 + LOCAL_WIN) >> 4) + 1) : n_ktiles;
            if (kt_end > n_ktiles) kt_end = n_ktiles;

            for (int kt = kt_start; kt < kt_end; kt++) {
                FLEET_FN(strip16_vnni_full)(qh_q + (size_t)i0 * HEAD_DIM, sq_buf + i0,
                                            kh_q + (size_t)kt * 16 * 64, sk_buf + kt * 16,
                                            &scores[0][kt * 16], mb, MAX_SEQ_LEN, HEAD_DIM, 0);
            }

            int span_j0 = kt_start * 16;
            int span_j1 = kt_end * 16;
            if (span_j1 > L) span_j1 = L;
            int j4_start = span_j0 >> 2;
            int j4_end = (span_j1 + 3) >> 2;
            int span_pad_end = j4_end * 4;
            for (int r = 0; r < mb; r++) {
                int qi = i0 + r;
                int j0 = is_local ? (qi > LOCAL_WIN ? qi - LOCAL_WIN : 0) : 0;
                int j1 = is_local ? (qi + LOCAL_WIN + 1 < L ? qi + LOCAL_WIN + 1 : L) : L;
                float *sr = scores[r];
                float max_s = -1e30f;
                int j = j0;
                if (j1 - j0 >= 8) {
                    __m256 vmax = _mm256_set1_ps(-1e30f);
                    for (; j + 8 <= j1; j += 8) vmax = _mm256_max_ps(vmax, _mm256_loadu_ps(sr + j));
                    max_s = FLEET_FN(hmax256_ps)(vmax);
                }
                for (; j < j1; j++) if (sr[j] > max_s) max_s = sr[j];

                __m256 vmax = _mm256_set1_ps(max_s), vsum = _mm256_setzero_ps();
                j = j0;
                for (; j + 8 <= j1; j += 8) {
                    __m256 e = FLEET_FN(fast_exp_avx2)(_mm256_sub_ps(_mm256_loadu_ps(sr + j), vmax));
                    _mm256_storeu_ps(sr + j, e);
                    vsum = _mm256_add_ps(vsum, e);
                }
                float sum = FLEET_FN(hsum256_ps)(vsum);
                for (; j < j1; j++) { float e = expf(sr[j] - max_s); sr[j] = e; sum += e; }

                sp[r] = 1.0f / (255.0f * sum);
                uint8_t *pr = p_u8[r];
                for (int k = j4_start * 4; k < j0; k++) pr[k] = 0;
                for (int k = j1; k < span_pad_end; k++) pr[k] = 0;
                __m256 v255 = _mm256_set1_ps(255.0f);
                j = j0;
                for (; j + 32 <= j1; j += 32) FLEET_FN(pack_32_floats_to_u8)(sr + j, v255, pr + j);
                for (; j < j1; j++) {
                    int v = (int)lrintf(sr[j] * 255.0f);
                    pr[j] = (uint8_t)(v < 0 ? 0 : (v > 255 ? 255 : v));
                }
            }

            for (int c = 0; c < 4; c++) {
                const int8_t *vp = vh_q + (size_t)c * n_k4 * 64;
                const __m256 sv0 = _mm256_load_ps(sv_buf + c * 16);
                const __m256 sv1 = _mm256_load_ps(sv_buf + c * 16 + 8);
                int col = h * HEAD_DIM + c * 16;
                if (mb == 6) {
                    __m256i i00=_mm256_setzero_si256(), i01=_mm256_setzero_si256();
                    __m256i i10=_mm256_setzero_si256(), i11=_mm256_setzero_si256();
                    __m256i i20=_mm256_setzero_si256(), i21=_mm256_setzero_si256();
                    __m256i i30=_mm256_setzero_si256(), i31=_mm256_setzero_si256();
                    __m256i i40=_mm256_setzero_si256(), i41=_mm256_setzero_si256();
                    __m256i i50=_mm256_setzero_si256(), i51=_mm256_setzero_si256();
                    const int32_t *p0 = (const int32_t *)p_u8[0];
                    const int32_t *p1 = (const int32_t *)p_u8[1];
                    const int32_t *p2 = (const int32_t *)p_u8[2];
                    const int32_t *p3 = (const int32_t *)p_u8[3];
                    const int32_t *p4 = (const int32_t *)p_u8[4];
                    const int32_t *p5 = (const int32_t *)p_u8[5];
                    for (int j4 = j4_start; j4 < j4_end; j4++) {
                        const int8_t *bp = vp + (size_t)j4 * 64;
                        __m256i b0 = _mm256_load_si256((const __m256i *)bp);
                        __m256i b1 = _mm256_load_si256((const __m256i *)(bp + 32));
                        __m256i t;
                        t = _mm256_set1_epi32(p0[j4]); i00 = _mm256_dpbusd_epi32(i00, t, b0); i01 = _mm256_dpbusd_epi32(i01, t, b1);
                        t = _mm256_set1_epi32(p1[j4]); i10 = _mm256_dpbusd_epi32(i10, t, b0); i11 = _mm256_dpbusd_epi32(i11, t, b1);
                        t = _mm256_set1_epi32(p2[j4]); i20 = _mm256_dpbusd_epi32(i20, t, b0); i21 = _mm256_dpbusd_epi32(i21, t, b1);
                        t = _mm256_set1_epi32(p3[j4]); i30 = _mm256_dpbusd_epi32(i30, t, b0); i31 = _mm256_dpbusd_epi32(i31, t, b1);
                        t = _mm256_set1_epi32(p4[j4]); i40 = _mm256_dpbusd_epi32(i40, t, b0); i41 = _mm256_dpbusd_epi32(i41, t, b1);
                        t = _mm256_set1_epi32(p5[j4]); i50 = _mm256_dpbusd_epi32(i50, t, b0); i51 = _mm256_dpbusd_epi32(i51, t, b1);
                    }
                    #define EMIT_PV(r, lo, hi) do { \
                        __m256 sr = _mm256_broadcast_ss(&sp[r]); \
                        float *op = out_seq + (size_t)(i0 + (r)) * HIDDEN + col; \
                        _mm256_storeu_ps(op,     _mm256_mul_ps(_mm256_cvtepi32_ps(lo), _mm256_mul_ps(sr, sv0))); \
                        _mm256_storeu_ps(op + 8, _mm256_mul_ps(_mm256_cvtepi32_ps(hi), _mm256_mul_ps(sr, sv1))); \
                    } while (0)
                    EMIT_PV(0, i00, i01); EMIT_PV(1, i10, i11); EMIT_PV(2, i20, i21);
                    EMIT_PV(3, i30, i31); EMIT_PV(4, i40, i41); EMIT_PV(5, i50, i51);
                    #undef EMIT_PV
                } else {
                    for (int r = 0; r < mb; r++) {
                        __m256i i0v = _mm256_setzero_si256(), i1v = _mm256_setzero_si256();
                        const int32_t *pr = (const int32_t *)p_u8[r];
                        for (int j4 = j4_start; j4 < j4_end; j4++) {
                            const int8_t *bp = vp + (size_t)j4 * 64;
                            __m256i t = _mm256_set1_epi32(pr[j4]);
                            i0v = _mm256_dpbusd_epi32(i0v, t, _mm256_load_si256((const __m256i *)bp));
                            i1v = _mm256_dpbusd_epi32(i1v, t, _mm256_load_si256((const __m256i *)(bp + 32)));
                        }
                        __m256 sr = _mm256_broadcast_ss(&sp[r]);
                        float *op = out_seq + (size_t)(i0 + r) * HIDDEN + col;
                        _mm256_storeu_ps(op,     _mm256_mul_ps(_mm256_cvtepi32_ps(i0v), _mm256_mul_ps(sr, sv0)));
                        _mm256_storeu_ps(op + 8, _mm256_mul_ps(_mm256_cvtepi32_ps(i1v), _mm256_mul_ps(sr, sv1)));
                    }
                }
            }
        }
    }
}
#endif

FLEET_TARGET static inline void FLEET_FN(attend_cls_row)(
    const float *q, const float *K, const float *V, int L, float *out
) {
    float scores[MAX_SEQ_LEN] __attribute__((aligned(32)));
    const __m256 q0 = _mm256_load_ps(q + 0),  q1 = _mm256_load_ps(q + 8);
    const __m256 q2 = _mm256_load_ps(q + 16), q3 = _mm256_load_ps(q + 24);
    const __m256 q4 = _mm256_load_ps(q + 32), q5 = _mm256_load_ps(q + 40);
    const __m256 q6 = _mm256_load_ps(q + 48), q7 = _mm256_load_ps(q + 56);
    float max_s = -1e30f;
    for (int j = 0; j < L; j++) {
        const float *kj = K + (size_t)j * HEAD_DIM;
        __m256 a0 = _mm256_mul_ps(q0, _mm256_load_ps(kj + 0));
        __m256 a1 = _mm256_mul_ps(q1, _mm256_load_ps(kj + 8));
        __m256 a2 = _mm256_mul_ps(q2, _mm256_load_ps(kj + 16));
        __m256 a3 = _mm256_mul_ps(q3, _mm256_load_ps(kj + 24));
        a0 = _mm256_fmadd_ps(q4, _mm256_load_ps(kj + 32), a0);
        a1 = _mm256_fmadd_ps(q5, _mm256_load_ps(kj + 40), a1);
        a2 = _mm256_fmadd_ps(q6, _mm256_load_ps(kj + 48), a2);
        a3 = _mm256_fmadd_ps(q7, _mm256_load_ps(kj + 56), a3);
        float s = FLEET_FN(hsum256_ps)(_mm256_add_ps(_mm256_add_ps(a0, a1), _mm256_add_ps(a2, a3)));
        scores[j] = s;
        if (s > max_s) max_s = s;
    }
    __m256 vmax = _mm256_set1_ps(max_s), vsum = _mm256_setzero_ps();
    int j = 0;
    for (; j + 8 <= L; j += 8) {
        __m256 e = FLEET_FN(fast_exp_avx2)(_mm256_sub_ps(_mm256_load_ps(scores + j), vmax));
        _mm256_store_ps(scores + j, e);
        vsum = _mm256_add_ps(vsum, e);
    }
    float sum = FLEET_FN(hsum256_ps)(vsum);
    for (; j < L; j++) { float e = expf(scores[j] - max_s); scores[j] = e; sum += e; }
    __m256 o0=_mm256_setzero_ps(), o1=_mm256_setzero_ps(), o2=_mm256_setzero_ps(), o3=_mm256_setzero_ps();
    __m256 o4=_mm256_setzero_ps(), o5=_mm256_setzero_ps(), o6=_mm256_setzero_ps(), o7=_mm256_setzero_ps();
    for (int k = 0; k < L; k++) {
        __m256 p = _mm256_set1_ps(scores[k]);
        const float *vk = V + (size_t)k * HEAD_DIM;
        o0 = _mm256_fmadd_ps(p, _mm256_load_ps(vk + 0),  o0);
        o1 = _mm256_fmadd_ps(p, _mm256_load_ps(vk + 8),  o1);
        o2 = _mm256_fmadd_ps(p, _mm256_load_ps(vk + 16), o2);
        o3 = _mm256_fmadd_ps(p, _mm256_load_ps(vk + 24), o3);
        o4 = _mm256_fmadd_ps(p, _mm256_load_ps(vk + 32), o4);
        o5 = _mm256_fmadd_ps(p, _mm256_load_ps(vk + 40), o5);
        o6 = _mm256_fmadd_ps(p, _mm256_load_ps(vk + 48), o6);
        o7 = _mm256_fmadd_ps(p, _mm256_load_ps(vk + 56), o7);
    }
    __m256 inv = _mm256_set1_ps(1.0f / sum);
    _mm256_storeu_ps(out + 0,  _mm256_mul_ps(o0, inv)); _mm256_storeu_ps(out + 8,  _mm256_mul_ps(o1, inv));
    _mm256_storeu_ps(out + 16, _mm256_mul_ps(o2, inv)); _mm256_storeu_ps(out + 24, _mm256_mul_ps(o3, inv));
    _mm256_storeu_ps(out + 32, _mm256_mul_ps(o4, inv)); _mm256_storeu_ps(out + 40, _mm256_mul_ps(o5, inv));
    _mm256_storeu_ps(out + 48, _mm256_mul_ps(o6, inv)); _mm256_storeu_ps(out + 56, _mm256_mul_ps(o7, inv));
}

/* ==================== Complete Micro-Batch Forward ==================== */

FLEET_TARGET static void FLEET_FN(run_microbatch)(const FleetModel *m, Scratch *s, const MicroBatch *mb) {
    const int n_seq = mb->count;
    const int T = mb->total_tok;
    int seq_starts[64];
    int seq_lens[64];

    int cursor = 0;
    for (int si = 0; si < n_seq; si++) {
        int orig_idx = m->cur_order[mb->start_idx + si];
        int off = m->cur_offsets[orig_idx];
        int len = m->cur_offsets[orig_idx + 1] - off;
        seq_starts[si] = cursor;
        seq_lens[si] = len;
        for (int t = 0; t < len; t++) {
            int32_t tid = m->cur_tokens[off + t];
            const uint16_t *src = m->emb_a + (size_t)tid * EMB_RANK;
            float *dst = s->qkv + (size_t)(cursor + t) * EMB_RANK;
            for (int d = 0; d < EMB_RANK; d += 8) {
                _mm256_store_ps(dst + d, _mm256_cvtph_ps(_mm_loadu_si128((const __m128i *)(src + d))));
            }
        }
        cursor += len;
    }
    FLEET_FN(gemm_fp16_ne_single)(s->qkv, (const uint16_t *)m->emb_proj.data, s->buf_h, T, HIDDEN, EMB_RANK, 0);
    FLEET_FN(layernorm_384)(s->buf_h, s->x, m->emb_norm, NULL, T);

    for (int l = 0; l < NUM_LAYERS - 1; l++) {
        const LayerWeights *lw = &m->layers[l];
        int qkv_g = vnni_group_size(&lw->wqkv);
        if (l == 0) {
            FLEET_FN(linear_forward)(s->x, s->aq, s->as, &lw->wqkv, s->qkv, T, 0);
        } else if (qkv_g > 0) {
            FLEET_FN(layernorm_384_quant)(s->x, lw->attn_norm, s->aq, s->as, T, qkv_g);
            FLEET_FN(linear_from_quant)(s->aq, s->as, &lw->wqkv, s->qkv, T, 0);
        } else {
            FLEET_FN(layernorm_384)(s->x, s->buf_h, lw->attn_norm, NULL, T);
            FLEET_FN(gemm_fp16_ne_single)(s->buf_h, (const uint16_t *)lw->wqkv.data, s->qkv, T, lw->wqkv.N, lw->wqkv.K, 0);
        }

        for (int si = 0; si < n_seq; si++) {
            int st = seq_starts[si], L = seq_lens[si];
#if FLEET_USE_ARL
            if (qkv_g > 0 && L >= 48) {
                int8_t *qh_q = (int8_t *)s->qh_1;
                float *sq_b  = (float *)(qh_q + MAX_SEQ_LEN * HEAD_DIM);
                int8_t *kh_q = (int8_t *)s->kh_t1;
                float *sk_b  = (float *)(kh_q + (MAX_SEQ_LEN / 16) * 16 * 64);
                int8_t *vh_q = (int8_t *)s->vh_p1;
                float *sv_b  = (float *)(vh_q + 4 * (MAX_SEQ_LEN / 4) * 64);
                FLEET_FN(attention_sequence_vnni)(m, s->qkv + (size_t)st * (3 * HIDDEN),
                                                  s->buf_h + (size_t)st * HIDDEN, L, IS_LOCAL_LAYER[l],
                                                  qh_q, sq_b, kh_q, sk_b, vh_q, sv_b);
            } else
#endif
            {
                FLEET_FN(attention_sequence)(m, s->qkv + (size_t)st * (3 * HIDDEN),
                                             s->buf_h + (size_t)st * HIDDEN, L, IS_LOCAL_LAYER[l],
                                             s->qh_1, s->kh_t1, s->vh_p1);
            }
        }

        FLEET_FN(linear_forward)(s->buf_h, s->aq, s->as, &lw->wo, s->x, T, 1);

        int wi_g = vnni_group_size(&lw->wi);
        int mwo_g = vnni_group_size(&lw->mlp_wo);
        if (wi_g > 0) {
            FLEET_FN(layernorm_384_quant)(s->x, lw->mlp_norm, s->aq, s->as, T, wi_g);
        } else {
            FLEET_FN(layernorm_384)(s->x, s->buf_h, lw->mlp_norm, NULL, T);
        }
        if (mwo_g == 32 || mwo_g == 64 || mwo_g == INTER_DIM) {
            int8_t *aq_geglu = (int8_t *)s->qkv;
            float *as_geglu = (float *)(aq_geglu + (((size_t)T * INTER_DIM + 63) & ~(size_t)63));
            FLEET_FN(fused_wi_geglu)(s->buf_h, s->aq, s->as, &lw->wi, mwo_g, NULL, aq_geglu, as_geglu, T);
            FLEET_FN(linear_from_quant)(aq_geglu, as_geglu, &lw->mlp_wo, s->x, T, 1);
        } else {
            FLEET_FN(fused_wi_geglu)(s->buf_h, s->aq, s->as, &lw->wi, 0, s->qkv, NULL, NULL, T);
            FLEET_FN(linear_forward)(s->qkv, s->aq, s->as, &lw->mlp_wo, s->x, T, 1);
        }
    }

    /* Layer 9: Exact CLS-Only Pruning */
    {
        const LayerWeights *lw = &m->layers[NUM_LAYERS - 1];
        FLEET_FN(layernorm_384)(s->x, s->buf_h, lw->attn_norm, NULL, T);
        FLEET_FN(linear_forward)(s->buf_h, s->aq, s->as, &lw->wqkv, s->qkv, T, 0);

        for (int si = 0; si < n_seq; si++) {
            memcpy(s->cls_buf + (size_t)si * HIDDEN, s->buf_h + (size_t)seq_starts[si] * HIDDEN, HIDDEN * sizeof(float));
        }
        FLEET_FN(gemm_fp16_ne_single)(s->cls_buf, (const uint16_t *)m->layer9_wq.data, s->cls_q, n_seq, HIDDEN, HIDDEN, 0);

        const __m256 v_scale = _mm256_set1_ps(0.125f);
        for (int si = 0; si < n_seq; si++) {
            int st = seq_starts[si], L = seq_lens[si];
            const float *kv_seq = s->qkv + (size_t)st * (2 * HIDDEN);
            const float *q_row = s->cls_q + (size_t)si * HIDDEN;
            float *out_row = s->buf_h + (size_t)si * HIDDEN;
            float q_scaled[HEAD_DIM] __attribute__((aligned(32)));
            for (int h = 0; h < NUM_HEADS; h++) {
                for (int t = 0; t < L; t++) {
                    const float *row = kv_seq + (size_t)t * (2 * HIDDEN);
                    const float *k_in = row + h * HEAD_DIM;
                    const float *v_in = row + HIDDEN + h * HEAD_DIM;
                    const float *ck = m->cos_tab[t], *sk = m->sin_tab[t];
                    float *k_out = s->qh_1 + (size_t)t * HEAD_DIM;
                    float *v_out = s->kh_t1 + (size_t)t * HEAD_DIM;
                    for (int d = 0; d < 32; d += 8) {
                        __m256 k0 = _mm256_loadu_ps(k_in + d), k1 = _mm256_loadu_ps(k_in + d + 32);
                        __m256 vck = _mm256_load_ps(ck + d), vsk = _mm256_load_ps(sk + d);
                        _mm256_store_ps(k_out + d,      _mm256_fnmadd_ps(k1, vsk, _mm256_mul_ps(k0, vck)));
                        _mm256_store_ps(k_out + d + 32, _mm256_fmadd_ps(k0, vsk, _mm256_mul_ps(k1, vck)));
                    }
                    memcpy(v_out, v_in, HEAD_DIM * sizeof(float));
                }
                for (int d = 0; d < HEAD_DIM; d += 8) {
                    _mm256_store_ps(q_scaled + d, _mm256_mul_ps(_mm256_loadu_ps(q_row + h * HEAD_DIM + d), v_scale));
                }
                FLEET_FN(attend_cls_row)(q_scaled, s->qh_1, s->kh_t1, L, out_row + h * HEAD_DIM);
            }
            memcpy(s->cls_buf + (size_t)si * HIDDEN, s->x + (size_t)st * HIDDEN, HIDDEN * sizeof(float));
        }

        FLEET_FN(gemm_fp16_ne_single)(s->buf_h, (const uint16_t *)lw->wo.data, s->cls_buf, n_seq, HIDDEN, HIDDEN, 1);
        FLEET_FN(layernorm_384)(s->cls_buf, s->cls_q, lw->mlp_norm, NULL, n_seq);
        FLEET_FN(gemm_fp16_ne_single)(s->cls_q, (const uint16_t *)lw->wi.data, s->cls_mid, n_seq, 2 * INTER_DIM, HIDDEN, 0);
        FLEET_FN(geglu_576_fp32)(s->cls_mid, s->cls_geglu, n_seq);
        FLEET_FN(gemm_fp16_ne_single)(s->cls_geglu, (const uint16_t *)lw->mlp_wo.data, s->cls_buf, n_seq, HIDDEN, INTER_DIM, 1);
    }

    /* Final Norm + CLS Scalar Head */
    FLEET_FN(layernorm_384)(s->cls_buf, s->cls_q, m->final_norm, NULL, n_seq);
    for (int si = 0; si < n_seq; si++) {
        const float *cls = s->cls_q + (size_t)si * HIDDEN;
        float proj_out[HIDDEN] __attribute__((aligned(32)));
        for (int n = 0; n < HIDDEN; n += 8) _mm256_store_ps(proj_out + n, _mm256_setzero_ps());
        for (int k = 0; k < HIDDEN; k++) {
            __m256 a = _mm256_set1_ps(cls[k]);
            const float *wrow = m->head_project + (size_t)k * HIDDEN;
            for (int n = 0; n < HIDDEN; n += 8) {
                _mm256_store_ps(proj_out + n, _mm256_fmadd_ps(a, _mm256_loadu_ps(wrow + n), _mm256_load_ps(proj_out + n)));
            }
        }
        for (int n = 0; n < HIDDEN; n += 8) {
            _mm256_store_ps(proj_out + n, FLEET_FN(fast_gelu_exact_avx2)(_mm256_load_ps(proj_out + n)));
        }
        float normed[HIDDEN] __attribute__((aligned(32)));
        FLEET_FN(layernorm_384)(proj_out, normed, m->head_norm_w, m->head_norm_b, 1);
        __m256 acc = _mm256_setzero_ps();
        for (int n = 0; n < HIDDEN; n += 8) {
            acc = _mm256_fmadd_ps(_mm256_load_ps(normed + n), _mm256_loadu_ps(m->scalar_w + n), acc);
        }
        int orig_idx = m->cur_order[mb->start_idx + si];
        m->cur_logits[orig_idx] = FLEET_FN(hsum256_ps)(acc) + m->scalar_b;
    }
}
