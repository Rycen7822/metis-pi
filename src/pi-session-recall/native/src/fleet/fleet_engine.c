#define _GNU_SOURCE
#include "fleet_engine.h"

#include <cpuid.h>
#include <fcntl.h>
#include <immintrin.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define MAGIC_STR "FLTR19M"
#define NUM_SLOTS 70
#define VOCAB_SIZE 50368
#define EMB_RANK 128
#define HIDDEN 384
#define NUM_LAYERS 10
#define NUM_HEADS 6
#define HEAD_DIM 64
#define INTER_DIM 576
#define MAX_SEQ_LEN 512
#define LOCAL_WIN 64
#define LN_EPS 1e-5f
#define MAX_MB_TOKENS 512
#define MC_TILE 48

enum {
    DTYPE_FP32 = 0,
    DTYPE_FP16_NE = 1,
    DTYPE_VNNI_G64 = 2,
    DTYPE_VNNI_G32 = 3,
    DTYPE_VNNI_FULL = 4
};

static const int IS_LOCAL_LAYER[NUM_LAYERS] = {0, 1, 1, 0, 1, 1, 0, 1, 1, 0};

typedef struct {
    char magic[8];
    uint32_t version;
    uint32_t num_slots;
    uint32_t header_size;
    uint32_t payload_size;
    uint8_t pad[8];
    uint8_t sha256[32];
} FleetHeader;

typedef struct {
    uint64_t offset;
    uint64_t bytes;
    uint32_t dtype;
    uint32_t rows;
    uint32_t cols;
    uint32_t slot;
} TensorDesc;

typedef struct {
    const void *data;
    const float *scales;
    uint32_t dtype;
    int K;
    int N;
} LinearWeight;

typedef struct {
    const float *attn_norm;
    LinearWeight wqkv; /* layer 9: Wkv [384, 768] */
    LinearWeight wo;
    const float *mlp_norm;
    LinearWeight wi;
    LinearWeight mlp_wo;
} LayerWeights;

typedef struct {
    float *x;           /* [MAX_MB_TOKENS, 384]   */
    float *buf_h;       /* [MAX_MB_TOKENS, 384]   */
    float *qkv;         /* [MAX_MB_TOKENS, 1152]  */
    float *qh_1;        /* [512, 64]              */
    float *kh_t1;       /* [512/16, 64, 16]       */
    float *vh_p1;       /* [4, 512, 16]           */
    int8_t *aq;         /* [MAX_MB_TOKENS, 576]   */
    float *as;          /* [MAX_MB_TOKENS, 18]    */
    float *cls_buf;     /* [64, 384]              */
    float *cls_q;       /* [64, 384]              */
    float *cls_mid;     /* [64, 1152]             */
    float *cls_geglu;   /* [64, 576]              */
} Scratch;

typedef struct {
    int start_idx;
    int count;
    int total_tok;
} MicroBatch;

typedef void (*MicroBatchFn)(const FleetModel *m, Scratch *s, const MicroBatch *mb);

struct FleetModel {
    void *mmap_base;
    size_t mmap_size;
    int tier;
    MicroBatchFn run_mb;

    const uint16_t *emb_a;
    LinearWeight emb_proj;
    const float *emb_norm;
    LayerWeights layers[NUM_LAYERS];
    LinearWeight layer9_wq;
    const float *final_norm;
    const float *head_project;
    const float *head_norm_w;
    const float *head_norm_b;
    const float *scalar_w;
    float scalar_b;

    float cos_tab[MAX_SEQ_LEN][HEAD_DIM / 2] __attribute__((aligned(64)));
    float sin_tab[MAX_SEQ_LEN][HEAD_DIM / 2] __attribute__((aligned(64)));
    float cos_q[MAX_SEQ_LEN][HEAD_DIM / 2] __attribute__((aligned(64)));
    float sin_q[MAX_SEQ_LEN][HEAD_DIM / 2] __attribute__((aligned(64)));

    int num_threads;
    pthread_t *threads;
    Scratch *scratches;
    pthread_mutex_t mu;
    pthread_cond_t cv_start;
    pthread_cond_t cv_done;
    int stop;
    uint64_t job_epoch;
    int active_workers;

    const int32_t *cur_tokens;
    const int32_t *cur_offsets;
    const int *cur_order;
    const MicroBatch *cur_mbs;
    int cur_num_mbs;
    float *cur_logits;
    atomic_int next_mb;
};

static inline int vnni_group_size(const LinearWeight *W) {
    if (W->dtype == DTYPE_VNNI_FULL) return W->K;
    if (W->dtype == DTYPE_VNNI_G64) return 64;
    if (W->dtype == DTYPE_VNNI_G32) return 32;
    return 0;
}

static void *alloc64(size_t bytes) {
    void *p = NULL;
    size_t sz = ((bytes + 63) / 64) * 64;
    if (sz == 0) sz = 64;
    if (posix_memalign(&p, 64, sz) != 0) abort();
    return p;
}

