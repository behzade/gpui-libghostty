#import <AppKit/AppKit.h>
#import <CoreVideo/CoreVideo.h>
#import <IOSurface/IOSurface.h>
#import <QuartzCore/QuartzCore.h>
#import <objc/runtime.h>
#import <stdatomic.h>
#import <stdlib.h>
#import <string.h>
#import <ghostty.h>
#include "ghostty_clipboard.h"

// Forward declaration so the presented frames of a surface can be reported back
// to it.
typedef struct gpui_ghostty_surface gpui_ghostty_surface;

@interface GpuiGhosttyView : NSView
@end

typedef void (*gpui_ghostty_wakeup_cb)(void *userdata);
// Adapter operation values: paste=0, read=1, write=2.
typedef bool (*gpui_ghostty_approve_clipboard_cb)(void *userdata, int operation, const char *text);

typedef struct gpui_ghostty_surface {
    ghostty_config_t config;
    ghostty_app_t app;
    ghostty_surface_t surface;
    NSView *parent;
    GpuiGhosttyView *view;
    void *wakeup_userdata;
    gpui_ghostty_wakeup_cb wakeup;
    gpui_ghostty_approve_clipboard_cb approve_clipboard;
    bool visible;
    bool hidden_rendering;
    _Atomic bool alive;
    _Atomic uint64_t frame_count;
    void (*program_status)(void *, const uint8_t *, size_t, const uint8_t *, size_t, const uint8_t *, size_t);
} gpui_ghostty_surface;

#include "ghostty_status.h"

@implementation GpuiGhosttyView
- (NSView *)hitTest:(NSPoint)point {
    (void)point;
    return nil;
}
@end

// Associates the surface a layer reports its frames to.
static void *const gpui_ghostty_frame_state_key = (void *)&gpui_ghostty_frame_state_key;

// Ghostty's Metal renderer presents a frame by handing the finished surface to
// the layer it installed on this view, and it does so without asking the
// embedder to draw: `GHOSTTY_ACTION_RENDER` only covers surfaces Ghostty asks us
// to draw, so counting there misses every frame the renderer produces on its own.
//
// The renderer can present the same surface twice in a row, so the count comes
// from the assignment itself rather than from watching the value change:
// `gpui_ghostty_presented_frame` becomes the layer class's own `setContents:`
// and forwards to the implementation Ghostty would have used.
static IMP gpui_ghostty_contents_forward = NULL;
static bool gpui_ghostty_contents_hooked = false;

typedef void (*gpui_ghostty_set_contents_f)(id, SEL, id);

static void gpui_ghostty_presented_frame(id layer, SEL selector, id contents) {
    gpui_ghostty_surface *state =
        (gpui_ghostty_surface *)objc_getAssociatedObject(layer, gpui_ghostty_frame_state_key);
    if (state != NULL) {
        atomic_fetch_add_explicit(&state->frame_count, 1, memory_order_release);
    }
    ((gpui_ghostty_set_contents_f)gpui_ghostty_contents_forward)(layer, selector, contents);
}

// Starts counting the frames Ghostty presents to this surface.
//
// The renderer creates its layer after the surface exists, so this runs both when
// the surface is created and whenever a caller asks for a count. Presenting a
// frame requires that layer, so no frame can be missed once a caller starts
// watching.
static void gpui_ghostty_count_frames(gpui_ghostty_surface *state) {
    if (state == NULL || state->view == nil) return;
    id layer = state->view.layer;
    if (layer == nil) return;
    objc_setAssociatedObject(layer, gpui_ghostty_frame_state_key, (id)state, OBJC_ASSOCIATION_ASSIGN);
    if (gpui_ghostty_contents_hooked) return;
    Class class = object_getClass(layer);
    if (class == Nil) return;
    Method inherited = class_getInstanceMethod(class, @selector(setContents:));
    IMP original = inherited == NULL ? NULL : method_getImplementation(inherited);
    if (!class_addMethod(class, @selector(setContents:), (IMP)gpui_ghostty_presented_frame, "v@:@")) {
        // The class defines its own setter, so interpose on that definition.
        Method defined = class_getInstanceMethod(class, @selector(setContents:));
        if (defined == NULL) return;
        original = method_getImplementation(defined);
        method_setImplementation(defined, (IMP)gpui_ghostty_presented_frame);
    }
    gpui_ghostty_contents_forward = original;
    gpui_ghostty_contents_hooked = true;
}

