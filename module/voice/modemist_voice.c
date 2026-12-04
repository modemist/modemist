/*
 * modemist-voice: a module's call sound as raw PCM on a local TCP
 * connection, for `modemist-cap --sound-stream tcp://127.0.0.1:PORT`, when
 * the capability runs inside the module. Signed 16-bit little-endian, mono,
 * 8 kHz both ways.
 *
 * Nothing here is specific to one module: which PCMs carry the call, which
 * mixers route it, the voice session to open, what to send after a call and
 * the vendor library are all options, and each module profile gives them
 * (`install.sound.helper`). What stays here is what every module needs:
 * opening the PCMs (plain ALSA ioctls, like tinyalsa), a wall-clock pace for
 * both directions (a driver that accepts writes at once and recovers from an
 * xrun at once must not be trusted to set the rate), real-time priority, a
 * small playback cushion, and a jitter buffer for the voice coming in: the
 * playback never waits for the network, it plays silence when a period is
 * not there in time (jitter.h).
 *
 *   modemist-voice serve --capture-device DEV --playback-device DEV [options]
 *       one client at a time; the sound runs while it is connected
 *   modemist-voice record SECONDS FILE --capture-device DEV --playback-device DEV [options]
 *       test: the far end -> FILE, a 1 kHz tone into the call
 *   modemist-voice mixer NAME VALUE --vendor-lib LIB
 *
 * options:
 *   --listen PORT                 serve on 127.0.0.1:PORT (7290)
 *   --period FRAMES               frames per PCM period (160 = 20 ms)
 *   --rate HZ                     the PCMs' rate when it is a multiple of 8000
 *   --lead PERIODS                playback periods written ahead (5)
 *   --jitter MS                   serve: voice buffered before it is played,
 *                                 again after each gap (40)
 *   --jitter-max MS               serve: more buffered than this (the page's
 *                                 clock is faster) is cut back to --jitter (120)
 *   --vendor-lib LIB              the module's audio library (Quectel's
 *                                 libql_lib_audio.so.1 API): mixers and the
 *                                 voice session go through it
 *   --route-device DEV            a voice session to open (hostless) each call
 *   --route-mixer NAME=ON:OFF     set before the session, back after (repeat;
 *                                 undone in reverse order)
 *   --stream-mixer NAME=ON:OFF    set while the PCMs run (repeat)
 *   --reset-fifo PATH             after each call, write --reset-line lines to
 *   --reset-line LINE             this FIFO (repeat; skipped when nobody reads)
 *   --order 0|1|2                 when the voice session opens: 0 after the
 *                                 mixers, before the PCMs start (default);
 *                                 1 before the PCMs open; 2 mixers after the PCMs
 *   --vendor-io                   PCM data through the vendor library too
 *   --no-pace                     trust the driver's blocking
 *   --verbose
 *
 * The vendor library calls, the mixer handling and the voice session come
 * from MaVo's module/mavo_pcm_bridge.c (MIT License, Copyright (c) 2026 MaVo
 * contributors). The vendor library is the module's own, loaded at run time.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sound/asound.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "jitter.h"

#define RATE 8000U
#define CHANNELS 1U
#define FORMAT_S16_LE 2U
/* flags of the vendor library's quec_pcm_open (out / in, mono; +1 hostless) */
#define PLAYBACK_FLAGS 0x01000000U
#define CAPTURE_FLAGS 0x11000000U
#define VOICE_PLAYBACK_FLAGS 0x01000001U
#define VOICE_CAPTURE_FLAGS 0x11000001U

#define MAX_LIST 16

typedef void *(*pcm_open_fn)(const char *, unsigned, unsigned, unsigned, unsigned, unsigned);
typedef int (*pcm_close_fn)(void *);
typedef int (*pcm_io_fn)(void *, void *, unsigned);
typedef unsigned (*pcm_len_fn)(void *);
typedef int (*set_mixer_fn)(const char *, int, const char *);

static struct {
    pcm_open_fn open;
    pcm_close_fn close;
    pcm_io_fn read, write;
    pcm_len_fn len;
    set_mixer_fn mixer;
} api;

/* NAME=ON:OFF */
struct mix {
    const char *name, *on, *off;
};

