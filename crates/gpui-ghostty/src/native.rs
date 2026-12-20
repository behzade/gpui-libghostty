//! Safe, narrow Rust ownership wrappers for Ghostty's native render surfaces.

use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{Arc, Mutex, OnceLock},
};

#[cfg(not(target_os = "linux"))]
use std::ffi::{CStr, CString};

use crate::clipboard::{ClipboardApproval, ClipboardApprovalCallback, ClipboardOperation};
use async_channel::{Receiver, Sender};

/// Latest OSC 7501 root record for a terminal. `clear` removes the record.
/// The message is decoded, untrusted text from the terminal program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramStatus {
    pub state: String,
    pub message: String,
    pub title: String,
}

/// The ordinary terminal title (OSC 0/2), independent of program status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalTitle(pub String);

type ProgramStatusFn =
    unsafe extern "C" fn(*mut c_void, *const u8, usize, *const u8, usize, *const u8, usize);

// A prompt can arrive before GPUI reads a report or after it emits one.
// Keep the lifetime of the latest record even after draining the pending event.
#[derive(Default)]
struct RootStatus {
    pending: Option<ProgramStatus>,
    transient: bool,
}

impl RootStatus {
    fn replace(&mut self, report: ProgramStatus) {
        self.transient = matches!(report.state.as_str(), "working" | "blocked");
        self.pending = Some(report);
    }

    fn expire(&mut self) -> bool {
        if !self.transient {
            return false;
        }
        self.replace(ProgramStatus {
            state: "clear".into(),
            message: String::new(),
            title: String::new(),
        });
        true
    }
}

struct NativeCallbacks {
    sender: Sender<()>,
    status: Mutex<RootStatus>,
    title: Sender<TerminalTitle>,
    approval: OnceLock<ClipboardApprovalCallback>,
}

#[derive(Clone)]
pub struct NativeWakeup {
    callbacks: Arc<NativeCallbacks>,
    receiver: Receiver<()>,
    title: Receiver<TerminalTitle>,
}

impl NativeWakeup {
    fn new() -> Self {
        let (sender, receiver) = async_channel::bounded(1);
        let (title, titles) = async_channel::bounded(1);
        Self {
            title: titles,
            callbacks: Arc::new(NativeCallbacks {
                sender,
                status: Mutex::default(),
                title,
                approval: OnceLock::new(),
            }),
            receiver,
        }
    }

    pub fn take_title(&self) -> Option<TerminalTitle> {
        self.title.try_recv().ok()
    }

    pub fn take_program_status(&self, process_alive: bool) -> Option<ProgramStatus> {
        let mut status = self.callbacks.status.lock().ok()?;
        if !process_alive {
            status.expire();
        }
        status.pending.take()
    }

