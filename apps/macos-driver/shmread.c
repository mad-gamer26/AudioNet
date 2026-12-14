/*
 * shmread.c — a dev harness that reads the virtual-mic shared ring directly
 * (no Core Audio, no microphone permission), to prove a writer is filling
 * it. Reports whether write_frame advances and whether recent samples carry
 * signal.
 *
 *   clang -O2 -o shmread shmread.c && ./shmread [seconds]
 */
#include <fcntl.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>

#include "audionet_shm.h"

int main(int argc, char **argv)
{
    double secs = (argc > 1) ? atof(argv[1]) : 3.0;
    int fd = shm_open(AUDIONET_SHM_NAME, O_RDONLY, 0);
    if (fd < 0) {
        perror("shm_open (no writer?)");
        return 1;
    }
    audionet_shm_t *s = mmap(NULL, sizeof(*s), PROT_READ, MAP_SHARED, fd, 0);
    if (s == MAP_FAILED) {
        perror("mmap");
        return 1;
    }
    printf("magic=0x%x version=%u rate=%u ch=%u ring=%u\n", s->magic, s->version,
           s->sample_rate, s->channels, s->ring_frames);
    uint64_t w0 = s->write_frame;
    usleep((useconds_t)(secs * 1e6));
    uint64_t w1 = s->write_frame;

    float peak = 0.0f;
    uint64_t n = 4800; /* last ~0.1 s */
    if (w1 >= n) {
        for (uint64_t i = 0; i < n; ++i) {
            uint64_t pos = w1 - n + i;
            uint64_t slot = (pos % AUDIONET_RING_FRAMES) * AUDIONET_CHANNELS;
            float a = fabsf(s->samples[slot]);
            if (a > peak) {
                peak = a;
            }
        }
    }
    printf("write_frame advanced %llu in %.1fs (%.0f/s), recent peak=%.4f\n",
           (unsigned long long)(w1 - w0), secs, (double)(w1 - w0) / secs, peak);
    printf("%s\n", (w1 > w0 && peak > 0.01f) ? "WRITER OK" : "WRITER NOT FEEDING");
    return 0;
}