static struct {
    const char *capture, *playback, *route_dev;
    const char *vendor_lib;
    struct mix route_mix[MAX_LIST], stream_mix[MAX_LIST];
    int n_route_mix, n_stream_mix;
    const char *reset_fifo;
    const char *reset_lines[MAX_LIST];
    int n_reset;
    int verbose;
    int vendor_io;        /* PCM data through the vendor library, not raw ALSA */
    unsigned period;      /* frames per period (raw ALSA) */
    int order;
    unsigned dev_rate;    /* the PCMs' rate (raw ALSA); the stream stays 8 kHz */
    int pace;             /* wall-clock pacing of both directions */
    unsigned lead;        /* playback periods written ahead */
    unsigned jitter_ms, jitter_max_ms;
} opt = {.period = 160, .dev_rate = 8000, .pace = 1, .lead = 5, .jitter_ms = 40, .jitter_max_ms = 120};

static volatile sig_atomic_t stopping;

static void logf_(const char *level, const char *fmt, ...)
{
    va_list ap;
    struct timespec t;
    clock_gettime(CLOCK_REALTIME, &t);
    /* dprintf, not stderr: zig's glibc 2.22 stubs break the copy relocation
     * of stdout / stderr on ARM (the program crashes while loading). */
    dprintf(2, "%ld.%03ld modemist-voice %s: ", (long)t.tv_sec, t.tv_nsec / 1000000L, level);
    va_start(ap, fmt);
    vdprintf(2, fmt, ap);
    va_end(ap);
    dprintf(2, "\n");
}

static int load_api(void)
{
    if (!opt.vendor_lib)
        return 0;
    void *h = dlopen(opt.vendor_lib, RTLD_NOW | RTLD_LOCAL);
    if (!h) {
        logf_("error", "dlopen %s: %s", opt.vendor_lib, dlerror());
        return -1;
    }
    api.open = (pcm_open_fn)dlsym(h, "quec_pcm_open");
    api.close = (pcm_close_fn)dlsym(h, "quec_pcm_close");
    api.read = (pcm_io_fn)dlsym(h, "quec_read_pcm");
    api.write = (pcm_io_fn)dlsym(h, "quec_write_pcm");
    api.len = (pcm_len_fn)dlsym(h, "quec_get_pem_buffer_len");
    api.mixer = (set_mixer_fn)dlsym(h, "quectel_clt_set_mixer_value");
    if (!api.open || !api.close || !api.read || !api.write || !api.len || !api.mixer) {
        logf_("error", "%s lacks a function this program needs", opt.vendor_lib);
        return -1;
    }
    return 0;
}

/* The vendor setter returns 0 on failure (MaVo). */
static int mixer(const char *name, const char *value)
{
    if (!api.mixer) {
        logf_("error", "mixer %s: needs --vendor-lib", name);
        return -1;
    }
    if (api.mixer(name, 1, value) == 0) {
        logf_("error", "mixer %s=%s failed", name, value);
        return -1;
    }
    if (opt.verbose)
        logf_("info", "mixer %s=%s", name, value);
    return 0;
}

static int valid_len(unsigned n) { return n >= 160U && n <= 65536U && (n & 1U) == 0U; }

/* ------------------------------------------------------------- raw ALSA */
/* The data PCMs are opened with plain ALSA ioctls (like tinyalsa): RW
 * interleaved, S16_LE, mono, 8 kHz, explicit periods and an explicit START.
 * Through the vendor library the AFE proxy capture returned at once with
 * zeros (no pacing), in and out of a call (2026-12-03). */

static void hw_mask(struct snd_pcm_hw_params *p, int n, unsigned bit)
{
    struct snd_mask *m = &p->masks[n - SNDRV_PCM_HW_PARAM_FIRST_MASK];
    memset(m->bits, 0, sizeof m->bits);
    m->bits[bit >> 5] |= 1U << (bit & 31U);
}

static void hw_int(struct snd_pcm_hw_params *p, int n, unsigned v)
{
    struct snd_interval *i = &p->intervals[n - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL];
    i->min = i->max = v;
    i->integer = 1;
}

struct pcm {
    void *vendor;
    int fd;
    int capture;
    int started;
    unsigned bytes; /* one period */
    struct timespec next; /* pacing */
    unsigned lead;        /* periods still to write unpaced (a cushion) */
    double late_max;      /* pacing: how late the wake-ups were (s) */
    unsigned long late_2ms, late_5ms, paced;
};

/* PREPARE, and START a capture that has been started before (an xrun). A
 * new capture is started by pcm_go() once the voice session is up: the
 * kernel's own USB audio function also only prepares these two PCMs when it
 * is enabled and starts them later (seen on the real module, 2026-12-03);
 * started early, the proxy capture returned a "full" buffer of zeros at once. */
