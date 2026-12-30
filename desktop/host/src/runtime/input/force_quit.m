// Use Finder's Apple menu even when the frontmost application is unresponsive.
// AX uses the host's Accessibility grant, not Apple Events / Automation.
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Carbon/Carbon.h>

// Rust owns the session and the deadline. Zero means cancelled/expired, not
// "reset the AX timeout to its default".
typedef float (^Remaining)(BOOL pressing);

static AXError prepare(id element, Remaining remaining, BOOL pressing) {
    if (!element || CFGetTypeID((__bridge CFTypeRef)element) != AXUIElementGetTypeID())
        return kAXErrorInvalidUIElement;
    float seconds = remaining(pressing);
    if (seconds <= 0) return kAXErrorCannotComplete;
    return AXUIElementSetMessagingTimeout((__bridge AXUIElementRef)element, seconds);
}

static id attribute(id element, CFStringRef name, Remaining remaining, AXError *error) {
    if (*error != kAXErrorSuccess || !element) return nil;
    *error = prepare(element, remaining, NO);
    if (*error != kAXErrorSuccess) return nil;
    AXUIElementRef ref = (__bridge AXUIElementRef)element;
    CFTypeRef value = NULL;
    AXError status = AXUIElementCopyAttributeValue(ref, name, &value);
    // Separators and items without shortcuts lack some attributes. Don't
    // mistake a hung Finder for another separator and keep sending messages.
    if (status == kAXErrorNoValue || status == kAXErrorAttributeUnsupported) return nil;
    *error = status;
    return CFBridgingRelease(value);
}

AXError ah_show_force_quit(Remaining remaining) {
    @autoreleasepool {
        if (!AXIsProcessTrusted()) return kAXErrorAPIDisabled;
        NSRunningApplication *finder =
            [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.apple.finder"].firstObject;
        pid_t pid = finder.processIdentifier;
        if (pid <= 0) return kAXErrorNoValue;
        id app = CFBridgingRelease(AXUIElementCreateApplication(pid));
        AXError error = kAXErrorSuccess;
        id bar = attribute(app, kAXMenuBarAttribute, remaining, &error);
        id apple = [attribute(bar, kAXChildrenAttribute, remaining, &error) firstObject];
        id menu = [attribute(apple, kAXChildrenAttribute, remaining, &error) firstObject];
        NSArray *items = attribute(menu, kAXChildrenAttribute, remaining, &error);
        id match = nil;
        for (id item in items) {
            // Command is implicit in AX. Match exactly ⌥⌘Esc, never the Shift
            // alternate that quits an app directly, regardless of menu language.
            id mods = attribute(item, kAXMenuItemCmdModifiersAttribute, remaining, &error);
            if (error != kAXErrorSuccess) return error;
            if (![mods isEqual:@(kAXMenuItemModifierOption)]) continue;
            id key = attribute(item, kAXMenuItemCmdVirtualKeyAttribute, remaining, &error);
            BOOL escape = key ? [key isEqual:@(kVK_Escape)]
                              : [attribute(item, kAXMenuItemCmdGlyphAttribute, remaining, &error)
                                    isEqual:@(kMenuEscapeGlyph)];
            if (!escape) continue;
            if (match) return kAXErrorFailure; // ambiguous shortcut
            match = item;
        }
        if (error != kAXErrorSuccess) return error;
        if (!match) return kAXErrorNoValue;
        error = prepare(match, remaining, YES);
        if (error != kAXErrorSuccess) return error;
        // Shift on the host can also select the destructive alternate.
        if (CGEventSourceFlagsState(kCGEventSourceStateCombinedSessionState) & kCGEventFlagMaskShift)
            return kAXErrorCannotComplete;
        return AXUIElementPerformAction((__bridge AXUIElementRef)match, kAXPressAction);
    }
}
