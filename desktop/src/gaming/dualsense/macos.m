// IOKit and Core Audio own the two functions of the same USB device.
// No default audio device, Bluetooth fallback or connection to the network here.
#import <Foundation/Foundation.h>
#import <AVFoundation/AVFoundation.h>
#import <AudioUnit/AudioUnit.h>
#import <CoreAudio/CoreAudio.h>
#import <IOKit/hid/IOHIDManager.h>
#include <math.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>

#define CAPACITY 65536
#define SCRATCH_FRAMES 4096

typedef struct {
    _Atomic uint32_t read, write;
    uint8_t bytes[CAPACITY];
} Ring;

typedef struct {
    IOHIDDeviceRef hid;
    uint8_t buffer[128], report[64];
    bool fresh, removed, scheduled;
    AudioDeviceID speakerDevice, micDevice;
    AudioUnit speaker, microphone;
    Ring playback, capture;
    int16_t playScratch[SCRATCH_FRAMES * 4];
    float recL[SCRATCH_FRAMES], recR[SCRATCH_FRAMES];
    int16_t recPcm[SCRATCH_FRAMES * 2];
    UInt32 waitingFrames;
    bool primed, permissionRequested;
} DS;

static void setDetail(char *detail, size_t len, const char *fmt, ...) {
    if (!detail || len == 0) return;
    va_list args;
    va_start(args, fmt);
    vsnprintf(detail, len, fmt, args);
    va_end(args);
}

// Single producer and consumer. Audio callbacks never allocate, wait or take locks.
static void push(Ring *r, const uint8_t *p, uint32_t n) {
    uint32_t w = atomic_load(&r->write);
    if (n > CAPACITY - (w - atomic_load(&r->read))) return;
    uint32_t first = MIN(n, CAPACITY - w % CAPACITY);
    memcpy(r->bytes + w % CAPACITY, p, first);
    memcpy(r->bytes, p + first, n - first);
    atomic_store(&r->write, w + n);
}

static bool pop(Ring *r, uint8_t *p, uint32_t n) {
    uint32_t at = atomic_load(&r->read);
    if (atomic_load(&r->write) - at < n) return false;
    uint32_t first = MIN(n, CAPACITY - at % CAPACITY);
    memcpy(p, r->bytes + at % CAPACITY, first);
    memcpy(p + first, r->bytes, n - first);
    atomic_store(&r->read, at + n);
    return true;
}

static void zeroOutputBuffers(AudioBufferList *buffers, UInt32 startFrame, UInt32 frames) {
    UInt32 totalBytes = frames * (UInt32)sizeof(float);
    UInt32 offsetBytes = startFrame * (UInt32)sizeof(float);
    UInt32 clearBytes = totalBytes - offsetBytes;
    for (UInt32 c = 0; c < 4; c++) {
        uint8_t *dst = (uint8_t *)buffers->mBuffers[c].mData;
        memset(dst + offsetBytes, 0, clearBytes);
        buffers->mBuffers[c].mDataByteSize = totalBytes;
    }
}

