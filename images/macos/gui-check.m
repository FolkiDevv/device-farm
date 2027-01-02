// An ordinary app that says whether apps and agents can work on this screen. It opens one window,
// asks for focus once, as any app does when it starts, and expects to keep it: it never asks again
// and touches no other app. Meanwhile it has Cua Driver look at the window and press its button,
// as an agent would, and expects to find its own colours in the picture and to get the click.
//
//   open -n -W FarmGuiCheck.app --args <result file>
//
// The result is one line: `ok ...` once the app was active and its window key for hold_ms without
// a break and the driver did both; `failed focus: ...` when the focus did not hold within limit_ms,
// `failed driver: ...` when the driver did not manage within driver_limit_ms, which allows for its
// start after a boot. `dialog=1` tells of a system dialog on the screen, such as a consent prompt.
#import <AppKit/AppKit.h>
#include <time.h>
#include <unistd.h>

static const uint64_t step_ms = 50, hold_ms = 3000, limit_ms = 12000, driver_limit_ms = 60000;
static const CGFloat width = 320, height = 200;
static NSString *const driver_path = @"/usr/local/bin/cua-driver", *const button_title = @"Farm check";

static uint64_t now_ms(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000; }

static void finish(NSString *path, NSString *line) {
    line = [line stringByReplacingOccurrencesOfString:@"\n" withString:@" "];
    BOOL written = [[line stringByAppendingString:@"\n"] writeToFile:path
                                                          atomically:YES
                                                            encoding:NSUTF8StringEncoding
                                                               error:nil];
    exit(written ? 0 : 1);
}

// The window's content: red on the left, blue on the right.
@interface Colours : NSView
@end
@implementation Colours
- (void)drawRect:(__unused NSRect)dirty {
    [[NSColor colorWithSRGBRed:1 green:0 blue:0 alpha:1] setFill];
    NSRectFill(NSMakeRect(0, 0, width / 2, height));
    [[NSColor colorWithSRGBRed:0 green:0 blue:1 alpha:1] setFill];
    NSRectFill(NSMakeRect(width / 2, 0, width / 2, height));
}
@end

@interface Clicks : NSObject
@property(atomic) BOOL received;
@end
@implementation Clicks
- (void)click:(__unused id)sender { self.received = YES; }
@end

// One `cua-driver call`: its JSON, or nil and the reason.
static NSDictionary *driver(NSString *tool, NSDictionary *input, NSArray *options, NSString **reason) {
    NSData *json = [NSJSONSerialization dataWithJSONObject:input options:0 error:nil];
    NSTask *task = [NSTask new];
    task.executableURL = [NSURL fileURLWithPath:driver_path];
    // A session of this run's own: the driver refuses a name whose session has ended.
    NSString *session = [NSString stringWithFormat:@"farm-gui-check-%d", getpid()];
    task.arguments = [@[ @"call", tool, [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding],
                         @"--session", session ] arrayByAddingObjectsFromArray:options];
    NSPipe *out = [NSPipe pipe], *err = [NSPipe pipe];
    task.standardInput = NSFileHandle.fileHandleWithNullDevice;
    task.standardOutput = out;
    task.standardError = err;
    NSError *error = nil;
    if (![task launchAndReturnError:&error]) {
        *reason = [NSString stringWithFormat:@"cannot run %@: %@", driver_path, error.localizedDescription];
        return nil;
    }
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 15 * NSEC_PER_SEC),
                   dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{ [task terminate]; });
    NSData *output = [out.fileHandleForReading readDataToEndOfFile];
    NSData *errors = [err.fileHandleForReading readDataToEndOfFile];
    [task waitUntilExit];
    NSDictionary *result = output.length ? [NSJSONSerialization JSONObjectWithData:output options:0 error:nil] : nil;
    if (task.terminationStatus == 0 && [result isKindOfClass:NSDictionary.class]) return result;
    NSString *text = [[NSString alloc] initWithData:errors.length ? errors : output encoding:NSUTF8StringEncoding];
    *reason = [NSString stringWithFormat:@"%@ exited with %d: %@", tool, task.terminationStatus,
                                         [text substringToIndex:MIN(text.length, 300u)]];
    return nil;
}

// Whether the picture shows `wanted` (red or blue) at a point of the window, counted from its
// bottom left. The display's colour profile shifts colours, hence the wide limits.
static BOOL shows(NSBitmapImageRep *image, NSSize window, NSPoint point, BOOL red) {
    NSColor *colour = [[image colorAtX:(NSInteger)(point.x / window.width * image.pixelsWide)
                                     y:(NSInteger)((1 - point.y / window.height) * image.pixelsHigh)]
        colorUsingColorSpace:NSColorSpace.sRGBColorSpace];
    CGFloat wanted = red ? colour.redComponent : colour.blueComponent;
    CGFloat other = red ? colour.blueComponent : colour.redComponent;
    return colour && wanted > 0.7 && other < 0.4 && colour.greenComponent < 0.4;
}