static void init_scratch(Scratch *s) {
    s->x         = alloc64((size_t)MAX_MB_TOKENS * HIDDEN * sizeof(float));
    s->buf_h     = alloc64((size_t)MAX_MB_TOKENS * HIDDEN * sizeof(float));
    s->qkv       = alloc64((size_t)MAX_MB_TOKENS * (3 * HIDDEN) * sizeof(float));
    s->qh_1      = alloc64((size_t)MAX_SEQ_LEN * HEAD_DIM * sizeof(float));
    s->kh_t1     = alloc64((size_t)(MAX_SEQ_LEN / 16) * HEAD_DIM * 16 * sizeof(float));
    s->vh_p1     = alloc64((size_t)4 * MAX_SEQ_LEN * 16 * sizeof(float));
    s->aq        = alloc64((size_t)MAX_MB_TOKENS * INTER_DIM * sizeof(int8_t));
    s->as        = alloc64((size_t)MAX_MB_TOKENS * (INTER_DIM / 32) * sizeof(float));
    s->cls_buf   = alloc64(64 * HIDDEN * sizeof(float));
    s->cls_q     = alloc64(64 * HIDDEN * sizeof(float));
    s->cls_mid   = alloc64(64 * (2 * INTER_DIM) * sizeof(float));
    s->cls_geglu = alloc64(64 * INTER_DIM * sizeof(float));
}

static void free_scratch(Scratch *s) {
    free(s->x); free(s->buf_h); free(s->qkv);
    free(s->qh_1); free(s->kh_t1); free(s->vh_p1);
    free(s->aq); free(s->as);
    free(s->cls_buf); free(s->cls_q); free(s->cls_mid); free(s->cls_geglu);
}

/* ==================== Runtime CPUID ISA Detection ==================== */

static inline uint64_t read_xcr0(void) {
    uint32_t eax, edx;
    __asm__ volatile("xgetbv" : "=a"(eax), "=d"(edx) : "c"(0));
    return ((uint64_t)edx << 32) | eax;
}

int fleet_detect_tier(void) {
    unsigned max_leaf = __get_cpuid_max(0, NULL);
    if (max_leaf < 7) return FLEET_TIER_SCALAR;
    unsigned eax = 0, ebx = 0, ecx = 0, edx = 0;
    __cpuid(1, eax, ebx, ecx, edx);
    int has_fma = (ecx >> 12) & 1;
    int has_osxsave = (ecx >> 27) & 1;
    int has_avx = (ecx >> 28) & 1;
    int has_f16c = (ecx >> 29) & 1;
    if (!has_osxsave || !has_avx || !has_fma || !has_f16c) return FLEET_TIER_SCALAR;
    if ((read_xcr0() & 0x6ULL) != 0x6ULL) return FLEET_TIER_SCALAR;

    __cpuid_count(7, 0, eax, ebx, ecx, edx);
    int has_avx2 = (ebx >> 5) & 1;
    if (!has_avx2) return FLEET_TIER_SCALAR;

    unsigned max_sub7 = eax;
    if (max_sub7 >= 1) {
        __cpuid_count(7, 1, eax, ebx, ecx, edx);
        int has_avx_vnni = (eax >> 4) & 1;
        int has_vnni_i8 = (edx >> 4) & 1;
        int has_neconv = (edx >> 5) & 1;
        if (has_avx_vnni && has_vnni_i8 && has_neconv) return FLEET_TIER_ARROWLAKE;
    }
    return FLEET_TIER_AVX2;
}

/* ==================== Tier 3: Arrow Lake SIMD Kernels ==================== */
#define FLEET_FN(name) name##_arl
#define FLEET_TARGET __attribute__((target("avx2,fma,f16c,avxvnni,avxvnniint8,avxneconvert")))
#define FLEET_USE_ARL 1
#include "fleet_kernels_impl.h"
#undef FLEET_FN
#undef FLEET_TARGET
#undef FLEET_USE_ARL

/* ==================== Tier 2: Universal AVX2 + FMA + F16C Kernels ==================== */
#define FLEET_FN(name) name##_avx2
#define FLEET_TARGET __attribute__((target("avx2,fma,f16c")))
#define FLEET_USE_ARL 0
#include "fleet_kernels_impl.h"
#undef FLEET_FN
#undef FLEET_TARGET
#undef FLEET_USE_ARL

/* ==================== Tier 1: Portable Scalar Fallback (Zero SIMD) ==================== */

static inline float fp16_to_fp32_scalar(uint16_t h) {
    uint32_t s = ((uint32_t)(h & 0x8000u)) << 16;
    uint32_t e = (h >> 10) & 0x1fu;
    uint32_t m = h & 0x03ffu;
    uint32_t f;
    if (e == 0) {
        if (m == 0) {
            f = s;
        } else {
            e = 1;
            while ((m & 0x0400u) == 0) { m <<= 1; e--; }
            m &= 0x03ffu;
            f = s | ((e + (127 - 15)) << 23) | (m << 13);
        }
    } else if (e == 31) {
        f = s | 0x7f800000u | (m << 13);
    } else {
        f = s | ((e + (127 - 15)) << 23) | (m << 13);
    }
    float out;
    memcpy(&out, &f, sizeof(out));
    return out;
}