static OSStatus play(void *ctx, AudioUnitRenderActionFlags *flags, const AudioTimeStamp *time,
                     UInt32 bus, UInt32 frames, AudioBufferList *buffers) {
    (void)flags; (void)time; (void)bus;
    DS *d = ctx;
    if (!buffers || buffers->mNumberBuffers < 4) return kAudio_ParamError;
    UInt32 outBytes = frames * (UInt32)sizeof(float);
    for (UInt32 c = 0; c < 4; c++) {
        if (!buffers->mBuffers[c].mData || buffers->mBuffers[c].mDataByteSize < outBytes) {
            return kAudio_ParamError;
        }
    }
    Ring *r = &d->playback;
    UInt32 available = (atomic_load(&r->write) - atomic_load(&r->read)) / 8;
    // Keep the jitter buffer for sustained playback, but bound the wait when
    // the host stops sending after a short effect. Never replay a stranded tail.
    UInt32 primeFrames = MIN((UInt32)(CAPACITY / 16), MAX(768u, frames * 2u));
    if (!available || (!d->primed && available < primeFrames && d->waitingFrames < primeFrames)) {
        d->waitingFrames = available ? d->waitingFrames + frames : 0;
        zeroOutputBuffers(buffers, 0, frames);
        d->primed = false;
        return noErr;
    }
    d->waitingFrames = 0;
    UInt32 renderFrames = MIN(available, frames);
    d->primed = renderFrames == frames;
    float *ch0 = buffers->mBuffers[0].mData;
    float *ch1 = buffers->mBuffers[1].mData;
    float *ch2 = buffers->mBuffers[2].mData;
    float *ch3 = buffers->mBuffers[3].mData;
    const float scale = 1.0f / 32768.0f;
    UInt32 done = 0;
    while (done < renderFrames) {
        UInt32 chunk = MIN(renderFrames - done, (UInt32)SCRATCH_FRAMES);
        if (!pop(r, (uint8_t *)d->playScratch, chunk * 8)) {
            zeroOutputBuffers(buffers, done, frames);
            d->primed = false;
            return noErr;
        }
        for (UInt32 i = 0; i < chunk; i++) {
            const int16_t *frame = &d->playScratch[i * 4];
            ch0[done + i] = (float)frame[0] * scale;
            ch1[done + i] = (float)frame[1] * scale;
            ch2[done + i] = (float)frame[2] * scale;
            ch3[done + i] = (float)frame[3] * scale;
        }
        done += chunk;
    }
    if (done < frames) {
        zeroOutputBuffers(buffers, done, frames);
    } else {
        for (UInt32 c = 0; c < 4; c++) buffers->mBuffers[c].mDataByteSize = outBytes;
    }
    return noErr;
}

static inline int16_t floatToPcm16(float v) {
    if (v > 1.0f) v = 1.0f;
    else if (v < -1.0f) v = -1.0f;
    return (int16_t)lrintf(v * 32767.0f);
}

static OSStatus record(void *ctx, AudioUnitRenderActionFlags *flags, const AudioTimeStamp *time,
                       UInt32 bus, UInt32 frames, AudioBufferList *unused) {
    (void)bus; (void)unused;
    DS *d = ctx;
    if (frames > SCRATCH_FRAMES) return kAudio_ParamError;
    UInt32 bytes = frames * (UInt32)sizeof(float);
    struct {
        UInt32 mNumberBuffers;
        AudioBuffer mBuffers[2];
    } list = {
        2,
        {
            {1, bytes, d->recL},
            {1, bytes, d->recR},
        },
    };
    OSStatus rc = AudioUnitRender(d->microphone, flags, time, 1, frames, (AudioBufferList *)&list);
    if (!rc) {
        for (UInt32 i = 0; i < frames; i++) {
            d->recPcm[i * 2] = floatToPcm16(d->recL[i]);
            d->recPcm[i * 2 + 1] = floatToPcm16(d->recR[i]);
        }
        push(&d->capture, (const uint8_t *)d->recPcm, frames * 4);
    }
    return rc;
}

static void stop(AudioUnit *unit) {
    if (!*unit) return;
    AudioOutputUnitStop(*unit);
    AudioUnitUninitialize(*unit);
    AudioComponentInstanceDispose(*unit);
    *unit = NULL;
}

