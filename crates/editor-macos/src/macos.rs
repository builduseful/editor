//! Minimal macOS host binary (`editor-gui`) binding `editor-app` to the thin ObjC adapter.
//!
//! Also supports headless snapshot rendering via CoreText for deterministic visual inspection:
//!   editor-gui --snapshot out.png --theme light|dark --size 1200x800 [--sidebar-root DIR] [FILE]

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use editor_app::{EditorApp, Env, LaunchConfig};
use editor_os::StdFileSystem;
use editor_platform::menu::{Menu, MenuItem, StandardItem};
use editor_platform::{
    ensure_frame_on_displays, AppCommand,
    CursorShape, DisplayInfo, FileSystem, FontMetrics, FontStyle,
    GlyphFormat, GlyphRasterizer, InputEvent, Key,
    LogicalRect,
    Modifiers, MouseButton, PlatformHost, RasterizedGlyph, SystemTheme,
    WindowGeometry, WindowMode, MIN_WINDOW_SIZE_PT,
    WINDOW_GEOMETRY_PREF_KEY,
};

#[repr(C)]
struct MacFontMetrics {
    ascent: f32,
    descent: f32,
    leading: f32,
    line_height: u32,
    cell_width: f32,
}

#[repr(C)]
struct MacRasterGlyph {
    width: u32,
    height: u32,
    bearing_x: i32,
    bearing_y: i32,
    advance: f32,
    is_color: u32,
    pixels: *mut u8,
    pixels_len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MacDisplayInfo {
    id: u64,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    is_primary: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MacWindowPlacement {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    mode: u32,
    display_id: u64,
    wa_x: i32,
    wa_y: i32,
    wa_w: u32,
    wa_h: u32,
    has_work_area: u32,
}

#[repr(C)]
struct MacCallbacks {
    userdata: *mut c_void,
    on_resize: extern "C" fn(*mut c_void, u32, u32, f32),
    on_key: extern "C" fn(*mut c_void, u16, u32, *const u8, usize, *const u8, usize),
    on_mouse: extern "C" fn(*mut c_void, u32, f32, f32, u8, u8, u32),
    on_scroll: extern "C" fn(*mut c_void, f32, f32, f32, f32, u32, u32),
    on_focus: extern "C" fn(*mut c_void, u32),
    on_theme: extern "C" fn(*mut c_void, u32),
    on_open_path: extern "C" fn(*mut c_void, *const c_char),
    on_fs_changed: extern "C" fn(*mut c_void, *const *const c_char, usize),
    on_drag: extern "C" fn(*mut c_void, u32, f32, f32, *const c_char),
    on_command: extern "C" fn(*mut c_void, u32),
    on_close_request: extern "C" fn(*mut c_void),
    on_build_menu: extern "C" fn(*mut c_void),
    on_will_terminate: extern "C" fn(*mut c_void),
    on_visibility: extern "C" fn(*mut c_void, u32),
    on_wake: extern "C" fn(*mut c_void),
    on_needs_render: extern "C" fn(*mut c_void, c_int, *mut u32, *mut u32, *mut f32) -> c_int,
    on_render_into: extern "C" fn(
        *mut c_void,
        *mut u32,
        u32,
        u32,
        usize,
        f32,
        c_int,
        i32,
        i32,
        i32,
        i32,
        *mut i32,
        *mut i32,
        *mut i32,
        *mut i32,
    ) -> c_int,
    on_resolve_initial_window:
        extern "C" fn(*mut c_void, *const MacDisplayInfo, usize, *mut MacWindowPlacement) -> c_int,
    on_window_geometry_changed: extern "C" fn(*mut c_void, *const MacWindowPlacement),
    on_recover_window_frame: extern "C" fn(
        *mut c_void,
        *const MacWindowPlacement,
        *const MacDisplayInfo,
        usize,
        *mut MacWindowPlacement,
    ) -> c_int,
}

extern "C" {
    fn mac_font_metrics(style: u32, size_px: f32, out: *mut MacFontMetrics);
    fn mac_rasterize_cluster(
        style: u32,
        size_px: f32,
        utf8: *const u8,
        utf8_len: usize,
        out: *mut MacRasterGlyph,
    );
    fn mac_free_glyph_pixels(ptr: *mut u8);
    fn mac_clipboard_get() -> *mut c_char;
    fn mac_clipboard_set(utf8: *const u8, len: usize);
    fn mac_free_cstr(ptr: *mut c_char);
    fn mac_pref_get(key: *const c_char) -> *mut c_char;
    fn mac_open_file_dialog(choose_dir: c_int) -> *mut c_char;
    fn mac_save_file_dialog(default_name: *const c_char) -> *mut c_char;
    fn mac_set_title(title: *const c_char);
    fn mac_set_cursor(cursor_id: u32);
    fn mac_request_redraw();
    fn mac_set_window_bg(r: u8, g: u8, b: u8);
    fn mac_close_window();
    fn mac_request_quit();
    fn mac_watch(paths: *const *const c_char, count: usize);
    fn mac_activate_app();
    fn mac_wake_main_loop();
    fn mac_schedule_wakeup(delay_ms: i64);
    fn mac_run_smoke_test(cb: MacCallbacks) -> c_int;
    fn mac_run_app(cb: MacCallbacks);
    fn mac_set_menu(items: *const MacMenuItem, count: usize);
}

// ============================================================================
// MacGlyphRasterizer (CoreText, called ONLY on atlas misses)
// ============================================================================

struct MacGlyphRasterizer;

fn style_id(s: FontStyle) -> u32 {
    match s {
        FontStyle::Mono => 0,
        FontStyle::MonoBold => 1,
        FontStyle::MonoItalic => 2,
        FontStyle::Ui => 3,
        FontStyle::UiBold => 4,
        FontStyle::UiItalic => 5,
        FontStyle::UiBoldItalic => 6,
    }
}

impl GlyphRasterizer for MacGlyphRasterizer {
    fn metrics(&mut self, style: FontStyle, size_px: f32) -> FontMetrics {
        let mut out = MacFontMetrics {
            ascent: 12.0,
            descent: 3.0,
            leading: 3.0,
            line_height: 18,
            cell_width: 8.0,
        };
        unsafe { mac_font_metrics(style_id(style), size_px, &mut out) };
        FontMetrics {
            ascent: out.ascent,
            descent: out.descent,
            leading: out.leading,
            line_height: out.line_height,
            cell_width: out.cell_width,
        }
    }

    fn rasterize(&mut self, style: FontStyle, size_px: f32, cluster: &str) -> RasterizedGlyph {
        let mut out = MacRasterGlyph {
            width: 0,
            height: 0,
            bearing_x: 0,
            bearing_y: 0,
            advance: 0.0,
            is_color: 0,
            pixels: std::ptr::null_mut(),
            pixels_len: 0,
        };
        unsafe {
            mac_rasterize_cluster(
                style_id(style),
                size_px,
                cluster.as_ptr(),
                cluster.len(),
                &mut out,
            );
        }
        let pixels = if !out.pixels.is_null() && out.pixels_len > 0 {
            let slice = unsafe { std::slice::from_raw_parts(out.pixels, out.pixels_len) };
            let vec = slice.to_vec();
            unsafe { mac_free_glyph_pixels(out.pixels) };
            vec
        } else {
            Vec::new()
        };
        RasterizedGlyph {
            width: out.width,
            height: out.height,
            bearing_x: out.bearing_x,
            bearing_y: out.bearing_y,
            advance: out.advance,
            format: if out.is_color != 0 {
                GlyphFormat::Bgra32
            } else {
                GlyphFormat::Alpha8
            },
            pixels,
        }
    }
}

// ============================================================================
// MacHost
// ============================================================================

struct MacHost;

/// Settings stored in `NSUserDefaults` by versions before the portable prefs file; read once
/// on first launch of a version that has none.
fn legacy_prefs(keys: &[&str]) -> Vec<(String, String)> {
    let read = |key: &str| {
        let k = CString::new(key).ok()?;
        let ptr = unsafe { mac_pref_get(k.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        unsafe { mac_free_cstr(ptr) };
        Some(s)
    };
    keys.iter()
        .filter_map(|k| read(k).map(|v| (k.to_string(), v)))
        .collect()
}

impl PlatformHost for MacHost {
    fn set_title(&mut self, title: &str) {
        if let Ok(cs) = CString::new(title) {
            unsafe { mac_set_title(cs.as_ptr()) };
        }
    }

    fn set_cursor(&mut self, cursor: CursorShape) {
        let id = match cursor {
            CursorShape::Arrow => 0,
            CursorShape::IBeam => 1,
            CursorShape::Pointer => 2,
            CursorShape::ResizeHorizontal => 3,
            CursorShape::ResizeVertical => 4,
            CursorShape::Grabbing => 5,
        };
        unsafe { mac_set_cursor(id) };
    }

    fn open_file_dialog(&mut self) -> Option<PathBuf> {
        let ptr = unsafe { mac_open_file_dialog(0) };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        unsafe { mac_free_cstr(ptr) };
        Some(PathBuf::from(s))
    }

    fn open_folder_dialog(&mut self) -> Option<PathBuf> {
        let ptr = unsafe { mac_open_file_dialog(1) };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        unsafe { mac_free_cstr(ptr) };
        Some(PathBuf::from(s))
    }

    fn save_file_dialog(&mut self, default_name: Option<&str>) -> Option<PathBuf> {
        let cs = default_name.and_then(|n| CString::new(n).ok());
        let ptr = unsafe {
            mac_save_file_dialog(cs.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null()))
        };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        unsafe { mac_free_cstr(ptr) };
        Some(PathBuf::from(s))
    }

    fn request_redraw(&mut self) {
        unsafe { mac_request_redraw() };
    }

    fn request_quit(&mut self) {
        unsafe { mac_request_quit() };
    }

    fn show_window(&mut self) {
        unsafe { mac_activate_app() };
    }

    fn clipboard_get(&self) -> Option<String> {
        let ptr = unsafe { mac_clipboard_get() };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        unsafe { mac_free_cstr(ptr) };
        Some(s)
    }

    fn clipboard_set(&mut self, text: &str) {
        unsafe { mac_clipboard_set(text.as_ptr(), text.len()) };
    }

    fn hide_window(&mut self) {
        // Hides the window and frees its surfaces; the app stays in the Dock.
        unsafe { mac_close_window() };
    }

    fn watch(&mut self, roots: &[PathBuf], _skip: &editor_platform::IgnoreRules) {
        // FSEvents is natively recursive and cheap, so `skip` is not needed here.
        let owned: Vec<CString> = roots
            .iter()
            .filter_map(|p| p.to_str().and_then(|s| CString::new(s).ok()))
            .collect();
        let ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        unsafe { mac_watch(ptrs.as_ptr(), ptrs.len()) };
    }
}

// ============================================================================
// Event Bridge & Keycode Decoding
// ============================================================================

struct Bridge {
    app: EditorApp,
    rasterizer: MacGlyphRasterizer,
    host: MacHost,
    last_window_bg: Option<(u8, u8, u8)>,
    /// Deadline the native one-shot timer is armed for.
    armed_wakeup: Option<u64>,
    /// Command for each native menu item tag.
    menu_commands: Vec<AppCommand>,
}

impl Bridge {
    /// Pull what the app wants after every callback: the window background and the one-shot
    /// wakeup deadline (re-armed only when it changed).
    fn after_callback(&mut self) {
        self.sync_window_bg();
        let next = self.app.next_wakeup_ms();
        if next != self.armed_wakeup {
            self.armed_wakeup = next;
            let delay = match next {
                Some(at) => at.saturating_sub(self.host.now_ms()).min(i64::MAX as u64) as i64,
                None => -1,
            };
            unsafe { mac_schedule_wakeup(delay) };
        }
    }

    fn sync_window_bg(&mut self) {
        let c = self.app.active_theme().surface;
        let rgb = (c.r, c.g, c.b);
        if self.last_window_bg != Some(rgb) {
            self.last_window_bg = Some(rgb);
            unsafe { mac_set_window_bg(c.r, c.g, c.b) };
        }
    }
}

/// Re-entrancy-safe wrapper passed as Objective-C `userdata`.
/// Prevents simultaneous `&mut Bridge` aliasing when AppKit runs nested modal loops
/// (`NSOpenPanel`, `NSSavePanel`) or synchronously dispatches `windowDidResignKey:`
/// / `applicationWillTerminate:` while another callback is already active on the stack.
struct BridgeCell {
    inner: std::cell::RefCell<Bridge>,
}

#[inline]
fn with_bridge<R>(ud: *mut c_void, default: R, f: impl FnOnce(&mut Bridge) -> R) -> R {
    if ud.is_null() {
        return default;
    }
    let bc = unsafe { &*(ud as *const BridgeCell) };
    match bc.inner.try_borrow_mut() {
        Ok(mut guard) => {
            let out = f(&mut guard);
            guard.after_callback();
            out
        }
        Err(_) => default,
    }
}

fn decode_mods(bits: u32) -> Modifiers {
    Modifiers {
        shift: bits & 1 != 0,
        ctrl: bits & 2 != 0,
        alt: bits & 4 != 0,
        meta: bits & 8 != 0,
        primary: false, // filled by the app from `Conventions`
    }
}

fn decode_key(keycode: u16, text: &str) -> Option<Key> {
    match keycode {
        36 | 76 => Some(Key::Enter),
        48 => Some(Key::Tab),
        51 => Some(Key::Backspace),
        117 => Some(Key::Delete),
        53 => Some(Key::Escape),
        123 => Some(Key::Left),
        124 => Some(Key::Right),
        126 => Some(Key::Up),
        125 => Some(Key::Down),
        115 => Some(Key::Home),
        119 => Some(Key::End),
        116 => Some(Key::PageUp),
        121 => Some(Key::PageDown),
        // Standard macOS hardware virtual keycodes for F1–F12.
        122 => Some(Key::F(1)),
        120 => Some(Key::F(2)),
        99 => Some(Key::F(3)),
        118 => Some(Key::F(4)),
        96 => Some(Key::F(5)),
        97 => Some(Key::F(6)),
        98 => Some(Key::F(7)),
        100 => Some(Key::F(8)),
        101 => Some(Key::F(9)),
        109 => Some(Key::F(10)),
        103 => Some(Key::F(11)),
        111 => Some(Key::F(12)),
        _ => {
            if let Some(ch) = text.chars().next() {
                // Normalize shifted US punctuation only when the OS reports the shifted symbol
                // for physical US keycodes, without overriding non-US layouts (Dvorak/QWERTZ/AZERTY).
                let norm = match (keycode, ch) {
                    (44, '?') => '/',
                    (42, '|') => '\\',
                    (24, '+') => '=',
                    (27, '_') => '-',
                    (33, '{') => '[',
                    (30, '}') => ']',
                    _ => ch,
                };
                Some(Key::Char(norm))
            } else {
                match keycode {
                    44 => Some(Key::Char('/')),
                    42 => Some(Key::Char('\\')),
                    24 => Some(Key::Char('=')),
                    27 => Some(Key::Char('-')),
                    33 => Some(Key::Char('[')),
                    30 => Some(Key::Char(']')),
                    _ => None,
                }
            }
        }
    }
}

// Layouts shared with `mac_adapter.m` (which asserts the same sizes): a mismatch fails the
// build on either side.
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<MacFontMetrics>() == 20);
    assert!(size_of::<MacRasterGlyph>() == 40);
    assert!(size_of::<MacDisplayInfo>() == 32);
    assert!(size_of::<MacWindowPlacement>() == 56);
    assert!(size_of::<MacCallbacks>() == 168);
    assert!(size_of::<MacMenuItem>() == 32);
};

/// One entry of the flattened menu passed to `mac_set_menu` (layout shared with ObjC).
#[repr(C)]
struct MacMenuItem {
    /// 0 begin menu, 1 command, 2 separator, 3 about, 4 hide, 5 hide others, 6 show all.
    kind: u32,
    tag: u32,
    /// Modifier bits as in `decode_mods`.
    mods: u32,
    title: *const c_char,
    key: *const c_char,
}

fn encode_mods(m: Modifiers) -> u32 {
    (m.shift as u32) | (m.ctrl as u32) << 1 | (m.alt as u32) << 2 | (m.meta as u32) << 3
}

/// AppKit key-equivalent string for `key`.
fn key_equivalent(key: Key) -> String {
    let c = match key {
        Key::Char(c) => c.to_ascii_lowercase(),
        Key::Enter => '\r',
        Key::Tab => '\t',
        Key::Backspace => '\u{8}',
        Key::Escape => '\u{1b}',
        Key::Up => '\u{F700}',
        Key::Down => '\u{F701}',
        Key::Left => '\u{F702}',
        Key::Right => '\u{F703}',
        Key::F(n) => char::from_u32(0xF704 + u32::from(n.saturating_sub(1))).unwrap_or('\0'),
        Key::Delete => '\u{F728}',
        Key::Home => '\u{F729}',
        Key::End => '\u{F72B}',
        Key::PageUp => '\u{F72C}',
        Key::PageDown => '\u{F72D}',
    };
    c.to_string()
}

/// Draw `menus` natively; returns the command for each item tag.
fn install_menu(menus: &[Menu]) -> Vec<AppCommand> {
    let cstr = |s: &str| CString::new(s.replace('\0', "")).unwrap_or_default();
    let mut strings: Vec<CString> = Vec::new();
    let mut rows: Vec<(u32, u32, u32, usize, usize)> = Vec::new();
    let mut commands = Vec::new();
    let push = |strings: &mut Vec<CString>, title: &str, key: &str| {
        strings.push(cstr(title));
        strings.push(cstr(key));
        (strings.len() - 2, strings.len() - 1)
    };
    for menu in menus {
        let (t, k) = push(&mut strings, &menu.title, "");
        rows.push((0, 0, 0, t, k));
        for item in &menu.items {
            let (kind, tag, mods, title, key) = match item {
                MenuItem::Command { title, command, shortcut } => {
                    commands.push(*command);
                    let (key, mods) = shortcut
                        .map(|(k, m)| (key_equivalent(k), encode_mods(m)))
                        .unwrap_or_default();
                    (1, commands.len() as u32 - 1, mods, title.as_str(), key)
                }
                MenuItem::Separator => (2, 0, 0, "", String::new()),
                MenuItem::Standard(StandardItem::About) => (3, 0, 0, "", String::new()),
                MenuItem::Standard(StandardItem::Hide) => (4, 0, 0, "", String::new()),
                MenuItem::Standard(StandardItem::HideOthers) => (5, 0, 0, "", String::new()),
                MenuItem::Standard(StandardItem::ShowAll) => (6, 0, 0, "", String::new()),
            };
            let (t, k) = push(&mut strings, title, &key);
            rows.push((kind, tag, mods, t, k));
        }
    }
    let items: Vec<MacMenuItem> = rows
        .iter()
        .map(|&(kind, tag, mods, t, k)| MacMenuItem {
            kind,
            tag,
            mods,
            title: strings[t].as_ptr(),
            key: strings[k].as_ptr(),
        })
        .collect();
    // `strings` outlives the call; ObjC copies everything it keeps.
    unsafe { mac_set_menu(items.as_ptr(), items.len()) };
    commands
}

extern "C" fn cb_resize(ud: *mut c_void, w: u32, h: u32, scale: f32) {
    with_bridge(ud, (), |b| {
        b.app.handle_event(
            InputEvent::Resize {
                width_px: w,
                height_px: h,
                scale,
            },
            &mut b.rasterizer,
            &mut b.host,
        );
    });
}

extern "C" fn cb_key(
    ud: *mut c_void,
    keycode: u16,
    mods: u32,
    key_ptr: *const u8,
    key_len: usize,
    text_ptr: *const u8,
    text_len: usize,
) {
    let key_str = if !key_ptr.is_null() && key_len > 0 {
        let slice = unsafe { std::slice::from_raw_parts(key_ptr, key_len) };
        std::str::from_utf8(slice).unwrap_or("")
    } else {
        ""
    };
    let text_str = if !text_ptr.is_null() && text_len > 0 {
        let slice = unsafe { std::slice::from_raw_parts(text_ptr, text_len) };
        std::str::from_utf8(slice).unwrap_or("")
    } else {
        ""
    };
    let Some(key) = decode_key(keycode, if key_str.is_empty() { text_str } else { key_str }) else {
        return;
    };
    let decoded_mods = decode_mods(mods);
    // AppKit sets `NSEvent.characters` to Private Use Area codepoints (`U+F700..=U+F8FF`) for
    // arrows/function keys and ASCII control bytes (`0x00..0x20`, `0x7F`) for `Ctrl+<letter>`.
    let text_opt = if matches!(key, Key::Char(_))
        && !text_str.is_empty()
        && !text_str.chars().any(|c| {
            matches!(c, '\u{F700}'..='\u{F8FF}')
                || (decoded_mods.ctrl && (c as u32) < 0x20)
                || c == '\x7F'
        })
    {
        Some(text_str.to_string())
    } else {
        None
    };
    with_bridge(ud, (), |b| {
        b.app.handle_event(
            InputEvent::KeyDown {
                key,
                mods: decoded_mods,
                text: text_opt,
            },
            &mut b.rasterizer,
            &mut b.host,
        );
    });
}

extern "C" fn cb_mouse(
    ud: *mut c_void,
    kind: u32,
    x: f32,
    y: f32,
    button: u8,
    clicks: u8,
    mods: u32,
) {
    let btn = match button {
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        _ => MouseButton::Left,
    };
    let ev = match kind {
        0 => InputEvent::MouseDown {
            x_px: x,
            y_px: y,
            button: btn,
            click_count: clicks,
            mods: decode_mods(mods),
        },
        1 => InputEvent::MouseMove {
            x_px: x,
            y_px: y,
            mods: decode_mods(mods),
        },
        _ => InputEvent::MouseUp {
            x_px: x,
            y_px: y,
            button: btn,
            mods: decode_mods(mods),
        },
    };
    with_bridge(ud, (), |b| {
        b.app
            .handle_event(ev, &mut b.rasterizer, &mut b.host);
    });
}

extern "C" fn cb_scroll(ud: *mut c_void, dx: f32, dy: f32, x: f32, y: f32, mods: u32, lines: u32) {
    let mods = decode_mods(mods);
    let ev = if lines != 0 {
        InputEvent::ScrollLines { dx, dy, x_px: x, y_px: y, mods }
    } else {
        InputEvent::Scroll { dx_px: dx, dy_px: dy, x_px: x, y_px: y, mods }
    };
    with_bridge(ud, (), |b| {
        b.app.handle_event(ev, &mut b.rasterizer, &mut b.host);
    });
}

extern "C" fn cb_focus(ud: *mut c_void, focused: u32) {
    with_bridge(ud, (), |b| {
        b.app.handle_event(
            InputEvent::FocusChanged(focused != 0),
            &mut b.rasterizer,
            &mut b.host,
        );
    });
}

extern "C" fn cb_theme(ud: *mut c_void, is_dark: u32) {
    let st = if is_dark != 0 {
        SystemTheme::Dark
    } else {
        SystemTheme::Light
    };
    with_bridge(ud, (), |b| {
        b.app.handle_event(
            InputEvent::SystemThemeChanged(st),
            &mut b.rasterizer,
            &mut b.host,
        );
    });
}

extern "C" fn cb_open_path(ud: *mut c_void, path_ptr: *const c_char) {
    if path_ptr.is_null() {
        return;
    }
    let p = PathBuf::from(unsafe { CStr::from_ptr(path_ptr) }.to_string_lossy().into_owned());
    with_bridge(ud, (), |b| {
        b.app.handle_event(
            InputEvent::OpenPath(p),
            &mut b.rasterizer,
            &mut b.host,
        );
    });
}

extern "C" fn cb_drag(
    ud: *mut c_void,
    phase: u32,
    x: f32,
    y: f32,
    path_ptr: *const c_char,
) {
    let ph = match phase {
        0 => editor_platform::DragPhase::Enter,
        1 => editor_platform::DragPhase::Move,
        2 => editor_platform::DragPhase::Exit,
        _ => editor_platform::DragPhase::Drop,
    };
    let path = if path_ptr.is_null() {
        None
    } else {
        Some(PathBuf::from(
            unsafe { CStr::from_ptr(path_ptr) }
                .to_string_lossy()
                .into_owned(),
        ))
    };
    with_bridge(ud, (), |b| {
        b.app.handle_event(
            InputEvent::ExternalDrag {
                phase: ph,
                x_px: x,
                y_px: y,
                path,
            },
            &mut b.rasterizer,
            &mut b.host,
        );
    });
}

extern "C" fn cb_fs_changed(ud: *mut c_void, paths_ptr: *const *const c_char, count: usize) {
    let mut paths = Vec::with_capacity(count.min(256));
    if !paths_ptr.is_null() && count > 0 {
        let slice = unsafe { std::slice::from_raw_parts(paths_ptr, count) };
        for &cp in slice {
            if !cp.is_null() {
                let s = unsafe { CStr::from_ptr(cp) }.to_string_lossy().into_owned();
                if !s.is_empty() {
                    paths.push(PathBuf::from(s));
                }
            }
        }
    }
    with_bridge(ud, (), |b| {
        b.app.handle_event(
            InputEvent::FsChanged(paths),
            &mut b.rasterizer,
            &mut b.host,
        );
    });
}

extern "C" fn cb_command(ud: *mut c_void, tag: u32) {
    with_bridge(ud, (), |b| {
        if let Some(&cmd) = b.menu_commands.get(tag as usize) {
            b.app
                .handle_event(InputEvent::Command(cmd), &mut b.rasterizer, &mut b.host);
        }
    });
}

extern "C" fn cb_close_request(ud: *mut c_void) {
    with_bridge(ud, (), |b| {
        b.app.handle_event(
            InputEvent::Command(AppCommand::CloseWindow),
            &mut b.rasterizer,
            &mut b.host,
        );
    });
}

extern "C" fn cb_build_menu(ud: *mut c_void) {
    with_bridge(ud, (), |b| {
        b.menu_commands = install_menu(&b.app.menu());
    });
}

extern "C" fn cb_will_terminate(ud: *mut c_void) {
    if ud.is_null() {
        return;
    }
    let bc = unsafe { &*(ud as *const BridgeCell) };
    if let Ok(mut b_guard) = bc.inner.try_borrow_mut() {
        let b = &mut *b_guard;
        b.app
            .handle_event(InputEvent::WillTerminate, &mut b.rasterizer, &mut b.host);
    }
}

extern "C" fn cb_visibility(ud: *mut c_void, visible: u32) {
    with_bridge(ud, (), |b| {
        b.app.handle_event(
            InputEvent::WindowVisible(visible != 0),
            &mut b.rasterizer,
            &mut b.host,
        );
    });
}

extern "C" fn cb_wake(ud: *mut c_void) {
    if ud.is_null() {
        return;
    }
    let bc = unsafe { &*(ud as *const BridgeCell) };
    let Ok(mut b_guard) = bc.inner.try_borrow_mut() else {
        // Re-entered from a nested AppKit loop (e.g. an open panel): retry shortly instead of
        // losing this wake.
        unsafe { mac_schedule_wakeup(50) };
        return;
    };
    let b = &mut *b_guard;
    // The one-shot timer (if it was the source) has fired: always re-arm after this wake.
    b.armed_wakeup = None;
    b.app
        .handle_event(InputEvent::Wake, &mut b.rasterizer, &mut b.host);
    b.after_callback();
}

extern "C" fn cb_needs_render(
    ud: *mut c_void,
    force: c_int,
    out_w: *mut u32,
    out_h: *mut u32,
    out_scale: *mut f32,
) -> c_int {
    with_bridge(ud, 0, |b| {
        if force == 0 && !b.app.is_dirty_frame() {
            return 0;
        }
        unsafe {
            *out_w = b.app.framebuffer.width;
            *out_h = b.app.framebuffer.height;
            *out_scale = b.app.framebuffer.scale;
        }
        1
    })
}

extern "C" fn cb_render_into(
    ud: *mut c_void,
    dst_pixels: *mut u32,
    w: u32,
    h: u32,
    stride_u32: usize,
    scale: f32,
    force_full: c_int,
    extra_x: i32,
    extra_y: i32,
    extra_w: i32,
    extra_h: i32,
    out_x: *mut i32,
    out_y: *mut i32,
    out_w: *mut i32,
    out_h: *mut i32,
) -> c_int {
    if dst_pixels.is_null() || w == 0 || h == 0 || w > 16384 || h > 16384 || stride_u32 < w as usize
    {
        return 0;
    }
    let Some(pixel_count) = stride_u32.checked_mul(h as usize) else {
        return 0;
    };
    if pixel_count > 16384 * 16384 {
        return 0;
    }
    with_bridge(ud, 0, |b| {
        let slice = unsafe { std::slice::from_raw_parts_mut(dst_pixels, pixel_count) };
        let surf = editor_platform::SurfaceMut {
            width: w,
            height: h,
            stride: stride_u32,
            scale,
            pixels: slice,
        };
        let extra_dirty = editor_platform::PixelRect::new(extra_x, extra_y, extra_w, extra_h);
        if let Some(painted) = b.app.render_into_with_damage(
            surf,
            &mut b.rasterizer,
            extra_dirty,
            force_full != 0,
        ) {
            unsafe {
                if !out_x.is_null() {
                    *out_x = painted.x;
                }
                if !out_y.is_null() {
                    *out_y = painted.y;
                }
                if !out_w.is_null() {
                    *out_w = painted.w;
                }
                if !out_h.is_null() {
                    *out_h = painted.h;
                }
            }
            1
        } else {
            0
        }
    })
}

fn decode_mac_displays(ptr: *const MacDisplayInfo, count: usize) -> Vec<DisplayInfo> {
    if ptr.is_null() || count == 0 {
        return Vec::new();
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, count.min(32)) };
    slice
        .iter()
        .map(|d| DisplayInfo {
            id: d.id,
            work_area: LogicalRect::new(d.x, d.y, d.width, d.height),
            is_primary: d.is_primary != 0,
        })
        .collect()
}

