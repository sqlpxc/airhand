// IOKit and Core Audio own the two functions of the same USB device.
// No default audio device, Bluetooth fallback or connection to the network here.
#import <Foundation/Foundation.h>
#import <AVFoundation/AVFoundation.h>
#import <AudioUnit/AudioUnit.h>
#import <IOKit/hid/IOHIDManager.h>
#include <stdatomic.h>

#define CAPACITY 32768
typedef struct {
    _Atomic uint32_t read, write;
    uint8_t bytes[CAPACITY];
} Ring;

typedef struct {
    IOHIDDeviceRef hid;
    uint8_t buffer[128], report[64];
    bool fresh, removed, scheduled;
    AudioDeviceID audio;
    AudioUnit speaker, microphone;
    Ring playback, capture;
    uint8_t scratch[16384];
    bool primed, permissionRequested;
} DS;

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

static OSStatus play(void *ctx, AudioUnitRenderActionFlags *flags, const AudioTimeStamp *time,
                     UInt32 bus, UInt32 frames, AudioBufferList *buffers) {
    DS *d = ctx;
    AudioBuffer *out = &buffers->mBuffers[0];
    UInt32 n = frames * 8;
    if (n > out->mDataByteSize || !out->mData) return kAudio_ParamError;
    Ring *r = &d->playback;
    uint32_t available = atomic_load(&r->write) - atomic_load(&r->read);
    if (!d->primed && available >= MAX(384 * 8, n)) d->primed = true;
    if (!d->primed || !pop(r, out->mData, n)) {
        memset(out->mData, 0, n);
        d->primed = false;
    }
    out->mDataByteSize = n;
    return noErr;
}

static OSStatus record(void *ctx, AudioUnitRenderActionFlags *flags, const AudioTimeStamp *time,
                       UInt32 bus, UInt32 frames, AudioBufferList *unused) {
    DS *d = ctx;
    if (frames > sizeof(d->scratch) / 4) return kAudio_ParamError;
    AudioBufferList list = {1, {{2, frames * 4, d->scratch}}};
    OSStatus rc = AudioUnitRender(d->microphone, flags, time, 1, frames, &list);
    if (!rc) push(&d->capture, d->scratch, list.mBuffers[0].mDataByteSize);
    return rc;
}

static void stop(AudioUnit *unit) {
    if (!*unit) return;
    AudioOutputUnitStop(*unit);
    AudioUnitUninitialize(*unit);
    AudioComponentInstanceDispose(*unit);
    *unit = NULL;
}

static bool start(DS *d, bool input) {
    AudioComponentDescription desc = {kAudioUnitType_Output, kAudioUnitSubType_HALOutput,
                                      kAudioUnitManufacturer_Apple, 0, 0};
    AudioComponent component = AudioComponentFindNext(NULL, &desc);
    AudioUnit *unit = input ? &d->microphone : &d->speaker;
    if (!component || AudioComponentInstanceNew(component, unit)) return false;
    UInt32 mic = input, output = !input;
    UInt32 channels = input ? 2 : 4;
    AudioStreamBasicDescription fmt = {48000, kAudioFormatLinearPCM,
        kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked, channels * 2,
        1, channels * 2, channels, 16, 0};
    AURenderCallbackStruct callback = {input ? record : play, d};
    if (AudioUnitSetProperty(*unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, 1, &mic, sizeof(mic)) ||
        AudioUnitSetProperty(*unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, 0, &output, sizeof(output)) ||
        AudioUnitSetProperty(*unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &d->audio, sizeof(d->audio)) ||
        AudioUnitSetProperty(*unit, kAudioUnitProperty_StreamFormat, input ? kAudioUnitScope_Output : kAudioUnitScope_Input,
                             input ? 1 : 0, &fmt, sizeof(fmt)) ||
        AudioUnitSetProperty(*unit, input ? kAudioOutputUnitProperty_SetInputCallback : kAudioUnitProperty_SetRenderCallback,
                             input ? kAudioUnitScope_Global : kAudioUnitScope_Input, 0, &callback, sizeof(callback)) ||
        AudioUnitInitialize(*unit) || AudioOutputUnitStart(*unit)) {
        stop(unit);
        return false;
    }
    return true;
}