    pub async fn wait(&self) {
        let _ = self.receiver.recv().await;
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn signal(&self) {
        let _ = self.callbacks.sender.try_send(());
    }

    // Installed once during Terminal::spawn, before servicing native events.
    pub fn init_clipboard_approval(&self, callback: Option<ClipboardApprovalCallback>) {
        if let Some(callback) = callback {
            let _ = self.callbacks.approval.set(callback);
        }
    }

    fn userdata(&self) -> *mut c_void {
        Arc::as_ptr(&self.callbacks).cast_mut().cast()
    }
}

unsafe extern "C" fn native_program_status(
    userdata: *mut c_void,
    state: *const u8,
    len: usize,
    message: *const u8,
    message_len: usize,
    title: *const u8,
    title_len: usize,
) {
    // SAFETY: The surface owns the callbacks through IO thread shutdown.
    // Both event types supply a valid title slice for this call.
    let (callbacks, title) = unsafe {
        (
            &*userdata.cast::<NativeCallbacks>(),
            std::slice::from_raw_parts(title, title_len),
        )
    };
    let title = String::from_utf8_lossy(title).into_owned();
    if state.is_null() {
        let _ = callbacks.title.force_send(TerminalTitle(title));
        let _ = callbacks.sender.try_send(());
        return;
    }
    // SAFETY: For a status report Zig also lends state and message slices.
    let (state, message) = unsafe {
        (
            std::slice::from_raw_parts(state, len),
            std::slice::from_raw_parts(message, message_len),
        )
    };
    let (Ok(state), Ok(message)) = (std::str::from_utf8(state), std::str::from_utf8(message))
    else {
        return;
    };
    let Ok(mut status) = callbacks.status.lock() else {
        return;
    };
    // Ghostty sends this internal marker for OSC 133 A, never as an OSC 7501 state.
    if state == "prompt" {
        if !status.expire() {
            return;
        }
    } else {
        status.replace(ProgramStatus {
            state: state.into(),
            message: message.into(),
            title,
        });
    }
    drop(status);
    let _ = callbacks.sender.try_send(());
}

unsafe extern "C" fn native_wakeup(userdata: *mut c_void) {
    let Some(sender) = NonNull::new(userdata.cast::<NativeCallbacks>()) else {
        return;
    };
    // SAFETY: NativeSurface keeps the Arc allocation alive until native teardown completes.
    let _ = unsafe { sender.as_ref() }.sender.try_send(());
}

// The shim uses the same lifetime-stable userdata as the wakeup callback.
unsafe extern "C" fn native_clipboard_approval(
    userdata: *mut c_void,
    operation: i32,
    text: *const std::ffi::c_char,
) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(callbacks) = NonNull::new(userdata.cast::<NativeCallbacks>()) else {
            return false;
        };
        if text.is_null() {
            return false;
        }
        let operation = match operation {
            0 => ClipboardOperation::Paste,
            1 => ClipboardOperation::Read,
            2 => ClipboardOperation::Write,
            _ => return false,
        };
        // SAFETY: NativeSurface owns userdata through teardown; the shim provides
        // a NUL-terminated string valid for this callback only.
        let callbacks = unsafe { callbacks.as_ref() };
        let callback = callbacks.approval.get();
        let text = unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy();
        callback.is_some_and(|callback| {
            callback(ClipboardApproval {
                operation,
                text: &text,
            })
        })
    }))
    .unwrap_or(false)
}

#[derive(Clone, Copy, PartialEq)]
struct NativeFrame {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale_factor: f64,
}

impl NativeFrame {
    fn new(x: f64, y: f64, width: f64, height: f64, scale_factor: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
            scale_factor,
        }
    }
}

struct NativeSurfaceState {
    frame: Option<NativeFrame>,
    visible: bool,
    requested_visible: bool,
}

impl Default for NativeSurfaceState {
    fn default() -> Self {
        Self {
            frame: None,
            visible: false,
            requested_visible: true,
        }
    }
}

pub(crate) struct NativeSnapshot {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bgra: Vec<u8>,
}

impl NativeSnapshot {
    unsafe fn copy_from_raw(
        pixels: *const u8,
        width: u32,
        height: u32,
        length: usize,
        bottom_up: bool,
    ) -> Result<Self, String> {
        let row_length = usize::try_from(width)
            .ok()
            .filter(|width| *width > 0)
            .and_then(|width| width.checked_mul(4));
        let expected = row_length.and_then(|row| {
            usize::try_from(height)
                .ok()
                .filter(|height| *height > 0)
                .and_then(|height| row.checked_mul(height))
        });
        let (Some(pixels), Some(row_length), Some(expected)) =
            (NonNull::new(pixels.cast_mut()), row_length, expected)
        else {
            return Err("native terminal snapshot has invalid dimensions".to_owned());
        };
        if expected != length {
            return Err("native terminal snapshot has invalid dimensions".to_owned());
        }

        // SAFETY: The caller guarantees that `pixels` references `length` readable bytes.
        let mut bgra = unsafe { std::slice::from_raw_parts(pixels.as_ptr(), length) }.to_vec();
        if bottom_up {
            flip_bgra_rows(&mut bgra, row_length);
        }
        Ok(Self {
            width,
            height,
            bgra,
        })
    }
}

