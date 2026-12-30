#import <AppKit/AppKit.h>
#import <Metal/Metal.h>
#import <QuartzCore/CAMetalLayer.h>
#import <QuartzCore/CAShapeLayer.h>
#import <QuartzCore/CATransaction.h>
#import <dispatch/dispatch.h>
#import "../macos/image.h"
#include <stdbool.h>
#include <stdint.h>

@interface AHPlayerMetalSurface : NSObject {
@public
    // Set once. Only the worker acquires drawables; only AppKit changes layout.
    CAMetalLayer *layer;

    // Main thread.
    __weak NSView *parent;
    uint64_t generation;

    // Render thread.
    id<MTLCommandQueue> queue;
    id<MTLRenderPipelineState> rgbaPipeline, nv12Pipeline;
    CVMetalTextureCacheRef cache;
    id<MTLTexture> upload, windowUpload;
    uint64_t revealed;
}
@end

@implementation AHPlayerMetalSurface
@end

void *ah_player_metal_open(void *ptr) {
    @autoreleasepool {
        if (![NSThread isMainThread]) return NULL;
        NSView *view = (__bridge NSView *)ptr;
        if (!view.window || !view.layer) return NULL;
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (!device) return NULL;

        AHPlayerMetalSurface *s = [AHPlayerMetalSurface new];
        s->parent = view;
        s->generation = 1;
        s->layer = [CAMetalLayer layer];
        s->layer.device = device;
        s->layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
        s->layer.framebufferOnly = YES;
        s->layer.presentsWithTransaction = NO;
        s->layer.opaque = YES;
        s->layer.hidden = YES;
        CGColorSpaceRef rgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (!rgb) return NULL;
        s->layer.colorspace = rgb;
        CGColorSpaceRelease(rgb);

        // A sublayer leaves GPUI's own backing layer and input handling intact.
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        [view.layer addSublayer:s->layer];
        [CATransaction commit];
        return (__bridge_retained void *)s;
    }
}

void *ah_player_metal_retain(void *ptr) {
    AHPlayerMetalSurface *s = (__bridge AHPlayerMetalSurface *)ptr;
    return (__bridge_retained void *)s;
}

uint64_t ah_player_metal_place(void *ptr, int32_t x, int32_t y, uint32_t width, uint32_t height) {
    AHPlayerMetalSurface *s = (__bridge AHPlayerMetalSurface *)ptr;
    NSView *view = s->parent;
    CGFloat scale = view.window.backingScaleFactor;
    if (scale <= 0 || !view.layer || s->layer.superlayer != view.layer ||
        width > 16384 || height > 16384) return 0;

    // NSView and its backing layer can have different coordinate systems.
    NSRect bounds = view.bounds;
    CGFloat top = view.isFlipped ? NSMinY(bounds) + y / scale
                                 : NSMaxY(bounds) - ((CGFloat)y + height) / scale;
    NSRect rect = NSMakeRect(NSMinX(bounds) + x / scale, top, width / scale, height / scale);
    CGRect frame = [view convertRectToLayer:rect];
    CGSize pixels = CGSizeMake(width, height);
    BOOL resized = !CGSizeEqualToSize(s->layer.drawableSize, pixels);
    if (s->layer.contentsScale == scale && CGRectEqualToRect(s->layer.frame, frame) &&
        !resized) return s->generation;

    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    s->layer.contentsScale = scale;
    s->layer.frame = frame;
    if (!CGSizeEqualToSize(s->layer.drawableSize, pixels)) s->layer.drawableSize = pixels;
    [CATransaction commit];
    // A static desktop may never submit another frame at the new size.
    if (resized) ++s->generation;
    return s->generation;
}

bool ah_player_metal_overlay(void *ptr, const int32_t *rects, size_t count) {
    AHPlayerMetalSurface *s = (__bridge AHPlayerMetalSurface *)ptr;
    CAShapeLayer *mask = nil;
    if (count > 0) {
        NSView *view = s->parent;
        CGFloat scale = view.window.backingScaleFactor;
        if (scale <= 0 || !view.layer || s->layer.superlayer != view.layer)
            return false;
        NSRect video = [view convertRectFromLayer:s->layer.frame];
        mask = [CAShapeLayer layer];
        mask.frame = s->layer.bounds;
        mask.contentsScale = scale;
        mask.masksToBounds = YES;
        mask.fillRule = kCAFillRuleEvenOdd;
        CGMutablePathRef path = CGPathCreateMutable();
        CGPathAddRect(path, NULL, mask.bounds);
        // The toolbar and its panel never overlap, including after a flip.
        for (size_t i = 0; i < count; i++) {
            const int32_t *a = rects + i * 5;
            CGFloat top = view.isFlipped ? NSMinY(video) + a[1] / scale
                                         : NSMaxY(video) - ((CGFloat)a[1] + a[3]) / scale;
            NSRect rect = NSMakeRect(NSMinX(video) + a[0] / scale, top, a[2] / scale, a[3] / scale);
            CGRect hole = [s->layer convertRect:[view convertRectToLayer:rect] fromLayer:view.layer];
            CGFloat r = MIN(MAX(0, a[4]) / scale, MIN(hole.size.width, hole.size.height) / 2);
            CGPathAddRoundedRect(path, NULL, hole, r, r);
        }
        mask.path = path;
        CGPathRelease(path);
    }
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    s->layer.mask = mask;
    [CATransaction commit];
    return true;
}

