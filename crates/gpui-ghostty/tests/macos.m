#import <AppKit/AppKit.h>
#import <Metal/Metal.h>
#include <assert.h>
#include <ghostty.h>

// Exercise the real callback, replacing just the system URL opener.
static NSMutableArray<NSString *> *opened;

@interface RecordingWorkspace : NSObject
@end
@implementation RecordingWorkspace
+ (instancetype)sharedWorkspace { return [[[self alloc] init] autorelease]; }
- (BOOL)openURL:(NSURL *)url {
    assert(NSThread.isMainThread);
    [opened addObject:url.absoluteString];
    return YES;
}
@end

static ghostty_runtime_action_cb handle_action;

static bool test_action(ghostty_app_t app, ghostty_target_s target, ghostty_action_s event) {
    bool handled = handle_action(app, target, event);
    if (event.tag != GHOSTTY_ACTION_OPEN_URL) return handled;
    // Never let an unhandled request fall back to Ghostty's external opener.
    assert(handled);
    return true;
}

static ghostty_app_t test_app_new(const ghostty_runtime_config_s *runtime, ghostty_config_t config) {
    ghostty_runtime_config_s test = *runtime;
    handle_action = runtime->action_cb;
    test.action_cb = test_action;
    return ghostty_app_new(&test, config);
}

#define NSWorkspace RecordingWorkspace
#define ghostty_app_new test_app_new
#import "../shim/ghostty_surface.m"
#undef ghostty_app_new
#undef NSWorkspace

static void wakeup(void *userdata) { (void)userdata; }

static void expect_opened(NSArray<NSString *> *expected) {
    // All opens scheduled by the shim must precede this block on the main queue.
    __block bool drained = false;
    dispatch_async(dispatch_get_main_queue(), ^{ drained = true; });
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:5];
    while (!drained && deadline.timeIntervalSinceNow > 0) {
        [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
    }
    assert(drained);
    if (![opened isEqualToArray:expected]) {
        NSLog(@"Expected %@, opened %@", expected, opened);
        exit(1);
    }
    [opened removeAllObjects];
}

#define LINK(s) ((ghostty_action_open_url_s){.url = s, .len = sizeof(s) - 1})

// Check the callback even on builders without a Metal display.
static void test_dispatch(void) {
    ghostty_action_s event = {.tag = GHOSTTY_ACTION_OPEN_URL};
    // Ghostty supplies a byte count and does not promise a NUL terminator.
    event.action.open_url = LINK("https://example.invalid/a?b=c#d");
    event.action.open_url.url = "https://example.invalid/a?b=c#dTRAILING";
    assert(runtime_action(NULL, (ghostty_target_s){0}, event));

    ghostty_action_open_url_s links[] = {
        LINK("http://localhost:3000"), LINK("file:///tmp/test.app"), LINK("https:relative"),
        LINK("https://user@example.org"), LINK("https://example.org/\0hidden"),
        LINK("https://example.org/\u202e"), LINK("https://example.org/\xff"),
    };
    for (size_t i = 0; i < sizeof(links) / sizeof(*links); i++) {
        event.action.open_url = links[i];
        event.action.open_url.kind = GHOSTTY_ACTION_OPEN_URL_KIND_OSC8;
        // Rejected links must also be consumed to prevent fallback to Ghostty.
        assert(runtime_action(NULL, (ghostty_target_s){0}, event));
    }
    assert(opened.count == 0);
    expect_opened(@[@"https://example.invalid/a?b=c#d", @"http://localhost:3000"]);
}

static void wait_for_text(gpui_ghostty_surface *s, const char *marker) {
    ghostty_selection_s viewport = {
        .top_left = {GHOSTTY_POINT_VIEWPORT, GHOSTTY_POINT_COORD_TOP_LEFT, 0, 0},
        .bottom_right = {GHOSTTY_POINT_VIEWPORT, GHOSTTY_POINT_COORD_BOTTOM_RIGHT, 0, 0},
    };
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:5];
    while (deadline.timeIntervalSinceNow > 0 && gpui_ghostty_surface_is_alive(s)) {
        gpui_ghostty_surface_tick(s);
        ghostty_text_s text = {0};
        if (ghostty_surface_read_text(s->surface, viewport, &text)) {
            bool found = text.text && strstr(text.text, marker);
            ghostty_surface_free_text(s->surface, &text);
            if (found) return;
        }
        [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
    }
    fprintf(stderr, "Terminal did not display %s\n", marker);
    exit(1);
}

