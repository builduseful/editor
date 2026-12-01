// macOS platform adapter: native UI toolkit glue only.
// - CoreText single-glyph rasterizer (called ONLY on atlas cache misses)
// - NSWindow + IOSurface BGRA8 presenter and raw event forwarder
// - NSPasteboard clipboard, native Open/Save panels, FSEvents

#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreServices/CoreServices.h>
#import <CoreText/CoreText.h>
#import <IOSurface/IOSurface.h>
#import <QuartzCore/QuartzCore.h>
#include <math.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

// ============================================================================
// 2. CoreText Single-Cluster Glyph Rasterizer
// ============================================================================

// FontStyle enum matches Rust: 0=Mono, 1=MonoBold, 2=MonoItalic, 3=Ui, 4=UiBold
// Returns a +1 retained CTFontRef; caller MUST CFRelease it!
static CTFontRef resolve_ct_font(uint32_t style, float size_px) CF_RETURNS_RETAINED {
    NSFont* ns_font = nil;
    CGFloat sz = (CGFloat)(size_px > 4.0f ? size_px : 12.0f);
    switch (style) {
        case 0: // Mono
            ns_font = [NSFont monospacedSystemFontOfSize:sz weight:NSFontWeightRegular];
            break;
        case 1: // MonoBold
            ns_font = [NSFont monospacedSystemFontOfSize:sz weight:NSFontWeightSemibold];
            break;
        case 2: // MonoItalic
            {
                NSFont* base = [NSFont monospacedSystemFontOfSize:sz weight:NSFontWeightRegular];
                ns_font = [[NSFontManager sharedFontManager] convertFont:base toHaveTrait:NSItalicFontMask];
                if (!ns_font) ns_font = base;
            }
            break;
        case 4: // UiBold
            ns_font = [NSFont systemFontOfSize:sz weight:NSFontWeightSemibold];
            break;
        case 5: // UiItalic
            {
                NSFont* base = [NSFont systemFontOfSize:sz weight:NSFontWeightRegular];
                ns_font = [[NSFontManager sharedFontManager] convertFont:base toHaveTrait:NSItalicFontMask];
                if (!ns_font) ns_font = base;
            }
            break;
        case 6: // UiBoldItalic
            {
                NSFont* base = [NSFont systemFontOfSize:sz weight:NSFontWeightSemibold];
                ns_font = [[NSFontManager sharedFontManager] convertFont:base toHaveTrait:NSItalicFontMask];
                if (!ns_font) ns_font = base;
            }
            break;
        case 3: // Ui
        default:
            ns_font = [NSFont systemFontOfSize:sz weight:NSFontWeightRegular];
            break;
    }
    if (!ns_font) {
        ns_font = [NSFont userFixedPitchFontOfSize:sz];
    }
    return (__bridge_retained CTFontRef)ns_font;
}

typedef struct {
    float ascent;
    float descent;
    float leading;
    uint32_t line_height;
    float cell_width;
} MacFontMetrics;

void mac_font_metrics(uint32_t style, float size_px, MacFontMetrics* out) {
    @autoreleasepool {
        CTFontRef font = resolve_ct_font(style, size_px);
        if (!font) return;
        CGFloat asc = CTFontGetAscent(font);
        CGFloat desc = CTFontGetDescent(font);
        CGFloat lead = CTFontGetLeading(font);
        if (lead < size_px * 0.16) {
            lead = ceil(size_px * 0.22);
        }
        UniChar ch = 'M';
        CGGlyph glyph = 0;
        CGSize adv = CGSizeZero;
        if (CTFontGetGlyphsForCharacters(font, &ch, &glyph, 1)) {
            CTFontGetAdvancesForGlyphs(font, kCTFontOrientationHorizontal, &glyph, &adv, 1);
        } else {
            adv.width = size_px * 0.6;
        }
        CFRelease(font);
        out->ascent = (float)asc;
        out->descent = (float)desc;
        out->leading = (float)lead;
        out->line_height = (uint32_t)ceil(asc + desc + lead);
        if (out->line_height < 8) out->line_height = 8;
        out->cell_width = (float)adv.width;
    }
}

typedef struct {
    uint32_t width;
    uint32_t height;
    int32_t bearing_x;
    int32_t bearing_y;
    float advance;
    uint32_t is_color; // 0 = Alpha8, 1 = Bgra32
    uint8_t* pixels;
    size_t pixels_len;
} MacRasterGlyph;

void mac_free_glyph_pixels(uint8_t* ptr) {
    if (ptr) free(ptr);
}

void mac_rasterize_cluster(uint32_t style, float size_px, const uint8_t* utf8, size_t utf8_len,
                           MacRasterGlyph* out) {
    if (!out) return;
    memset(out, 0, sizeof(*out));
    if (!utf8 || utf8_len == 0) return;
    @autoreleasepool {
        NSString* str = [[NSString alloc] initWithBytes:utf8
                                                 length:utf8_len
                                               encoding:NSUTF8StringEncoding];
        if (!str || str.length == 0) {
            return;
        }
        CTFontRef font = resolve_ct_font(style, size_px);
        if (!font) return;
        NSDictionary* attrs = @{
            (id)kCTFontAttributeName: (__bridge id)font,
            (id)kCTForegroundColorAttributeName: (__bridge id)[NSColor whiteColor].CGColor,
        };
        NSAttributedString* attrStr = [[NSAttributedString alloc] initWithString:str attributes:attrs];
        CTLineRef line = CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)attrStr);
        CFRelease(font);
        if (!line) return;

        CGFloat asc = 0, desc = 0, lead = 0;
        double adv = CTLineGetTypographicBounds(line, &asc, &desc, &lead);
        out->advance = (float)adv;

        // Detect whether CoreText fell back to a color emoji font.
        BOOL is_color = NO;
        CFArrayRef runs = CTLineGetGlyphRuns(line);
        CFIndex run_count = CFArrayGetCount(runs);
        for (CFIndex i = 0; i < run_count; i++) {
            CTRunRef run = (CTRunRef)CFArrayGetValueAtIndex(runs, i);
            CFDictionaryRef run_attrs = CTRunGetAttributes(run);
            CTFontRef run_font = (CTFontRef)CFDictionaryGetValue(run_attrs, kCTFontAttributeName);
            if (run_font) {
                CTFontSymbolicTraits traits = CTFontGetSymbolicTraits(run_font);
                if (traits & kCTFontTraitColorGlyphs) {
                    is_color = YES;
                    break;
                }
            }
        }

        CGRect bounds = CTLineGetBoundsWithOptions(line, kCTLineBoundsUseGlyphPathBounds);
        if (CGRectIsEmpty(bounds) || bounds.size.width <= 0.0 || bounds.size.height <= 0.0) {
            // Color emoji sometimes reports empty path bounds; use typographic bounds instead.
            if (is_color && adv > 0.0) {
                bounds = CGRectMake(0.0, -desc, adv, asc + desc);
            } else {
                CFRelease(line);
                return;
            }
        }

        int32_t pad = 1;
        int32_t min_x = (int32_t)floor(bounds.origin.x) - pad;
        int32_t min_y = (int32_t)floor(bounds.origin.y) - pad;
        int32_t max_x = (int32_t)ceil(bounds.origin.x + bounds.size.width) + pad;
        int32_t max_y = (int32_t)ceil(bounds.origin.y + bounds.size.height) + pad;

        uint32_t w = (uint32_t)(max_x > min_x ? max_x - min_x : 0);
        uint32_t h = (uint32_t)(max_y > min_y ? max_y - min_y : 0);
        if (w == 0 || h == 0 || w > 512 || h > 512) {
            CFRelease(line);
            return;
        }

        out->width = w;
        out->height = h;
        out->bearing_x = min_x;
        out->bearing_y = max_y;
        out->is_color = is_color ? 1 : 0;

        if (is_color) {
            size_t len = (size_t)w * (size_t)h * 4;
            uint8_t* buf = (uint8_t*)calloc(1, len);
            if (!buf) {
                out->width = 0;
                out->height = 0;
                CFRelease(line);
                return;
            }
            CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
            CGContextRef ctx = CGBitmapContextCreate(
                buf, w, h, 8, w * 4, cs,
                (CGBitmapInfo)kCGBitmapByteOrder32Little | (CGBitmapInfo)kCGImageAlphaPremultipliedFirst);
            CGColorSpaceRelease(cs);
            if (ctx) {
                CGContextSetAllowsAntialiasing(ctx, true);
                CGContextSetShouldAntialias(ctx, true);
                CGContextSetTextPosition(ctx, (CGFloat)(-min_x), (CGFloat)(-min_y));
                CTLineDraw(line, ctx);
                CGContextRelease(ctx);
            }
            out->pixels = buf;
            out->pixels_len = len;
        } else {
            size_t len = (size_t)w * (size_t)h;
            uint8_t* buf = (uint8_t*)calloc(1, len);
            if (!buf) {
                out->width = 0;
                out->height = 0;
                CFRelease(line);
                return;
            }
            CGColorSpaceRef cs = CGColorSpaceCreateDeviceGray();
            CGContextRef ctx = CGBitmapContextCreate(buf, w, h, 8, w, cs, (CGBitmapInfo)kCGImageAlphaNone);
            CGColorSpaceRelease(cs);
            if (ctx) {
                CGContextSetAllowsAntialiasing(ctx, true);
                CGContextSetShouldAntialias(ctx, true);
                CGContextSetAllowsFontSmoothing(ctx, true);
                CGContextSetShouldSmoothFonts(ctx, false);
                CGContextSetGrayFillColor(ctx, 1.0, 1.0);
                CGContextSetTextPosition(ctx, (CGFloat)(-min_x), (CGFloat)(-min_y));
                CTLineDraw(line, ctx);
                CGContextRelease(ctx);
            }
            out->pixels = buf;
            out->pixels_len = len;
        }

        CFRelease(line);
    }
}