static int raw_start(struct pcm *p)
{
    if (ioctl(p->fd, SNDRV_PCM_IOCTL_PREPARE) < 0)
        return -1;
    if (p->capture && p->started && ioctl(p->fd, SNDRV_PCM_IOCTL_START) < 0)
        return -1;
    return 0;
}

static int pcm_go(struct pcm *p)
{
    if (p->vendor || p->fd < 0 || !p->capture)
        return 0;
    p->started = 1;
    return ioctl(p->fd, SNDRV_PCM_IOCTL_START);
}

static int raw_open(struct pcm *p, const char *dev, int capture)
{
    unsigned card = 0, device = 0;
    char path[64];
    if (sscanf(dev, "hw:%u,%u", &card, &device) != 2) {
        logf_("error", "%s: want hw:CARD,DEVICE", dev);
        return -1;
    }
    snprintf(path, sizeof path, "/dev/snd/pcmC%uD%u%c", card, device, capture ? 'c' : 'p');
    p->fd = open(path, O_RDWR | O_CLOEXEC);
    if (p->fd < 0) {
        logf_("error", "open %s: %s", path, strerror(errno));
        return -1;
    }
    struct snd_pcm_hw_params hp;
    memset(&hp, 0, sizeof hp);
    for (int n = SNDRV_PCM_HW_PARAM_FIRST_MASK; n <= SNDRV_PCM_HW_PARAM_LAST_MASK; n++)
        memset(hp.masks[n - SNDRV_PCM_HW_PARAM_FIRST_MASK].bits, 0xff, sizeof hp.masks[0].bits);
    for (int n = SNDRV_PCM_HW_PARAM_FIRST_INTERVAL; n <= SNDRV_PCM_HW_PARAM_LAST_INTERVAL; n++)
        hp.intervals[n - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL].max = ~0U;
    hp.rmask = ~0U;
    hp.info = ~0U;
    hw_mask(&hp, SNDRV_PCM_HW_PARAM_ACCESS, SNDRV_PCM_ACCESS_RW_INTERLEAVED);
    hw_mask(&hp, SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_FORMAT_S16_LE);
    hw_mask(&hp, SNDRV_PCM_HW_PARAM_SUBFORMAT, SNDRV_PCM_SUBFORMAT_STD);
    hw_int(&hp, SNDRV_PCM_HW_PARAM_SAMPLE_BITS, 16);
    hw_int(&hp, SNDRV_PCM_HW_PARAM_FRAME_BITS, 16);
    hw_int(&hp, SNDRV_PCM_HW_PARAM_CHANNELS, CHANNELS);
    hw_int(&hp, SNDRV_PCM_HW_PARAM_RATE, opt.dev_rate);
    /* The AFE proxy takes 256-byte periods only (128 frames here); the
     * buffer is left to the driver (it picked 98304 bytes). */
    hw_int(&hp, SNDRV_PCM_HW_PARAM_PERIOD_SIZE, opt.period);
    if (ioctl(p->fd, SNDRV_PCM_IOCTL_HW_PARAMS, &hp) < 0) {
        logf_("error", "%s hw params (%u Hz mono S16, %u-frame periods): %s", path, opt.dev_rate, opt.period, strerror(errno));
        goto fail;
    }
    unsigned buffer = hp.intervals[SNDRV_PCM_HW_PARAM_BUFFER_SIZE - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL].min;
    if (buffer < opt.period * 2)
        buffer = opt.period * 2;
    if (opt.verbose)
        logf_("info", "%s: period %u frames, buffer %u frames", path, opt.period, buffer);
    struct snd_pcm_sw_params sp;
    memset(&sp, 0, sizeof sp);
    sp.tstamp_mode = SNDRV_PCM_TSTAMP_NONE;
    sp.period_step = 1;
    sp.avail_min = opt.period;
    /* start at the first period; never stop on an under/overrun: the proxy
     * hands every written period to the DSP at once, so the ALSA side looks
     * empty after each write and an xrun stop + recovery per period would
     * cut the sound (the pacing above keeps the real rate) */
    sp.start_threshold = 1;
    sp.boundary = buffer;
    while (sp.boundary * 2 <= 0x7fffffffUL - buffer)
        sp.boundary *= 2;
    sp.stop_threshold = sp.boundary;
    if (ioctl(p->fd, SNDRV_PCM_IOCTL_SW_PARAMS, &sp) < 0) {
        logf_("error", "%s sw params: %s", path, strerror(errno));
        goto fail;
    }
    p->capture = capture;
    p->bytes = opt.period * 2;
    if (raw_start(p) < 0) {
        logf_("error", "%s prepare/start: %s", path, strerror(errno));
        goto fail;
    }
    return 0;
fail:
    close(p->fd);
    p->fd = -1;
    return -1;
}

