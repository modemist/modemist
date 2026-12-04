/*
 * The page's voice on its way into the call (modemist-voice serve): a
 * receiver thread puts whatever the socket delivers in, the playback thread
 * takes one period per tick. When a period is not there in time (the
 * network or the capability was late), the playback plays silence instead of
 * waiting: the PCM keeps its pace and the late sound is played after it.
 *
 *   - prime: after the start and after each underrun, nothing is taken until
 *     this much is buffered (a small cushion against the next late packet);
 *   - max: when more than this is buffered (the page's clock runs a little
 *     faster than ours), the oldest part is dropped down to prime, so the
 *     delay does not grow over a long call.
 *
 * Plain C, no Linux headers: jitter_test.c runs it on any computer.
 */
#ifndef MODEMIST_JITTER_H
#define MODEMIST_JITTER_H

#include <pthread.h>
#include <stdlib.h>
#include <string.h>

struct jitter {
    pthread_mutex_t mu;
    char *buf;
    size_t cap, head, len; /* a ring of bytes */
    size_t prime, max;     /* bytes */
    int primed;
    unsigned long taken, silent, underruns, dropped;
};

/* Sizes in bytes of 16-bit samples (kept even, so a drop never splits a
 * sample); cap must hold max plus a burst. */
static int jitter_init(struct jitter *j, size_t prime, size_t max, size_t cap)
{
    memset(j, 0, sizeof *j);
    j->prime = prime & ~(size_t)1;
    j->max = max & ~(size_t)1;
    if (j->max < j->prime) j->max = j->prime;
    j->cap = cap & ~(size_t)1;
    if (j->cap < j->max + 2) j->cap = j->max + 2;
    j->buf = malloc(j->cap);
    if (!j->buf) return -1;
    pthread_mutex_init(&j->mu, NULL);
    return 0;
}

static void jitter_free(struct jitter *j)
{
    if (!j->buf) return;
    pthread_mutex_destroy(&j->mu);
    free(j->buf);
    j->buf = NULL;
}

/* drops n (even) bytes from the head; the lock is held */
static void jitter_drop(struct jitter *j, size_t n)
{
    if (n > j->len) n = j->len;
    j->head = (j->head + n) % j->cap;
    j->len -= n;
    j->dropped += n;
}

/* What the socket delivered (any length, a sample may be split). */
static void jitter_put(struct jitter *j, const char *p, size_t n)
{
    pthread_mutex_lock(&j->mu);
    if (n > j->cap) { /* never with the sizes used; keep the newest */
        size_t skip = (n - j->cap + 1) & ~(size_t)1;
        jitter_drop(j, j->len & ~(size_t)1);
        j->dropped += skip;
        p += skip;
        n -= skip;
    }
    if (j->len + n > j->cap)
        jitter_drop(j, (j->len + n - j->cap + 1) & ~(size_t)1);
    size_t tail = (j->head + j->len) % j->cap;
    size_t first = j->cap - tail < n ? j->cap - tail : n;
    memcpy(j->buf + tail, p, first);
    memcpy(j->buf, p + first, n - first);
    j->len += n;
    if (j->len > j->max)
        jitter_drop(j, (j->len - j->prime) & ~(size_t)1);
    pthread_mutex_unlock(&j->mu);
}

/* One period of n (even) bytes into out: 1 with the page's voice, 0 with
 * silence (nothing in time, or still filling the cushion). */
static int jitter_take(struct jitter *j, char *out, size_t n)
{
    int got = 0;
    pthread_mutex_lock(&j->mu);
    size_t need = j->prime > n ? j->prime : n;
    if (!j->primed && j->len >= need)
        j->primed = 1;
    if (j->primed && j->len >= n) {
        size_t first = j->cap - j->head < n ? j->cap - j->head : n;
        memcpy(out, j->buf + j->head, first);
        memcpy(out + first, j->buf, n - first);
        j->head = (j->head + n) % j->cap;
        j->len -= n;
        j->taken++;
        got = 1;
    } else {
        if (j->primed) {
            j->primed = 0;
            j->underruns++;
        }
        j->silent++;
        memset(out, 0, n);
    }
    pthread_mutex_unlock(&j->mu);
    return got;
}

#endif