// ============================================================================
// 3. Clipboard & Dialog Helpers
// ============================================================================

char* mac_clipboard_get(void) {
    @autoreleasepool {
        NSPasteboard* pb = [NSPasteboard generalPasteboard];
        NSString* s = [pb stringForType:NSPasteboardTypeString];
        if (!s) return NULL;
        const char* utf8 = [s UTF8String];
        return utf8 ? strdup(utf8) : NULL;
    }
}

void mac_clipboard_set(const uint8_t* utf8, size_t len) {
    if (!utf8 && len > 0) return;
    @autoreleasepool {
        NSString* s = len == 0
            ? @""
            : [[NSString alloc] initWithBytes:utf8 length:len encoding:NSUTF8StringEncoding];
        if (!s) return;
        NSPasteboard* pb = [NSPasteboard generalPasteboard];
        [pb clearContents];
        [pb setString:s forType:NSPasteboardTypeString];
    }
}

void mac_free_cstr(char* p) {
    if (p) free(p);
}

char* mac_pref_get(const char* key) {
    if (!key) return NULL;
    @autoreleasepool {
        NSString* k = [NSString stringWithUTF8String:key];
        if (!k) return NULL;
        NSString* v = [[NSUserDefaults standardUserDefaults] stringForKey:k];
        if (!v) return NULL;
        const char* utf8 = [v UTF8String];
        return utf8 ? strdup(utf8) : NULL;
    }
}

char* mac_open_file_dialog(int choose_dir) {
    @autoreleasepool {
        NSOpenPanel* panel = [NSOpenPanel openPanel];
        panel.canChooseFiles = choose_dir ? NO : YES;
        panel.canChooseDirectories = choose_dir ? YES : NO;
        panel.allowsMultipleSelection = NO;
        if ([panel runModal] == NSModalResponseOK) {
            NSURL* url = panel.URL;
            if (url && url.path) {
                const char* utf8 = [url.path UTF8String];
                if (utf8) return strdup(utf8);
            }
        }
        return NULL;
    }
}

char* mac_save_file_dialog(const char* default_name) {
    @autoreleasepool {
        NSSavePanel* panel = [NSSavePanel savePanel];
        if (default_name && default_name[0]) {
            NSString* defName = [NSString stringWithUTF8String:default_name];
            if (defName) panel.nameFieldStringValue = defName;
        }
        if ([panel runModal] == NSModalResponseOK) {
            NSURL* url = panel.URL;
            if (url && url.path) {
                const char* utf8 = [url.path UTF8String];
                if (utf8) return strdup(utf8);
            }
        }
        return NULL;
    }
}

// Returns 0=Save, 1=Discard, 2=Cancel
// Open a validated http(s):// URL in the user's default browser. Returns 1 on success, 0 on error.
// ============================================================================
// 4. Minimal NSWindow + CALayer BGRA8 Framebuffer Presenter
// ============================================================================

typedef struct {
    uint64_t id;
    int32_t x;
    int32_t y;
    uint32_t width;
    uint32_t height;
    uint32_t is_primary;
} MacDisplayInfo;

typedef struct {
    int32_t x;
    int32_t y;
    uint32_t width;
    uint32_t height;
    uint32_t mode; // 0 = Normal, 1 = Maximized, 2 = Fullscreen
    uint64_t display_id;
    int32_t wa_x;
    int32_t wa_y;
    uint32_t wa_w;
    uint32_t wa_h;
    uint32_t has_work_area;
} MacWindowPlacement;

typedef struct {
    void* userdata;
    void (*on_resize)(void* ud, uint32_t w, uint32_t h, float scale);
    void (*on_key)(void* ud, uint16_t keycode, uint32_t mods,
                   const uint8_t* key_utf8, size_t key_len,
                   const uint8_t* text_utf8, size_t text_len);
    void (*on_mouse)(void* ud, uint32_t kind, float x, float y, uint8_t button, uint8_t clicks, uint32_t mods);
    // `lines` = 1: deltas are whole lines (non-precise wheels); 0: backing pixels.
    void (*on_scroll)(void* ud, float dx, float dy, float x, float y, uint32_t mods,
                      uint32_t lines);
    void (*on_focus)(void* ud, uint32_t focused);
    void (*on_theme)(void* ud, uint32_t is_dark);
    void (*on_open_path)(void* ud, const char* path);
    void (*on_fs_changed)(void* ud, const char* const* paths, size_t count);
    void (*on_drag)(void* ud, uint32_t phase, float x, float y, const char* path);
    // A menu item (tag from `mac_set_menu`) was chosen with the mouse or menu navigation.
    void (*on_command)(void* ud, uint32_t tag);
    // The window's close button was pressed (Rust decides whether and how to close).
    void (*on_close_request)(void* ud);
    // Rust calls `mac_set_menu` from here.
    void (*on_build_menu)(void* ud);
    void (*on_will_terminate)(void* ud);
    // Window shown (1) or hidden / minimized / closed (0).
    void (*on_visibility)(void* ud, uint32_t visible);
    // The one-shot wakeup timer fired, or `mac_wake_main_loop` was called.
    void (*on_wake)(void* ud);
    // Zero-copy swapchain render: Rust paints directly into a free back-buffer IOSurface
    // with buffer-age damage tracking (zero duplicate CPU framebuffer, zero tearing/flicker).
    int (*on_needs_render)(void* ud, int force, uint32_t* out_w, uint32_t* out_h, float* out_scale);
    int (*on_render_into)(void* ud, uint32_t* dst_pixels, uint32_t w, uint32_t h,
                          size_t stride_u32, float scale, int force_full,
                          int32_t extra_x, int32_t extra_y, int32_t extra_w, int32_t extra_h,
                          int32_t* out_x, int32_t* out_y, int32_t* out_w, int32_t* out_h);
    // Cross-platform window geometry persistence & multi-monitor recovery (resolved in Rust).
    int (*on_resolve_initial_window)(void* ud, const MacDisplayInfo* displays, size_t count,
                                     MacWindowPlacement* out_placement);
    void (*on_window_geometry_changed)(void* ud, const MacWindowPlacement* geom);
    int (*on_recover_window_frame)(void* ud, const MacWindowPlacement* current,
                                   const MacDisplayInfo* displays, size_t count,
                                   MacWindowPlacement* out_fixed);
} MacCallbacks;

static uint32_t encode_mods(NSEventModifierFlags f) {
    uint32_t m = 0;
    if (f & NSEventModifierFlagShift) m |= 1;
    if (f & NSEventModifierFlagControl) m |= 2;
    if (f & NSEventModifierFlagOption) m |= 4;
    if (f & NSEventModifierFlagCommand) m |= 8;
    return m;
}

static uint32_t detect_is_dark(NSAppearance* appearance) {
    NSAppearanceName match = [appearance bestMatchFromAppearancesWithNames:@[
        NSAppearanceNameAqua,
        NSAppearanceNameDarkAqua,
    ]];
    return [match isEqualToString:NSAppearanceNameDarkAqua] ? 1 : 0;
}

#define MAX_SWAP_SLOTS 3

typedef struct {
    IOSurfaceRef surface;
    BOOL needs_full;
    BOOL is_volatile;
    int32_t dmg_x;
    int32_t dmg_y;
    int32_t dmg_w;
    int32_t dmg_h;
} SwapSlot;

static void rect_union_into(int32_t* dx, int32_t* dy, int32_t* dw, int32_t* dh,
                            int32_t rx, int32_t ry, int32_t rw, int32_t rh) {
    if (rw <= 0 || rh <= 0) return;
    if (*dw <= 0 || *dh <= 0) {
        *dx = rx;
        *dy = ry;
        *dw = rw;
        *dh = rh;
        return;
    }
    int32_t x0 = *dx < rx ? *dx : rx;
    int32_t y0 = *dy < ry ? *dy : ry;
    int32_t r0 = *dx + *dw;
    int32_t r1 = rx + rw;
    int32_t b0 = *dy + *dh;
    int32_t b1 = ry + rh;
    int32_t x1 = r0 > r1 ? r0 : r1;
    int32_t y1 = b0 > b1 ? b0 : b1;
    *dx = x0;
    *dy = y0;
    *dw = x1 - x0;
    *dh = y1 - y0;
}