fn flip_bgra_rows(pixels: &mut [u8], row_length: usize) {
    let rows = pixels.len() / row_length;
    for row in 0..rows / 2 {
        let opposite = rows - row - 1;
        let (before, after) = pixels.split_at_mut(opposite * row_length);
        before[row * row_length..(row + 1) * row_length].swap_with_slice(&mut after[..row_length]);
    }
}

impl NativeSurfaceState {
    fn frame_changed(&self, frame: NativeFrame) -> bool {
        self.frame != Some(frame)
    }

    fn commit_frame(&mut self, frame: NativeFrame) {
        self.frame = Some(frame);
    }

    fn update_visibility(&mut self, visible: bool) -> bool {
        self.requested_visible = visible;
        let visible = visible && self.frame.is_some();
        if self.visible == visible {
            return false;
        }
        self.visible = visible;
        true
    }
}

#[cfg(target_os = "macos")]
use std::{
    ffi::{c_char, c_int},
    marker::PhantomData,
    rc::Rc,
};

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    #[repr(C)]
    struct RawSurface {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        fn gpui_ghostty_surface_new(
            parent_view: *mut c_void,
            working_directory: *const c_char,
            command: *const c_char,
            load_user_config: bool,
            theme_config_path: *const c_char,
            quiet_login: bool,
            wakeup_userdata: *mut c_void,
            wakeup: unsafe extern "C" fn(*mut c_void),
            approve_clipboard: unsafe extern "C" fn(*mut c_void, i32, *const c_char) -> bool,
            program_status: ProgramStatusFn,
        ) -> *mut RawSurface;
        fn gpui_ghostty_surface_free(surface: *mut RawSurface);
        fn gpui_ghostty_surface_tick(surface: *mut RawSurface);
        fn gpui_ghostty_surface_is_alive(surface: *const RawSurface) -> bool;
        fn gpui_ghostty_surface_frame_count(surface: *mut RawSurface) -> u64;
        fn gpui_ghostty_surface_update_theme(
            surface: *mut RawSurface,
            load_user_config: bool,
            theme_config_path: *const c_char,
        ) -> bool;
        fn gpui_ghostty_surface_snapshot(
            surface: *mut RawSurface,
            pixels: *mut *mut u8,
            width: *mut u32,
            height: *mut u32,
            length: *mut usize,
        ) -> bool;
        fn gpui_ghostty_surface_snapshot_free(pixels: *mut u8);
        fn gpui_ghostty_surface_set_frame(
            surface: *mut RawSurface,
            x: f64,
            y: f64,
            width: f64,
            height: f64,
        );
        fn gpui_ghostty_surface_set_visible(surface: *mut RawSurface, visible: bool);
        fn gpui_ghostty_surface_set_hidden_rendering(surface: *mut RawSurface, rendered: bool);
        fn gpui_ghostty_surface_set_focus(surface: *mut RawSurface, focused: bool);
        fn gpui_ghostty_surface_key(
            surface: *mut RawSurface,
            action: c_int,
            modifiers: c_int,
            consumed_modifiers: c_int,
            keycode: u32,
            text: *const c_char,
            unshifted_codepoint: u32,
        ) -> bool;
        fn gpui_ghostty_surface_text(surface: *mut RawSurface, text: *const c_char, length: usize);
        fn gpui_ghostty_surface_mouse_position(
            surface: *mut RawSurface,
            x: f64,
            y: f64,
            modifiers: c_int,
        );
        fn gpui_ghostty_surface_mouse_button(
            surface: *mut RawSurface,
            state: c_int,
            button: c_int,
            modifiers: c_int,
        );
        fn gpui_ghostty_surface_left_release_outside(surface: *mut RawSurface, modifiers: c_int);
        fn gpui_ghostty_surface_mouse_scroll(
            surface: *mut RawSurface,
            x: f64,
            y: f64,
            modifiers: c_int,
        );
    }

    pub struct NativeSurface {
        raw: NonNull<RawSurface>,
        wakeup: NativeWakeup,
        state: NativeSurfaceState,
        _working_directory: CString,
        _command: CString,
        _main_thread: PhantomData<Rc<()>>,
    }

    impl NativeSurface {
        /// Creates a Ghostty-rendered child view attached to an AppKit `NSView`.
        ///
        /// # Safety
        /// The parent view must remain valid until this surface is dropped.
        /// Create, use, and drop it on the AppKit main thread.
        // The parameters mirror the C entry point one for one.
        #[allow(clippy::too_many_arguments)]
        pub(crate) unsafe fn new(
            _display: Option<NonNull<c_void>>,
            parent_view: NonNull<c_void>,
            _scale_factor: f64,
            working_directory: CString,
            command: CString,
            load_user_config: bool,
            theme_config_path: Option<&CStr>,
            quiet_login: bool,
        ) -> Result<Self, &'static str> {
            let wakeup = NativeWakeup::new();
            // SAFETY: The C shim validates creation failures. The parent pointer and
            // main-thread lifetime requirements are this method's documented boundary.
            let raw = unsafe {
                gpui_ghostty_surface_new(
                    parent_view.as_ptr(),
                    working_directory.as_ptr(),
                    command.as_ptr(),
                    load_user_config,
                    theme_config_path.map_or(std::ptr::null(), CStr::as_ptr),
                    quiet_login,
                    wakeup.userdata(),
                    native_wakeup,
                    native_clipboard_approval,
                    native_program_status,
                )
            };
            let raw = NonNull::new(raw).ok_or("libghostty could not create a terminal surface")?;
            Ok(Self {
                raw,
                wakeup,
                state: NativeSurfaceState::default(),
                _working_directory: working_directory,
                _command: command,
                _main_thread: PhantomData,
            })
        }

        pub fn wakeup(&self) -> NativeWakeup {
            self.wakeup.clone()
        }

        pub fn tick(&mut self) {
            // SAFETY: `raw` is owned by this value and calls stay on the main thread.
            unsafe { gpui_ghostty_surface_tick(self.raw.as_ptr()) }
        }

        /// Number of frames Ghostty has drawn for this surface. It advances once
        /// per rendered frame, so a caller can wait for a configuration change to
        /// reach the screen without guessing a delay.
        pub fn frame_count(&self) -> u64 {
            // SAFETY: `raw` is valid for the lifetime of the surface.
            unsafe { gpui_ghostty_surface_frame_count(self.raw.as_ptr()) }
        }

        pub fn is_alive(&self) -> bool {
            // SAFETY: `raw` remains valid for this value's lifetime.
            unsafe { gpui_ghostty_surface_is_alive(self.raw.as_ptr()) }
        }

        /// Rebuilds the running surface's configuration from the given sources.
        ///
        /// Ghostty derives everything it needs before returning, so the theme file
        /// may be removed once this call completes.
        pub(crate) fn update_theme(
            &mut self,
            load_user_config: bool,
            theme_config_path: Option<&CStr>,
        ) -> bool {
            // SAFETY: `raw` is valid, the optional path outlives the call, and the
            // shim copies the derived configuration before it returns.
            unsafe {
                gpui_ghostty_surface_update_theme(
                    self.raw.as_ptr(),
                    load_user_config,
                    theme_config_path.map_or(std::ptr::null(), CStr::as_ptr),
                )
            }
        }

        pub(crate) fn snapshot(&mut self) -> Result<NativeSnapshot, String> {
            let mut pixels = std::ptr::null_mut();
            let mut width = 0;
            let mut height = 0;
            let mut length = 0;
            // SAFETY: The shim initializes all outputs and returns a malloc-owned
            // buffer which remains valid until the matching free call below.
            let captured = unsafe {
                gpui_ghostty_surface_snapshot(
                    self.raw.as_ptr(),
                    &mut pixels,
                    &mut width,
                    &mut height,
                    &mut length,
                )
            };
            if !captured {
                return Err("capture native terminal frame".to_owned());
            }
            // SAFETY: A successful shim call returns `length` readable bytes in `pixels`.
            let result =
                unsafe { NativeSnapshot::copy_from_raw(pixels, width, height, length, false) };
            // SAFETY: `pixels` is either null or the allocation returned by the shim.
            unsafe { gpui_ghostty_surface_snapshot_free(pixels) }
            result
        }

        pub fn set_frame(&mut self, x: f64, y: f64, width: f64, height: f64, scale_factor: f64) {
            let frame = NativeFrame::new(x, y, width, height, scale_factor);
            if !self.state.frame_changed(frame) {
                return;
            }
            // SAFETY: `raw` is valid and geometry values cross the C boundary by value.
            unsafe { gpui_ghostty_surface_set_frame(self.raw.as_ptr(), x, y, width, height) }
            self.state.commit_frame(frame);
            self.set_visible(self.state.requested_visible);
        }

        pub fn set_visible(&mut self, visible: bool) {
            if self.state.update_visibility(visible) {
                // SAFETY: `raw` is valid and this is called from the AppKit main thread.
                unsafe { gpui_ghostty_surface_set_visible(self.raw.as_ptr(), self.state.visible) }
            }
        }

        pub fn set_focus(&mut self, focused: bool) {
            // SAFETY: `raw` is valid and this is called from the AppKit main thread.
            unsafe { gpui_ghostty_surface_set_focus(self.raw.as_ptr(), focused) }
        }

        /// Keeps the renderer running while the surface's view is hidden, so a
        /// caller that presents a captured frame can read a current one back.
        pub fn set_hidden_rendering(&mut self, rendered: bool) {
            // SAFETY: `raw` is valid and the value crosses the ABI by value.
            unsafe { gpui_ghostty_surface_set_hidden_rendering(self.raw.as_ptr(), rendered) }
        }

        pub fn key(
            &mut self,
            action: KeyAction,
            modifiers: Modifiers,
            consumed_modifiers: Modifiers,
            keycode: u32,
            text: Option<&CStr>,
            unshifted_codepoint: u32,
        ) -> bool {
            // SAFETY: Optional text remains valid for the duration of the call and
            // all integer values match the C shim's stable adapter ABI.
            unsafe {
                gpui_ghostty_surface_key(
                    self.raw.as_ptr(),
                    action as c_int,
                    modifiers.bits(),
                    consumed_modifiers.bits(),
                    keycode,
                    text.map_or(std::ptr::null(), CStr::as_ptr),
                    unshifted_codepoint,
                )
            }
        }

        pub fn text(&mut self, text: &CStr) {
            // SAFETY: The bytes remain valid for the duration of the call.
            unsafe {
                gpui_ghostty_surface_text(self.raw.as_ptr(), text.as_ptr(), text.to_bytes().len())
            }
        }

        pub fn mouse_position(&mut self, x: f64, y: f64, modifiers: Modifiers) {
            // SAFETY: Values cross the adapter ABI by value.
            unsafe {
                gpui_ghostty_surface_mouse_position(self.raw.as_ptr(), x, y, modifiers.bits())
            }
        }

        pub fn left_release_outside(&mut self, modifiers: Modifiers) {
            // SAFETY: The surface is live and receives the modifiers by value.
            unsafe {
                gpui_ghostty_surface_left_release_outside(self.raw.as_ptr(), modifiers.bits())
            }
        }

        pub fn mouse_button(
            &mut self,
            state: MouseState,
            button: MouseButton,
            modifiers: Modifiers,
        ) {
            // SAFETY: Values cross the adapter ABI by value.
            unsafe {
                gpui_ghostty_surface_mouse_button(
                    self.raw.as_ptr(),
                    state as c_int,
                    button as c_int,
                    modifiers.bits(),
                )
            }
        }

        pub(crate) fn take_clipboard_read(&mut self) -> Option<ClipboardRead> {
            None
        }

        pub(crate) fn complete_clipboard_read(&mut self, _request: ClipboardRead, _text: &CStr) {}

        pub fn take_clipboard_write(&mut self) -> Option<ClipboardWrite> {
            None
        }

        pub fn mouse_scroll(&mut self, x: f64, y: f64, precision: bool) {
            // Bit zero is Ghostty's high-precision scroll flag. Momentum is left
            // unset because GPUI does not expose AppKit's momentum phase directly.
            let scroll_flags = i32::from(precision);
            // SAFETY: Values cross the adapter ABI by value.
            unsafe { gpui_ghostty_surface_mouse_scroll(self.raw.as_ptr(), x, y, scroll_flags) }
        }
    }

    impl Drop for NativeSurface {
        fn drop(&mut self) {
            // SAFETY: This value uniquely owns `raw` and drops on the AppKit main thread.
            unsafe { gpui_ghostty_surface_free(self.raw.as_ptr()) }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The shim defines this constructor with these parameters in this order,
        /// including the quiet-login flag between the theme path and the wakeup
        /// data. Binding the declared type here fails the build when the two
        /// drift apart, instead of passing a mismatched argument list across the
        /// C boundary.
        #[test]
        fn surface_constructor_type_matches_the_shim() {
            let _: unsafe extern "C" fn(
                *mut c_void,
                *const c_char,
                *const c_char,
                bool,
                *const c_char,
                bool,
                *mut c_void,
                unsafe extern "C" fn(*mut c_void),
                unsafe extern "C" fn(*mut c_void, i32, *const c_char) -> bool,
                ProgramStatusFn,
            ) -> *mut RawSurface = gpui_ghostty_surface_new;
        }

        /// Waiting for a themed frame means reading the frame counter and asking
        /// this surface for a theme update. Both entry points must exist for this
        /// platform, and both report "nothing happened" without a surface.
        #[test]
        fn frame_counting_and_theme_updates_guard_a_missing_surface() {
            let null = std::ptr::null_mut();
            // SAFETY: A null surface is documented as a no-op for these calls,
            // which is what this test asserts.
            unsafe {
                assert_eq!(gpui_ghostty_surface_frame_count(null), 0);
                assert!(!gpui_ghostty_surface_update_theme(
                    null,
                    false,
                    std::ptr::null()
                ));
                gpui_ghostty_surface_set_hidden_rendering(null, true);
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use platform::NativeSurface;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
pub use linux::NativeSurface;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub struct NativeSurface;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl NativeSurface {
    /// # Safety
    /// The parent window and display must outlive the surface on their UI thread.
    pub(crate) unsafe fn new(
        _display: Option<NonNull<c_void>>,
        _parent_view: NonNull<c_void>,
        _scale_factor: f64,
        _working_directory: CString,
        _command: CString,
        _load_user_config: bool,
        _theme_config_path: Option<&CStr>,
        _quiet_login: bool,
    ) -> Result<Self, &'static str> {
        Err("libghostty native surfaces require macOS or Wayland")
    }

    pub fn wakeup(&self) -> NativeWakeup {
        NativeWakeup::new()
    }
    pub fn tick(&mut self) {}
    pub fn is_alive(&self) -> bool {
        false
    }
    pub(crate) fn update_theme(
        &mut self,
        _load_user_config: bool,
        _theme_config_path: Option<&CStr>,
    ) -> bool {
        false
    }
    pub(crate) fn snapshot(&mut self) -> Result<NativeSnapshot, String> {
        Err("native terminal snapshots require macOS or Wayland".to_owned())
    }
    pub fn set_frame(&mut self, _x: f64, _y: f64, _width: f64, _height: f64, _scale_factor: f64) {}
    pub fn set_visible(&mut self, _visible: bool) {}
    pub fn set_hidden_rendering(&mut self, _rendered: bool) {}
    pub fn frame_count(&self) -> u64 {
        0
    }
    pub fn set_focus(&mut self, _focused: bool) {}
    pub fn key(
        &mut self,
        _action: KeyAction,
        _modifiers: Modifiers,
        _consumed_modifiers: Modifiers,
        _keycode: u32,
        _text: Option<&CStr>,
        _unshifted_codepoint: u32,
    ) -> bool {
        false
    }
    pub fn text(&mut self, _text: &CStr) {}
    pub fn mouse_position(&mut self, _x: f64, _y: f64, _modifiers: Modifiers) {}
    pub fn mouse_button(
        &mut self,
        _state: MouseState,
        _button: MouseButton,
        _modifiers: Modifiers,
    ) {
    }
    pub fn mouse_scroll(&mut self, _x: f64, _y: f64, _precision: bool) {}
    pub(crate) fn take_clipboard_read(&mut self) -> Option<ClipboardRead> {
        None
    }
    pub(crate) fn complete_clipboard_read(&mut self, _request: ClipboardRead, _text: &CStr) {}
    pub fn take_clipboard_write(&mut self) -> Option<ClipboardWrite> {
        None
    }
}

pub(crate) struct ClipboardRead {
    pub selection: bool,
    #[allow(dead_code)]
    request: NonNull<c_void>,
}

pub struct ClipboardWrite {
    pub selection: bool,
    pub text: String,
}

#[derive(Clone, Copy)]
#[repr(i32)]
pub enum KeyAction {
    Release = 0,
    Press = 1,
    Repeat = 2,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Modifiers(i32);

impl Modifiers {
    pub const SHIFT: Self = Self(1 << 0);
    pub const CONTROL: Self = Self(1 << 1);
    pub const ALT: Self = Self(1 << 2);
    pub const SUPER: Self = Self(1 << 3);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    const fn bits(self) -> i32 {
        self.0
    }
}

#[derive(Clone, Copy)]
#[repr(i32)]
pub enum MouseState {
    Release = 0,
    Press = 1,
}

#[derive(Clone, Copy)]
#[repr(i32)]
pub enum MouseButton {
    Unknown = 0,
    Left = 1,
    Right = 2,
    Middle = 3,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_visibility_survives_layout_and_resize() {
        let mut state = NativeSurfaceState::default();
        assert!(!state.update_visibility(false));
        let first = NativeFrame::new(0.0, 0.0, 100.0, 100.0, 1.0);
        state.commit_frame(first);
        assert!(!state.update_visibility(state.requested_visible));
        assert!(!state.visible);
        assert!(!state.frame_changed(first));
        state.commit_frame(NativeFrame::new(10.0, 10.0, 200.0, 200.0, 2.0));
        assert!(!state.update_visibility(state.requested_visible));
        assert!(!state.visible);
        assert!(state.update_visibility(true));
        assert!(state.visible);
        assert!(state.update_visibility(false));
        assert!(!state.visible);
    }

    #[test]
    fn native_surface_is_only_revealed_after_its_first_frame() {
        let mut state = NativeSurfaceState::default();
        assert!(!state.update_visibility(true));
        assert!(!state.visible);
        state.commit_frame(NativeFrame::new(0.0, 0.0, 100.0, 100.0, 1.0));
        assert!(state.update_visibility(state.requested_visible));
        assert!(state.visible);
    }

    fn approve(wakeup: &NativeWakeup, operation: i32, text: &std::ffi::CStr) -> bool {
        // SAFETY: Both userdata and text remain live for this synchronous call.
        unsafe { native_clipboard_approval(wakeup.userdata(), operation, text.as_ptr()) }
    }

    #[test]
    fn clipboard_policy_receives_operation_and_text() {
        for (code, operation) in [
            (0, ClipboardOperation::Paste),
            (1, ClipboardOperation::Read),
            (2, ClipboardOperation::Write),
        ] {
            let wakeup = NativeWakeup::new();
            wakeup.init_clipboard_approval(Some(Arc::new(move |request| {
                request.operation == operation && request.text == "approved"
            })));
            assert!(approve(&wakeup, code, c"approved"));
            assert!(!approve(&wakeup, code, c"secret"));
            assert!(!approve(&wakeup, 99, c"approved"));
        }
    }

    #[test]
    fn missing_or_panicking_clipboard_policy_denies_access() {
        let wakeup = NativeWakeup::new();
        assert!(!approve(&wakeup, 1, c"secret"));
        wakeup.init_clipboard_approval(Some(Arc::new(|_| panic!("policy failure"))));
        assert!(!approve(&wakeup, 1, c"secret"));
    }

    fn report(wakeup: &NativeWakeup, state: &str) {
        let text = String::from("OK?");
        // SAFETY: All inputs live until the callback returns.
        unsafe {
            native_program_status(
                wakeup.userdata(),
                state.as_ptr(),
                state.len(),
                text.as_ptr(),
                text.len(),
                b"Task".as_ptr(),
                4,
            )
        };
    }

    #[test]
    fn program_status_wakes_only_its_surface_and_keeps_the_latest_record() {
        let wakeup = NativeWakeup::new();
        let other = NativeWakeup::new();
        report(&wakeup, "working");
        report(&wakeup, "blocked");
        assert_eq!(wakeup.receiver.try_recv(), Ok(()));
        assert_eq!(
            wakeup.take_program_status(true),
            Some(ProgramStatus {
                state: "blocked".into(),
                message: "OK?".into(),
                title: "Task".into(),
            })
        );
        assert!(wakeup.take_program_status(true).is_none());
        assert!(other.receiver.is_empty());
        assert!(other.take_program_status(true).is_none());
    }

    #[test]
    fn prompt_and_exit_clear_pending_or_delivered_transient_status_once() {
        for state in ["working", "blocked"] {
            for prompt in [true, false] {
                for delivered in [true, false] {
                    let wakeup = NativeWakeup::new();
                    report(&wakeup, state);
                    if delivered {
                        assert_eq!(wakeup.receiver.try_recv(), Ok(()));
                        assert_eq!(
                            wakeup.take_program_status(true).expect("report").state,
                            state
                        );
                    }
                    if prompt {
                        report(&wakeup, "prompt");
                        assert_eq!(wakeup.receiver.try_recv(), Ok(()));
                    }
                    assert_eq!(
                        wakeup.take_program_status(prompt),
                        Some(ProgramStatus {
                            state: "clear".into(),
                            message: String::new(),
                            title: String::new(),
                        })
                    );
                    report(&wakeup, "prompt");
                    assert!(wakeup.take_program_status(false).is_none());
                }
            }
        }
    }

    #[test]
    fn prompt_and_exit_preserve_the_latest_persistent_status() {
        let wakeup = NativeWakeup::new();
        for state in ["idle", "done", "error", "clear"] {
            report(&wakeup, "working");
            report(&wakeup, state);
            report(&wakeup, "prompt");
            assert_eq!(
                wakeup.take_program_status(false).expect("report").state,
                state
            );
            report(&wakeup, "prompt");
            assert!(wakeup.take_program_status(false).is_none());
        }
    }

    #[test]
    fn report_after_prompt_replaces_pending_clear() {
        let wakeup = NativeWakeup::new();
        report(&wakeup, "blocked");
        report(&wakeup, "prompt");
        report(&wakeup, "working");
        assert_eq!(
            wakeup.take_program_status(true).expect("report").state,
            "working"
        );
    }

    #[test]
    fn native_wakeup_coalesces_duplicate_signals() {
        let wakeup = NativeWakeup::new();
        wakeup.signal();
        wakeup.signal();

        assert_eq!(wakeup.receiver.try_recv(), Ok(()));
        assert_eq!(
            wakeup.receiver.try_recv(),
            Err(async_channel::TryRecvError::Empty)
        );
    }
}