static void command_left_button(gpui_ghostty_surface *s, ghostty_input_mouse_state_e state) {
    gpui_ghostty_surface_mouse_button(s, state, GHOSTTY_MOUSE_LEFT, GHOSTTY_MODS_SUPER);
}

static void exercise_clicks(gpui_ghostty_surface *s, CGFloat scale) {
    ghostty_surface_size_s size = ghostty_surface_size(s->surface);
    double x = 5.5 * size.cell_width_px / scale;
    double h = size.cell_height_px / scale;

    // Unmatched releases, and a release outside followed by re-entry without blur.
    gpui_ghostty_surface_mouse_position(s, x, 0.5 * h, 0);
    command_left_button(s, GHOSTTY_MOUSE_RELEASE);
    command_left_button(s, GHOSTTY_MOUSE_PRESS);
    gpui_ghostty_surface_left_release_outside(s, GHOSTTY_MODS_SUPER);
    command_left_button(s, GHOSTTY_MOUSE_RELEASE);
    expect_opened(@[]);

    NSArray<NSString *> *targets = @[@"https://example.invalid/plain", @"https://example.invalid/target"];
    for (unsigned row = 0; row < targets.count; row++) {
        double y = (row + 0.5) * h;
        // Stationary on the plain URL, one pixel of motion on the OSC 8 label.
        gpui_ghostty_surface_mouse_position(s, x, y, 0);
        gpui_ghostty_surface_mouse_position(s, x + row / scale, y, GHOSTTY_MODS_SUPER);
        command_left_button(s, GHOSTTY_MOUSE_PRESS);
        command_left_button(s, GHOSTTY_MOUSE_RELEASE);
        expect_opened(@[targets[row]]);
    }

    // A duplicate release and a click interrupted by focus loss must both cancel.
    command_left_button(s, GHOSTTY_MOUSE_RELEASE);
    command_left_button(s, GHOSTTY_MOUSE_PRESS);
    gpui_ghostty_surface_set_focus(s, false);
    gpui_ghostty_surface_set_focus(s, true);
    command_left_button(s, GHOSTTY_MOUSE_RELEASE);
    expect_opened(@[]);

    // Rewrite the same cells mid-click. Keep the labels identical while changing
    // an OSC 8 target and then turning ordinary text into a link.
    const char *markers[] = {"replaced", "inserted"};
    for (unsigned i = 0; i < 2; i++) {
        gpui_ghostty_surface_mouse_position(s, x, (1.5 + i) * h, GHOSTTY_MODS_SUPER);
        command_left_button(s, GHOSTTY_MOUSE_PRESS);
        gpui_ghostty_surface_text(s, "\r", 1);
        wait_for_text(s, markers[i]);
        command_left_button(s, GHOSTTY_MOUSE_RELEASE);
        expect_opened(@[]);
    }

    // The application owns the mouse until Shift overrides its capture.
    gpui_ghostty_surface_text(s, "\r", 1);
    wait_for_text(s, "captured");
    assert(ghostty_surface_mouse_captured(s->surface));
    gpui_ghostty_surface_mouse_position(s, x, 0.5 * h, 0);
    command_left_button(s, GHOSTTY_MOUSE_PRESS);
    command_left_button(s, GHOSTTY_MOUSE_RELEASE);
    expect_opened(@[]);
    int bypass = GHOSTTY_MODS_SHIFT | GHOSTTY_MODS_SUPER;
    gpui_ghostty_surface_mouse_button(s, GHOSTTY_MOUSE_PRESS, GHOSTTY_MOUSE_LEFT, bypass);
    gpui_ghostty_surface_mouse_button(s, GHOSTTY_MOUSE_RELEASE, GHOSTTY_MOUSE_LEFT, bypass);
    expect_opened(@[targets[0]]);
}

typedef struct { const uint8_t *ptr; size_t len; } StatusText;
typedef struct {
    StatusText state, id, app, kind, message, title;
    uint8_t progress;
} StatusReport;

static void expect_field(StatusText field, const char *expected) {
    assert(field.len == strlen(expected) && !memcmp(field.ptr, expected, field.len));
}

static atomic_bool saw_named_record;

static void status_callback(void *userdata, const void *raw, const uint8_t *title, size_t len) {
    (void)userdata;
    (void)title;
    (void)len;
    if (!raw) return;
    const StatusReport *report = raw;
    if (!report->id.len) return;
    expect_field(report->state, "blocked");
    expect_field(report->id, "build/test");
    expect_field(report->app, "cargo");
    expect_field(report->kind, "auth");
    expect_field(report->message, "OK?");
    expect_field(report->title, "Task");
    assert(report->progress == 45);
    atomic_store(&saw_named_record, true);
}

