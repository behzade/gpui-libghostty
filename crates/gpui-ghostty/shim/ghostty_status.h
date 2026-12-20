// Included after the platform surface definition. OSC 7501 reports and
// ordinary titles share the surface lifetime, but update independent records.
void gpui_ghostty_program_status(void *userdata, const uint8_t *status, size_t len,
                                 const uint8_t *message, size_t message_len,
                                 const uint8_t *title, size_t title_len) {
    gpui_ghostty_surface *surface = userdata;
    if (!surface || !surface->program_status) return;
    surface->program_status(surface->wakeup_userdata, status, len, message, message_len,
                            title, title_len);
}

static bool handle_title(ghostty_target_s target, ghostty_action_s action) {
    if (action.tag != GHOSTTY_ACTION_SET_TITLE || target.tag != GHOSTTY_TARGET_SURFACE ||
        !target.target.surface) return false;
    gpui_ghostty_surface *surface = ghostty_surface_userdata(target.target.surface);
    if (!surface || !surface->program_status) return false;
    const char *title = action.action.set_title.title;
    if (!title) title = "";
    // A null status distinguishes an OSC 0/2 title from an OSC 7501 report.
    surface->program_status(surface->wakeup_userdata, NULL, 0, NULL, 0,
                            (const uint8_t *)title, strlen(title));
    return true;
}
