// Both platforms read the selection synchronously on the surface's UI thread.
void gpui_ghostty_surface_read_selection(gpui_ghostty_surface *surface, void *userdata,
                                         void (*copy)(void *, const uint8_t *, size_t)) {
    ghostty_text_s text = {0};
    if (!ghostty_surface_read_selection(surface->surface, &text)) return;
    if (text.text && text.text_len) copy(userdata, (const uint8_t *)text.text, text.text_len);
    ghostty_surface_free_text(surface->surface, &text);
}
