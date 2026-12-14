/*
 * audionet_shm.h — the shared-memory contract between AudioNet (the writer)
 * and the AudioNet virtual-microphone driver (the reader, inside coreaudiod).
 *
 * AudioNet writes interleaved 48 kHz stereo float samples into a ring and
 * advances `write_frame`. The driver, running in coreaudiod, maps the same
 * POSIX shared-memory object read-only and drains the ring at the audio
 * clock, playing silence whenever the writer is absent or has fallen behind
 * (an underrun). This is the only audio path into the device: it is a true
 * input-only microphone, with no speaker side and no loopback.
 *
 * The layout is a fixed ABI. Both sides must agree on it exactly; bump
 * AUDIONET_SHM_VERSION on any incompatible change. The same struct is
 * mirrored in Rust (crates/audionet-node) with #[repr(C)].
 */
#ifndef AUDIONET_SHM_H
#define AUDIONET_SHM_H

#include <stdint.h>

/* POSIX shm name (shm_open). coreaudiod runs as the _coreaudio user, so the
 * object is created world-readable and the driver opens it read-only. */
#define AUDIONET_SHM_NAME "/audionet-mic"

#define AUDIONET_SHM_MAGIC 0x414E4D31u /* 'ANM1' */
#define AUDIONET_SHM_VERSION 1u

#define AUDIONET_SAMPLE_RATE 48000u
#define AUDIONET_CHANNELS 2u
/* Ring capacity in frames (1 second). A frame is AUDIONET_CHANNELS samples. */
#define AUDIONET_RING_FRAMES 48000u
#define AUDIONET_RING_SAMPLES (AUDIONET_RING_FRAMES * AUDIONET_CHANNELS)

/*
 * Shared layout. Writer (AudioNet) owns `write_frame` and `host_time`;
 * reader (driver) only reads them. `samples` is a ring of interleaved
 * stereo float frames. Frame index N lives at
 * samples[(N % AUDIONET_RING_FRAMES) * AUDIONET_CHANNELS + channel].
 *
 * Ordering: the writer fills the sample slots, then publishes the new
 * `write_frame` with release semantics; the reader loads `write_frame` with
 * acquire semantics before reading the slots below it. `host_time` is the
 * mach_absolute_time of the most recent write, so the reader can tell a
 * live writer from a stale one.
 */
typedef struct {
    uint32_t magic;       /* AUDIONET_SHM_MAGIC once initialised */
    uint32_t version;     /* AUDIONET_SHM_VERSION */
    uint32_t sample_rate; /* AUDIONET_SAMPLE_RATE */
    uint32_t channels;    /* AUDIONET_CHANNELS */
    uint32_t ring_frames; /* AUDIONET_RING_FRAMES */
    uint32_t _pad;
    volatile uint64_t write_frame; /* total frames ever written (monotonic) */
    volatile uint64_t host_time;   /* mach_absolute_time of the last write */
    volatile uint64_t writer_epoch;/* bumped each time a writer attaches */
    uint64_t _reserved[5];
    float samples[AUDIONET_RING_SAMPLES];
} audionet_shm_t;

#endif /* AUDIONET_SHM_H */