static bool property(AudioObjectID id, AudioObjectPropertySelector key, void *value, UInt32 size) {
    AudioObjectPropertyAddress p = {key, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
    return !AudioObjectGetPropertyData(id, &p, 0, NULL, &size, value);
}

static NSString *copyStringProp(AudioObjectID id, AudioObjectPropertySelector key) {
    CFStringRef value = NULL;
    UInt32 size = sizeof(value);
    AudioObjectPropertyAddress p = {key, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
    if (AudioObjectGetPropertyData(id, &p, 0, NULL, &size, &value) || !value) return nil;
    return CFBridgingRelease(value);
}

static UInt32 channelCount(AudioDeviceID id, AudioObjectPropertyScope scope) {
    AudioObjectPropertyAddress p = {kAudioDevicePropertyStreamConfiguration, scope,
                                    kAudioObjectPropertyElementMain};
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(id, &p, 0, NULL, &size) || size < sizeof(UInt32)) return 0;
    NSMutableData *data = [NSMutableData dataWithLength:size];
    if (AudioObjectGetPropertyData(id, &p, 0, NULL, &size, data.mutableBytes)) return 0;
    const AudioBufferList *list = data.bytes;
    UInt32 total = 0;
    for (UInt32 i = 0; i < list->mNumberBuffers; i++) {
        total += list->mBuffers[i].mNumberChannels;
    }
    return total;
}

static bool containsCI(NSString *haystack, NSString *needle) {
    return haystack.length > 0 && needle.length > 0 &&
        [haystack localizedCaseInsensitiveContainsString:needle];
}

static bool findAudioDevices(DS *d, NSString *product, uint32_t locationId,
                             char *detail, size_t detailLen) {
    AudioObjectPropertyAddress key = {kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal,
                                      kAudioObjectPropertyElementMain};
    UInt32 n = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &key, 0, NULL, &n) || !n) {
        setDetail(detail, detailLen, "no CoreAudio devices");
        return false;
    }
    NSMutableData *storage = [NSMutableData dataWithLength:n];
    AudioDeviceID *ids = storage.mutableBytes;
    if (!property(kAudioObjectSystemObject, key.mSelector, ids, n)) {
        setDetail(detail, detailLen, "failed to enumerate CoreAudio devices");
        return false;
    }

    NSString *locShort = locationId ? [NSString stringWithFormat:@":%x", locationId] : nil;
    NSString *locFull = locationId ? [NSString stringWithFormat:@":%08x", locationId] : nil;

    NSMutableArray<NSNumber *> *outLoc = [NSMutableArray array];
    NSMutableArray<NSNumber *> *outAll = [NSMutableArray array];
    NSMutableArray<NSNumber *> *outFallbackLoc = [NSMutableArray array];
    NSMutableArray<NSNumber *> *outFallbackAll = [NSMutableArray array];

    NSMutableArray<NSNumber *> *inLoc = [NSMutableArray array];
    NSMutableArray<NSNumber *> *inAll = [NSMutableArray array];
    NSMutableArray<NSNumber *> *inFallbackLoc = [NSMutableArray array];
    NSMutableArray<NSNumber *> *inFallbackAll = [NSMutableArray array];

    NSMutableArray<NSString *> *usbSummary = [NSMutableArray array];
    UInt32 usbCount = 0;

    for (UInt32 i = 0; i < n / sizeof(*ids); i++) {
        AudioDeviceID dev = ids[i];
        UInt32 transport = 0;
        if (!property(dev, kAudioDevicePropertyTransportType, &transport, sizeof(transport)) ||
            transport != kAudioDeviceTransportTypeUSB) continue;
        usbCount++;

        NSString *uid = copyStringProp(dev, kAudioDevicePropertyDeviceUID);
        NSString *name = copyStringProp(dev, kAudioObjectPropertyName);
        NSString *mfg = copyStringProp(dev, kAudioObjectPropertyManufacturer);
        UInt32 outCh = channelCount(dev, kAudioObjectPropertyScopeOutput);
        UInt32 inCh = channelCount(dev, kAudioObjectPropertyScopeInput);

        if (usbSummary.count < 6) {
            [usbSummary addObject:[NSString stringWithFormat:@"%@(%u/%u)",
                name.length ? name : (uid.length ? uid : @"?"), inCh, outCh]];
        }

        bool isSony = containsCI(mfg, @"Sony") || containsCI(uid, @"Sony") ||
            containsCI(uid, @"054C") || containsCI(name, @"DualSense") ||
            containsCI(uid, @"DualSense");
        bool isController = (product.length > 0 && (containsCI(name, product) || containsCI(uid, product))) ||
            containsCI(name, @"DualSense") || containsCI(uid, @"DualSense") ||
            containsCI(name, @"Wireless Controller") || containsCI(uid, @"Wireless Controller") ||
            containsCI(uid, @"0CE6");
        if (!isSony || !isController) continue;

        bool locMatch = locationId != 0 && (containsCI(uid, locShort) || containsCI(uid, locFull));
        NSNumber *boxed = @(dev);

        if (outCh == 4) {
            [outAll addObject:boxed];
            if (locMatch) [outLoc addObject:boxed];
        } else if (outCh > 4) {
            [outFallbackAll addObject:boxed];
            if (locMatch) [outFallbackLoc addObject:boxed];
        }

        if (inCh == 2) {
            [inAll addObject:boxed];
            if (locMatch) [inLoc addObject:boxed];
        } else if (inCh > 2) {
            [inFallbackAll addObject:boxed];
            if (locMatch) [inFallbackLoc addObject:boxed];
        }
    }

    NSArray<NSNumber *> *outCandidates = outLoc.count ? outLoc
        : outAll.count ? outAll
        : outFallbackLoc.count ? outFallbackLoc
        : outFallbackAll;
    if (outCandidates.count == 0) {
        NSString *joined = [usbSummary componentsJoinedByString:@", "];
        setDetail(detail, detailLen, "no DualSense 4ch USB audio (usb=%u: %s)",
                  usbCount, joined.UTF8String ? joined.UTF8String : "");
        return false;
    }
    if (outCandidates.count > 1) {
        setDetail(detail, detailLen, "multiple DualSense audio outputs (%lu)",
                  (unsigned long)outCandidates.count);
        return false;
    }
    d->speakerDevice = (AudioDeviceID)outCandidates[0].unsignedIntValue;

    NSArray<NSNumber *> *inCandidates = inLoc.count ? inLoc
        : inAll.count ? inAll
        : inFallbackLoc.count ? inFallbackLoc
        : inFallbackAll;
    d->micDevice = inCandidates.count == 1 ? (AudioDeviceID)inCandidates[0].unsignedIntValue : 0;
    return true;
}

