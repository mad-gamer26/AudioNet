/*
 * tonewriter.c — a throwaway test writer for the AudioNet virtual mic.
 *
 * Creates the shared-memory ring the driver reads and fills it with a
 * 440 Hz sine at 48 kHz stereo, in real time, exactly as the real engine
 * will. Use it to prove the driver path end to end: run this, then record
 * the "AudioNet" input in any app and you should capture the tone.
 *
 *   clang -O2 -o tonewriter tonewriter.c && ./tonewriter [seconds]
 */
#include <fcntl.h>
#include <math.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#include "audionet_shm.h"

int main(int argc, char **argv)
{
    double seconds = (argc > 1) ? atof(argv[1]) : 30.0;

    shm_unlink(AUDIONET_SHM_NAME);
    int fd = shm_open(AUDIONET_SHM_NAME, O_CREAT | O_RDWR, 0666);
    if (fd < 0) {
        perror("shm_open");
        return 1;
    }
    if (ftruncate(fd, sizeof(audionet_shm_t)) != 0) {
        perror("ftruncate");
        return 1;
    }
    fchmod(fd, 0666);
    audionet_shm_t *s = mmap(NULL, sizeof(audionet_shm_t), PROT_READ | PROT_WRITE,
                             MAP_SHARED, fd, 0);
    if (s == MAP_FAILED) {
        perror("mmap");
        return 1;
    }
    memset(s, 0, sizeof(*s));
    s->version = AUDIONET_SHM_VERSION;
    s->sample_rate = AUDIONET_SAMPLE_RATE;
    s->channels = AUDIONET_CHANNELS;
    s->ring_frames = AUDIONET_RING_FRAMES;
    s->writer_epoch = 1;
    atomic_store_explicit((_Atomic uint64_t *)&s->write_frame, 0, memory_order_release);
    s->magic = AUDIONET_SHM_MAGIC; /* publish last */

    printf("writing a 440 Hz tone for %.0f s (Ctrl-C to stop)\n", seconds);

    const double rate = AUDIONET_SAMPLE_RATE;
    const double freq = 440.0;
    uint64_t total = (uint64_t)(seconds * rate);
    uint64_t written = 0;
    double phase = 0.0;
    const double dphase = 2.0 * M_PI * freq / rate;

    /* Produce in ~10 ms chunks, pacing to real time. */
    const uint64_t chunk = (uint64_t)(rate * 0.01);
    struct timespec t0;
    clock_gettime(CLOCK_MONOTONIC, &t0);

    while (written < total) {
        uint64_t n = chunk;
        if (written + n > total) {
            n = total - written;
        }
        uint64_t w = atomic_load_explicit((_Atomic uint64_t *)&s->write_frame, memory_order_relaxed);
        for (uint64_t i = 0; i < n; ++i) {
            float v = (float)(0.25 * sin(phase));
            phase += dphase;
            if (phase > 2.0 * M_PI) {
                phase -= 2.0 * M_PI;
            }
            uint64_t slot = ((w + i) % AUDIONET_RING_FRAMES) * AUDIONET_CHANNELS;
            s->samples[slot + 0] = v;
            s->samples[slot + 1] = v;
        }
        s->host_time = mach_absolute_time();
        atomic_store_explicit((_Atomic uint64_t *)&s->write_frame, w + n, memory_order_release);
        written += n;

        /* Pace: sleep until this chunk's real-time deadline. */
        double due = (double)written / rate;
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        double elapsed = (now.tv_sec - t0.tv_sec) + (now.tv_nsec - t0.tv_nsec) / 1e9;
        double wait = due - elapsed;
        if (wait > 0) {
            struct timespec ts = {(time_t)wait, (long)((wait - (time_t)wait) * 1e9)};
            nanosleep(&ts, NULL);
        }
    }
    printf("done\n");
    munmap(s, sizeof(*s));
    close(fd);
    /* Leave the object in place so the driver sees it go stale, then unlink. */
    shm_unlink(AUDIONET_SHM_NAME);
    return 0;
}