fn mode_to_u32(m: WindowMode) -> u32 {
    match m {
        WindowMode::Normal => 0,
        WindowMode::Maximized => 1,
        WindowMode::Fullscreen => 2,
    }
}

fn u32_to_mode(v: u32) -> WindowMode {
    match v {
        1 => WindowMode::Maximized,
        2 => WindowMode::Fullscreen,
        _ => WindowMode::Normal,
    }
}

extern "C" fn cb_resolve_initial_window(
    ud: *mut c_void,
    displays_ptr: *const MacDisplayInfo,
    display_count: usize,
    out_placement: *mut MacWindowPlacement,
) -> c_int {
    if out_placement.is_null() {
        return 0;
    }
    let displays = decode_mac_displays(displays_ptr, display_count);
    with_bridge(ud, 0, |b| {
        let resolved = b.app.initial_placement(&displays);
        unsafe {
            *out_placement = MacWindowPlacement {
                x: resolved.frame.x,
                y: resolved.frame.y,
                width: resolved.frame.width,
                height: resolved.frame.height,
                mode: mode_to_u32(resolved.mode),
                display_id: 0,
                wa_x: 0,
                wa_y: 0,
                wa_w: 0,
                wa_h: 0,
                has_work_area: 0,
            };
        }
        1
    })
}