static void setHidden(AHPlayerMetalSurface *s, BOOL hidden) {
    if (s->layer.hidden == hidden) return;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    s->layer.hidden = hidden;
    [CATransaction commit];
}

void ah_player_metal_hide(void *ptr) {
    AHPlayerMetalSurface *s = (__bridge AHPlayerMetalSurface *)ptr;
    ++s->generation;
    setHidden(s, YES);
}

bool ah_player_metal_prepare(void *ptr, const uint8_t *shader, size_t len) {
    @autoreleasepool {
        AHPlayerMetalSurface *s = (__bridge AHPlayerMetalSurface *)ptr;
        id<MTLDevice> device = s->layer.device;
        s->queue = [device newCommandQueue];
        if (!s->queue || CVMetalTextureCacheCreate(NULL, NULL, device, NULL, &s->cache) != kCVReturnSuccess)
            return false;
        NSString *source = [[NSString alloc] initWithBytes:shader length:len encoding:NSUTF8StringEncoding];
        NSError *error = nil;
        id<MTLLibrary> library = [device newLibraryWithSource:source options:nil error:&error];
        MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
        d.vertexFunction = [library newFunctionWithName:@"videoVertex"];
        d.fragmentFunction = [library newFunctionWithName:@"videoFragment"];
        d.colorAttachments[0].pixelFormat = s->layer.pixelFormat;
        if (d.vertexFunction && d.fragmentFunction)
            s->rgbaPipeline = [device newRenderPipelineStateWithDescriptor:d error:&error];
        d.fragmentFunction = [library newFunctionWithName:@"nv12Fragment"];
        if (d.vertexFunction && d.fragmentFunction)
            s->nv12Pipeline = [device newRenderPipelineStateWithDescriptor:d error:&error];
        if (!s->rgbaPipeline || !s->nv12Pipeline) {
            NSLog(@"Airhand Metal pipeline failed: %@", error);
            return false;
        }
        return true;
    }
}

typedef struct {
    uint32_t x, y, width, height;
} AHRect;

// Layout shared with Layer in metal.rs. Exactly one source is present.
typedef struct {
    AHRect rect;
    const uint8_t *rgba;
    const AHPlayerImage *nv12;
} AHLayer;

static bool within(AHRect r, AHRect canvas) {
    return r.width && r.height && r.x < canvas.width && r.y < canvas.height &&
           r.width <= canvas.width - r.x && r.height <= canvas.height - r.y;
}

// The desktop is always uncomposited. A repeated window frame, a reveal
// and a resize can all reuse it without restoring pixels under the overlay.
static bool upload(AHPlayerMetalSurface *s, const AHLayer *layer, bool window,
                   const AHRect *patches, size_t count) {
    const AHRect r = layer->rect;
    id<MTLTexture> __strong *slot = window ? &s->windowUpload : &s->upload;
    AHRect full = {0, 0, r.width, r.height};
    if ((*slot).width != r.width || (*slot).height != r.height) {
        MTLTextureDescriptor *d = [MTLTextureDescriptor
            texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
            width:r.width height:r.height mipmapped:NO];
        // Intel Macs cannot use shared textures, even on integrated GPUs.
        d.storageMode = MTLStorageModeManaged;
        if (@available(macOS 11.0, *)) {
            if ([s->queue.device supportsFamily:MTLGPUFamilyApple7])
                d.storageMode = MTLStorageModeShared;
        }
        d.usage = MTLTextureUsageShaderRead;
        *slot = [s->queue.device newTextureWithDescriptor:d];
        if (!*slot) return false;
        patches = &full;
        count = 1;
    }
    if (window) {
        patches = &full;
        count = 1;
    }
    for (size_t i = 0; i < count; ++i) {
        AHRect p = patches[i];
        if (!within(p, r)) return false;
        const uint8_t *src = layer->rgba + 4 * ((size_t)p.y * r.width + p.x);
        [*slot replaceRegion:MTLRegionMake2D(p.x, p.y, p.width, p.height)
                 mipmapLevel:0 withBytes:src bytesPerRow:r.width * 4];
    }
    return true;
}