// Stops counting frames for a surface that is going away, so a frame the renderer
// may still present cannot reach freed memory.
static void gpui_ghostty_forget_frames(gpui_ghostty_surface *state) {
    if (state == NULL || state->view == nil) return;
    id layer = state->view.layer;
    if (layer == nil) return;
    objc_setAssociatedObject(layer, gpui_ghostty_frame_state_key, nil, OBJC_ASSOCIATION_ASSIGN);
}

static void runtime_wakeup(void *userdata) {
    gpui_ghostty_surface *state = userdata;
    state->wakeup(state->wakeup_userdata);
}

// Terminal output controls both plain links and OSC 8 targets. Only dispatch web URLs.
static NSURL *terminal_web_url(ghostty_action_open_url_s link) {
    if (link.url == NULL || link.len == 0) return nil;
    NSString *text = [[[NSString alloc] initWithBytes:link.url
                                              length:link.len
                                            encoding:NSUTF8StringEncoding] autorelease];
    if (text == nil ||
        [text rangeOfCharacterFromSet:NSCharacterSet.controlCharacterSet].location != NSNotFound ||
        [text rangeOfCharacterFromSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].location != NSNotFound) {
        return nil;
    }
    NSURL *url = [NSURL URLWithString:text];
    NSString *scheme = url.scheme.lowercaseString;
    if (![scheme isEqualToString:@"https"] && ![scheme isEqualToString:@"http"]) return nil;
    if (url.host.length == 0 || url.user != nil || url.password != nil) return nil;
    return url;
}

static bool runtime_action(ghostty_app_t app, ghostty_target_s target, ghostty_action_s action) {
    (void)app;
    if (action.tag == GHOSTTY_ACTION_OPEN_URL) {
        ghostty_action_open_url_s link = action.action.open_url;
        if (link.kind != GHOSTTY_ACTION_OPEN_URL_KIND_UNKNOWN &&
            link.kind != GHOSTTY_ACTION_OPEN_URL_KIND_OSC8) return false;
        NSURL *url = terminal_web_url(link);
        if (url != nil) {
            // Ghostty holds its renderer lock while processing a click.
            dispatch_async(dispatch_get_main_queue(), ^{
                [NSWorkspace.sharedWorkspace openURL:url];
            });
        }
        // Also consume rejected links so Ghostty cannot retry them with its default opener.
        return true;
    }
    if (handle_title(target, action)) return true;
    if (action.tag == GHOSTTY_ACTION_RENDER &&
        target.tag == GHOSTTY_TARGET_SURFACE &&
        target.target.surface != NULL) {
        ghostty_surface_draw(target.target.surface);
        return true;
    }
    return false;
}

static ghostty_clipboard_read_result_e runtime_read_clipboard(
    void *userdata, ghostty_clipboard_e location, void *request,
    const char *const *mimes, size_t count, bool list
) {
    gpui_ghostty_surface *state = userdata;
    if (!gpui_ghostty_clipboard_wants_text(mimes, count, list)) {
        return GHOSTTY_CLIPBOARD_READ_UNSUPPORTED;
    }
    if (location != GHOSTTY_CLIPBOARD_STANDARD) return GHOSTTY_CLIPBOARD_READ_UNSUPPORTED;
    if (state->surface == NULL) return GHOSTTY_CLIPBOARD_READ_UNAVAILABLE;
    NSString *text = [[NSPasteboard generalPasteboard] stringForType:NSPasteboardTypeString];
    if (text == nil) return GHOSTTY_CLIPBOARD_READ_UNAVAILABLE;
    const char *utf8 = text.UTF8String;
    if (utf8 == NULL || strlen(utf8) != [text lengthOfBytesUsingEncoding:NSUTF8StringEncoding]) {
        return GHOSTTY_CLIPBOARD_READ_UNAVAILABLE;
    }
    gpui_ghostty_complete_text(state->surface, text.UTF8String, request);
    return GHOSTTY_CLIPBOARD_READ_STARTED;
}