static void safe_release_surface(IOSurfaceRef surf) {
    if (!surf) return;
    // ONLY mark kIOSurfacePurgeableEmpty when WindowServer is NOT actively scanning out this
    // surface. Purging an in-use surface zeroes GPU pages mid-composite and causes resize flicker!
    // When still in use, plain CFRelease lets WindowServer finish its vsync scanout cleanly
    // before the kernel reclaims the pages automatically.
    if (!IOSurfaceIsInUse(surf)) {
        IOSurfaceSetPurgeable(surf, kIOSurfacePurgeableEmpty, NULL);
    }
    CFRelease(surf);
}

@interface EditorSurfaceView : NSView {
    SwapSlot _slots[MAX_SWAP_SLOTS];
    int _frontIdx;
    uint32_t _surfW;
    uint32_t _surfH;
    BOOL _inPresent;
}
@property (nonatomic) MacCallbacks cb;
- (void)scheduleRedraw;
- (void)presentFramebuffer;
- (void)reclaimSpareSurfaces;
- (void)releaseAllSlotsAndClearLayer;
- (void)notifyResize;
@end

@implementation EditorSurfaceView

- (instancetype)initWithFrame:(NSRect)frameRect {
    self = [super initWithFrame:frameRect];
    if (self) {
        memset(_slots, 0, sizeof(_slots));
        _frontIdx = -1;
        _surfW = 0;
        _surfH = 0;
        _inPresent = NO;
        self.wantsLayer = YES;
        self.layerContentsRedrawPolicy = NSViewLayerContentsRedrawDuringViewResize;
    }
    return self;
}

- (void)releaseAllSlotsAndClearLayer {
    [NSObject cancelPreviousPerformRequestsWithTarget:self
                                             selector:@selector(reclaimSpareSurfaces)
                                               object:nil];
    // Detach layer.contents and flush CoreAnimation BEFORE releasing surfaces so
    // an onscreen layer never references a purged IOSurface and WindowServer drops its retain.
    if (self.layer) {
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        self.layer.contents = nil;
        [CATransaction commit];
        [CATransaction flush];
    }
    for (int i = 0; i < MAX_SWAP_SLOTS; i++) {
        if (_slots[i].surface) {
            safe_release_surface(_slots[i].surface);
            _slots[i].surface = NULL;
        }
        _slots[i].needs_full = YES;
        _slots[i].is_volatile = NO;
        _slots[i].dmg_x = 0;
        _slots[i].dmg_y = 0;
        _slots[i].dmg_w = 0;
        _slots[i].dmg_h = 0;
    }
    _frontIdx = -1;
    _surfW = 0;
    _surfH = 0;
}

- (void)dealloc {
    [NSObject cancelPreviousPerformRequestsWithTarget:self];
    [self releaseAllSlotsAndClearLayer];
}

- (BOOL)isFlipped { return YES; }
- (BOOL)isOpaque { return YES; }
- (BOOL)wantsUpdateLayer { return YES; }
- (BOOL)acceptsFirstResponder { return YES; }

- (void)updateLayer {
    [self presentFramebuffer];
}

- (void)scheduleRedraw {
    [self setNeedsDisplay:YES];
}

- (void)viewDidMoveToWindow {
    [super viewDidMoveToWindow];
    self.wantsLayer = YES;
    self.layer.opaque = YES;
    [self registerForDraggedTypes:@[NSPasteboardTypeFileURL]];
    [self notifyResize];
    [self scheduleRedraw];
}

- (NSPoint)pixelPointFromDrag:(id<NSDraggingInfo>)sender {
    NSPoint pt = [self convertPoint:[sender draggingLocation] fromView:nil];
    CGFloat scale = self.window.backingScaleFactor > 0 ? self.window.backingScaleFactor : 1.0;
    return NSMakePoint(pt.x * scale, pt.y * scale);
}

- (NSString*)firstDraggedFilePath:(id<NSDraggingInfo>)sender {
    NSPasteboard* pb = [sender draggingPasteboard];
    NSArray<NSURL*>* urls = [pb readObjectsForClasses:@[[NSURL class]]
                                              options:@{NSPasteboardURLReadingFileURLsOnlyKey: @YES}];
    return urls.count > 0 ? urls.firstObject.path : nil;
}

- (NSDragOperation)draggingEntered:(id<NSDraggingInfo>)sender {
    NSString* path = [self firstDraggedFilePath:sender];
    if (path) {
        if (self.cb.on_drag) {
            NSPoint p = [self pixelPointFromDrag:sender];
            self.cb.on_drag(self.cb.userdata, 0, (float)p.x, (float)p.y, [path UTF8String]);
        }
        return NSDragOperationCopy;
    }
    return NSDragOperationNone;
}

- (NSDragOperation)draggingUpdated:(id<NSDraggingInfo>)sender {
    if (self.cb.on_drag) {
        NSPoint p = [self pixelPointFromDrag:sender];
        self.cb.on_drag(self.cb.userdata, 1, (float)p.x, (float)p.y, NULL);
    }
    return NSDragOperationCopy;
}

- (void)draggingExited:(id<NSDraggingInfo>)sender {
    (void)sender;
    if (self.cb.on_drag) {
        self.cb.on_drag(self.cb.userdata, 2, 0.0f, 0.0f, NULL);
    }
}

- (BOOL)performDragOperation:(id<NSDraggingInfo>)sender {
    NSString* path = [self firstDraggedFilePath:sender];
    if (path) {
        if (self.cb.on_drag) {
            NSPoint p = [self pixelPointFromDrag:sender];
            self.cb.on_drag(self.cb.userdata, 3, (float)p.x, (float)p.y, [path UTF8String]);
            return YES;
        } else if (self.cb.on_open_path) {
            self.cb.on_open_path(self.cb.userdata, [path UTF8String]);
            [self scheduleRedraw];
            return YES;
        }
    }
    return NO;
}

- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    for (NSTrackingArea* area in self.trackingAreas) {
        [self removeTrackingArea:area];
    }
    NSTrackingAreaOptions opts = NSTrackingMouseMoved | NSTrackingMouseEnteredAndExited |
                                 NSTrackingActiveInKeyWindow | NSTrackingInVisibleRect;
    NSTrackingArea* tracking = [[NSTrackingArea alloc] initWithRect:self.bounds
                                                            options:opts
                                                              owner:self
                                                           userInfo:nil];
    [self addTrackingArea:tracking];
}

- (void)setFrameSize:(NSSize)newSize {
    [super setFrameSize:newSize];
    [self notifyResize];
    [self scheduleRedraw];
    if (self.window && self.window.visible) {
        // Drive AppKit's updateLayer synchronously inside the live-resize CATransaction so
        // the window frame and matching IOSurface commit together atomically.
        [self displayIfNeeded];
    }
}

- (void)viewDidChangeEffectiveAppearance {
    [super viewDidChangeEffectiveAppearance];
    if (self.cb.on_theme) {
        self.cb.on_theme(self.cb.userdata, detect_is_dark(self.effectiveAppearance));
    }
    [self scheduleRedraw];
}

- (void)viewDidChangeBackingProperties {
    [super viewDidChangeBackingProperties];
    [self notifyResize];
    [self scheduleRedraw];
    if (self.window && self.window.visible) {
        [self displayIfNeeded];
    }
}

- (void)notifyResize {
    CGFloat scale = self.window.backingScaleFactor;
    if (scale < 1.0) scale = 1.0;
    uint32_t w = (uint32_t)fmax(1.0, round(self.bounds.size.width * scale));
    uint32_t h = (uint32_t)fmax(1.0, round(self.bounds.size.height * scale));
    if (self.cb.on_resize) {
        self.cb.on_resize(self.cb.userdata, w, h, (float)scale);
    }
}

- (IOSurfaceRef)createSurfaceWidth:(uint32_t)w height:(uint32_t)h {
    if (w == 0 || h == 0 || w > 16384 || h > 16384) {
        return NULL;
    }
    size_t bpr = IOSurfaceAlignProperty(kIOSurfaceBytesPerRow, (size_t)w * 4);
    size_t alloc_size = IOSurfaceAlignProperty(kIOSurfaceAllocSize, bpr * (size_t)h);
    NSDictionary* props = @{
        (id)kIOSurfaceWidth: @(w),
        (id)kIOSurfaceHeight: @(h),
        (id)kIOSurfaceBytesPerElement: @(4),
        (id)kIOSurfaceBytesPerRow: @(bpr),
        (id)kIOSurfaceAllocSize: @(alloc_size),
        (id)kIOSurfacePixelFormat: @(0x42475241u), // 'BGRA'
    };
    IOSurfaceRef surf = IOSurfaceCreate((__bridge CFDictionaryRef)props);
    if (surf) {
        IOSurfaceSetValue(surf, kIOSurfaceColorSpace, kCGColorSpaceSRGB);
    }
    return surf;
}