static int pcm_open2(struct pcm *p, const char *dev, int capture)
{
    memset(p, 0, sizeof *p);
    p->fd = -1;
    p->capture = capture;
    if (!opt.vendor_io)
        return raw_open(p, dev, capture);
    p->vendor = api.open(dev, capture ? CAPTURE_FLAGS : PLAYBACK_FLAGS, RATE, CHANNELS, FORMAT_S16_LE, 0);
    if (!p->vendor)
        return -1;
    p->bytes = api.len(p->vendor);
    if (!valid_len(p->bytes)) {
        logf_("error", "%s buffer length %u", dev, p->bytes);
        return -1;
    }
    return 0;
}

/* Wall-clock pacing (SimHolder's fix for the same symptom on this module):
 * the proxy PCMs accept writes at once and hand out reads at once, and
 * recover from an xrun at once, so a loop that trusts them to block bursts a
 * period train and then underruns ("tick - gap - tick" in the call). Each
 * direction keeps its own clock and moves at most one period per period
 * time, however fast the driver answers. */
static void pace(struct pcm *p)
{
    unsigned rate = opt.vendor_io ? RATE : opt.dev_rate;
    long period_ns = (long)((double)(p->bytes / 2) * 1e9 / rate);
    if (p->next.tv_sec == 0) {
        clock_gettime(CLOCK_MONOTONIC, &p->next);
        return;
    }
    p->next.tv_nsec += period_ns;
    while (p->next.tv_nsec >= 1000000000L) {
        p->next.tv_nsec -= 1000000000L;
        p->next.tv_sec++;
    }
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    double behind = (now.tv_sec - p->next.tv_sec) + (now.tv_nsec - p->next.tv_nsec) / 1e9;
    if (behind > 0.2) {
        p->next = now; /* fell far behind (a stall): do not burst to catch up */
        return;
    }
    while (clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &p->next, NULL) == EINTR && !stopping)
        ;
    clock_gettime(CLOCK_MONOTONIC, &now);
    double late = (now.tv_sec - p->next.tv_sec) + (now.tv_nsec - p->next.tv_nsec) / 1e9;
    p->paced++;
    if (late > p->late_max) p->late_max = late;
    if (late > 0.002) p->late_2ms++;
    if (late > 0.005) p->late_5ms++;
}

/* One period; 0 on success. A raw xrun is recovered once. */
static int pcm_io(struct pcm *p, void *buf)
{
    if (p->lead)
        p->lead--; /* the cushion goes in at once; the clock starts after it */
    else if (opt.pace)
        pace(p);
    if (p->vendor)
        return p->capture ? api.read(p->vendor, buf, p->bytes) : api.write(p->vendor, buf, p->bytes);
    for (int tries = 0; tries < 2; tries++) {
        struct snd_xferi x;
        memset(&x, 0, sizeof x);
        x.buf = buf;
        x.frames = p->bytes / 2;
        if (ioctl(p->fd, p->capture ? SNDRV_PCM_IOCTL_READI_FRAMES : SNDRV_PCM_IOCTL_WRITEI_FRAMES, &x) == 0)
            return 0;
        if (errno != EPIPE || raw_start(p) < 0)
            return -1;
        if (opt.verbose)
            logf_("warn", "%s xrun, restarted", p->capture ? "capture" : "playback");
    }
    return -1;
}

static void pcm_close2(struct pcm *p)
{
    if (p->vendor) api.close(p->vendor);
    if (p->fd >= 0) {
        ioctl(p->fd, SNDRV_PCM_IOCTL_DROP);
        close(p->fd);
    }
    p->vendor = NULL;
    p->fd = -1;
}

/* ------------------------------------------------------------ a session */

struct session {
    int fd;          /* client socket, or -1 */
    FILE *rec;       /* record mode: far end goes here */
    double seconds;  /* record mode: how long */
    void *route_cap, *route_play;
    struct pcm cap, play;
    int route_on, down_on, up_on;
    volatile int done;
    unsigned long down_frames, up_frames;
    unsigned long down_nonzero, down_loud; /* samples != 0, |x| >= 256 */
    int down_peak;
    struct timespec t0;
    struct jitter jb;  /* serve mode: the voice coming in */
};