extern "C" fn cb_window_geometry_changed(ud: *mut c_void, geom_ptr: *const MacWindowPlacement) {
    if geom_ptr.is_null() {
        return;
    }
    let raw = unsafe { *geom_ptr };
    if raw.width == 0 || raw.height == 0 {
        return;
    }
    let geom = WindowGeometry {
        frame: LogicalRect::new(raw.x, raw.y, raw.width, raw.height),
        display_id: (raw.display_id != 0).then_some(raw.display_id),
        saved_work_area: (raw.has_work_area != 0 && raw.wa_w > 0 && raw.wa_h > 0)
            .then_some(LogicalRect::new(raw.wa_x, raw.wa_y, raw.wa_w, raw.wa_h)),
        mode: u32_to_mode(raw.mode),
    };
    with_bridge(ud, (), |b| {
        b.app
            .handle_event(InputEvent::WindowGeometry(geom), &mut b.rasterizer, &mut b.host);
    });
}

extern "C" fn cb_recover_window_frame(
    _ud: *mut c_void,
    current_ptr: *const MacWindowPlacement,
    displays_ptr: *const MacDisplayInfo,
    display_count: usize,
    out_fixed: *mut MacWindowPlacement,
) -> c_int {
    if current_ptr.is_null() || out_fixed.is_null() {
        return 0;
    }
    let cur = unsafe { *current_ptr };
    let displays = decode_mac_displays(displays_ptr, display_count);
    let current_rect = LogicalRect::new(cur.x, cur.y, cur.width, cur.height);
    let Some(fixed) = ensure_frame_on_displays(current_rect, &displays, MIN_WINDOW_SIZE_PT) else {
        return 0;
    };
    unsafe {
        *out_fixed = MacWindowPlacement {
            x: fixed.x,
            y: fixed.y,
            width: fixed.width,
            height: fixed.height,
            mode: cur.mode,
            display_id: 0,
            wa_x: 0,
            wa_y: 0,
            wa_w: 0,
            wa_h: 0,
            has_work_area: 0,
        };
    }
    1
}

