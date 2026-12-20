/* OPi-CP2AA mSBC interface. MIT OR Apache-2.0. */
#include "sbc.h"
#include <stdlib.h>

struct bridge { sbc_t encoder, decoder; };
void *cp2aa_msbc_create(void) {
    struct bridge *b = calloc(1, sizeof(*b));
    if (b) { sbc_reset(&b->encoder); sbc_reset(&b->decoder); }
    return b;
}
void cp2aa_msbc_free(void *b) { free(b); }
int cp2aa_msbc_encode(void *ctx, const int16_t *pcm, unsigned char *frame) {
    struct bridge *b = ctx;
    const struct sbc_frame config = { .msbc = true, .freq = SBC_FREQ_16K,
        .mode = SBC_MODE_MONO, .bam = SBC_BAM_LOUDNESS,
        .nblocks = 15, .nsubbands = 8, .bitpool = 26 };
    return sbc_encode(&b->encoder, pcm, 1, NULL, 0, &config, frame, 57);
}
int cp2aa_msbc_decode(void *ctx, const unsigned char *frame, int16_t *pcm) {
    struct bridge *b = ctx;
    struct sbc_frame config;
    if (sbc_probe(frame, &config) || !config.msbc || config.mode != SBC_MODE_MONO ||
        config.nblocks != 15 || config.nsubbands != 8) return -1;
    return sbc_decode(&b->decoder, frame, 57, &config, pcm, 1, NULL, 0);
}