static inline float gelu_scalar(float x) {
    return 0.5f * x * (1.0f + erff(x * 0.7071067811865475244f));
}

static void layernorm_scalar(const float *src, float *dst, const float *gamma, const float *beta, int M) {
    for (int m = 0; m < M; m++) {
        const float *x = src + (size_t)m * HIDDEN;
        float *y = dst + (size_t)m * HIDDEN;
        float mean = 0.0f;
        for (int d = 0; d < HIDDEN; d++) mean += x[d];
        mean /= (float)HIDDEN;
        float var = 0.0f;
        for (int d = 0; d < HIDDEN; d++) { float v = x[d] - mean; var += v * v; }
        float inv = 1.0f / sqrtf(var / (float)HIDDEN + LN_EPS);
        for (int d = 0; d < HIDDEN; d++) {
            float n = (x[d] - mean) * inv * gamma[d];
            y[d] = beta ? (n + beta[d]) : n;
        }
    }
}

static void linear_scalar(const float *A, int8_t *aq, float *as, const LinearWeight *W, float *C, int M, int add_res) {
    const int K = W->K, N = W->N;
    if (W->dtype == DTYPE_FP16_NE) {
        const uint16_t *Bp = (const uint16_t *)W->data;
        for (int m = 0; m < M; m++) {
            const float *a = A + (size_t)m * K;
            float *c = C + (size_t)m * N;
            for (int nb = 0; nb < N / 16; nb++) {
                float acc[16];
                if (add_res) memcpy(acc, c + nb * 16, sizeof(acc));
                else memset(acc, 0, sizeof(acc));
                const uint16_t *b = Bp + (size_t)nb * K * 16;
                for (int k = 0; k < K; k++) {
                    float ak = a[k];
                    const uint16_t *bk = b + k * 16;
                    for (int u = 0; u < 8; u++) {
                        acc[u]     += ak * fp16_to_fp32_scalar(bk[2 * u]);
                        acc[8 + u] += ak * fp16_to_fp32_scalar(bk[2 * u + 1]);
                    }
                }
                memcpy(c + nb * 16, acc, sizeof(acc));
            }
        }
        return;
    }

    const int G = vnni_group_size(W);
    const int n_groups = K / G;
    for (int m = 0; m < M; m++) {
        const float *row = A + (size_t)m * K;
        int8_t *qrow = aq + (size_t)m * K;
        float *srow = as + (size_t)m * n_groups;
        for (int g = 0; g < n_groups; g++) {
            float max_abs = 0.0f;
            for (int d = 0; d < G; d++) {
                float v = fabsf(row[g * G + d]);
                if (v > max_abs) max_abs = v;
            }
            srow[g] = (max_abs > 0.0f) ? (max_abs / 127.0f) : 1.0f;
            float inv = (max_abs > 0.0f) ? (127.0f / max_abs) : 0.0f;
            for (int d = 0; d < G; d++) {
                int v = (int)lrintf(row[g * G + d] * inv);
                if (v < -127) v = -127;
                if (v > 127) v = 127;
                qrow[g * G + d] = (int8_t)v;
            }
        }
    }

    const int8_t *Bq = (const int8_t *)W->data;
    const float *Bs = W->scales;
    const int k4_per_g = G / 4;
    for (int m = 0; m < M; m++) {
        const int8_t *qa = aq + (size_t)m * K;
        const float *sa = as + (size_t)m * n_groups;
        float *c = C + (size_t)m * N;
        for (int nb = 0; nb < N / 16; nb++) {
            float acc[16];
            if (add_res) memcpy(acc, c + nb * 16, sizeof(acc));
            else memset(acc, 0, sizeof(acc));
            const int8_t *b = Bq + (size_t)nb * (K / 4) * 64;
            const float *bs = (W->dtype == DTYPE_VNNI_FULL) ? (Bs + nb * 16) : (Bs + (size_t)nb * n_groups * 16);
            for (int g = 0; g < n_groups; g++) {
                int32_t iacc[16] = {0};
                int k4_base = g * k4_per_g;
                for (int k4 = 0; k4 < k4_per_g; k4++) {
                    const int8_t *a4 = qa + (k4_base + k4) * 4;
                    const int8_t *bp = b + (size_t)(k4_base + k4) * 64;
                    for (int lane = 0; lane < 8; lane++) {
                        const int8_t *b0 = bp + lane * 4;
                        const int8_t *b1 = bp + 32 + lane * 4;
                        iacc[lane]     += a4[0]*b0[0] + a4[1]*b0[1] + a4[2]*b0[2] + a4[3]*b0[3];
                        iacc[8 + lane] += a4[0]*b1[0] + a4[1]*b1[1] + a4[2]*b1[2] + a4[3]*b1[3];
                    }
                }
                for (int u = 0; u < 16; u++) acc[u] += (float)iacc[u] * (sa[g] * bs[g * 16 + u]);
            }
            memcpy(c + nb * 16, acc, sizeof(acc));
        }
    }
}