// ============================================================================
// Entrypoint (Live Window OR Headless CoreText PNG Snapshot)
// ============================================================================

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = LaunchConfig::parse(&args);
    if cfg.version {
        println!("{}", LaunchConfig::version_line());
        return;
    }

    let fs: Arc<dyn FileSystem> = Arc::new(StdFileSystem);

    // Headless snapshot: real CoreText + Apple Color Emoji glyphs, written to a PNG.
    if let Some(out_png) = &cfg.snapshot {
        let png = editor_app::snapshot(&cfg, &mut MacGlyphRasterizer, fs, editor_os::host_info());
        if let Err(e) = std::fs::write(out_png, png) {
            eprintln!("failed to save snapshot {}: {e}", out_png.display());
            std::process::exit(1);
        }
        return;
    }

    if cfg.smoke_test {
        let mem_fs = Arc::new(editor_platform::MemoryFileSystem::new());
        mem_fs.add_file(
            "/smoke/main.rs",
            b"fn main() {\n    let msg = \"hello macos\";\n    println!(\"{msg}\");\n}\n".to_vec(),
        );
        let mut bridge = Bridge {
            app: EditorApp::new_zero_copy(mem_fs, 1600, 1000, 2.0),
            rasterizer: MacGlyphRasterizer,
            host: MacHost,
            last_window_bg: None,
            armed_wakeup: None,
            menu_commands: Vec::new(),
        };
        bridge.app.launch_size = Some((800, 520));
        bridge.app.open_folder(Path::new("/smoke"), &mut bridge.host);
        let _ = bridge.app.open_file(Path::new("/smoke/main.rs"), &mut bridge.host);
        let bridge_cell = Box::new(BridgeCell {
            inner: std::cell::RefCell::new(bridge),
        });
        let ud = (&*bridge_cell as *const BridgeCell) as *mut c_void;
        let cbs = MacCallbacks {
            userdata: ud,
            on_resize: cb_resize,
            on_key: cb_key,
            on_mouse: cb_mouse,
            on_scroll: cb_scroll,
            on_focus: cb_focus,
            on_theme: cb_theme,
            on_open_path: cb_open_path,
            on_fs_changed: cb_fs_changed,
            on_drag: cb_drag,
            on_command: cb_command,
            on_close_request: cb_close_request,
            on_build_menu: cb_build_menu,
            on_will_terminate: cb_will_terminate,
            on_visibility: cb_visibility,
            on_wake: cb_wake,
            on_needs_render: cb_needs_render,
            on_render_into: cb_render_into,
            on_resolve_initial_window: cb_resolve_initial_window,
            on_window_geometry_changed: cb_window_geometry_changed,
            on_recover_window_frame: cb_recover_window_frame,
        };
        let rc = unsafe { mac_run_smoke_test(cbs) };
        if rc != 0 {
            std::process::exit(rc);
        }
        let saved = bridge_cell
            .inner
            .borrow()
            .app
            .pref(WINDOW_GEOMETRY_PREF_KEY)
            .map(str::to_string);
        if saved.as_deref().and_then(WindowGeometry::decode).is_none() {
            eprintln!("[gui-smoke] expected valid persisted WindowGeometry, got: {saved:?}");
            std::process::exit(1);
        }
        return;
    }

    // Serve the per-user IPC socket (`editor open` / `close` / `quit`), or hand this launch's
    // paths to the instance that already serves it and exit.
    let forward = cfg.forward_requests(fs.as_ref());
    let ipc = match editor_os::ipc::claim_or_forward(
        editor_os::ipc::default_socket_path(),
        &forward,
        Arc::new(|| unsafe { mac_wake_main_loop() }),
    ) {
        Ok(editor_os::ipc::Claim::Primary(server)) => Some(server),
        Ok(editor_os::ipc::Claim::Forwarded) => return,
        Err(e) => {
            eprintln!("editor: running without IPC ({e})");
            None
        }
    };

    // Live window (no CPU framebuffer: the app paints straight into IOSurfaces).
    let mut host = MacHost;
    let env = Env {
        fs,
        info: editor_os::host_info(),
        services: Some(editor_os::services(|| unsafe { mac_wake_main_loop() })),
        import_prefs: Some(Box::new(legacy_prefs)),
        ipc,
    };
    let app = EditorApp::launch(env, &cfg, &mut host);
    let bridge = Bridge {
        app,
        rasterizer: MacGlyphRasterizer,
        host,
        last_window_bg: None,
        armed_wakeup: None,
            menu_commands: Vec::new(),
    };

    let bridge_cell = Box::new(BridgeCell {
        inner: std::cell::RefCell::new(bridge),
    });
    let ud = (&*bridge_cell as *const BridgeCell) as *mut c_void;
    let cbs = MacCallbacks {
        userdata: ud,
        on_resize: cb_resize,
        on_key: cb_key,
        on_mouse: cb_mouse,
        on_scroll: cb_scroll,
        on_focus: cb_focus,
        on_theme: cb_theme,
        on_open_path: cb_open_path,
        on_fs_changed: cb_fs_changed,
        on_drag: cb_drag,
        on_command: cb_command,
            on_close_request: cb_close_request,
            on_build_menu: cb_build_menu,
        on_will_terminate: cb_will_terminate,
        on_visibility: cb_visibility,
        on_wake: cb_wake,
        on_needs_render: cb_needs_render,
        on_render_into: cb_render_into,
        on_resolve_initial_window: cb_resolve_initial_window,
        on_window_geometry_changed: cb_window_geometry_changed,
        on_recover_window_frame: cb_recover_window_frame,
    };

    unsafe { mac_run_app(cbs) };
}