static void runtime_confirm_read_clipboard(
    void *userdata,
    const ghostty_clipboard_confirm_s *confirm,
    void *request,
    ghostty_clipboard_request_e kind
) {
    gpui_ghostty_surface *state = userdata;
    if (state->surface != NULL) {
        gpui_ghostty_confirm_clipboard(state->surface, confirm, request, kind,
            state->approve_clipboard, state->wakeup_userdata);
    }
}

static void runtime_write_clipboard(
    void *userdata,
    ghostty_clipboard_e location,
    const ghostty_clipboard_content_s *content,
    size_t count,
    bool confirm
) {
    gpui_ghostty_surface *state = userdata;
    if (location != GHOSTTY_CLIPBOARD_STANDARD) return;
    for (size_t index = 0; index < count; index++) {
        char *copy = gpui_ghostty_clipboard_text(&content[index]);
        if (copy == NULL) continue;
        if (confirm && (state->approve_clipboard == NULL ||
            !state->approve_clipboard(state->wakeup_userdata, 2, copy))) {
            free(copy);
            return;
        }
        NSString *text = [NSString stringWithUTF8String:copy];
        free(copy);
        if (text == nil) return;
        NSPasteboard *pasteboard = [NSPasteboard generalPasteboard];
        [pasteboard clearContents];
        [pasteboard setString:text forType:NSPasteboardTypeString];
        return;
    }
}

static void runtime_close_surface(void *userdata, bool process_alive) {
    (void)process_alive;
    gpui_ghostty_surface *state = userdata;
    atomic_store_explicit(&state->alive, false, memory_order_release);
    runtime_wakeup(state);
}

static CGFloat backing_scale(NSView *parent) {
    return parent.window.backingScaleFactor ?: NSScreen.mainScreen.backingScaleFactor;
}

