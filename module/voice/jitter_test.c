/*
 * Tests for jitter.h on the development computer:
 *   cc -Wall -Wextra -o /tmp/jitter_test module/voice/jitter_test.c -lpthread && /tmp/jitter_test
 */
#include <assert.h>
#include <stdio.h>

#include "jitter.h"

#define P 256 /* one period: 128 samples, 16 ms */

static void fill(char *p, size_t n, short v)
{
    for (size_t i = 0; i + 1 < n; i += 2) {
        p[i] = (char)(v & 0xff);
        p[i + 1] = (char)((v >> 8) & 0xff);
    }
}

static short first(const char *p) { return (short)((unsigned char)p[0] | ((unsigned char)p[1] << 8)); }

int main(void)
{
    struct jitter j;
    char in[2048], out[P];

    /* start: silence until the 40 ms cushion (640 bytes) is there */
    assert(jitter_init(&j, 640, 3200, 16000) == 0);
    assert(jitter_take(&j, out, P) == 0 && first(out) == 0);
    fill(in, 320, 100); /* one 20 ms page frame */
    jitter_put(&j, in, 320);
    assert(jitter_take(&j, out, P) == 0); /* 320 < 640: still filling */
    fill(in, 320, 200);
    jitter_put(&j, in, 320);
    assert(jitter_take(&j, out, P) == 1 && first(out) == 100);
    assert(jitter_take(&j, out, P) == 1); /* 384 left */
    assert(jitter_take(&j, out, P) == 0); /* 128 < 256: underrun, silence */
    assert(j.underruns == 1 && j.len == 128);
    /* after the underrun it waits for the cushion again */
    fill(in, 320, 300);
    jitter_put(&j, in, 320); /* 448 */
    assert(jitter_take(&j, out, P) == 0);
    jitter_put(&j, in, 320); /* 768 >= 640 */
    assert(jitter_take(&j, out, P) == 1 && first(out) == 200); /* the old rest comes first */
    jitter_free(&j);

    /* a split sample survives: odd-sized pieces */
    assert(jitter_init(&j, 0, 3200, 16000) == 0);
    fill(in, 2 * P, 0x1234);
    jitter_put(&j, in, 3);
    jitter_put(&j, in + 3, 2 * P - 3);
    assert(jitter_take(&j, out, P) == 1 && first(out) == 0x1234 && first(out + P - 2) == 0x1234);
    jitter_free(&j);

    /* too far ahead: dropped down to the cushion, newest kept */
    assert(jitter_init(&j, 640, 3200, 16000) == 0);
    for (short v = 1; v <= 11; v++) { /* 11 x 320 = 3520 > 3200 */
        fill(in, 320, v);
        jitter_put(&j, in, 320);
    }
    assert(j.len == 640 && j.dropped == 2880);
    assert(jitter_take(&j, out, P) == 1 && first(out) == 10);
    jitter_free(&j);

    /* the ring wraps (1000 bytes, 300 in / 256 out a round): the samples
     * come out in order, none doubled; when it runs over max, the oldest go
     * and it carries on from the newest */
    assert(jitter_init(&j, P, 900, 1000) == 0);
    short next_in = 0, next_out = 0;
    unsigned long drops = 0;
    for (int round = 0; round < 60; round++) {
        short *v = (short *)(void *)in;
        for (int i = 0; i < 150; i++) v[i] = next_in++;
        jitter_put(&j, in, 300);
        if (j.dropped) { /* over max: down to the cushion */
            assert(j.len == P);
            next_out = (short)(next_in - (short)(j.len / 2));
            j.dropped = 0;
            drops++;
        }
        assert(jitter_take(&j, out, P) == 1);
        short *o = (short *)(void *)out;
        for (int i = 0; i < P / 2; i++, next_out++)
            if (o[i] != next_out) { printf("round %d: sample %d is %d, want %d\n", round, i, o[i], next_out); return 1; }
    }
    assert(j.taken == 60 && drops > 0 && j.underruns == 0);
    jitter_free(&j);

    printf("jitter: all passed\n");
    return 0;
}