/* After a call, lines for a FIFO the module's own voice service reads
 * (QDC507: "T", "T", "B" to /run/voc_svr roll its voice routing back, as
 * MaVo and SimHolder do; without it a later call's downlink can be silent).
 * Opened non-blocking: when nothing reads the FIFO it is skipped. */
static void reset_after_call(void)
{
    if (!opt.reset_fifo || !opt.n_reset)
        return;
    int fd = open(opt.reset_fifo, O_WRONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        logf_("info", "%s: %s (skipped)", opt.reset_fifo, strerror(errno));
        return;
    }
    int ok = 1;
    for (int i = 0; i < opt.n_reset && ok; i++)
        ok = dprintf(fd, "%s\n", opt.reset_lines[i]) > 0;
    close(fd);
    logf_("info", "%s: %d reset line(s) %s", opt.reset_fifo, opt.n_reset, ok ? "sent" : "failed");
}

/* Sets each mixer to its ON value, or (undo) back to OFF in reverse order. */
static int mixers(const struct mix *m, int n, int on)
{
    int rc = 0;
    for (int i = 0; i < n; i++) {
        const struct mix *x = on ? &m[i] : &m[n - 1 - i];
        if (mixer(x->name, on ? x->on : x->off) && on)
            return -1;
    }
    return rc;
}

static void route_off(struct session *s)
{
    if (s->route_play) api.close(s->route_play);
    if (s->route_cap) api.close(s->route_cap);
    s->route_play = s->route_cap = NULL;
    if (s->route_on) {
        mixers(opt.route_mix, opt.n_route_mix, 0);
        s->route_on = 0;
        reset_after_call();
    }
}

static int route_mixers(struct session *s)
{
    if (s->route_on)
        return 0;
    s->route_on = 1;
    return mixers(opt.route_mix, opt.n_route_mix, 1);
}

/* The voice session (e.g. a hostless VoLTE front end), opened both ways. */
static int route_voice(struct session *s)
{
    s->route_cap = api.open(opt.route_dev, VOICE_CAPTURE_FLAGS, RATE, CHANNELS, FORMAT_S16_LE, 1);
    s->route_play = api.open(opt.route_dev, VOICE_PLAYBACK_FLAGS, RATE, CHANNELS, FORMAT_S16_LE, 1);
    if (!s->route_cap || !s->route_play) {
        logf_("error", "could not open the voice session on %s", opt.route_dev);
        return -1;
    }
    logf_("info", "voice session open on %s", opt.route_dev);
    return 0;
}

/* Real-time priority for the two sound threads: wake-ups on time matter
 * more than anything else this small CPU does during a call. */
static void realtime(const char *name)
{
    struct sched_param sp = {.sched_priority = 20};
    if (pthread_setschedparam(pthread_self(), SCHED_FIFO, &sp) != 0 && opt.verbose)
        logf_("warn", "%s: no real-time priority", name);
}

/* The device may run faster than the 8 kHz stream (k = dev_rate / 8000):
 * the capture is averaged k:1, the playback repeated 1:k. */
static unsigned ratio(void) { return opt.vendor_io ? 1U : opt.dev_rate / RATE; }

static void *down_thread(void *p)
{
    struct session *s = p;
    realtime("capture");
    unsigned len = s->cap.bytes, k = ratio();
    unsigned out_len = len / k;
    char *buf = calloc(1, len);
    short *out = calloc(1, out_len);
    double frames_limit = s->seconds * RATE * 2.0 / out_len;
    while (!s->done && !stopping) {
        if (pcm_io(&s->cap, buf) != 0) {
            logf_("error", "capture read failed: %s", strerror(errno));
            break;
        }
        s->down_frames++;
        const short *in = (const short *)buf;
        for (unsigned i = 0; i < len / 2; i++) {
            int a = in[i] < 0 ? -in[i] : in[i];
            if (a) s->down_nonzero++;
            if (a >= 256) s->down_loud++;
            if (a > s->down_peak) s->down_peak = a;
        }
        for (unsigned i = 0; i < out_len / 2; i++) {
            int acc = 0;
            for (unsigned j = 0; j < k; j++)
                acc += in[i * k + j];
            out[i] = (short)(acc / (int)k);
        }
        if (s->rec) {
            /* the file gets SECONDS of sound; the session lasts SECONDS of
             * wall time (so the tone plays that long even when the capture
             * runs ahead) */
            if (s->down_frames <= frames_limit)
                fwrite(out, 1, out_len, s->rec);
            struct timespec t;
            clock_gettime(CLOCK_MONOTONIC, &t);
            if ((t.tv_sec - s->t0.tv_sec) + (t.tv_nsec - s->t0.tv_nsec) / 1e9 >= s->seconds)
                break;
            if (s->down_frames > frames_limit)
                usleep(16000);
            continue;
        }
        size_t off = 0;
        while (off < out_len) {
            ssize_t n = send(s->fd, (char *)out + off, out_len - off, MSG_NOSIGNAL);
            if (n > 0) { off += (size_t)n; continue; }
            if (n < 0 && errno == EINTR) continue;
            goto out; /* client gone */
        }
    }
out:
    free(buf);
    free(out);
    s->done = 1;
    return NULL;
}