// Draw the optional desktop and the foreground in the same render pass.
static bool render(AHPlayerMetalSurface *s, uint64_t generation, const AHLayer *base,
                   const AHLayer *window, id<MTLTexture> first, id<MTLTexture> chroma) {
    id<CAMetalDrawable> drawable = [s->layer nextDrawable];
    id<MTLCommandBuffer> commands = [s->queue commandBuffer];
    if (!drawable || !commands) return false;
    MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
    pass.colorAttachments[0].texture = drawable.texture;
    pass.colorAttachments[0].loadAction = MTLLoadActionDontCare;
    pass.colorAttachments[0].storeAction = MTLStoreActionStore;
    id<MTLRenderCommandEncoder> encoder = [commands renderCommandEncoderWithDescriptor:pass];
    if (!encoder) return false;
    if (window) {
        [encoder setRenderPipelineState:s->rgbaPipeline];
        [encoder setFragmentTexture:s->upload atIndex:0];
        [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
        const AHRect r = window->rect;
        const double sx = (double)drawable.texture.width / base->rect.width;
        const double sy = (double)drawable.texture.height / base->rect.height;
        [encoder setViewport:(MTLViewport){r.x * sx, r.y * sy, r.width * sx, r.height * sy, 0, 1}];
    }
    [encoder setRenderPipelineState:chroma ? s->nv12Pipeline : s->rgbaPipeline];
    [encoder setFragmentTexture:first atIndex:0];
    if (chroma) {
        const AHPlayerImage *image = (window ? window : base)->nv12;
        float kr = 0.2126f, kb = 0.0722f; // BT.709
        if (image->matrix == 601) { kr = 0.299f; kb = 0.114f; }
        if (image->matrix == 2020) { kr = 0.2627f; kb = 0.0593f; }
        const float color[] = {kr, kb, image->fullRange ? 255.f : 219.f, image->fullRange ? 255.f : 224.f};
        const float crop[] = {image->x, image->y, image->width, image->height};
        [encoder setFragmentTexture:chroma atIndex:1];
        [encoder setFragmentBytes:color length:sizeof(color) atIndex:0];
        [encoder setFragmentBytes:crop length:sizeof(crop) atIndex:1];
    }
    [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    [encoder endEncoding];
    [commands presentDrawable:drawable];
    [commands commit];
    // Bound work in flight. Neither the upload texture nor the VT pixel
    // buffer (and its two texture views) can be recycled before this point.
    [commands waitUntilCompleted];
    if (commands.status != MTLCommandBufferStatusCompleted) return false;
    if (s->revealed != generation) {
        s->revealed = generation;
        dispatch_async(dispatch_get_main_queue(), ^{
            if (s->generation == generation) setHidden(s, NO);
        });
    }
    return true;
}

bool ah_player_metal_draw(void *ptr, uint64_t generation, const AHLayer *base,
                          const AHLayer *window, const AHRect *patches, size_t count) {
    @autoreleasepool {
        AHPlayerMetalSurface *s = (__bridge AHPlayerMetalSurface *)ptr;
        if (window && (!base->rgba || !within(window->rect, base->rect))) return false;
        if (base->rgba && !upload(s, base, false, patches, count)) return false;
        if (window && window->rgba && !upload(s, window, true, NULL, 0)) return false;
        const AHPlayerImage *image = (window ? window : base)->nv12;
        if (!image)
            return render(s, generation, base, window, window ? s->windowUpload : s->upload, nil);
        CVPixelBufferRef buffer = image->buffer;
        const MTLPixelFormat formats[] = {MTLPixelFormatR8Unorm, MTLPixelFormatRG8Unorm};
        CVMetalTextureRef views[2] = {NULL, NULL};
        for (size_t i = 0; i < 2; ++i) {
            if (CVMetalTextureCacheCreateTextureFromImage(NULL, s->cache, buffer, NULL, formats[i],
                    CVPixelBufferGetWidthOfPlane(buffer, i), CVPixelBufferGetHeightOfPlane(buffer, i),
                    i, &views[i]) != kCVReturnSuccess) break;
        }
        id<MTLTexture> y = views[0] ? CVMetalTextureGetTexture(views[0]) : nil;
        id<MTLTexture> uv = views[1] ? CVMetalTextureGetTexture(views[1]) : nil;
        bool ok = y && uv && render(s, generation, base, window, y, uv);
        if (views[0]) CFRelease(views[0]);
        if (views[1]) CFRelease(views[1]);
        return ok;
    }
}

// Either owner can finish first. Detach immediately on UI drop, or on the next
// main-queue turn if rendering failed. The other owner still has its own +1.
void ah_player_metal_close(void *ptr) {
    AHPlayerMetalSurface *s = (__bridge_transfer AHPlayerMetalSurface *)ptr;
    dispatch_block_t detach = ^{
        ++s->generation;
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        s->layer.hidden = YES;
        [s->layer removeFromSuperlayer];
        [CATransaction commit];
    };
    if ([NSThread isMainThread]) {
        detach();
    } else {
        s->upload = nil;
        s->windowUpload = nil;
        if (s->cache) {
            CFRelease(s->cache);
            s->cache = NULL;
        }
        s->rgbaPipeline = nil;
        s->nv12Pipeline = nil;
        s->queue = nil;
        dispatch_async(dispatch_get_main_queue(), detach);
    }
}