- (int)acquireBackSlotWidth:(uint32_t)w height:(uint32_t)h deferredOldFront:(IOSurfaceRef*)outOldFront {
    if (outOldFront) *outOldFront = NULL;
    if (_surfW != w || _surfH != h) {
        // Zero-flicker resize: retire non-front surfaces safely and keep the currently displayed
        // front surface attached until the freshly painted surface atomically replaces it.
        for (int i = 0; i < MAX_SWAP_SLOTS; i++) {
            if (_slots[i].surface) {
                if (i == _frontIdx && outOldFront) {
                    *outOldFront = _slots[i].surface;
                } else {
                    safe_release_surface(_slots[i].surface);
                }
                _slots[i].surface = NULL;
            }
            _slots[i].needs_full = YES;
            _slots[i].is_volatile = NO;
            _slots[i].dmg_x = 0;
            _slots[i].dmg_y = 0;
            _slots[i].dmg_w = 0;
            _slots[i].dmg_h = 0;
        }
        _frontIdx = -1;
        _surfW = w;
        _surfH = h;
    }

    // 1. Prefer an already-allocated non-front slot that WindowServer is NOT currently scanning out.
    for (int i = 0; i < MAX_SWAP_SLOTS; i++) {
        if (i == _frontIdx) continue;
        if (_slots[i].surface && !IOSurfaceIsInUse(_slots[i].surface)) {
            return i;
        }
    }

    // 2. Otherwise allocate the first empty slot (lazily grows 1 -> 2 -> 3 only if GPU is busy).
    for (int i = 0; i < MAX_SWAP_SLOTS; i++) {
        if (!_slots[i].surface) {
            _slots[i].surface = [self createSurfaceWidth:w height:h];
            _slots[i].needs_full = YES;
            _slots[i].is_volatile = NO;
            _slots[i].dmg_x = 0;
            _slots[i].dmg_y = 0;
            _slots[i].dmg_w = 0;
            _slots[i].dmg_h = 0;
            return _slots[i].surface ? i : -1;
        }
    }

    // 3. Fallback if all 3 slots are somehow in use: pick the oldest non-front slot (never _frontIdx).
    return (_frontIdx + 1) % MAX_SWAP_SLOTS;
}

- (void)reclaimSpareSurfaces {
    // Free any burst 3rd slot and mark the spare back-buffer volatile 200ms after activity stops.
    // macOS immediately excludes VOLATILE surfaces from Physical footprint while keeping the
    // spare surface hot for <5us non-volatile re-acquisition on the next scroll or keystroke!
    int keptSpare = 0;
    for (int i = 0; i < MAX_SWAP_SLOTS; i++) {
        if (i == _frontIdx || !_slots[i].surface) continue;
        if (IOSurfaceIsInUse(_slots[i].surface)) continue;
        if (keptSpare == 0) {
            keptSpare = 1;
            if (!_slots[i].is_volatile) {
                if (IOSurfaceSetPurgeable(_slots[i].surface, kIOSurfacePurgeableVolatile, NULL) == kIOReturnSuccess) {
                    _slots[i].is_volatile = YES;
                }
            }
        } else {
            // Release any extra burst slot beyond double-buffering.
            safe_release_surface(_slots[i].surface);
            _slots[i].surface = NULL;
            _slots[i].needs_full = YES;
            _slots[i].is_volatile = NO;
            _slots[i].dmg_x = 0;
            _slots[i].dmg_y = 0;
            _slots[i].dmg_w = 0;
            _slots[i].dmg_h = 0;
        }
    }
}

- (void)presentFramebuffer {
    if (_inPresent || !self.cb.on_needs_render || !self.cb.on_render_into) return;
    int needFreshSurface = (_frontIdx < 0 || !_slots[_frontIdx].surface) ? 1 : 0;
    uint32_t w = 0, h = 0;
    float scale = 1.0f;
    if (!self.cb.on_needs_render(self.cb.userdata, needFreshSurface, &w, &h, &scale) || w == 0 || h == 0) {
        return;
    }

    _inPresent = YES;
    IOSurfaceRef oldFront = NULL;
    int slotIdx = [self acquireBackSlotWidth:w height:h deferredOldFront:&oldFront];
    if (slotIdx < 0 || !_slots[slotIdx].surface) {
        if (oldFront) CFRelease(oldFront);
        _inPresent = NO;
        return;
    }

    SwapSlot* slot = &_slots[slotIdx];
    if (slot->is_volatile) {
        uint32_t oldState = kIOSurfacePurgeableNonVolatile;
        IOSurfaceSetPurgeable(slot->surface, kIOSurfacePurgeableNonVolatile, &oldState);
        slot->is_volatile = NO;
        if (oldState == kIOSurfacePurgeableEmpty) {
            slot->needs_full = YES;
        }
    }

    int painted = 0;
    int32_t px = 0, py = 0, pw = 0, ph = 0;
    if (IOSurfaceLock(slot->surface, 0, NULL) == kIOReturnSuccess) {
        uint32_t* dst = (uint32_t*)IOSurfaceGetBaseAddress(slot->surface);
        size_t stride_u32 = IOSurfaceGetBytesPerRow(slot->surface) / 4;
        if (dst && stride_u32 >= w) {
            painted = self.cb.on_render_into(
                self.cb.userdata, dst, w, h, stride_u32, scale,
                slot->needs_full ? 1 : 0,
                slot->dmg_x, slot->dmg_y, slot->dmg_w, slot->dmg_h,
                &px, &py, &pw, &ph);
        }
        IOSurfaceUnlock(slot->surface, 0, NULL);
    }

    if (painted) {
        slot->needs_full = NO;
        slot->dmg_x = 0;
        slot->dmg_y = 0;
        slot->dmg_w = 0;
        slot->dmg_h = 0;

        // Propagate this frame's painted damage to every other slot so buffer-age stays bit-exact!
        for (int j = 0; j < MAX_SWAP_SLOTS; j++) {
            if (j == slotIdx || !_slots[j].surface || _slots[j].needs_full) continue;
            rect_union_into(&_slots[j].dmg_x, &_slots[j].dmg_y,
                            &_slots[j].dmg_w, &_slots[j].dmg_h,
                            px, py, pw, ph);
        }

        // Atomic GPU flip onto the newly painted distinct IOSurface (NEVER set contents = nil!).
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        self.layer.opaque = YES;
        self.layer.contentsScale = scale > 0.0f ? (CGFloat)scale : 1.0;
        self.layer.contents = (__bridge id)slot->surface;
        [CATransaction commit];
        _frontIdx = slotIdx;

        // Release the old front surface safely without stalling CATransaction or purging pages
        // WindowServer is still scanning out for the outgoing frame.
        if (oldFront) {
            safe_release_surface(oldFront);
        }

        // Schedule idle reclamation 200ms after activity stops (>12 vsyncs, <530ms caret blink).
        [NSObject cancelPreviousPerformRequestsWithTarget:self
                                                 selector:@selector(reclaimSpareSurfaces)
                                                   object:nil];
        [self performSelector:@selector(reclaimSpareSurfaces) withObject:nil afterDelay:0.2];
    } else if (oldFront) {
        // Layer may still reference oldFront; drop our ref without marking Empty.
        CFRelease(oldFront);
    }
    _inPresent = NO;
}

- (NSPoint)pixelPointFromEvent:(NSEvent*)event {
    NSPoint pt = [self convertPoint:event.locationInWindow fromView:nil];
    CGFloat scale = self.window.backingScaleFactor > 0 ? self.window.backingScaleFactor : 1.0;
    return NSMakePoint(pt.x * scale, pt.y * scale);
}

- (void)keyDown:(NSEvent*)event {
    if (!self.cb.on_key) return;
    NSString* rawKey = event.charactersIgnoringModifiers;
    const char* key_utf8 = rawKey ? [rawKey UTF8String] : "";
    size_t key_len = key_utf8 ? strlen(key_utf8) : 0;

    NSString* chars = event.characters;
    const char* text_utf8 = chars ? [chars UTF8String] : "";
    size_t text_len = text_utf8 ? strlen(text_utf8) : 0;

    self.cb.on_key(self.cb.userdata, event.keyCode, encode_mods(event.modifierFlags),
                   (const uint8_t*)key_utf8, key_len,
                   (const uint8_t*)text_utf8, text_len);
}

- (void)mouseDown:(NSEvent*)event {
    [self.window makeFirstResponder:self];
    NSPoint p = [self pixelPointFromEvent:event];
    NSEventModifierFlags flags = event.modifierFlags;
    BOOL ctrlSecondary = (flags & NSEventModifierFlagControl) &&
                         !(flags & (NSEventModifierFlagCommand | NSEventModifierFlagOption |
                                    NSEventModifierFlagShift)) &&
                         event.clickCount == 1;
    uint8_t button = ctrlSecondary ? 1 : 0;
    self.cb.on_mouse(self.cb.userdata, 0, (float)p.x, (float)p.y, button,
                     (uint8_t)MIN(event.clickCount, 3), encode_mods(flags));
}