static void run_microbatch_scalar(const FleetModel *m, Scratch *s, const MicroBatch *mb) {
    const int n_seq = mb->count;
    const int T = mb->total_tok;
    int seq_starts[64], seq_lens[64];

    int cursor = 0;
    for (int si = 0; si < n_seq; si++) {
        int orig_idx = m->cur_order[mb->start_idx + si];
        int off = m->cur_offsets[orig_idx];
        int len = m->cur_offsets[orig_idx + 1] - off;
        seq_starts[si] = cursor;
        seq_lens[si] = len;
        for (int t = 0; t < len; t++) {
            const uint16_t *src = m->emb_a + (size_t)m->cur_tokens[off + t] * EMB_RANK;
            float *dst = s->qkv + (size_t)(cursor + t) * EMB_RANK;
            for (int d = 0; d < EMB_RANK; d++) dst[d] = fp16_to_fp32_scalar(src[d]);
        }
        cursor += len;
    }
    linear_scalar(s->qkv, s->aq, s->as, &m->emb_proj, s->buf_h, T, 0);
    layernorm_scalar(s->buf_h, s->x, m->emb_norm, NULL, T);

    float scores[MAX_SEQ_LEN];
    for (int l = 0; l < NUM_LAYERS - 1; l++) {
        const LayerWeights *lw = &m->layers[l];
        if (l == 0) {
            linear_scalar(s->x, s->aq, s->as, &lw->wqkv, s->qkv, T, 0);
        } else {
            layernorm_scalar(s->x, s->buf_h, lw->attn_norm, NULL, T);
            linear_scalar(s->buf_h, s->aq, s->as, &lw->wqkv, s->qkv, T, 0);
        }
        for (int si = 0; si < n_seq; si++) {
            int st = seq_starts[si], L = seq_lens[si];
            const float *qkv_seq = s->qkv + (size_t)st * (3 * HIDDEN);
            float *out_seq = s->buf_h + (size_t)st * HIDDEN;
            int is_local = IS_LOCAL_LAYER[l];
            for (int h = 0; h < NUM_HEADS; h++) {
                for (int t = 0; t < L; t++) {
                    const float *row = qkv_seq + (size_t)t * (3 * HIDDEN);
                    const float *qi = row + h * HEAD_DIM;
                    const float *ki = row + HIDDEN + h * HEAD_DIM;
                    float *qo = s->qh_1 + (size_t)t * HEAD_DIM;
                    float *ko = s->kh_t1 + (size_t)t * HEAD_DIM;
                    for (int d = 0; d < 32; d++) {
                        qo[d]      = qi[d] * m->cos_q[t][d] - qi[d + 32] * m->sin_q[t][d];
                        qo[d + 32] = qi[d] * m->sin_q[t][d] + qi[d + 32] * m->cos_q[t][d];
                        ko[d]      = ki[d] * m->cos_tab[t][d] - ki[d + 32] * m->sin_tab[t][d];
                        ko[d + 32] = ki[d] * m->sin_tab[t][d] + ki[d + 32] * m->cos_tab[t][d];
                    }
                }
                for (int i = 0; i < L; i++) {
                    int j0 = is_local ? (i > LOCAL_WIN ? i - LOCAL_WIN : 0) : 0;
                    int j1 = is_local ? (i + LOCAL_WIN + 1 < L ? i + LOCAL_WIN + 1 : L) : L;
                    const float *qi = s->qh_1 + (size_t)i * HEAD_DIM;
                    float max_s = -1e30f;
                    for (int j = j0; j < j1; j++) {
                        const float *kj = s->kh_t1 + (size_t)j * HEAD_DIM;
                        float dot = 0.0f;
                        for (int d = 0; d < HEAD_DIM; d++) dot += qi[d] * kj[d];
                        scores[j] = dot;
                        if (dot > max_s) max_s = dot;
                    }
                    float sum = 0.0f;
                    for (int j = j0; j < j1; j++) { scores[j] = expf(scores[j] - max_s); sum += scores[j]; }
                    float inv = 1.0f / sum;
                    float *op = out_seq + (size_t)i * HIDDEN + h * HEAD_DIM;
                    memset(op, 0, HEAD_DIM * sizeof(float));
                    for (int j = j0; j < j1; j++) {
                        float p = scores[j] * inv;
                        const float *vj = qkv_seq + (size_t)j * (3 * HIDDEN) + 2 * HIDDEN + h * HEAD_DIM;
                        for (int d = 0; d < HEAD_DIM; d++) op[d] += p * vj[d];
                    }
                }
            }
        }
        linear_scalar(s->buf_h, s->aq, s->as, &lw->wo, s->x, T, 1);
        layernorm_scalar(s->x, s->buf_h, lw->mlp_norm, NULL, T);
        linear_scalar(s->buf_h, s->aq, s->as, &lw->wi, s->qkv, T, 0);
        for (int t = 0; t < T; t++) {
            float *mid = s->qkv + (size_t)t * (2 * INTER_DIM);
            float *dst = s->qkv + (size_t)t * INTER_DIM;
            for (int d = 0; d < INTER_DIM; d++) dst[d] = gelu_scalar(mid[d]) * mid[INTER_DIM + d];
        }
        linear_scalar(s->qkv, s->aq, s->as, &lw->mlp_wo, s->x, T, 1);
    }

    /* Layer 9: Exact CLS-Only Pruning */
    {
        const LayerWeights *lw = &m->layers[NUM_LAYERS - 1];
        layernorm_scalar(s->x, s->buf_h, lw->attn_norm, NULL, T);
        linear_scalar(s->buf_h, s->aq, s->as, &lw->wqkv, s->qkv, T, 0);
        for (int si = 0; si < n_seq; si++) {
            memcpy(s->cls_buf + (size_t)si * HIDDEN, s->buf_h + (size_t)seq_starts[si] * HIDDEN, HIDDEN * sizeof(float));
        }
        linear_scalar(s->cls_buf, s->aq, s->as, &m->layer9_wq, s->cls_q, n_seq, 0);
        for (int si = 0; si < n_seq; si++) {
            int st = seq_starts[si], L = seq_lens[si];
            const float *kv_seq = s->qkv + (size_t)st * (2 * HIDDEN);
            const float *q_row = s->cls_q + (size_t)si * HIDDEN;
            float *out_row = s->buf_h + (size_t)si * HIDDEN;
            for (int h = 0; h < NUM_HEADS; h++) {
                float max_s = -1e30f;
                for (int t = 0; t < L; t++) {
                    const float *ki = kv_seq + (size_t)t * (2 * HIDDEN) + h * HEAD_DIM;
                    float dot = 0.0f;
                    for (int d = 0; d < 32; d++) {
                        float kr0 = ki[d] * m->cos_tab[t][d] - ki[d + 32] * m->sin_tab[t][d];
                        float kr1 = ki[d] * m->sin_tab[t][d] + ki[d + 32] * m->cos_tab[t][d];
                        dot += (q_row[h * HEAD_DIM + d] * 0.125f) * kr0 + (q_row[h * HEAD_DIM + d + 32] * 0.125f) * kr1;
                    }
                    scores[t] = dot;
                    if (dot > max_s) max_s = dot;
                }
                float sum = 0.0f;
                for (int t = 0; t < L; t++) { scores[t] = expf(scores[t] - max_s); sum += scores[t]; }
                float inv = 1.0f / sum;
                float *op = out_row + h * HEAD_DIM;
                memset(op, 0, HEAD_DIM * sizeof(float));
                for (int t = 0; t < L; t++) {
                    float p = scores[t] * inv;
                    const float *vi = kv_seq + (size_t)t * (2 * HIDDEN) + HIDDEN + h * HEAD_DIM;
                    for (int d = 0; d < HEAD_DIM; d++) op[d] += p * vi[d];
                }
            }
            memcpy(s->cls_buf + (size_t)si * HIDDEN, s->x + (size_t)st * HIDDEN, HIDDEN * sizeof(float));
        }
        linear_scalar(s->buf_h, s->aq, s->as, &lw->wo, s->cls_buf, n_seq, 1);
        layernorm_scalar(s->cls_buf, s->cls_q, lw->mlp_norm, NULL, n_seq);
        linear_scalar(s->cls_q, s->aq, s->as, &lw->wi, s->cls_mid, n_seq, 0);
        for (int si = 0; si < n_seq; si++) {
            const float *mid = s->cls_mid + (size_t)si * (2 * INTER_DIM);
            float *g = s->cls_geglu + (size_t)si * INTER_DIM;
            for (int d = 0; d < INTER_DIM; d++) g[d] = gelu_scalar(mid[d]) * mid[INTER_DIM + d];
        }
        linear_scalar(s->cls_geglu, s->aq, s->as, &lw->mlp_wo, s->cls_buf, n_seq, 1);
    }

    layernorm_scalar(s->cls_buf, s->cls_q, m->final_norm, NULL, n_seq);
    for (int si = 0; si < n_seq; si++) {
        const float *cls = s->cls_q + (size_t)si * HIDDEN;
        float proj_out[HIDDEN] = {0};
        for (int k = 0; k < HIDDEN; k++) {
            const float *wrow = m->head_project + (size_t)k * HIDDEN;
            float a = cls[k];
            for (int n = 0; n < HIDDEN; n++) proj_out[n] += a * wrow[n];
        }
        for (int n = 0; n < HIDDEN; n++) proj_out[n] = gelu_scalar(proj_out[n]);
        float normed[HIDDEN];
        layernorm_scalar(proj_out, normed, m->head_norm_w, m->head_norm_b, 1);
        float acc = m->scalar_b;
        for (int n = 0; n < HIDDEN; n++) acc += normed[n] * m->scalar_w[n];
        m->cur_logits[m->cur_order[mb->start_idx + si]] = acc;
    }
}