gpui_ghostty_surface *gpui_ghostty_surface_new(
    void *parent_view,
    const char *working_directory,
    const char *command,
    bool load_user_config,
    const char *theme_config_path,
    bool quiet_login,
    void *wakeup_userdata,
    gpui_ghostty_wakeup_cb wakeup,
    gpui_ghostty_approve_clipboard_cb approve_clipboard,
    void (*program_status)(void *, const uint8_t *, size_t, const uint8_t *, size_t, const uint8_t *, size_t)
) {
    static dispatch_once_t once;
    static int init_result = -1;
    dispatch_once(&once, ^{
        setenv("GHOSTTY_LOG", "stderr", 0);
        init_result = ghostty_init(0, NULL);
    });
    if (init_result != GHOSTTY_SUCCESS || parent_view == NULL ||
        wakeup_userdata == NULL || wakeup == NULL) return NULL;

    gpui_ghostty_surface *state = calloc(1, sizeof(gpui_ghostty_surface));
    if (state == NULL) return NULL;
    atomic_init(&state->alive, true);
    state->wakeup_userdata = wakeup_userdata;
    state->wakeup = wakeup;
    state->approve_clipboard = approve_clipboard;
    state->program_status = program_status;
    state->parent = (NSView *)parent_view;
    state->view = [[GpuiGhosttyView alloc] initWithFrame:NSMakeRect(0, 0, 800, 600)];
    [state->view setHidden:YES];
    [state->parent addSubview:state->view];

    state->config = ghostty_config_new();
    if (state->config == NULL) goto fail;
    if (load_user_config) {
        ghostty_config_load_default_files(state->config);
        ghostty_config_load_recursive_files(state->config);
    }
    if (theme_config_path != NULL) {
        ghostty_config_load_file(state->config, theme_config_path);
    }
    ghostty_config_finalize(state->config);

    ghostty_runtime_config_s runtime = {
        .userdata = state,
        .supports_selection_clipboard = false,
        .wakeup_cb = runtime_wakeup,
        .action_cb = runtime_action,
        .read_clipboard_cb = runtime_read_clipboard,
        .confirm_read_clipboard_cb = runtime_confirm_read_clipboard,
        .write_clipboard_cb = runtime_write_clipboard,
        .close_surface_cb = runtime_close_surface,
    };
    state->app = ghostty_app_new(&runtime, state->config);
    if (state->app == NULL) goto fail;

    ghostty_surface_config_s surface_config = ghostty_surface_config_new();
    surface_config.platform_tag = GHOSTTY_PLATFORM_MACOS;
    surface_config.platform.macos.nsview = state->view;
    surface_config.userdata = state;
    surface_config.scale_factor = backing_scale(state->parent);
    ghostty_env_var_s environment[] = {
        { .key = "TERM", .value = "xterm-256color" },
        { .key = "COLORTERM", .value = "truecolor" },
        { .key = "TERM_PROGRAM", .value = "gpui-ghostty" },
        { .key = "GHOSTTY_QUIET_LOGIN", .value = "1" },
    };
    size_t environment_count = sizeof(environment) / sizeof(environment[0]);
    if (!quiet_login) environment_count -= 1;
    surface_config.working_directory = working_directory;
    surface_config.command = command;
    surface_config.env_vars = environment;
    surface_config.env_var_count = environment_count;
    surface_config.wait_after_command = false;
    surface_config.context = GHOSTTY_SURFACE_CONTEXT_WINDOW;
    state->surface = ghostty_surface_new(state->app, &surface_config);
    if (state->surface == NULL) goto fail;

    // Count presented frames from here on. The renderer may not have installed the
    // layer it draws into yet, so asking for a count is what finishes this off.
    gpui_ghostty_count_frames(state);

    ghostty_app_set_focus(state->app, false);
    ghostty_surface_set_focus(state->surface, false);
    return state;

fail:
    if (state->surface != NULL) ghostty_surface_free(state->surface);
    if (state->app != NULL) ghostty_app_free(state->app);
    if (state->config != NULL) ghostty_config_free(state->config);
    [state->view removeFromSuperview];
    [state->view release];
    free(state);
    return NULL;
}

void gpui_ghostty_surface_free(gpui_ghostty_surface *state) {
    if (state == NULL) return;
    // Stop counting before the view goes away, so a later frame can't reach a
    // surface that has been freed.
    gpui_ghostty_forget_frames(state);
    [state->view removeFromSuperview];
    if (state->surface != NULL) ghostty_surface_free(state->surface);
    if (state->app != NULL) ghostty_app_free(state->app);
    if (state->config != NULL) ghostty_config_free(state->config);
    [state->view release];
    free(state);
}

void gpui_ghostty_surface_tick(gpui_ghostty_surface *state) {
    if (state == NULL || state->app == NULL) return;
    ghostty_app_tick(state->app);
}

bool gpui_ghostty_surface_is_alive(const gpui_ghostty_surface *state) {
    return state != NULL && atomic_load_explicit(&state->alive, memory_order_acquire)
        && !ghostty_surface_process_exited(state->surface);
}

// Counts the frames Ghostty has handed to this surface. A caller that applies a
// new configuration can wait for the count to move instead of guessing a delay.
uint64_t gpui_ghostty_surface_frame_count(gpui_ghostty_surface *state) {
    if (state == NULL) return 0;
    // The renderer installs its layer shortly after the surface is created, so
    // this is also the moment to attach to it.
    gpui_ghostty_count_frames(state);
    return atomic_load_explicit(&state->frame_count, memory_order_acquire);
}