- (void)rightMouseDown:(NSEvent*)event {
    [self.window makeFirstResponder:self];
    NSPoint p = [self pixelPointFromEvent:event];
    self.cb.on_mouse(self.cb.userdata, 0, (float)p.x, (float)p.y, 1,
                     (uint8_t)MIN(event.clickCount, 3), encode_mods(event.modifierFlags));
}

- (void)mouseDragged:(NSEvent*)event {
    NSPoint p = [self pixelPointFromEvent:event];
    self.cb.on_mouse(self.cb.userdata, 1, (float)p.x, (float)p.y, 0, 1,
                     encode_mods(event.modifierFlags));
}

- (void)mouseMoved:(NSEvent*)event {
    NSPoint p = [self pixelPointFromEvent:event];
    self.cb.on_mouse(self.cb.userdata, 1, (float)p.x, (float)p.y, 0, 0,
                     encode_mods(event.modifierFlags));
}

- (void)mouseExited:(NSEvent*)event {
    // Signal pointer exit cleanly so sidebar, tab strip, and scrollbar hover states clear immediately.
    self.cb.on_mouse(self.cb.userdata, 1, -1000.0f, -1000.0f, 0, 0,
                     encode_mods(event.modifierFlags));
}

- (void)mouseUp:(NSEvent*)event {
    NSPoint p = [self pixelPointFromEvent:event];
    self.cb.on_mouse(self.cb.userdata, 2, (float)p.x, (float)p.y, 0, 1,
                     encode_mods(event.modifierFlags));
}

- (void)rightMouseUp:(NSEvent*)event {
    NSPoint p = [self pixelPointFromEvent:event];
    self.cb.on_mouse(self.cb.userdata, 2, (float)p.x, (float)p.y, 1, 1,
                     encode_mods(event.modifierFlags));
}

- (void)scrollWheel:(NSEvent*)event {
    NSPoint p = [self pixelPointFromEvent:event];
    BOOL precise = event.hasPreciseScrollingDeltas;
    CGFloat scale = self.window.backingScaleFactor > 0 ? self.window.backingScaleFactor : 1.0;
    CGFloat mult = precise ? scale : 1.0;
    float dx = (float)(-event.scrollingDeltaX * mult);
    float dy = (float)(-event.scrollingDeltaY * mult);
    self.cb.on_scroll(self.cb.userdata, dx, dy, (float)p.x, (float)p.y,
                      encode_mods(event.modifierFlags), precise ? 0 : 1);
}

@end

static NSWindow* g_window = nil;
static EditorSurfaceView* g_view = nil;
static FSEventStreamRef g_fs_stream = NULL;
static NSArray<NSString*>* g_watch_paths = nil;
static void stop_fs_watcher_stream(void) {
    if (g_fs_stream) {
        FSEventStreamStop(g_fs_stream);
        FSEventStreamInvalidate(g_fs_stream);
        FSEventStreamRelease(g_fs_stream);
        g_fs_stream = NULL;
    }
}

void mac_set_title(const char* title) {
    if (!g_window || !title) return;
    @autoreleasepool {
        NSString* t = [NSString stringWithUTF8String:title];
        if (t) g_window.title = t;
    }
}

void mac_set_cursor(uint32_t cursor_id) {
    switch (cursor_id) {
        case 1: [[NSCursor IBeamCursor] set]; break;
        case 2: [[NSCursor pointingHandCursor] set]; break;
        case 3: [[NSCursor resizeLeftRightCursor] set]; break;
        case 4: [[NSCursor resizeUpDownCursor] set]; break;
        case 5: [[NSCursor closedHandCursor] set]; break;
        default: [[NSCursor arrowCursor] set]; break;
    }
}

void mac_request_redraw(void) {
    // Non-reentrant, vsync-coalesced invalidation: CoreAnimation invokes updateLayer once per frame!
    if (g_view) {
        [g_view scheduleRedraw];
    }
}

void mac_set_window_bg(uint8_t r, uint8_t g, uint8_t b) {
    @autoreleasepool {
        NSColor* col = [NSColor colorWithSRGBRed:(CGFloat)r / 255.0
                                           green:(CGFloat)g / 255.0
                                            blue:(CGFloat)b / 255.0
                                           alpha:1.0];
        if (g_window) {
            g_window.backgroundColor = col;
        }
        if (g_view && g_view.layer) {
            [CATransaction begin];
            [CATransaction setDisableActions:YES];
            g_view.layer.backgroundColor = col.CGColor;
            [CATransaction commit];
        }
    }
}

static CGFloat primary_screen_height(void) {
    NSArray<NSScreen*>* screens = [NSScreen screens];
    if (screens.count > 0) {
        return screens[0].frame.size.height;
    }
    return 0.0;
}

static uint64_t screen_display_id(NSScreen* screen) {
    if (!screen) return 0;
    NSNumber* num = screen.deviceDescription[@"NSScreenNumber"];
    return num ? (uint64_t)num.unsignedIntValue : 0;
}

static void appkit_rect_to_logical(NSRect r, CGFloat primaryH,
                                   int32_t* ox, int32_t* oy, uint32_t* ow, uint32_t* oh) {
    *ox = (int32_t)llround(r.origin.x);
    *oy = (int32_t)llround(primaryH - (r.origin.y + r.size.height));
    *ow = (uint32_t)fmax(1.0, round(r.size.width));
    *oh = (uint32_t)fmax(1.0, round(r.size.height));
}

static NSRect logical_to_appkit_rect(int32_t x, int32_t y, uint32_t w, uint32_t h, CGFloat primaryH) {
    CGFloat originY = primaryH - ((CGFloat)y + (CGFloat)h);
    return NSMakeRect((CGFloat)x, originY, (CGFloat)w, (CGFloat)h);
}

static size_t collect_displays(MacDisplayInfo* out, size_t cap) {
    NSArray<NSScreen*>* screens = [NSScreen screens];
    if (screens.count == 0 || !out || cap == 0) return 0;
    CGFloat primaryH = screens[0].frame.size.height;
    size_t n = screens.count < cap ? screens.count : cap;
    for (size_t i = 0; i < n; i++) {
        NSScreen* s = screens[i];
        MacDisplayInfo info = {0};
        info.id = screen_display_id(s);
        appkit_rect_to_logical(s.visibleFrame, primaryH, &info.x, &info.y, &info.width, &info.height);
        info.is_primary = (i == 0) ? 1u : 0u;
        out[i] = info;
    }
    return n;
}

static BOOL window_is_fullscreen(NSWindow* win) {
    return win && ((win.styleMask & NSWindowStyleMaskFullScreen) != 0);
}

@interface EditorAppDelegate : NSObject <NSApplicationDelegate, NSWindowDelegate>
@property (nonatomic) MacCallbacks cb;
@property (nonatomic, strong) NSTimer* wakeTimer;
@property (nonatomic) NSRect lastNormalFrame;
@property (nonatomic) BOOL hasNormalFrame;
@property (nonatomic) BOOL smokeMode;
- (void)scheduleWakeup:(int64_t)delayMs;
- (void)showWindow;
- (void)persistWindowGeometryNow;
- (void)recoverWindowFrameIfOffscreen;
@end

static EditorAppDelegate* g_delegate = nil;

static void fsevents_callback(
    ConstFSEventStreamRef streamRef,
    void* clientCallBackInfo,
    size_t numEvents,
    void* eventPaths,
    const FSEventStreamEventFlags eventFlags[],
    const FSEventStreamEventId eventIds[]
) {
    (void)streamRef;
    (void)clientCallBackInfo;
    (void)eventIds;
    if (!g_delegate || !g_delegate.cb.on_fs_changed || numEvents == 0) return;

    @autoreleasepool {
        NSArray* nsPaths = (__bridge NSArray*)eventPaths;
        if (!nsPaths) return;
        size_t nsCount = (size_t)nsPaths.count;
        if (numEvents > nsCount) numEvents = nsCount;
        if (numEvents == 0) return;

        // Classification (VCS internals, build dirs, editor temps) is portable policy in Rust.
        // Overflow or kernel-dropped events become an empty list: "reconcile everything".
        const size_t cap = 256;
        const FSEventStreamEventFlags rescan = kFSEventStreamEventFlagMustScanSubDirs |
                                               kFSEventStreamEventFlagUserDropped |
                                               kFSEventStreamEventFlagKernelDropped |
                                               kFSEventStreamEventFlagRootChanged;
        BOOL reconcile = numEvents > cap;
        for (size_t i = 0; i < numEvents && !reconcile; i++) {
            if (eventFlags[i] & rescan) reconcile = YES;
        }
        if (reconcile) {
            g_delegate.cb.on_fs_changed(g_delegate.cb.userdata, NULL, 0);
            return;
        }
        const char* paths[256];
        size_t out_n = 0;
        for (size_t i = 0; i < numEvents; i++) {
            id item = nsPaths[i];
            if (![item isKindOfClass:[NSString class]]) continue;
            const char* utf8 = [(NSString*)item UTF8String];
            if (utf8 && utf8[0] != '\0') {
                paths[out_n++] = utf8;
            }
        }
        if (out_n > 0) {
            g_delegate.cb.on_fs_changed(g_delegate.cb.userdata, paths, out_n);
        }
    }
}