/* ==================== Persistent Pthread Pool ==================== */

typedef struct { FleetModel *m; int tid; } WorkerArg;

static void worker_drain(FleetModel *m, int tid) {
    Scratch *s = &m->scratches[tid];
    MicroBatchFn fn = m->run_mb;
    for (;;) {
        int idx = atomic_fetch_add_explicit(&m->next_mb, 1, memory_order_relaxed);
        if (idx >= m->cur_num_mbs) break;
        fn(m, s, &m->cur_mbs[idx]);
    }
}

static void *worker_main(void *arg) {
    WorkerArg *wa = (WorkerArg *)arg;
    FleetModel *m = wa->m;
    int tid = wa->tid;
    free(wa);
    uint64_t seen_epoch = 0;
    for (;;) {
        pthread_mutex_lock(&m->mu);
        while (!m->stop && m->job_epoch == seen_epoch) pthread_cond_wait(&m->cv_start, &m->mu);
        if (m->stop) { pthread_mutex_unlock(&m->mu); return NULL; }
        seen_epoch = m->job_epoch;
        pthread_mutex_unlock(&m->mu);

        worker_drain(m, tid);

        pthread_mutex_lock(&m->mu);
        if (--m->active_workers == 0) pthread_cond_signal(&m->cv_done);
        pthread_mutex_unlock(&m->mu);
    }
}