bool gpui_ghostty_surface_update_theme(
    gpui_ghostty_surface *state,
    bool load_user_config,
    const char *theme_config_path
) {
    if (state == NULL || state->surface == NULL) return false;
    ghostty_config_t config = ghostty_config_new();
    if (config == NULL) return false;
    if (load_user_config) {
        ghostty_config_load_default_files(config);
        ghostty_config_load_recursive_files(config);
    }
    if (theme_config_path != NULL) {
        ghostty_config_load_file(config, theme_config_path);
    }
    ghostty_config_finalize(config);
    ghostty_surface_update_config(state->surface, config);
    ghostty_config_free(config);
    // Render the derived configuration now instead of waiting for the next
    // wakeup, so the new colors reach the layer as soon as possible.
    ghostty_surface_refresh(state->surface);
    return true;
}

bool gpui_ghostty_surface_snapshot(
    gpui_ghostty_surface *state,
    uint8_t **pixels,
    uint32_t *width,
    uint32_t *height,
    size_t *length
) {
    if (pixels == NULL || width == NULL || height == NULL || length == NULL) return false;
    *pixels = NULL;
    *width = 0;
    *height = 0;
    *length = 0;
    if (state == NULL || state->view == nil) return false;

    id contents = state->view.layer.contents;
    if (contents == nil || CFGetTypeID((CFTypeRef)contents) != IOSurfaceGetTypeID()) return false;
    IOSurfaceRef surface = (IOSurfaceRef)contents;
    CFRetain(surface);
    if (IOSurfaceLock(surface, kIOSurfaceLockReadOnly, NULL) != kIOReturnSuccess) {
        CFRelease(surface);
        return false;
    }

    size_t surface_width = IOSurfaceGetWidth(surface);
    size_t surface_height = IOSurfaceGetHeight(surface);
    OSType pixel_format = IOSurfaceGetPixelFormat(surface);
    size_t source_stride = IOSurfaceGetBytesPerRow(surface);
    const uint8_t *source = IOSurfaceGetBaseAddress(surface);
    bool valid = pixel_format == kCVPixelFormatType_32BGRA && surface_width > 0 &&
        surface_height > 0 && source != NULL && surface_width <= UINT32_MAX &&
        surface_height <= UINT32_MAX &&
        surface_width <= SIZE_MAX / 4 && surface_height <= SIZE_MAX / (surface_width * 4) &&
        source_stride >= surface_width * 4;
    size_t destination_stride = valid ? surface_width * 4 : 0;
    size_t byte_length = valid ? destination_stride * surface_height : 0;
    uint8_t *copy = valid ? malloc(byte_length) : NULL;
    if (copy != NULL) {
        for (size_t row = 0; row < surface_height; row++) {
            memcpy(copy + row * destination_stride, source + row * source_stride, destination_stride);
        }
        *pixels = copy;
        *width = (uint32_t)surface_width;
        *height = (uint32_t)surface_height;
        *length = byte_length;
    }

    IOSurfaceUnlock(surface, kIOSurfaceLockReadOnly, NULL);
    CFRelease(surface);
    return copy != NULL;
}

void gpui_ghostty_surface_snapshot_free(uint8_t *pixels) {
    free(pixels);
}

// Ghostty resizes the drawable but leaves the Metal layer at its initial scale.
static void sync_layer_scale(CALayer *layer, CGFloat scale) {
    if (layer == nil || layer.contentsScale == scale) return;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    layer.contentsScale = scale;
    [layer setNeedsDisplay];
    [CATransaction commit];
}

