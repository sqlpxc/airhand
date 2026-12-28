// Exercise the real AUHAL callback offline by default. See docs/development.zh-CN.md.
#include "../src-tauri/src/dualsense/macos.m"
#include <assert.h>

// Feed exactly one burst, then render with no new arrivals. Only ch2/3 carry
// data, with different values to detect swapped motors or duplicated samples.
static bool burst(unsigned frames, unsigned quantum, bool primed) {
    DS *d = calloc(1, sizeof(*d));
    assert(d && frames <= 4096 && quantum <= 2048);
    d->primed = primed;
    // Also exercise a split write/read across the ring boundary.
    atomic_store(&d->playback.read, CAPACITY - 64);
    atomic_store(&d->playback.write, CAPACITY - 64);
    int16_t pcm[4096][4];
    for (unsigned i = 0; i < frames; i++) {
        pcm[i][0] = pcm[i][1] = 0;
        pcm[i][2] = i + 1;
        pcm[i][3] = -(int)(i + 2);
    }
    push(&d->playback, (uint8_t *)pcm, frames * 8);
    float out[4][2048];
    struct { UInt32 count; AudioBuffer buffers[4]; } list = { .count = 4 };
    for (unsigned c = 0; c < 4; c++)
        list.buffers[c] = (AudioBuffer){1, quantum * sizeof(float), out[c]};
    unsigned got = 0;
    bool gap = false;
    for (unsigned t = 0; t < frames + 8192; t += quantum) {
        memset(out, 0xff, sizeof(out));
        assert(play(d, NULL, NULL, 0, quantum, (AudioBufferList *)&list) == noErr);
        for (unsigned i = 0; i < quantum; i++) {
            assert(out[0][i] == 0 && out[1][i] == 0);
            if (out[2][i] == 0 && out[3][i] == 0) {
                if (got > 0 && got < frames) gap = true;
                continue;
            }
            assert(got < frames);
            assert(out[2][i] == pcm[got][2] / 32768.f);
            assert(out[3][i] == pcm[got][3] / 32768.f);
            got++;
        }
    }
    printf("quantum=%4u primed=%d rendered=%u/%u\n", quantum, primed, got, frames);
    free(d);
    return got == frames && !gap;
}

static void reports(void) {
    uint8_t in[64], out[48], expected[48];
    for (unsigned mode = 0; mode < 4; mode++) {
        memset(in, 0xa5, sizeof(in));
        in[0] = 2;
        in[1] = 0xfe | (mode & 1);
        in[39] = 0x02 | ((mode & 2) << 1);
        for (int motor = 3; motor <= 4; motor++) {
            in[3] = in[4] = 0;
            in[motor] = 120;
            prepareOutput(out, in);
            assert(!memcmp(in, out, sizeof(out)));
        }
        in[3] = in[4] = 0;
        memcpy(expected, in, sizeof(expected));
        // Keep a mode-select-only preamble, trigger effects, LEDs and audio controls.
        if (mode) {
            expected[1] = 0xfc;
            expected[39] = 0x02;
        }
        prepareOutput(out, in);
        assert(!memcmp(expected, out, sizeof(out)));
    }
}

// With the pad resting on a table, compare successive acceleration samples.
// Report 0x01 contains three signed little-endian axes starting at byte 22.
static void measure(DS *d, const char *label, unsigned ms, int channel) {
    uint64_t start = clock_gettime_nsec_np(CLOCK_MONOTONIC);
    unsigned sent = 0, count = 0;
    double sum = 0;
    int16_t prev[3] = {0};
    for (;;) {
        uint64_t elapsed = clock_gettime_nsec_np(CLOCK_MONOTONIC) - start;
        if (elapsed >= ms * 1000000ULL) break;
        if (channel >= 0 && sent <= elapsed * 48000 / 1000000000ULL) {
            int16_t block[192][4] = {0};
            for (unsigned i = 0; i < 192; i++) {
                double ramp = fmin(1, fmin(sent + i, ms * 48.0 - sent - i) / 480);
                block[i][channel] = lrint(7800 * ramp * sin(2 * M_PI * (sent + i) / 480));
            }
            ah_ds_audio(d, (const uint8_t *)block, sizeof(block));
            sent += 192;
        }
        uint8_t b[64];
        int n = ah_ds_poll(d, b);
        if (n < 0) break;
        if (!n) continue;
        int16_t a[3];
        memcpy(a, b + 22, sizeof(a));
        if (count) {
            for (unsigned i = 0; i < 3; i++) {
                double delta = a[i] - prev[i];
                sum += delta * delta;
            }
        }
        memcpy(prev, a, sizeof(a));
        count++;
    }
    printf("%s: samples=%u acceleration delta RMS=%.1f\n",
           label, count, count > 1 ? sqrt(sum / (count - 1)) : NAN);
}

static int deviceTest(void) {
    int error = 0;
    char detail[256] = {0};
    DS *d = ah_ds_open(&error, detail, sizeof(detail));
    if (!d) {
        fprintf(stderr, "USB DualSense open failed (%d) %s\n", error, detail);
        return 1;
    }
    measure(d, "rest", 600, -1);
    bool ok = true;
    for (int v2 = 0; v2 <= 1 && ok; v2++) {
        uint8_t report[48] = {2};
        report[1] = v2 ? 2 : 3;
        report[39] = v2 ? 4 : 0;
        report[4 - v2] = 120;
        ok = ah_ds_output(d, report, sizeof(report));
        measure(d, v2 ? "enhanced right" : "legacy left", 320, -1);
        report[4 - v2] = 0;
        ok &= ah_ds_output(d, report, sizeof(report));
        measure(d, "settle", 600, -1);
        // No extra HID reset here. The stop report must have restored PCM.
        measure(d, v2 ? "PCM ch3" : "PCM ch2", 400, 2 + v2);
        measure(d, "drain", 300, -1);
        ah_ds_audio_idle(d);
        measure(d, "rest", 300, -1);
    }
    ok &= !d->removed;
    ah_ds_close(d);
    return ok ? 0 : 1;
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "--device")) {
        @autoreleasepool { return deviceTest(); }
    }
    reports();
    bool ok = true;
    for (unsigned n = 128; n <= 2048; n *= 2) {
        ok &= burst(192, n, false);  // One 4 ms USB playback block.
        ok &= burst(192, n, true);   // Tail after a stream stops.
        ok &= burst(1728, n, false); // One block and eight blocks' worth of padding.
        ok &= burst(4096, n, false);
    }
    return ok ? 0 : 1;
}