static void selected(void *userdata, const uint8_t *text, size_t len) {
    assert(len >= 8 && memmem(text, len, "verified", 8));
    *(bool *)userdata = true;
}

static void test_program_status_and_selection(NSView *view) {
    // Read the exact response from the PTY, including each query's terminator.
    const char *command = "/bin/bash --noprofile --norc -c 'stty raw -echo; "
        "printf \"\\033]7501;state=blocked:id=build/test:app=cargo:kind=auth:"
        "progress=45:msg=T0s/:title=VGFzaw==\\007\"; "
        "for end in \"\\007\" \"\\033\\\\\\\\\"; do "
        "printf -v reply \"\\033]7501;?:states=idle,working,done,blocked,error:"
        "kinds=permission,question,auth$end\"; "
        "printf \"\\033]7501;?$end\"; "
        "IFS= read -r -t 3 -n ${#reply} actual || exit 1; "
        "[[ $actual == \"$reply\" ]] || exit 2; done; "
        "printf verified; exec /bin/sleep 30'";
    gpui_ghostty_surface *s = gpui_ghostty_surface_new(
        view, "/", command, false, NULL, true, view, wakeup, NULL, status_callback);
    assert(s);
    gpui_ghostty_surface_set_frame(s, 0, 0, 600, 200);
    wait_for_text(s, "verified");
    assert(atomic_load(&saw_named_record));
    bool copied = false;
    gpui_ghostty_surface_read_selection(s, &copied, selected);
    assert(!copied);
    assert(ghostty_surface_binding_action(s->surface, "select_all", strlen("select_all")));
    gpui_ghostty_surface_read_selection(s, &copied, selected);
    assert(copied);
    gpui_ghostty_surface_free(s);
}

static void test_surface(void) {
    if (!MTLCreateSystemDefaultDevice() || !NSScreen.mainScreen) {
        fprintf(stderr, "::warning::Skipped native frame and click checks (requires a display and Metal)\n");
        return;
    }
    [NSApplication sharedApplication];
    NSView *view = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, 600, 200)];
    // Wait for input before each rewrite so the test controls exactly when text changes.
    const char *command = "/bin/bash --noprofile --norc -c 'stty -echo; printf \"\\033[2J\\033[H"
                          "https://example.invalid/plain\\r\\n"
                          "\\033]8;;https://example.invalid/target\\007Explicit link\\033]8;;\\007"
                          "\\r\\nOrdinary text\\r\\nready\"; "
                          "read -r; printf \"\\033[2;1H\\033]8;;https://example.invalid/other\\007"
                          "Explicit link\\033]8;;\\007\\033[4;1Hreplaced\"; "
                          "read -r; printf \"\\033[3;1H\\033]8;;https://example.invalid/new\\007"
                          "Ordinary text\\033]8;;\\007\\033[4;1Hinserted\"; "
                          "read -r; printf \"\\033[?1000h\\033[?1006h\\033[4;1Hcaptured\"; "
                          "exec /bin/sleep 30'";
    gpui_ghostty_surface *s = gpui_ghostty_surface_new(
        view, "/", command, false, NULL, true, view, wakeup, NULL, NULL);
    assert(s);
    gpui_ghostty_surface_set_frame(s, 0, 0, 600, 200);
    gpui_ghostty_surface_set_focus(s, true);
    wait_for_text(s, "ready");

    // Simulate a move from a different display without resizing the view.
    CGFloat scale = NSScreen.mainScreen.backingScaleFactor;
    s->view.layer.contentsScale = scale == 1 ? 2 : 1;
    gpui_ghostty_surface_set_frame(s, 0, 0, 600, 200);
    assert(s->view.layer.contentsScale == scale);
    exercise_clicks(s, scale);
    gpui_ghostty_surface_free(s);
    test_program_status_and_selection(view);
    [view release];
}

int main(void) {
    @autoreleasepool {
        // Headless builders can still check for unnecessary redraws at the same scale.
        CALayer *layer = [CALayer layer];
        sync_layer_scale(layer, 2);
        assert(layer.contentsScale == 2 && layer.needsDisplay);
        [layer displayIfNeeded];
        sync_layer_scale(layer, 2);
        assert(!layer.needsDisplay);

        opened = [NSMutableArray array];
        test_dispatch();
        test_surface();
    }
}