static void start_fs_watcher_stream(void) {
    stop_fs_watcher_stream();
    NSArray<NSString*>* paths = g_watch_paths;
    if (paths.count == 0) return;

    FSEventStreamContext ctx = {0, NULL, NULL, NULL, NULL};
    // Single kernel-coalesced (0.25s) event stream on main dispatch queue:
    // zero polling threads, zero wakeups while idle, ignores our own process's writes.
    FSEventStreamCreateFlags flags =
        kFSEventStreamCreateFlagUseCFTypes |
        kFSEventStreamCreateFlagFileEvents |
        kFSEventStreamCreateFlagIgnoreSelf;
    g_fs_stream = FSEventStreamCreate(
        NULL,
        fsevents_callback,
        &ctx,
        (__bridge CFArrayRef)paths,
        kFSEventStreamEventIdSinceNow,
        0.25,
        flags
    );
    if (g_fs_stream) {
        FSEventStreamSetDispatchQueue(g_fs_stream, dispatch_get_main_queue());
        FSEventStreamStart(g_fs_stream);
    }
}

// Replace the watched set (Rust decides what and when; empty stops watching).
void mac_watch(const char* const* paths, size_t count) {
    @autoreleasepool {
        NSMutableArray<NSString*>* next = [NSMutableArray arrayWithCapacity:count];
        for (size_t i = 0; i < count; i++) {
            NSString* p = paths[i] ? [NSString stringWithUTF8String:paths[i]] : nil;
            if (p.length > 0) [next addObject:p];
        }
        g_watch_paths = next;
        start_fs_watcher_stream();
    }
}

// Visibility changes reach Rust asynchronously: some originate inside a Rust callback
// (closing the window), which must not be re-entered.
static void notify_visibility(uint32_t visible) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_delegate && g_delegate.cb.on_visibility && g_delegate.cb.userdata) {
            g_delegate.cb.on_visibility(g_delegate.cb.userdata, visible);
        }
    });
}

void mac_close_window(void) {
    // macOS document-app convention: close/hide window while staying alive in Dock (white dot)
    // with 0.00% idle CPU, zero kernel FS wakeups, and zero retained IOSurface GPU buffers.
    // Called from inside a Rust callback, which must not be re-entered: report the final
    // geometry from the main queue, ahead of the visibility change (whose flush saves it).
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_delegate) {
            [g_delegate persistWindowGeometryNow];
        }
    });
    if (g_window) {
        [g_window orderOut:nil];
    }
    notify_visibility(0);
    if (g_view) {
        [g_view releaseAllSlotsAndClearLayer];
    }
}

void mac_request_quit(void) {
    // `terminate:` never returns and runs `applicationWillTerminate` synchronously. Requested
    // from inside a Rust callback, that would skip the final geometry and `WillTerminate`
    // (hot-exit backups, session, prefs), so terminate once the callback has returned.
    dispatch_async(dispatch_get_main_queue(), ^{
        [NSApp terminate:nil];
    });
}

void mac_activate_app(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [NSApp activateIgnoringOtherApps:YES];
        if (g_delegate) {
            [g_delegate showWindow];
        } else if (g_window) {
            [g_window makeKeyAndOrderFront:nil];
        }
    });
}

@implementation EditorAppDelegate

- (void)applicationDidFinishLaunching:(NSNotification*)note {
    (void)note;
    if (self.cb.on_build_menu) {
        self.cb.on_build_menu(self.cb.userdata);
    }

    NSWindowStyleMask style = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                              NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable;

    MacDisplayInfo displays[32];
    size_t displayCount = collect_displays(displays, 32);
    CGFloat primaryH = primary_screen_height();

    MacWindowPlacement resolved = {0};
    BOOL hasResolved = NO;
    if (self.cb.on_resolve_initial_window && self.cb.userdata) {
        hasResolved = self.cb.on_resolve_initial_window(
                          self.cb.userdata, displays, displayCount, &resolved) != 0;
    }

    NSRect outerFrame = NSMakeRect(0, 0, 1120, 740);
    NSRect contentFrame = outerFrame;
    if (hasResolved && resolved.width > 0 && resolved.height > 0 && primaryH > 0.0) {
        outerFrame = logical_to_appkit_rect(
            resolved.x, resolved.y, resolved.width, resolved.height, primaryH);
        contentFrame = [NSWindow contentRectForFrameRect:outerFrame styleMask:style];
    }

    g_window = [[NSWindow alloc] initWithContentRect:contentFrame
                                           styleMask:style
                                             backing:NSBackingStoreBuffered
                                               defer:NO];
    g_window.minSize = NSMakeSize(380, 300);
    g_window.title = @"editor";
    g_window.delegate = self;
    g_window.acceptsMouseMovedEvents = YES;
    g_window.collectionBehavior |= NSWindowCollectionBehaviorFullScreenPrimary;

    if (hasResolved && resolved.width > 0 && resolved.height > 0 && primaryH > 0.0) {
        [g_window setFrame:outerFrame display:NO];
    } else {
        [g_window center];
    }
    self.lastNormalFrame = g_window.frame;
    self.hasNormalFrame = YES;

    NSRect viewBounds = NSMakeRect(0, 0, contentFrame.size.width, contentFrame.size.height);
    g_view = [[EditorSurfaceView alloc] initWithFrame:viewBounds];
    g_view.cb = self.cb;
    g_window.contentView = g_view;

    if (self.cb.on_theme) {
        self.cb.on_theme(self.cb.userdata, detect_is_dark(g_view.effectiveAppearance));
    }

    [g_view notifyResize];
    [g_view scheduleRedraw];
    [g_view displayIfNeeded];

    if (self.smokeMode) {
        [g_window orderBack:nil];
        return;
    }

    [g_window makeKeyAndOrderFront:nil];
    [g_window makeFirstResponder:g_view];
    [NSApp activateIgnoringOtherApps:YES];

    if (hasResolved && resolved.mode == 2) {
        [g_window toggleFullScreen:nil];
    }
}

- (MacWindowPlacement)captureCurrentPlacement {
    MacWindowPlacement out = {0};
    if (!g_window) return out;
    CGFloat primaryH = primary_screen_height();
    BOOL isFS = window_is_fullscreen(g_window);
    NSRect frame = (isFS && self.hasNormalFrame) ? self.lastNormalFrame : g_window.frame;
    appkit_rect_to_logical(frame, primaryH, &out.x, &out.y, &out.width, &out.height);
    out.mode = isFS ? 2u : 0u;
    NSScreen* scr = g_window.screen ?: [NSScreen mainScreen];
    if (scr) {
        out.display_id = screen_display_id(scr);
        appkit_rect_to_logical(scr.visibleFrame, primaryH, &out.wa_x, &out.wa_y, &out.wa_w, &out.wa_h);
        out.has_work_area = 1u;
    }
    return out;
}

- (void)persistWindowGeometryNow {
    [NSObject cancelPreviousPerformRequestsWithTarget:self
                                             selector:@selector(persistWindowGeometryNow)
                                               object:nil];
    if (!g_window || !self.cb.on_window_geometry_changed || !self.cb.userdata) return;
    if (!window_is_fullscreen(g_window)) {
        self.lastNormalFrame = g_window.frame;
        self.hasNormalFrame = YES;
    }
    MacWindowPlacement geom = [self captureCurrentPlacement];
    if (geom.width > 0 && geom.height > 0) {
        self.cb.on_window_geometry_changed(self.cb.userdata, &geom);
    }
}

- (void)schedulePersistWindowGeometry {
    [NSObject cancelPreviousPerformRequestsWithTarget:self
                                             selector:@selector(persistWindowGeometryNow)
                                               object:nil];
    [self performSelector:@selector(persistWindowGeometryNow) withObject:nil afterDelay:0.25];
}

- (void)recoverWindowFrameIfOffscreen {
    if (!g_window || window_is_fullscreen(g_window)) return;
    if (!self.cb.on_recover_window_frame || !self.cb.userdata) return;
    MacDisplayInfo displays[32];
    size_t displayCount = collect_displays(displays, 32);
    CGFloat primaryH = primary_screen_height();
    if (displayCount == 0 || primaryH <= 0.0) return;
    MacWindowPlacement cur = [self captureCurrentPlacement];
    MacWindowPlacement fixed = {0};
    if (self.cb.on_recover_window_frame(self.cb.userdata, &cur, displays, displayCount, &fixed)) {
        NSRect target = logical_to_appkit_rect(fixed.x, fixed.y, fixed.width, fixed.height, primaryH);
        [g_window setFrame:target display:g_window.visible animate:NO];
        self.lastNormalFrame = g_window.frame;
        self.hasNormalFrame = YES;
        [self persistWindowGeometryNow];
    }
}

- (void)windowDidEndLiveResize:(NSNotification*)note {
    (void)note;
    [self persistWindowGeometryNow];
}

