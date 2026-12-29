#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#include <math.h>
#include <stdbool.h>
#include <stdint.h>

@interface AHMouseLock : NSObject {
@public
    __weak NSWindow *window;
    id monitor;
    BOOL active;
    BOOL enabledMoves;
    int64_t dx, dy;
}
- (void)releasePointer;
@end

static __weak AHMouseLock *owner;

static bool focused(NSWindow *window) {
    return NSThread.isMainThread && NSApp.isActive && window.isKeyWindow &&
           window.isVisible && !window.isMiniaturized;
}

@implementation AHMouseLock
- (void)releasePointer {
    if (!active) return;
    active = NO;
    [NSNotificationCenter.defaultCenter removeObserver:self];
    if (monitor) [NSEvent removeMonitor:monitor];
    monitor = nil;
    if (enabledMoves) window.acceptsMouseMovedEvents = NO;
    CGAssociateMouseAndMouseCursorPosition(true);
    [NSCursor unhide];
    owner = nil;
}
- (void)cancel:(NSNotification *)note {
    [self releasePointer];
}
@end

// Cache only the window number and top-left origin, never a borrowed NSView.
// Invert global y so all screens share the same downward-positive coordinates.
NSInteger ah_drag_origin(void *rawView, float *origin) {
    NSView *view = (__bridge NSView *)rawView;
    NSWindow *window = view.window;
    NSRect bounds = view.bounds;
    NSPoint top = NSMakePoint(NSMinX(bounds), view.isFlipped ? NSMinY(bounds) : NSMaxY(bounds));
    NSPoint p = [window convertPointToScreen:[view convertPoint:top toView:nil]];
    origin[0] = p.x;
    origin[1] = -p.y;
    return window.windowNumber;
}

NSInteger ah_drag_window(float x, float y) {
    return [NSWindow windowNumberAtPoint:NSMakePoint(x, -y) belowWindowWithWindowNumber:0];
}

// GPUI tiles use physical pixels from the top left. AppKit view coordinates
// are in points and can be flipped; Quartz global coordinates start at the
// upper left of the primary display, even on multi-display desktops.
void *ah_mouse_lock(void *rawView, bool warp, int32_t *point) {
    if (!NSThread.isMainThread || owner) return NULL;
    NSView *view = (__bridge NSView *)rawView;
    NSWindow *window = view.window;
    if (!focused(window)) return NULL;
    CGFloat scale = window.backingScaleFactor;
    NSRect bounds = view.bounds;
    NSPoint screen = NSEvent.mouseLocation;
    NSPoint p;
    if (warp) {
        CGFloat fromTop = point[1] / scale;
        p = NSMakePoint(NSMinX(bounds) + point[0] / scale,
                        view.isFlipped ? NSMinY(bounds) + fromTop : NSMaxY(bounds) - fromTop);
        screen = [window convertPointToScreen:[view convertPoint:p toView:nil]];
    } else {
        p = [view convertPoint:[window convertPointFromScreen:screen] fromView:nil];
        point[0] = floor((p.x - NSMinX(bounds)) * scale);
        point[1] = floor((view.isFlipped ? p.y - NSMinY(bounds) : NSMaxY(bounds) - p.y) * scale);
    }
    if (!NSPointInRect(p, bounds) ||
        [NSWindow windowNumberAtPoint:screen belowWindowWithWindowNumber:0] != window.windowNumber)
        return NULL;
    if (warp) {
        NSScreen *main = NSScreen.screens.firstObject;
        if (!main || CGWarpMouseCursorPosition(CGPointMake(screen.x, NSMaxY(main.frame) - screen.y))
                         != kCGErrorSuccess) return NULL;
    }
    if (CGAssociateMouseAndMouseCursorPosition(false) != kCGErrorSuccess) return NULL;
    [NSCursor hide];
    AHMouseLock *lock = [AHMouseLock new];
    lock->window = window;
    lock->enabledMoves = !window.acceptsMouseMovedEvents;
    if (lock->enabledMoves) window.acceptsMouseMovedEvents = YES;
    lock->active = YES;
    owner = lock;
    __weak AHMouseLock *weak = lock;
    NSEventMask mask = NSEventMaskMouseMoved | NSEventMaskLeftMouseDragged |
                       NSEventMaskRightMouseDragged | NSEventMaskOtherMouseDragged | NSEventMaskKeyDown;
    lock->monitor = [NSEvent addLocalMonitorForEventsMatchingMask:mask handler:^NSEvent *(NSEvent *event) {
        AHMouseLock *held = weak;
        if (!held || !held->active) return event;
        if (!focused(held->window) || event.window != held->window ||
            (event.type == NSEventTypeKeyDown && event.keyCode == 53)) {
            [held releasePointer];
            return event; // Esc must also revoke the view's grant.
        }
        if (event.type == NSEventTypeKeyDown) return event;
        CGEventRef raw = event.CGEvent;
        if (!raw) return event;
        held->dx += CGEventGetIntegerValueField(raw, kCGMouseEventDeltaX);
        held->dy += CGEventGetIntegerValueField(raw, kCGMouseEventDeltaY);
        return nil; // GPUI still owns buttons, wheel and keyboard.
    }];
    if (!lock->monitor || !focused(window)) {
        [lock releasePointer];
        return NULL;
    }
    NSNotificationCenter *nc = NSNotificationCenter.defaultCenter;
    for (NSNotificationName name in @[NSWindowDidResignKeyNotification, NSWindowWillCloseNotification,
                                       NSWindowWillMiniaturizeNotification, NSWindowDidMoveNotification,
                                       NSWindowWillStartLiveResizeNotification]) {
        [nc addObserver:lock selector:@selector(cancel:) name:name object:window];
    }
    [nc addObserver:lock selector:@selector(cancel:) name:NSApplicationWillResignActiveNotification object:NSApp];
    [nc addObserver:lock selector:@selector(cancel:) name:NSApplicationWillTerminateNotification object:NSApp];
    return (__bridge_retained void *)lock;
}

bool ah_mouse_active(void *ptr) {
    AHMouseLock *lock = (__bridge AHMouseLock *)ptr;
    if (!focused(lock->window)) [lock releasePointer];
    return lock->active;
}

bool ah_mouse_read(void *ptr, int32_t *delta) {
    if (!ah_mouse_active(ptr)) return false;
    AHMouseLock *lock = (__bridge AHMouseLock *)ptr;
    delta[0] = MIN(INT32_MAX, MAX(INT32_MIN, lock->dx));
    delta[1] = MIN(INT32_MAX, MAX(INT32_MIN, lock->dy));
    lock->dx = lock->dy = 0;
    return true;
}

void ah_mouse_unlock(void *ptr) {
    AHMouseLock *lock = (__bridge_transfer AHMouseLock *)ptr;
    [lock releasePointer];
}