static void *up_thread(void *p)
{
    struct session *s = p;
    realtime("playback");
    unsigned len = s->play.bytes, k = ratio();
    unsigned in_len = len / k;
    char *buf = calloc(1, len);
    short *in = calloc(1, in_len);
    unsigned long n_tone = 0;
    unsigned dev = opt.vendor_io ? RATE : opt.dev_rate;
    while (!s->done && !stopping) {
        if (s->rec) {
            /* a 1 kHz tone at about -12 dBFS, at the device's rate */
            short *v = (short *)buf;
            for (unsigned i = 0; i < len / 2; i++, n_tone++)
                v[i] = (short)(8000.0 * sin(2.0 * M_PI * 1000.0 * (double)n_tone / dev));
        } else {
            /* what came in by now, or silence: never wait for the network */
            jitter_take(&s->jb, (char *)in, in_len);
            short *v = (short *)buf;
            for (unsigned i = 0; i < in_len / 2; i++)
                for (unsigned j = 0; j < k; j++)
                    v[i * k + j] = in[i];
        }
        if (pcm_io(&s->play, buf) != 0) {
            logf_("error", "playback write failed: %s", strerror(errno));
            break;
        }
        s->up_frames++;
    }
    free(buf);
    free(in);
    s->done = 1;
    return NULL;
}

