// IOSurface-backed NV12 can be write-combined. Random sampling or even
// memcmp on those pages is very slow on Apple Silicon. Blit both planes to
// ordinary cacheable shared memory in one command, without converting color.
#import <CoreVideo/CoreVideo.h>
#import <Metal/Metal.h>

@interface AHRivSnapshots : NSObject {
@public
    id<MTLCommandQueue> queue;
    CVMetalTextureCacheRef cache;
    id<MTLBuffer> buffers[2];
    NSUInteger width, height;
}
@end

@implementation AHRivSnapshots
- (void)dealloc {
    if (cache) CFRelease(cache);
}
@end

void *ah_riv_snapshots_new(uint32_t width, uint32_t height) {
    @autoreleasepool {
        if (width < 4 || !height || width > 4096 || height > 2304 || ((width | height) & 1)) return NULL;
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        AHRivSnapshots *s = [AHRivSnapshots new];
        s->width = width;
        s->height = height;
        s->queue = [device newCommandQueue];
        if (!s->queue || CVMetalTextureCacheCreate(NULL, NULL, device, NULL, &s->cache) != kCVReturnSuccess)
            return NULL;
        for (int i = 0; i < 2; ++i) {
            s->buffers[i] = [device newBufferWithLength:width * height * 3 / 2
                                                options:MTLResourceStorageModeShared];
            if (!s->buffers[i]) return NULL;
        }
        return (__bridge_retained void *)s;
    }
}

void ah_riv_snapshots_close(void *ptr) {
    CFRelease(ptr);
}

const uint8_t *ah_riv_snapshot(void *ptr, CVPixelBufferRef image, unsigned slot) {
    @autoreleasepool {
        AHRivSnapshots *s = (__bridge AHRivSnapshots *)ptr;
        if (slot > 1 || CVPixelBufferGetPixelFormatType(image) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
            CVPixelBufferGetWidth(image) != s->width || CVPixelBufferGetHeight(image) != s->height)
            return NULL;
        id<MTLBuffer> target = s->buffers[slot];
        id<MTLCommandBuffer> commands = [s->queue commandBuffer];
        id<MTLBlitCommandEncoder> blit = [commands blitCommandEncoder];
        if (!blit) return NULL;
        CVMetalTextureRef views[2] = {NULL, NULL};
        bool ok = true;
        for (int i = 0; i < 2; ++i) {
            NSUInteger w = s->width >> i, h = s->height >> i;
            MTLPixelFormat fmt = i == 0 ? MTLPixelFormatR8Unorm : MTLPixelFormatRG8Unorm;
            if (CVMetalTextureCacheCreateTextureFromImage(NULL, s->cache, image, NULL,
                    fmt, w, h, i, &views[i]) != kCVReturnSuccess || !views[i]) {
                ok = false;
                break;
            }
            id<MTLTexture> plane = CVMetalTextureGetTexture(views[i]);
            if (!plane) { ok = false; break; }
            [blit copyFromTexture:plane sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0)
                       sourceSize:MTLSizeMake(w, h, 1) toBuffer:target
                destinationOffset:i ? s->width * s->height : 0
           destinationBytesPerRow:s->width destinationBytesPerImage:0];
        }
        [blit endEncoding];
        if (ok) {
            [commands commit];
            [commands waitUntilCompleted];
            ok = commands.status == MTLCommandBufferStatusCompleted;
        }
        for (int i = 0; i < 2; ++i) if (views[i]) CFRelease(views[i]);
        return ok ? target.contents : NULL;
    }
}