// The driver sees the window and presses its button: nil, or what went wrong.
static NSString *see_and_act(NSInteger window, NSSize size, Clicks *clicks, NSString *picture) {
    NSString *reason = nil;
    [NSFileManager.defaultManager removeItemAtPath:picture error:nil];
    NSDictionary *state = driver(@"get_window_state",
                                 @{@"pid" : @(getpid()), @"window_id" : @(window), @"tree_format" : @"elements"},
                                 @[ @"--screenshot-out-file", picture ], &reason);
    if (!state) return reason;
    NSData *data = [NSData dataWithContentsOfFile:picture];
    NSBitmapImageRep *image = data ? [NSBitmapImageRep imageRepWithData:data] : nil;
    if (!image) return [NSString stringWithFormat:@"no screenshot: %@", state[@"screenshot_error"] ?: @"no reason given"];
    if (!shows(image, size, NSMakePoint(width / 4, height * 3 / 4), YES) ||
        !shows(image, size, NSMakePoint(width * 3 / 4, height * 3 / 4), NO))
        return @"the screenshot does not show the window's colours";
    NSString *token = nil;
    for (NSDictionary *element in state[@"elements"])
        if ([element[@"role"] isEqual:@"AXButton"] && [element[@"label"] isEqual:button_title])
            token = element[@"element_token"];
    if (!token) return @"the window's button is not among its elements";
    if (!driver(@"click", @{@"element_token" : token}, @[], &reason)) return reason;
    for (int i = 0; i < 60 && !clicks.received; i++) usleep(50000);
    return clicks.received ? nil : @"the click did not reach the window's button";
}

// A system dialog on the screen, by the process that draws them; window owners need no permission.
static BOOL dialog_open(void) {
    NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly, kCGNullWindowID));
    for (NSDictionary *window in windows)
        if ([window[(id)kCGWindowOwnerName] isEqual:@"UserNotificationCenter"]) return YES;
    return NO;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc != 2) return 2;
        alarm(90); // never hangs, whatever the window server does
        NSString *path = @(argv[1]);
        NSApplication *app = NSApplication.sharedApplication;
        app.activationPolicy = NSApplicationActivationPolicyRegular;
        NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, width, height)
                                                       styleMask:NSWindowStyleMaskTitled
                                                         backing:NSBackingStoreBuffered
                                                           defer:NO];
        window.title = @"Farm GUI check";
        window.contentView = [Colours new];
        Clicks *clicks = [Clicks new];
        NSButton *button = [NSButton buttonWithTitle:button_title target:clicks action:@selector(click:)];
        button.frame = NSMakeRect(100, 20, 120, 32);
        [window.contentView addSubview:button];
        [window center];

        uint64_t start = now_ms();
        __block uint64_t held_from = 0, last = 0, longest = 0;
        __block unsigned samples = 0, focused = 0;
        __block uint64_t driven_ms = 0; // when the driver was done, from the start; main thread only
        __block NSString *driver_reason = @"no answer yet";
        [NSTimer scheduledTimerWithTimeInterval:step_ms / 1000.0 repeats:YES block:^(__unused NSTimer *timer) {
            uint64_t now = now_ms();
            samples++;
            if (app.isActive && window.isKeyWindow) {
                focused++;
                // A gap between samples could hide a loss of focus: count from after it.
                if (!held_from || now - last > step_ms * 5) held_from = now;
                longest = MAX(longest, now - held_from);
            } else {
                held_from = 0;
            }
            last = now;
            NSString *counts = [NSString stringWithFormat:@"focused=%u/%u longest_ms=%llu", focused,
                                                          samples, longest];
            if (longest >= hold_ms && driven_ms)
                finish(path, [NSString stringWithFormat:@"ok %@ driver_ms=%llu dialog=%d", counts, driven_ms, dialog_open()]);
            if (longest < hold_ms && now - start >= limit_ms) {
                NSString *front = NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier;
                finish(path, [NSString stringWithFormat:@"failed focus: %@ active=%d key=%d front=%@", counts,
                                                        app.isActive, window.isKeyWindow,
                                                        front ?: @"unknown"]);
            }
            if (now - start >= driver_limit_ms)
                finish(path, [NSString stringWithFormat:@"failed driver: %@ dialog=%d", driver_reason, dialog_open()]);
        }];
        dispatch_async(dispatch_get_main_queue(), ^{
            [window makeKeyAndOrderFront:nil];
            [app activate];
            NSInteger number = window.windowNumber;
            NSSize size = window.frame.size;
            dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                for (NSString *reason = @""; reason; ) {
                    reason = see_and_act(number, size, clicks, [path stringByAppendingString:@".png"]);
                    dispatch_async(dispatch_get_main_queue(), ^{
                        if (reason) driver_reason = reason;
                        else driven_ms = now_ms() - start;
                    });
                    if (reason) usleep(500000);
                }
            });
        });
        [app run];
    }
    return 1;
}