/* ==================== Descriptor Validation & Public API ==================== */

static int bind_linear(LinearWeight *lw, const uint8_t *base, size_t file_size, const TensorDesc *d, int exp_k, int exp_n) {
    if ((int)d->rows != exp_k || (int)d->cols != exp_n) return -1;
    if ((d->offset & 63u) != 0 || d->offset > file_size || d->bytes > file_size - d->offset) return -1;
    lw->dtype = d->dtype;
    lw->K = exp_k;
    lw->N = exp_n;
    lw->data = base + d->offset;
    if (d->dtype == DTYPE_FP16_NE) {
        size_t need = (size_t)exp_k * (size_t)exp_n * sizeof(uint16_t);
        if (d->bytes < need) return -1;
        lw->scales = NULL;
        return 0;
    }
    int g = vnni_group_size(lw);
    if (g <= 0 || (exp_k % g) != 0 || (exp_n % 16) != 0) return -1;
    size_t q_bytes = (size_t)exp_k * (size_t)exp_n;
    size_t s_off = ((q_bytes + 63) / 64) * 64;
    size_t s_bytes = (size_t)(exp_k / g) * (size_t)exp_n * sizeof(float);
    if (d->bytes < s_off + s_bytes) return -1;
    lw->scales = (const float *)(base + d->offset + s_off);
    return 0;
}

static int check_fp32_slot(const TensorDesc *d, size_t file_size, size_t elems) {
    if (d->dtype != DTYPE_FP32) return -1;
    size_t need = elems * sizeof(float);
    if ((d->offset & 63u) != 0 || d->offset > file_size || d->bytes < need || d->bytes > file_size - d->offset) return -1;
    return 0;
}

