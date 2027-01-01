// An ordinary app that says whether apps can work on this screen: it opens one window, asks for
// focus once, as any app does when it starts, and expects to keep it. It never asks again and
// touches no other app: when something else holds the focus, the check fails and names it.
//
//   open -n -W FarmGuiCheck.app --args <result file>
//
// The result is one line: `ok ...` once the app was active and its window key for hold_ms without
// a break, `failed ...` when that did not happen within limit_ms.
#import <AppKit/AppKit.h>
#include <time.h>
#include <unistd.h>

static const uint64_t step_ms = 50, hold_ms = 3000, limit_ms = 12000;

static uint64_t now_ms(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000; }

static void finish(NSString *path, NSString *line) {
    BOOL written = [[line stringByAppendingString:@"\n"] writeToFile:path
                                                          atomically:YES
                                                            encoding:NSUTF8StringEncoding
                                                               error:nil];
    exit(written ? 0 : 1);
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc != 2) return 2;
        alarm(20); // never hangs, whatever the window server does
        NSString *path = @(argv[1]);
        NSApplication *app = NSApplication.sharedApplication;
        app.activationPolicy = NSApplicationActivationPolicyRegular;
        NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 320, 200)
                                                       styleMask:NSWindowStyleMaskTitled
                                                         backing:NSBackingStoreBuffered
                                                           defer:NO];
        window.title = @"Farm GUI check";
        [window center];

        uint64_t start = now_ms();
        __block uint64_t held_from = 0, last = 0, longest = 0;
        __block unsigned samples = 0, focused = 0;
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
            if (longest >= hold_ms) finish(path, [@"ok " stringByAppendingString:counts]);
            if (now - start >= limit_ms) {
                NSString *front = NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier;
                finish(path, [NSString stringWithFormat:@"failed %@ active=%d key=%d front=%@", counts,
                                                        app.isActive, window.isKeyWindow,
                                                        front ?: @"unknown"]);
            }
        }];
        dispatch_async(dispatch_get_main_queue(), ^{
            [window makeKeyAndOrderFront:nil];
            [app activate];
        });
        [app run];
    }
    return 1;
}