static bool property(AudioObjectID id, AudioObjectPropertySelector key, void *value, UInt32 size) {
    AudioObjectPropertyAddress p = {key, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
    return !AudioObjectGetPropertyData(id, &p, 0, NULL, &size, value);
}

static AudioDeviceID audioDevice(NSString *product) {
    AudioObjectPropertyAddress key = {kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal,
                                      kAudioObjectPropertyElementMain};
    UInt32 n = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &key, 0, NULL, &n) || !n) return 0;
    NSMutableData *storage = [NSMutableData dataWithLength:n];
    AudioDeviceID *ids = storage.mutableBytes;
    if (!property(kAudioObjectSystemObject, key.mSelector, ids, n)) return 0;
    AudioDeviceID result = 0;
    for (UInt32 i = 0; i < n / sizeof(*ids); i++) {
        UInt32 transport = 0;
        CFStringRef uid = NULL;
        if (!property(ids[i], kAudioDevicePropertyTransportType, &transport, sizeof(transport)) ||
            transport != kAudioDeviceTransportTypeUSB ||
            !property(ids[i], kAudioDevicePropertyDeviceUID, &uid, sizeof(uid))) continue;
        NSString *name = CFBridgingRelease(uid);
        if (![name localizedCaseInsensitiveContainsString:@"Sony"] ||
            ![name localizedCaseInsensitiveContainsString:product]) continue;
        // Never guess which physical microphone to open.
        if (result) return 0;
        result = ids[i];
    }
    return result;
}

static void input(void *ctx, IOReturn status, void *sender, IOHIDReportType type,
                  uint32_t id, uint8_t *report, CFIndex n) {
    DS *d = ctx;
    if (status || type != kIOHIDReportTypeInput || id != 1) return;
    if (n == 64 && report[0] == 1) memcpy(d->report, report, 64);
    else if (n == 63) { d->report[0] = 1; memcpy(d->report + 1, report, 63); }
    else return;
    d->fresh = true;
}

static void removed(void *ctx, IOReturn result, void *sender) {
    ((DS *)ctx)->removed = true;
}

void ah_ds_close(DS *d) {
    stop(&d->microphone);
    stop(&d->speaker);
    if (d->scheduled) {
        IOHIDDeviceUnscheduleFromRunLoop(d->hid, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
        if (!d->removed) {
            // Release both triggers and stop continuous rumble when leaving a game.
            uint8_t off[48] = {2, 0x0f};
            off[11] = off[22] = 0x05;
            IOHIDDeviceSetReport(d->hid, kIOHIDReportTypeOutput, 2, off, sizeof(off));
        }
        IOHIDDeviceClose(d->hid, kIOHIDOptionsTypeNone);
    }
    CFRelease(d->hid);
    free(d);
}

DS *ah_ds_open(int *error) {
    @autoreleasepool {
        *error = 1;
        IOHIDManagerRef manager = IOHIDManagerCreate(NULL, kIOHIDOptionsTypeNone);
        if (!manager) return NULL;
        NSDictionary *match = @{@kIOHIDVendorIDKey: @0x054c, @kIOHIDProductIDKey: @0x0ce6,
                                @kIOHIDTransportKey: @"USB"};
        IOHIDManagerSetDeviceMatching(manager, (__bridge CFDictionaryRef)match);
        NSSet *devices = CFBridgingRelease(IOHIDManagerCopyDevices(manager));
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
        if (product.length) d->audio = audioDevice(product);
        if (!d->audio || !start(d, false)) { ah_ds_close(d); return NULL; }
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
    return n >= 48 && n <= 64 && report[0] == 2 &&
        !IOHIDDeviceSetReport(d->hid, kIOHIDReportTypeOutput, 2, report, n);
}

void ah_ds_audio(DS *d, const uint8_t *bytes, size_t n) {
    push(&d->playback, bytes, (uint32_t)n);
}

int ah_ds_record(DS *d, bool on) {
    @autoreleasepool {
        if (!on) {
            stop(&d->microphone);
            atomic_store(&d->capture.read, atomic_load(&d->capture.write));
            return true;
        }
        AVAuthorizationStatus status = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
        if (status == AVAuthorizationStatusNotDetermined) {
            if (!d->permissionRequested) {
                d->permissionRequested = true;
                [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL granted) {}];
            }
            return 0; // Poll authorization without blocking the HID run loop.
        }
        return status == AVAuthorizationStatusAuthorized && start(d, true) ? 1 : -1;
    }
}

bool ah_ds_read(DS *d, uint8_t *bytes, size_t n) {
    return pop(&d->capture, bytes, (uint32_t)n);
}