- (void)windowDidMove:(NSNotification*)note {
    (void)note;
    if (!g_window || g_window.inLiveResize || window_is_fullscreen(g_window)) return;
    self.lastNormalFrame = g_window.frame;
    self.hasNormalFrame = YES;
    [self schedulePersistWindowGeometry];
}

- (void)windowWillEnterFullScreen:(NSNotification*)note {
    (void)note;
    if (g_window && !window_is_fullscreen(g_window)) {
        self.lastNormalFrame = g_window.frame;
        self.hasNormalFrame = YES;
    }
}

- (void)windowDidEnterFullScreen:(NSNotification*)note {
    (void)note;
    [self persistWindowGeometryNow];
}

- (void)windowDidExitFullScreen:(NSNotification*)note {
    (void)note;
    if (g_window) {
        self.lastNormalFrame = g_window.frame;
        self.hasNormalFrame = YES;
    }
    [self persistWindowGeometryNow];
}

- (void)applicationDidChangeScreenParameters:(NSNotification*)note {
    (void)note;
    [self recoverWindowFrameIfOffscreen];
}

// One one-shot timer, armed by Rust to `EditorApp::next_wakeup_ms()` (negative = cancel).
// Nothing repeats: an idle, unfocused or hidden editor schedules nothing (zero idle CPU).
- (void)scheduleWakeup:(int64_t)delayMs {
    if (self.wakeTimer) {
        [self.wakeTimer invalidate];
        self.wakeTimer = nil;
    }
    if (delayMs < 0) return;
    NSTimeInterval secs = (NSTimeInterval)delayMs / 1000.0;
    self.wakeTimer = [NSTimer scheduledTimerWithTimeInterval:secs
                                                      target:self
                                                    selector:@selector(onWake:)
                                                    userInfo:nil
                                                     repeats:NO];
    self.wakeTimer.tolerance = MIN(0.05, secs * 0.1);
}

- (void)onWake:(NSTimer*)t {
    if (t && t == self.wakeTimer) {
        self.wakeTimer = nil;
    }
    if (self.cb.on_wake && self.cb.userdata) {
        self.cb.on_wake(self.cb.userdata);
    }
}

- (void)windowDidBecomeKey:(NSNotification*)note {
    (void)note;
    if (self.cb.on_focus) self.cb.on_focus(self.cb.userdata, 1);
}

- (void)windowDidResignKey:(NSNotification*)note {
    (void)note;
    [self persistWindowGeometryNow];
    if (self.cb.on_focus) self.cb.on_focus(self.cb.userdata, 0);
    if (g_view) [g_view reclaimSpareSurfaces];
}

- (void)showWindow {
    if (!g_window) return;
    if (!g_window.visible) {
        [self recoverWindowFrameIfOffscreen];
        if (self.smokeMode) {
            [g_window orderBack:nil];
        } else {
            [g_window makeKeyAndOrderFront:nil];
        }
        if (g_view) {
            if (!self.smokeMode) {
                [g_window makeFirstResponder:g_view];
            }
            [g_view notifyResize];
            [g_view scheduleRedraw];
            [g_view displayIfNeeded];
        }
        notify_visibility(1);
    } else if (!self.smokeMode) {
        [g_window makeKeyAndOrderFront:nil];
    }
}

- (BOOL)windowShouldClose:(NSWindow*)sender {
    (void)sender;
    // Route red close button through Rust's portable dirty-buffer guard & `request_close_window()`.
    if (self.cb.on_close_request) {
        self.cb.on_close_request(self.cb.userdata);
    }
    return NO;
}

- (BOOL)application:(NSApplication*)sender openFile:(NSString*)filename {
    (void)sender;
    if (self.cb.on_open_path && filename) {
        [self showWindow];
        self.cb.on_open_path(self.cb.userdata, [filename UTF8String]);
        return YES;
    }
    return NO;
}

- (void)application:(NSApplication*)sender openFiles:(NSArray<NSString*>*)filenames {
    (void)sender;
    if (filenames.count > 0 && self.cb.on_open_path) {
        [self showWindow];
        for (NSString* filename in filenames) {
            const char* utf8 = [filename UTF8String];
            if (utf8) {
                self.cb.on_open_path(self.cb.userdata, utf8);
            }
        }
        [NSApp replyToOpenOrPrint:NSApplicationDelegateReplySuccess];
        return;
    }
    [NSApp replyToOpenOrPrint:NSApplicationDelegateReplyFailure];
}

- (BOOL)applicationShouldTerminateAfterLastWindowClosed:(NSApplication*)sender {
    (void)sender;
    // Standard macOS document-app behavior: keep running in Dock (white dot) until Cmd+Q.
    return NO;
}

- (void)applicationWillTerminate:(NSNotification*)note {
    (void)note;
    [self persistWindowGeometryNow];
    stop_fs_watcher_stream();
    [self scheduleWakeup:-1];
    if (self.cb.on_will_terminate && self.cb.userdata) {
        self.cb.on_will_terminate(self.cb.userdata);
    }
    // Clear raw Rust userdata pointers so no late AppKit/dispatch callback can dereference
    // `BridgeCell` after `mac_run_app` returns and Rust drops it.
    MacCallbacks cleared = {0};
    self.cb = cleared;
    if (g_view) {
        g_view.cb = cleared;
    }
}

- (BOOL)applicationShouldHandleReopen:(NSApplication*)sender hasVisibleWindows:(BOOL)flag {
    (void)sender;
    if (!flag) {
        [self showWindow];
    }
    return YES;
}

- (void)applicationDidHide:(NSNotification*)note {
    (void)note;
    if (g_view) {
        [g_view releaseAllSlotsAndClearLayer];
    }
    notify_visibility(0);
}

- (void)applicationDidUnhide:(NSNotification*)note {
    (void)note;
    if (g_window && g_window.visible) {
        if (g_view) {
            [g_view notifyResize];
            [g_view scheduleRedraw];
            [g_view displayIfNeeded];
        }
        notify_visibility(1);
    }
}

- (void)windowDidMiniaturize:(NSNotification*)note {
    (void)note;
    if (g_view) {
        [g_view releaseAllSlotsAndClearLayer];
    }
    notify_visibility(0);
}

- (void)windowDidDeminiaturize:(NSNotification*)note {
    (void)note;
    [self recoverWindowFrameIfOffscreen];
    if (g_view) {
        [g_view notifyResize];
        [g_view scheduleRedraw];
        [g_view displayIfNeeded];
    }
    notify_visibility(1);
}

- (void)dispatchMenuCommand:(NSMenuItem*)item {
    // Triggered by its shortcut: hand the key press to the portable keymap, which resolves it
    // in context (e.g. ⌘C in a find field copies the field, not the document). Menu
    // navigation (unmodified Return) and mouse clicks run the item's command.
    NSEvent* ev = NSApp.currentEvent;
    NSEventModifierFlags chordMods =
        NSEventModifierFlagCommand | NSEventModifierFlagControl | NSEventModifierFlagOption;
    if (ev.type == NSEventTypeKeyDown && item.keyEquivalent.length > 0 &&
        (ev.modifierFlags & chordMods) != 0 && g_view) {
        [g_view keyDown:ev];
        return;
    }
    if (self.cb.on_command) {
        self.cb.on_command(self.cb.userdata, (uint32_t)item.tag);
    }
}

@end

typedef struct {
    // 0 begin menu, 1 command, 2 separator, 3 about, 4 hide, 5 hide others, 6 show all.
    uint32_t kind;
    uint32_t tag;
    // Modifier bits as in `encode_mods`.
    uint32_t mods;
    const char* title;
    // Key equivalent (UTF-8); empty for none.
    const char* key;
} MacMenuItem;

// Layouts shared with Rust (`macos.rs` asserts the same sizes): a mismatch fails the build.
_Static_assert(sizeof(MacFontMetrics) == 20, "MacFontMetrics layout");
_Static_assert(sizeof(MacRasterGlyph) == 40, "MacRasterGlyph layout");
_Static_assert(sizeof(MacDisplayInfo) == 32, "MacDisplayInfo layout");
_Static_assert(sizeof(MacWindowPlacement) == 56, "MacWindowPlacement layout");
_Static_assert(sizeof(MacCallbacks) == 168, "MacCallbacks layout");
_Static_assert(sizeof(MacMenuItem) == 32, "MacMenuItem layout");

static NSString* menu_string(const char* s) {
    NSString* out = s ? [NSString stringWithUTF8String:s] : nil;
    return out ?: @"";
}