FleetModel *fleet_load_tier(const char *path, int num_threads, int forced_tier) {
    int hw_tier = fleet_detect_tier();
    int tier = (forced_tier == FLEET_TIER_AUTO) ? hw_tier : forced_tier;
    if (tier < FLEET_TIER_SCALAR || tier > hw_tier) return NULL;

    int fd = open(path, O_RDONLY);
    if (fd < 0) return NULL;
    struct stat st;
    if (fstat(fd, &st) != 0 || st.st_size < (off_t)(sizeof(FleetHeader) + NUM_SLOTS * sizeof(TensorDesc))) {
        close(fd);
        return NULL;
    }
    size_t file_size = (size_t)st.st_size;
    void *base = mmap(NULL, file_size, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    if (base == MAP_FAILED) return NULL;
    madvise(base, file_size, MADV_WILLNEED);

    const FleetHeader *hdr = (const FleetHeader *)base;
    if (memcmp(hdr->magic, MAGIC_STR, 8) != 0 || hdr->version != 1 || hdr->num_slots != NUM_SLOTS ||
        hdr->header_size < sizeof(FleetHeader) + NUM_SLOTS * sizeof(TensorDesc) ||
        (uint64_t)hdr->header_size + (uint64_t)hdr->payload_size != (uint64_t)file_size) {
        munmap(base, file_size);
        return NULL;
    }

    const uint8_t *b = (const uint8_t *)base;
    const TensorDesc *descs = (const TensorDesc *)(b + sizeof(FleetHeader));
    for (int i = 0; i < NUM_SLOTS; i++) {
        if ((int)descs[i].slot != i) { munmap(base, file_size); return NULL; }
    }

    FleetModel *m = (FleetModel *)alloc64(sizeof(FleetModel));
    memset(m, 0, sizeof(FleetModel));
    m->mmap_base = base;
    m->mmap_size = file_size;
    m->tier = tier;
    m->run_mb = (tier == FLEET_TIER_ARROWLAKE) ? run_microbatch_arl
              : (tier == FLEET_TIER_AVX2)      ? run_microbatch_avx2
                                               : run_microbatch_scalar;

    int ok = 0;
    if (descs[0].dtype != DTYPE_FP16_NE || descs[0].rows != VOCAB_SIZE || descs[0].cols != EMB_RANK ||
        descs[0].offset > file_size || descs[0].bytes < (size_t)VOCAB_SIZE * EMB_RANK * sizeof(uint16_t) ||
        descs[0].bytes > file_size - descs[0].offset) {
        ok = -1;
    }
    m->emb_a = (const uint16_t *)(b + descs[0].offset);
    ok |= bind_linear(&m->emb_proj, b, file_size, &descs[1], EMB_RANK, HIDDEN);
    ok |= check_fp32_slot(&descs[2], file_size, HIDDEN);
    m->emb_norm = (const float *)(b + descs[2].offset);

    for (int l = 0; l < NUM_LAYERS; l++) {
        int slot = 3 + 6 * l;
        if (l == 0) {
            m->layers[l].attn_norm = NULL;
        } else {
            ok |= check_fp32_slot(&descs[slot + 0], file_size, HIDDEN);
            m->layers[l].attn_norm = (const float *)(b + descs[slot + 0].offset);
        }
        int qkv_out = (l < NUM_LAYERS - 1) ? (3 * HIDDEN) : (2 * HIDDEN);
        ok |= bind_linear(&m->layers[l].wqkv, b, file_size, &descs[slot + 1], HIDDEN, qkv_out);
        ok |= bind_linear(&m->layers[l].wo, b, file_size, &descs[slot + 2], HIDDEN, HIDDEN);
        ok |= check_fp32_slot(&descs[slot + 3], file_size, HIDDEN);
        m->layers[l].mlp_norm = (const float *)(b + descs[slot + 3].offset);
        ok |= bind_linear(&m->layers[l].wi, b, file_size, &descs[slot + 4], HIDDEN, 2 * INTER_DIM);
        ok |= bind_linear(&m->layers[l].mlp_wo, b, file_size, &descs[slot + 5], INTER_DIM, HIDDEN);
    }
    ok |= bind_linear(&m->layer9_wq, b, file_size, &descs[63], HIDDEN, HIDDEN);
    ok |= check_fp32_slot(&descs[64], file_size, HIDDEN);
    ok |= check_fp32_slot(&descs[65], file_size, HIDDEN * HIDDEN);
    ok |= check_fp32_slot(&descs[66], file_size, HIDDEN);
    ok |= check_fp32_slot(&descs[67], file_size, HIDDEN);
    ok |= check_fp32_slot(&descs[68], file_size, HIDDEN);
    ok |= check_fp32_slot(&descs[69], file_size, 1);

    if (ok != 0) {
        munmap(base, file_size);
        free(m);
        return NULL;
    }

    m->final_norm   = (const float *)(b + descs[64].offset);
    m->head_project = (const float *)(b + descs[65].offset);
    m->head_norm_w  = (const float *)(b + descs[66].offset);
    m->head_norm_b  = (const float *)(b + descs[67].offset);
    m->scalar_w     = (const float *)(b + descs[68].offset);
    m->scalar_b     = *(const float *)(b + descs[69].offset);

    double inv_freq[HEAD_DIM / 2];
    for (int i = 0; i < HEAD_DIM / 2; i++) inv_freq[i] = 1.0 / pow(160000.0, (double)(2 * i) / (double)HEAD_DIM);
    for (int p = 0; p < MAX_SEQ_LEN; p++) {
        for (int i = 0; i < HEAD_DIM / 2; i++) {
            double ang = (double)p * inv_freq[i];
            float c = (float)cos(ang), s = (float)sin(ang);
            m->cos_tab[p][i] = c; m->sin_tab[p][i] = s;
            m->cos_q[p][i] = c * 0.125f; m->sin_q[p][i] = s * 0.125f;
        }
    }

    if (num_threads <= 0) {
        long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
        num_threads = (ncpu > 0) ? (int)ncpu : 8;
        if (num_threads > 16) num_threads = 16;
    }
    if (num_threads > 64) num_threads = 64;
    m->num_threads = num_threads;
    m->scratches = (Scratch *)calloc((size_t)num_threads, sizeof(Scratch));
    for (int t = 0; t < num_threads; t++) init_scratch(&m->scratches[t]);

    pthread_mutex_init(&m->mu, NULL);
    pthread_cond_init(&m->cv_start, NULL);
    pthread_cond_init(&m->cv_done, NULL);

    if (num_threads > 1) {
        m->threads = (pthread_t *)calloc((size_t)(num_threads - 1), sizeof(pthread_t));
        for (int t = 1; t < num_threads; t++) {
            WorkerArg *wa = (WorkerArg *)malloc(sizeof(WorkerArg));
            wa->m = m; wa->tid = t;
            pthread_create(&m->threads[t - 1], NULL, worker_main, wa);
        }
    }
    return m;
}

void fleet_free(FleetModel *m) {
    if (!m) return;
    if (m->num_threads > 1) {
        pthread_mutex_lock(&m->mu);
        m->stop = 1;
        pthread_cond_broadcast(&m->cv_start);
        pthread_mutex_unlock(&m->mu);
        for (int t = 1; t < m->num_threads; t++) pthread_join(m->threads[t - 1], NULL);
        free(m->threads);
    }
    pthread_mutex_destroy(&m->mu);
    pthread_cond_destroy(&m->cv_start);
    pthread_cond_destroy(&m->cv_done);
    for (int t = 0; t < m->num_threads; t++) free_scratch(&m->scratches[t]);
    free(m->scratches);
    munmap(m->mmap_base, m->mmap_size);
    free(m);
}

void fleet_info(const FleetModel *m, int *out_threads, int *out_tier) {
    if (!m) return;
    if (out_threads) *out_threads = m->num_threads;
    if (out_tier) *out_tier = m->tier;
}

typedef struct { int idx; int len; } SeqLen;
static int cmp_seq_desc(const void *a, const void *b) {
    const SeqLen *x = (const SeqLen *)a, *y = (const SeqLen *)b;
    return (y->len - x->len) ? (y->len - x->len) : (x->idx - y->idx);
}

int fleet_score_ragged(
    FleetModel *m,
    const int32_t *token_ids,
    const int32_t *offsets,
    int num_seqs,
    float *out_logits
) {
    if (!m || num_seqs <= 0) return 0;

    SeqLen *sl = (SeqLen *)malloc((size_t)num_seqs * sizeof(SeqLen));
    int *order = (int *)malloc((size_t)num_seqs * sizeof(int));
    int total_toks = 0;
    for (int i = 0; i < num_seqs; i++) {
        int off = offsets[i];
        int len = offsets[i + 1] - off;
        if (off < 0 || len <= 0 || len > MAX_SEQ_LEN) { free(sl); free(order); return -1; }
        for (int t = 0; t < len; t++) {
            int32_t tid = token_ids[off + t];
            if (tid < 0 || tid >= VOCAB_SIZE) { free(sl); free(order); return -2; }
        }
        sl[i].idx = i; sl[i].len = len; total_toks += len;
    }
    qsort(sl, (size_t)num_seqs, sizeof(SeqLen), cmp_seq_desc);
    for (int i = 0; i < num_seqs; i++) order[i] = sl[i].idx;

    int target_tok = total_toks / (m->num_threads * 3);
    if (target_tok < 96) target_tok = 96;
    if (target_tok > 288) target_tok = 288;
    if (num_seqs <= m->num_threads * 2) target_tok = 1;

    MicroBatch *mbs = (MicroBatch *)malloc((size_t)num_seqs * sizeof(MicroBatch));
    int num_mbs = 0, i = 0;
    while (i < num_seqs) {
        int start = i, sum = 0, cnt = 0;
        while (i < num_seqs && cnt < 32) {
            int l = sl[i].len;
            if (cnt > 0 && (sum + l > MAX_MB_TOKENS || sum + l > target_tok)) break;
            sum += l; cnt++; i++;
        }
        mbs[num_mbs].start_idx = start;
        mbs[num_mbs].count = cnt;
        mbs[num_mbs].total_tok = sum;
        num_mbs++;
    }

    m->cur_tokens = token_ids;
    m->cur_offsets = offsets;
    m->cur_order = order;
    m->cur_mbs = mbs;
    m->cur_num_mbs = num_mbs;
    m->cur_logits = out_logits;
    atomic_store_explicit(&m->next_mb, 0, memory_order_relaxed);

    if (m->num_threads == 1 || num_mbs == 1) {
        worker_drain(m, 0);
    } else {
        pthread_mutex_lock(&m->mu);
        m->active_workers = m->num_threads - 1;
        m->job_epoch++;
        pthread_cond_broadcast(&m->cv_start);
        pthread_mutex_unlock(&m->mu);

        worker_drain(m, 0);

        pthread_mutex_lock(&m->mu);
        while (m->active_workers > 0) pthread_cond_wait(&m->cv_done, &m->mu);
        pthread_mutex_unlock(&m->mu);
    }

    free(mbs); free(order); free(sl);
    return 0;
}