static void ensureSampleRate(AudioDeviceID dev) {
    AudioObjectPropertyAddress p = {kAudioDevicePropertyNominalSampleRate,
                                    kAudioObjectPropertyScopeGlobal,
                                    kAudioObjectPropertyElementMain};
    Float64 rate = 0;
    UInt32 size = sizeof(rate);
    if (!AudioObjectGetPropertyData(dev, &p, 0, NULL, &size, &rate) && fabs(rate - 48000.0) > 1.0) {
        Float64 target = 48000.0;
        AudioObjectSetPropertyData(dev, &p, 0, NULL, sizeof(target), &target);
    }
}

static bool setupAudio(DS *d, bool input, bool probe, char *detail, size_t detailLen) {
    AudioDeviceID dev = input ? d->micDevice : d->speakerDevice;
    if (!dev) {
        setDetail(detail, detailLen, "no DualSense audio device");
        return false;
    }
    ensureSampleRate(dev);

    AudioComponentDescription desc = {kAudioUnitType_Output, kAudioUnitSubType_HALOutput,
                                      kAudioUnitManufacturer_Apple, 0, 0};
    AudioComponent component = AudioComponentFindNext(NULL, &desc);
    AudioUnit *unit = input ? &d->microphone : &d->speaker;
    if (!component) {
        setDetail(detail, detailLen, "AUHAL component not found");
        return false;
    }
    OSStatus st = AudioComponentInstanceNew(component, unit);
    if (st) {
        setDetail(detail, detailLen, "AUHAL create (%d)", (int)st);
        return false;
    }

    UInt32 mic = input, output = !input;
    UInt32 channels = input ? 2 : 4;
    AudioStreamBasicDescription fmt = {
        48000.0,
        kAudioFormatLinearPCM,
        kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
        4,
        1,
        4,
        channels,
        32,
        0,
    };
    AURenderCallbackStruct callback = {input ? record : play, d};

    const char *step = NULL;
    if ((st = AudioUnitSetProperty(*unit, kAudioOutputUnitProperty_EnableIO,
                                   kAudioUnitScope_Input, 1, &mic, sizeof(mic)))) {
        step = "enableInput";
    } else if ((st = AudioUnitSetProperty(*unit, kAudioOutputUnitProperty_EnableIO,
                                          kAudioUnitScope_Output, 0, &output, sizeof(output)))) {
        step = "enableOutput";
    } else if ((st = AudioUnitSetProperty(*unit, kAudioOutputUnitProperty_CurrentDevice,
                                          kAudioUnitScope_Global, 0, &dev, sizeof(dev)))) {
        step = "setDevice";
    } else if ((st = AudioUnitSetProperty(*unit, kAudioUnitProperty_StreamFormat,
                                          input ? kAudioUnitScope_Output : kAudioUnitScope_Input,
                                          input ? 1 : 0, &fmt, sizeof(fmt)))) {
        step = "setFormat";
    } else if ((st = AudioUnitSetProperty(*unit,
                                          input ? kAudioOutputUnitProperty_SetInputCallback
                                                : kAudioUnitProperty_SetRenderCallback,
                                          input ? kAudioUnitScope_Global : kAudioUnitScope_Input,
                                          0, &callback, sizeof(callback)))) {
        step = "setCallback";
    } else if ((st = AudioUnitInitialize(*unit))) {
        step = "initialize";
    } else if (!probe && (st = AudioOutputUnitStart(*unit))) {
        step = "start";
    }

    if (step) {
        setDetail(detail, detailLen, "AUHAL %s (%d)", step, (int)st);
        stop(unit);
        return false;
    }
    return true;
}