void gpui_ghostty_surface_set_frame(
    gpui_ghostty_surface *state,
    double x,
    double y,
    double width,
    double height
) {
    if (state == NULL || state->surface == NULL) return;
    double parent_height = NSHeight(state->parent.bounds);
    [state->view setFrame:NSMakeRect(x, parent_height - y - height, width, height)];
    CGFloat scale = backing_scale(state->parent);
    sync_layer_scale(state->view.layer, scale);
    ghostty_surface_set_content_scale(state->surface, scale, scale);
    ghostty_surface_set_size(state->surface, (uint32_t)(width * scale), (uint32_t)(height * scale));
    ghostty_surface_refresh(state->surface);
}

void gpui_ghostty_surface_set_visible(gpui_ghostty_surface *state, bool visible) {
    if (state == NULL || state->surface == NULL) return;
    state->visible = visible;
    [state->view setHidden:!visible];
    ghostty_surface_set_occlusion(state->surface, visible || state->hidden_rendering);
    if (visible) ghostty_surface_refresh(state->surface);
}

// Keeps a hidden surface rendering so a caller that draws a captured frame can
// read the current one back. Cleared when the surface is visible again.
void gpui_ghostty_surface_set_hidden_rendering(
    gpui_ghostty_surface *state,
    bool rendered
) {
    if (state == NULL || state->surface == NULL) return;
    if (state->hidden_rendering == rendered) return;
    state->hidden_rendering = rendered;
    if (!state->visible) ghostty_surface_set_occlusion(state->surface, rendered);
}

void gpui_ghostty_surface_set_focus(gpui_ghostty_surface *state, bool focused) {
    if (state == NULL || state->surface == NULL) return;
    ghostty_app_set_focus(state->app, focused);
    ghostty_surface_set_focus(state->surface, focused);
}

bool gpui_ghostty_surface_key(
    gpui_ghostty_surface *state,
    int action,
    int modifiers,
    int consumed_modifiers,
    uint32_t keycode,
    const char *text,
    uint32_t unshifted_codepoint
) {
    if (state == NULL || state->surface == NULL) return false;
    ghostty_input_key_s event = {
        .action = (ghostty_input_action_e)action,
        .mods = (ghostty_input_mods_e)modifiers,
        .consumed_mods = (ghostty_input_mods_e)consumed_modifiers,
        .keycode = keycode,
        .text = text,
        .unshifted_codepoint = unshifted_codepoint,
        .composing = false,
    };
    return ghostty_surface_key(state->surface, event);
}

void gpui_ghostty_surface_text(gpui_ghostty_surface *state, const char *text, size_t length) {
    if (state != NULL && state->surface != NULL) ghostty_surface_text(state->surface, text, length);
}

void gpui_ghostty_surface_mouse_position(
    gpui_ghostty_surface *state,
    double x,
    double y,
    int modifiers
) {
    if (state != NULL && state->surface != NULL) {
        ghostty_surface_mouse_pos(state->surface, x, y, (ghostty_input_mods_e)modifiers);
    }
}

void gpui_ghostty_surface_left_release_outside(gpui_ghostty_surface *state, int modifiers) {
    if (state != NULL && state->surface != NULL) {
        ghostty_surface_left_release_outside(state->surface, (ghostty_input_mods_e)modifiers);
    }
}

void gpui_ghostty_surface_mouse_button(
    gpui_ghostty_surface *state,
    int mouse_state,
    int button,
    int modifiers
) {
    if (state != NULL && state->surface != NULL) {
        ghostty_surface_mouse_button(
            state->surface,
            (ghostty_input_mouse_state_e)mouse_state,
            (ghostty_input_mouse_button_e)button,
            (ghostty_input_mods_e)modifiers
        );
    }
}

void gpui_ghostty_surface_mouse_scroll(
    gpui_ghostty_surface *state,
    double x,
    double y,
    int modifiers
) {
    if (state != NULL && state->surface != NULL) {
        ghostty_surface_mouse_scroll(state->surface, x, y, modifiers);
    }
}
