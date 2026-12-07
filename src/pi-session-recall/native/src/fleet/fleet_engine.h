#ifndef FLEET_ENGINE_H
#define FLEET_ENGINE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct FleetModel FleetModel;

enum {
    FLEET_TIER_AUTO = 0,
    FLEET_TIER_SCALAR = 1,
    FLEET_TIER_AVX2 = 2,
    FLEET_TIER_ARROWLAKE = 3
};

/* Load 64-byte-aligned .fleetbin via zero-copy mmap.
 * num_threads <= 0 auto-selects min(online_cpus, 16); forced_tier = 0 auto-detects ISA.
 */
FleetModel *fleet_load_tier(const char *path, int num_threads, int forced_tier);

void fleet_free(FleetModel *m);

/* Score num_seqs ragged sequences in parallel:
 *   token_ids[offsets[i] .. offsets[i+1]] -> out_logits[i]
 * Returns 0 on success, non-zero on invalid input or bounds error.
 */
int fleet_score_ragged(
    FleetModel *m,
    const int32_t *token_ids,
    const int32_t *offsets,
    int num_seqs,
    float *out_logits
);

void fleet_info(const FleetModel *m, int *out_threads, int *out_tier);
int fleet_detect_tier(void);

#ifdef __cplusplus
}
#endif

#endif