static void input(void *ctx, IOReturn status, void *sender, IOHIDReportType type,
                  uint32_t id, uint8_t *report, CFIndex n) {
    (void)sender;
    DS *d = ctx;
    if (status || type != kIOHIDReportTypeInput || id != 1) return;
    if (n == 64 && report[0] == 1) memcpy(d->report, report, 64);
    else if (n == 63) { d->report[0] = 1; memcpy(d->report + 1, report, 63); }
    else return;
    d->fresh = true;
}

static void removed(void *ctx, IOReturn result, void *sender) {
    (void)result; (void)sender;
    ((DS *)ctx)->removed = true;
}

// USB report 0x02, offsets include the report ID. See hid-playstation.c and
// SDL_hidapi_ps5.c. Bit 1 selects emulated rumble even with both motors at zero,
// which silences PCM haptics until another report clears it.
static void prepareOutput(uint8_t out[48], const uint8_t *report) {
    memcpy(out, report, 48);
    bool rumble = (out[1] & 0x01) || (out[39] & 0x04);
    if (rumble && (out[1] & 0x02) && !out[3] && !out[4]) {
        out[1] &= ~0x03;
        out[39] &= ~0x04;
    }
}

static bool resetEffects(DS *d) {
    // Disable trigger effects and return to PCM mode. Mode survives HID close.
    uint8_t off[48] = {2, 0x0c};
    off[11] = off[22] = 0x05;
    return !IOHIDDeviceSetReport(d->hid, kIOHIDReportTypeOutput, 2, off, sizeof(off));
}