// Replace the menu bar with Rust's model (`EditorApp::menu`).
void mac_set_menu(const MacMenuItem* items, size_t count) {
    @autoreleasepool {
        NSMenu* bar = [[NSMenu alloc] init];
        NSMenu* current = nil;
        NSString* appName = @"";
        for (size_t i = 0; i < count; i++) {
            const MacMenuItem* it = &items[i];
            NSString* title = menu_string(it->title);
            if (it->kind == 0) {
                NSMenuItem* top = [[NSMenuItem alloc] init];
                current = [[NSMenu alloc] initWithTitle:title];
                top.submenu = current;
                [bar addItem:top];
                if (bar.numberOfItems == 1) appName = title;
                continue;
            }
            if (!current) continue;
            switch (it->kind) {
                case 1: {
                    NSMenuItem* mi = [[NSMenuItem alloc] initWithTitle:title
                                                                action:@selector(dispatchMenuCommand:)
                                                         keyEquivalent:menu_string(it->key)];
                    mi.target = g_delegate;
                    mi.tag = (NSInteger)it->tag;
                    NSEventModifierFlags m = 0;
                    if (it->mods & 1) m |= NSEventModifierFlagShift;
                    if (it->mods & 2) m |= NSEventModifierFlagControl;
                    if (it->mods & 4) m |= NSEventModifierFlagOption;
                    if (it->mods & 8) m |= NSEventModifierFlagCommand;
                    mi.keyEquivalentModifierMask = m;
                    [current addItem:mi];
                    break;
                }
                case 2:
                    [current addItem:[NSMenuItem separatorItem]];
                    break;
                case 3:
                    [current addItemWithTitle:[NSString stringWithFormat:@"About %@", appName]
                                       action:@selector(orderFrontStandardAboutPanel:)
                                keyEquivalent:@""];
                    break;
                case 4:
                    [current addItemWithTitle:[NSString stringWithFormat:@"Hide %@", appName]
                                       action:@selector(hide:)
                                keyEquivalent:@"h"];
                    break;
                case 5: {
                    NSMenuItem* mi = [current addItemWithTitle:@"Hide Others"
                                                        action:@selector(hideOtherApplications:)
                                                 keyEquivalent:@"h"];
                    mi.keyEquivalentModifierMask =
                        NSEventModifierFlagCommand | NSEventModifierFlagOption;
                    break;
                }
                case 6:
                    [current addItemWithTitle:@"Show All"
                                       action:@selector(unhideAllApplications:)
                                keyEquivalent:@""];
                    break;
                default:
                    break;
            }
        }
        NSApp.mainMenu = bar;
    }
}

void mac_wake_main_loop(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_delegate) {
            [g_delegate onWake:nil];
        }
    });
}

void mac_schedule_wakeup(int64_t delay_ms) {
    if (g_delegate) {
        [g_delegate scheduleWakeup:delay_ms];
    }
}

static int verify_view_surface(EditorSurfaceView* view, const char* phase) {
    if (!view || !view.layer) {
        fprintf(stderr, "[gui-smoke] %s: missing view or backing CALayer\n", phase);
        return 0;
    }
    CALayer* layer = view.layer;
    if (!layer.isOpaque) {
        fprintf(stderr, "[gui-smoke] %s: backing layer is not opaque\n", phase);
        return 0;
    }
    if (layer.geometryFlipped != view.isFlipped) {
        fprintf(stderr, "[gui-smoke] %s: layer.geometryFlipped (%d) != view.isFlipped (%d)\n",
                phase, (int)layer.geometryFlipped, (int)view.isFlipped);
        return 0;
    }
    NSSize vb = view.bounds.size;
    CGSize lb = layer.bounds.size;
    if (vb.width < 100.0 || vb.height < 100.0 ||
        fabs(lb.width - vb.width) > 1.0 || fabs(lb.height - vb.height) > 1.0) {
        fprintf(stderr, "[gui-smoke] %s: layer bounds (%.1fx%.1f) mismatch view bounds (%.1fx%.1f)\n",
                phase, lb.width, lb.height, vb.width, vb.height);
        return 0;
    }
    if (!layer.contents) {
        fprintf(stderr, "[gui-smoke] %s: layer.contents is nil (blank window!)\n", phase);
        return 0;
    }
    CFTypeRef ref = (__bridge CFTypeRef)layer.contents;
    if (CFGetTypeID(ref) != IOSurfaceGetTypeID()) {
        fprintf(stderr, "[gui-smoke] %s: layer.contents is not an IOSurface\n", phase);
        return 0;
    }
    IOSurfaceRef surf = (IOSurfaceRef)ref;
    CGFloat scale = view.window.backingScaleFactor > 0 ? view.window.backingScaleFactor : 1.0;
    size_t expW = (size_t)fmax(1.0, round(vb.width * scale));
    size_t expH = (size_t)fmax(1.0, round(vb.height * scale));
    size_t gotW = IOSurfaceGetWidth(surf);
    size_t gotH = IOSurfaceGetHeight(surf);
    if (gotW != expW || gotH != expH) {
        fprintf(stderr, "[gui-smoke] %s: IOSurface %zux%zu != expected %zux%zu\n",
                phase, gotW, gotH, expW, expH);
        return 0;
    }
    if (IOSurfaceLock(surf, kIOSurfaceLockReadOnly, NULL) != kIOReturnSuccess) {
        fprintf(stderr, "[gui-smoke] %s: IOSurfaceLock(ReadOnly) failed\n", phase);
        return 0;
    }
    const uint32_t* px = (const uint32_t*)IOSurfaceGetBaseAddress(surf);
    size_t stride = IOSurfaceGetBytesPerRow(surf) / 4;
    uint32_t seen[8] = {0};
    int distinct = 0;
    int opaqueSamples = 0;
    if (px && stride >= gotW) {
        for (int gy = 0; gy < 24; gy++) {
            size_t y = ((size_t)gy * gotH) / 24;
            for (int gx = 0; gx < 24; gx++) {
                size_t x = ((size_t)gx * gotW) / 24;
                uint32_t v = px[y * stride + x];
                if ((v >> 24) == 0xFFu) opaqueSamples++;
                int found = 0;
                for (int k = 0; k < distinct; k++) {
                    if (seen[k] == v) { found = 1; break; }
                }
                if (!found && distinct < 8) {
                    seen[distinct++] = v;
                }
            }
        }
    }
    IOSurfaceUnlock(surf, kIOSurfaceLockReadOnly, NULL);
    if (opaqueSamples == 0 || distinct < 3) {
        fprintf(stderr, "[gui-smoke] %s: IOSurface appears blank (opaque=%d distinct=%d)\n",
                phase, opaqueSamples, distinct);
        return 0;
    }
    return 1;
}

int mac_run_smoke_test(MacCallbacks cb) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyProhibited];
        EditorAppDelegate* del = [[EditorAppDelegate alloc] init];
        del.cb = cb;
        del.smokeMode = YES;
        g_delegate = del;
        [NSApp setDelegate:del];
        [del applicationDidFinishLaunching:
                 [NSNotification notificationWithName:NSApplicationDidFinishLaunchingNotification
                                               object:NSApp]];
        [[NSRunLoop mainRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];

        int ok = 1;
        if (!verify_view_surface(g_view, "initial")) ok = 0;

        if (ok && g_window) {
            NSRect f = g_window.frame;
            f.size.width += 140.0;
            f.size.height += 90.0;
            [g_window setFrame:f display:YES];
            if (!verify_view_surface(g_view, "resize-grow")) ok = 0;
        }
        if (ok && g_window) {
            NSRect f = g_window.frame;
            f.size.width -= 180.0;
            f.size.height -= 120.0;
            [g_window setFrame:f display:YES];
            if (!verify_view_surface(g_view, "resize-shrink")) ok = 0;
        }
        if (ok && g_window) {
            [del windowDidEndLiveResize:
                     [NSNotification notificationWithName:NSWindowDidEndLiveResizeNotification
                                                   object:g_window]];
            mac_close_window();
            // Deliver the queued geometry and `WindowVisible(false)` to Rust.
            [[NSRunLoop mainRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
            if (g_view.layer.contents != nil) {
                fprintf(stderr, "[gui-smoke] hide: expected layer.contents == nil after close\n");
                ok = 0;
            }
        }
        if (ok && g_window) {
            [del showWindow];
            [[NSRunLoop mainRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
            if (!verify_view_surface(g_view, "reopen")) ok = 0;
        }

        [NSObject cancelPreviousPerformRequestsWithTarget:del];
        stop_fs_watcher_stream();
        [del scheduleWakeup:-1];
        if (g_view) {
            [g_view releaseAllSlotsAndClearLayer];
        }
        if (g_window) {
            [g_window orderOut:nil];
        }
        MacCallbacks cleared = {0};
        del.cb = cleared;
        if (g_view) g_view.cb = cleared;
        g_view = nil;
        g_window = nil;
        g_delegate = nil;
        return ok ? 0 : 1;
    }
}

void mac_run_app(MacCallbacks cb) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        EditorAppDelegate* del = [[EditorAppDelegate alloc] init];
        del.cb = cb;
        g_delegate = del;
        [NSApp setDelegate:del];
        [NSApp run];
        [NSObject cancelPreviousPerformRequestsWithTarget:del];
        stop_fs_watcher_stream();
        [del scheduleWakeup:-1];
        MacCallbacks cleared = {0};
        del.cb = cleared;
        if (g_view) {
            g_view.cb = cleared;
        }
        g_view = nil;
        g_window = nil;
        g_delegate = nil;
    }
}