/* serve: the socket into the jitter buffer, until the client goes */
static void *recv_thread(void *p)
{
    struct session *s = p;
    char tmp[2048];
    while (!s->done && !stopping) {
        ssize_t n = recv(s->fd, tmp, sizeof tmp, 0);
        if (n > 0) {
            jitter_put(&s->jb, tmp, (size_t)n);
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        break; /* closed or broken */
    }
    s->done = 1;
    return NULL;
}

static int run_session(struct session *s)
{
    int rc = -1;
    pthread_t down, up, rx;
    int down_started = 0, up_started = 0, rx_started = 0;
    if (s->fd >= 0 && jitter_init(&s->jb, opt.jitter_ms * 16U, opt.jitter_max_ms * 16U, RATE * 2U) < 0) {
        logf_("error", "out of memory");
        return -1;
    }
    /* The proxy PCMs open first, then the voice session (SimHolder's order:
     * the USB audio gadget holds them before the route is switched). With
     * --route-first the voice session opens first. */
    /* order 0 (SimHolder's): mixers, proxies prepared, voice session,
     * START; 1: mixers, voice session, proxies, START; 2: proxies, mixers,
     * voice session, START. */
    int route = opt.route_dev || opt.n_route_mix;
    if (route && opt.order != 2 && route_mixers(s))
        goto out;
    if (opt.route_dev && opt.order == 1 && route_voice(s))
        goto out;
    if (opt.n_stream_mix) {
        s->down_on = 1;
        if (mixers(opt.stream_mix, opt.n_stream_mix, 1))
            goto out;
    }
    if (pcm_open2(&s->cap, opt.capture, 1)) {
        logf_("error", "could not open capture %s", opt.capture);
        goto out;
    }
    if (pcm_open2(&s->play, opt.playback, 0)) {
        logf_("error", "could not open playback %s", opt.playback);
        goto out;
    }
    s->play.lead = opt.lead;
    if (route && opt.order == 2 && route_mixers(s))
        goto out;
    if (opt.route_dev && opt.order != 1 && route_voice(s))
        goto out;
    if (pcm_go(&s->cap) < 0) {
        logf_("error", "capture start: %s", strerror(errno));
        goto out;
    }
    clock_gettime(CLOCK_MONOTONIC, &s->t0);
    logf_("info", "sound on (%s): capture %s (%u bytes), playback %s (%u bytes)", opt.vendor_io ? "vendor library" : "raw ALSA",
          opt.capture, s->cap.bytes, opt.playback, s->play.bytes);
    if (s->fd >= 0 && pthread_create(&rx, NULL, recv_thread, s) == 0) rx_started = 1;
    if (pthread_create(&down, NULL, down_thread, s) == 0) down_started = 1;
    if (pthread_create(&up, NULL, up_thread, s) == 0) up_started = 1;
    if (!down_started || !up_started || (s->fd >= 0 && !rx_started)) {
        s->done = 1;
    }
    while (!s->done && !stopping)
        usleep(20000);
    s->done = 1;
    if (s->fd >= 0) shutdown(s->fd, SHUT_RDWR);
    /* a blocked PCM read/write returns within one period */
    if (down_started) pthread_join(down, NULL);
    if (up_started) pthread_join(up, NULL);
    if (rx_started) pthread_join(rx, NULL); /* recv ends with the shutdown */
    rc = 0;
out:
    pcm_close2(&s->play);
    pcm_close2(&s->cap);
    if (s->down_on) mixers(opt.stream_mix, opt.n_stream_mix, 0);
    s->up_on = s->down_on = 0;
    route_off(s);
    struct timespec t1;
    clock_gettime(CLOCK_MONOTONIC, &t1);
    double secs = (t1.tv_sec - s->t0.tv_sec) + (t1.tv_nsec - s->t0.tv_nsec) / 1e9;
    logf_("info", "pacing (playback): %lu wake-ups, %lu > 2 ms late, %lu > 5 ms late, worst %.1f ms; (capture) worst %.1f ms",
          s->play.paced, s->play.late_2ms, s->play.late_5ms, s->play.late_max * 1e3, s->cap.late_max * 1e3);
    logf_("info", "sound off: %lu periods from the call, %lu into it, in %.2f s; far end: %lu non-zero samples, %lu >= 256, peak %d",
          s->down_frames, s->up_frames, s->t0.tv_sec ? secs : 0.0, s->down_nonzero, s->down_loud, s->down_peak);
    if (s->jb.buf) {
        logf_("info", "into the call: %lu periods of the page's voice, %lu of silence (%lu gaps), %lu bytes dropped (ahead)",
              s->jb.taken, s->jb.silent, s->jb.underruns, s->jb.dropped);
        jitter_free(&s->jb);
    }
    return rc;
}

/* ------------------------------------------------------------------ main */

static void on_signal(int sig) { (void)sig; stopping = 1; }

static void usage(void)
{
    dprintf(2,
            "usage: modemist-voice serve --capture-device DEV --playback-device DEV [options]\n"
            "       modemist-voice record SECONDS FILE --capture-device DEV --playback-device DEV [options]\n"
            "       modemist-voice mixer NAME VALUE --vendor-lib LIB\n"
            "options: --listen PORT (7290) --period FRAMES (160) --rate HZ (8000) --lead PERIODS (5)\n"
            "         --jitter MS (40) --jitter-max MS (120)\n"
            "         --vendor-lib LIB --route-device DEV --route-mixer NAME=ON:OFF --stream-mixer NAME=ON:OFF\n"
            "         --reset-fifo PATH --reset-line LINE --order 0|1|2 --vendor-io --no-pace --verbose\n");
    exit(2);
}

/* NAME=ON:OFF (the name may contain spaces and '='; the last '=' splits). */
static void add_mix(struct mix *list, int *n, char *arg)
{
    char *eq = strrchr(arg, '=');
    char *colon = eq ? strchr(eq, ':') : NULL;
    if (!eq || !colon || *n >= MAX_LIST) usage();
    *eq = 0;
    *colon = 0;
    list[*n].name = arg;
    list[*n].on = eq + 1;
    list[*n].off = colon + 1;
    (*n)++;
}

int main(int argc, char **argv)
{
    if (argc < 2) usage();
    const char *mode = argv[1];
    int port = 7290;
    double seconds = 0;
    const char *file = NULL;
    const char *mix_name = NULL, *mix_value = NULL;
    int i = 2;
    if (!strcmp(mode, "record")) {
        if (argc < 4) usage();
        seconds = atof(argv[2]);
        file = argv[3];
        i = 4;
    } else if (!strcmp(mode, "mixer")) {
        if (argc < 4) usage();
        mix_name = argv[2];
        mix_value = argv[3];
        i = 4;
    } else if (strcmp(mode, "serve")) {
        usage();
    }
    for (; i < argc; i++) {
        if (!strcmp(argv[i], "--listen") && i + 1 < argc) port = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--capture-device") && i + 1 < argc) opt.capture = argv[++i];
        else if (!strcmp(argv[i], "--playback-device") && i + 1 < argc) opt.playback = argv[++i];
        else if (!strcmp(argv[i], "--route-device") && i + 1 < argc) opt.route_dev = argv[++i];
        else if (!strcmp(argv[i], "--route-mixer") && i + 1 < argc) add_mix(opt.route_mix, &opt.n_route_mix, argv[++i]);
        else if (!strcmp(argv[i], "--stream-mixer") && i + 1 < argc) add_mix(opt.stream_mix, &opt.n_stream_mix, argv[++i]);
        else if (!strcmp(argv[i], "--vendor-lib") && i + 1 < argc) opt.vendor_lib = argv[++i];
        else if (!strcmp(argv[i], "--reset-fifo") && i + 1 < argc) opt.reset_fifo = argv[++i];
        else if (!strcmp(argv[i], "--reset-line") && i + 1 < argc && opt.n_reset < MAX_LIST) opt.reset_lines[opt.n_reset++] = argv[++i];
        else if (!strcmp(argv[i], "--vendor-io")) opt.vendor_io = 1;
        else if (!strcmp(argv[i], "--no-pace")) opt.pace = 0;
        else if (!strcmp(argv[i], "--lead") && i + 1 < argc) opt.lead = (unsigned)atoi(argv[++i]);
        else if (!strcmp(argv[i], "--jitter") && i + 1 < argc) opt.jitter_ms = (unsigned)atoi(argv[++i]);
        else if (!strcmp(argv[i], "--jitter-max") && i + 1 < argc) opt.jitter_max_ms = (unsigned)atoi(argv[++i]);
        else if (!strcmp(argv[i], "--order") && i + 1 < argc) opt.order = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--rate") && i + 1 < argc) {
            opt.dev_rate = (unsigned)atoi(argv[++i]);
            if (opt.dev_rate % RATE || opt.dev_rate < RATE) usage();
        }
        else if (!strcmp(argv[i], "--period") && i + 1 < argc) opt.period = (unsigned)atoi(argv[++i]);
        else if (!strcmp(argv[i], "--verbose")) opt.verbose = 1;
        else usage();
    }
    if (mix_name) {
        if (load_api()) return 1;
        return mixer(mix_name, mix_value) ? 1 : 0;
    }
    if (!opt.capture || !opt.playback) {
        dprintf(2, "modemist-voice: --capture-device and --playback-device are required (they differ per module)\n");
        usage();
    }
    if ((opt.route_dev || opt.n_route_mix || opt.n_stream_mix || opt.vendor_io) && !opt.vendor_lib) {
        dprintf(2, "modemist-voice: mixers, a voice session and --vendor-io need --vendor-lib\n");
        return 2;
    }
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_signal;
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    signal(SIGPIPE, SIG_IGN);
    if (load_api()) return 1;

    if (file) {
        struct session s;
        memset(&s, 0, sizeof s);
        s.fd = -1;
        s.seconds = seconds;
        s.rec = fopen(file, "wb");
        if (!s.rec) {
            logf_("error", "%s: %s", file, strerror(errno));
            return 1;
        }
        int rc = run_session(&s);
        fclose(s.rec);
        return rc ? 1 : 0;
    }

    int ln = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    int one = 1;
    setsockopt(ln, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons((unsigned short)port);
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(ln, (struct sockaddr *)&a, sizeof a) || listen(ln, 1)) {
        logf_("error", "listen 127.0.0.1:%d: %s", port, strerror(errno));
        return 1;
    }
    logf_("info", "listening on 127.0.0.1:%d (capture %s, playback %s, %d-frame periods%s%s)", port, opt.capture, opt.playback,
          opt.period, opt.route_dev ? ", voice session on " : "", opt.route_dev ? opt.route_dev : "");
    while (!stopping) {
        int fd = accept4(ln, NULL, NULL, SOCK_CLOEXEC);
        if (fd < 0) {
            if (errno == EINTR) continue;
            logf_("error", "accept: %s", strerror(errno));
            sleep(1);
            continue;
        }
        setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
        struct session s;
        memset(&s, 0, sizeof s);
        s.fd = fd;
        run_session(&s);
        close(fd);
    }
    close(ln);
    return 0;
}