void ah_ds_close(DS *d) {
    stop(&d->microphone);
    stop(&d->speaker);
    if (d->scheduled) {
        IOHIDDeviceUnscheduleFromRunLoop(d->hid, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
        if (!d->removed) resetEffects(d);
        IOHIDDeviceClose(d->hid, kIOHIDOptionsTypeNone);
    }
    CFRelease(d->hid);
    free(d);
}

DS *ah_ds_open(int *error, char *detail, size_t detail_len) {
    @autoreleasepool {
        if (detail && detail_len > 0) detail[0] = '\0';
        *error = 1;
        IOHIDManagerRef manager = IOHIDManagerCreate(NULL, kIOHIDOptionsTypeNone);
        if (!manager) return NULL;
        NSDictionary *match = @{@kIOHIDVendorIDKey: @0x054c, @kIOHIDProductIDKey: @0x0ce6,
                                @kIOHIDTransportKey: @"USB"};
        IOHIDManagerSetDeviceMatching(manager, (__bridge CFDictionaryRef)match);
        NSSet *devices = CFBridgingRelease(IOHIDManagerCopyDevices(manager));
        if (devices.count == 0) {
            if (IOHIDManagerOpen(manager, kIOHIDOptionsTypeNone) == kIOReturnSuccess) {
                devices = CFBridgingRelease(IOHIDManagerCopyDevices(manager));
                IOHIDManagerClose(manager, kIOHIDOptionsTypeNone);
            }
        }
        CFRelease(manager);
        if (devices.count != 1) {
            if (devices.count > 1) *error = 4;
            return NULL;
        }
        DS *d = calloc(1, sizeof(DS));
        if (!d) return NULL;
        d->hid = (IOHIDDeviceRef)CFRetain((__bridge CFTypeRef)devices.anyObject);
        *error = 2;
        if (IOHIDDeviceOpen(d->hid, kIOHIDOptionsTypeNone)) { ah_ds_close(d); return NULL; }
        IOHIDDeviceRegisterInputReportCallback(d->hid, d->buffer, sizeof(d->buffer), input, d);
        IOHIDDeviceRegisterRemovalCallback(d->hid, removed, d);
        IOHIDDeviceScheduleWithRunLoop(d->hid, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
        d->scheduled = true;
        *error = 3;
        NSString *product = (__bridge NSString *)IOHIDDeviceGetProperty(d->hid, CFSTR(kIOHIDProductKey));
        NSNumber *locNum = (__bridge NSNumber *)IOHIDDeviceGetProperty(d->hid, CFSTR(kIOHIDLocationIDKey));
        uint32_t locationId = locNum ? locNum.unsignedIntValue : 0;
        if (!findAudioDevices(d, product, locationId, detail, detail_len) ||
            !setupAudio(d, false, true, detail, detail_len)) {
            ah_ds_close(d);
            return NULL;
        }
        // Validate the format without starting an empty USB stream.
        stop(&d->speaker);
        if (!resetEffects(d)) {
            setDetail(detail, detail_len, "DualSense HID reset effects");
            ah_ds_close(d);
            return NULL;
        }
        return d;
    }
}

bool ah_ds_feature(DS *d, uint8_t id, uint8_t *bytes, size_t len) {
    CFIndex n = (CFIndex)len;
    bytes[0] = id;
    if (IOHIDDeviceGetReport(d->hid, kIOHIDReportTypeFeature, id, bytes, &n)) return false;
    if (n == (CFIndex)len - 1) { memmove(bytes + 1, bytes, n); bytes[0] = id; return true; }
    return n == (CFIndex)len && bytes[0] == id;
}

int ah_ds_poll(DS *d, uint8_t *report) {
    @autoreleasepool {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.001, true);
        if (d->removed) return -1;
        if (!d->fresh) return 0;
        d->fresh = false;
        memcpy(report, d->report, 64);
        return 1;
    }
}

bool ah_ds_output(DS *d, const uint8_t *report, size_t n) {
    if (n < 48 || n > 64 || report[0] != 2) return false;
    uint8_t out[48];
    prepareOutput(out, report);
    return !IOHIDDeviceSetReport(d->hid, kIOHIDReportTypeOutput, 2, out, sizeof(out));
}

void ah_ds_audio(DS *d, const uint8_t *bytes, size_t n) {
    if (!d->speaker) {
        // Windows forwards up to eight silent blocks even on a fresh stream.
        // Only use them to drain active playback, never to wake an idle unit.
        size_t i = 0;
        while (i < n && !bytes[i]) i++;
        if (i == n) return;
        @autoreleasepool {
            if (!setupAudio(d, false, false, NULL, 0)) return;
        }
    }
    push(&d->playback, bytes, (uint32_t)n);
}

void ah_ds_audio_idle(DS *d) {
    if (!d->speaker) return;
    stop(&d->speaker);
    d->primed = false;
    d->waitingFrames = 0;
    atomic_store(&d->playback.read, atomic_load(&d->playback.write));
}

int ah_ds_record(DS *d, bool on) {
    @autoreleasepool {
        if (!on) {
            stop(&d->microphone);
            atomic_store(&d->capture.read, atomic_load(&d->capture.write));
            return 1;
        }
        AVAuthorizationStatus status = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        if (status == AVAuthorizationStatusNotDetermined) {
            if (!d->permissionRequested) {
                d->permissionRequested = true;
                [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL granted) { (void)granted; }];
            }
            return 0; // Poll authorization without blocking the HID run loop.
        }
        return status == AVAuthorizationStatusAuthorized && setupAudio(d, true, false, NULL, 0) ? 1 : -1;
    }
}

bool ah_ds_read(DS *d, uint8_t *bytes, size_t n) {
    return pop(&d->capture, bytes, (uint32_t)n);
}
