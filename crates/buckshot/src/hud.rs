//! Native macOS transparent always-on-top HUD overlay via `objc2` / `objc2-app-kit`.
//! Level 1000, click-through outside hot zones, App Nap opt-out, never steals focus.

use std::path::PathBuf;

use crate::controller::BotController;

// Palette & layout constants
pub const COL_BG: (f64, f64, f64) = (11.0 / 255.0, 11.0 / 255.0, 20.0 / 255.0); // #0B0B14
pub const COL_BORDER: (f64, f64, f64) = (37.0 / 255.0, 37.0 / 255.0, 56.0 / 255.0); // #252538
pub const COL_RED_HI: (f64, f64, f64) = (200.0 / 255.0, 48.0 / 255.0, 48.0 / 255.0); // #C83030
pub const COL_GREEN: (f64, f64, f64) = (24.0 / 255.0, 136.0 / 255.0, 74.0 / 255.0); // #18884A
pub const COL_GREEN_HI: (f64, f64, f64) = (32.0 / 255.0, 192.0 / 255.0, 96.0 / 255.0); // #20C060
pub const COL_AMBER_HI: (f64, f64, f64) = (200.0 / 255.0, 154.0 / 255.0, 40.0 / 255.0); // #C89A28
pub const COL_TEXT: (f64, f64, f64) = (184.0 / 255.0, 184.0 / 255.0, 168.0 / 255.0); // #B8B8A8
pub const COL_TEXT_DIM: (f64, f64, f64) = (72.0 / 255.0, 72.0 / 255.0, 64.0 / 255.0); // #484840
pub const COL_TEXT_HI: (f64, f64, f64) = (240.0 / 255.0, 234.0 / 255.0, 216.0 / 255.0); // #F0EAD8
pub const COL_BTN_BG: (f64, f64, f64) = (17.0 / 255.0, 17.0 / 255.0, 32.0 / 255.0); // #111120

pub const M: f64 = 28.0;
pub const TP: f64 = 16.0;
pub const TASK_LH: f64 = 46.0;
pub const TASK_W: f64 = 480.0;
pub const MAX_TASKS_H: f64 = 560.0;
pub const MAC_WINDOW_LEVEL: isize = 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Zone {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
}

impl Zone {
    pub const fn new(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
        Zone { x1, y1, x2, y2 }
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x1 && x <= self.x2 && y >= self.y1 && y <= self.y2
    }

    pub fn width(&self) -> f64 {
        self.x2 - self.x1
    }

    pub fn height(&self) -> f64 {
        self.y2 - self.y1
    }
}

#[derive(Clone, Debug, Default)]
pub struct HudLayout {
    pub screen_w: f64,
    pub ai_btn: Zone,
    pub auto_btn: Zone,
    pub stop_btn: Zone,
    pub name_btn: Zone,
    pub score_box: Zone,
    pub close_btn: Zone,
    pub tasks_area: Zone,
    pub task_heights: Vec<f64>,
    pub tasks_max_scroll: f64,
}

impl HudLayout {
    /// Compute HUD button & tasks panel rectangles for screen width `w` and
    /// measured wrapped task text heights.
    pub fn compute(w: f64, measured_heights: &[f64], scroll: &mut f64) -> Self {
        let ai_btn = Zone::new(M, M, M + 90.0, M + 46.0);
        let auto_btn = Zone::new(M + 100.0, M, M + 230.0, M + 46.0);
        let stop_btn = Zone::new(M + 240.0, M, M + 420.0, M + 46.0);
        let name_btn = Zone::new(M + 430.0, M, M + 620.0, M + 46.0);
        let score_box = Zone::new(M + 630.0, M, M + 960.0, M + 46.0);
        let close_btn = Zone::new(w - M - 46.0, M, w - M, M + 46.0);

        let task_heights: Vec<f64> = measured_heights
            .iter()
            .map(|&th| (th + 20.0).max(TASK_LH))
            .collect();
        let row_sum: f64 = if task_heights.is_empty() {
            TASK_LH
        } else {
            task_heights.iter().sum()
        };
        let content_h = TP + 28.0 + row_sum + TP;
        let tasks_h = content_h.min(MAX_TASKS_H);
        let tasks_max_scroll = (content_h - tasks_h).max(0.0);
        *scroll = scroll.clamp(0.0, tasks_max_scroll);

        let tasks_y1 = ai_btn.y2 + 12.0;
        let tasks_area = Zone::new(M, tasks_y1, M + TASK_W, tasks_y1 + tasks_h);

        HudLayout {
            screen_w: w,
            ai_btn,
            auto_btn,
            stop_btn,
            name_btn,
            score_box,
            close_btn,
            tasks_area,
            task_heights,
            tasks_max_scroll,
        }
    }

    pub fn hot_zones(&self) -> [Zone; 6] {
        [
            self.tasks_area,
            self.ai_btn,
            self.auto_btn,
            self.stop_btn,
            self.name_btn,
            self.close_btn,
        ]
    }

    pub fn is_over_hot_zone(&self, x: f64, y: f64) -> bool {
        self.hot_zones().iter().any(|z| z.contains(x, y))
    }
}

/// Launch the macOS HUD main loop (blocks until user clicks X or terminates).
pub fn run_hud(ctl: BotController, pid_file: Option<PathBuf>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        macos::run(ctl, pid_file)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (ctl, pid_file);
        Err("HUD requires macOS (AppKit via objc2-app-kit). Use `buckshot --headless` or `buckshot replay` on non-macOS hosts.".to_string())
    }
}

#[cfg(target_os = "macos")]
#[allow(unused_unsafe)]
mod macos {
    use std::cell::RefCell;
    use std::path::PathBuf;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2::{class, define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBezierPath, NSColor,
        NSEvent, NSEventModifierFlags, NSFont, NSGraphicsContext, NSMutableParagraphStyle,
        NSRunningApplication, NSScreen, NSTextAlignment, NSView, NSWindow,
        NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
    };
    use objc2_foundation::{
        ns_string, NSActivityOptions, NSDictionary, NSObjectProtocol, NSPoint, NSProcessInfo,
        NSRect, NSSize, NSString, NSTimer,
    };
    use serde_json::json;

    use super::*;
    use crate::controller::fmt_score;
    use crate::live_bridge::now_unix_secs;

    // The HUD shows only on the game's desktop: visible while the game (or the HUD itself) is the
    // frontmost app, which can only happen on the game's Space. Uses NSWorkspace only: reading
    // other apps' window lists (CGWindowList) needs screen-recording rights and pops the system
    // "Share a Window" picker on recent macOS.
    fn is_game_app(app: &NSRunningApplication) -> bool {
        let name = app.localizedName().map(|n| n.to_string()).unwrap_or_default();
        name.contains("Buckshot Roulette") || name == "CrossOver-Hosted Application"
    }

    /// The game (or the HUD itself) is the frontmost app: the game's desktop is the active one.
    fn game_or_hud_frontmost() -> bool {
        let ws = NSWorkspace::sharedWorkspace();
        let me = NSRunningApplication::currentApplication();
        ws.frontmostApplication().is_some_and(|front| *front == *me || is_game_app(&front))
    }

    fn game_running() -> bool {
        let apps = NSWorkspace::sharedWorkspace().runningApplications();
        (0..apps.count()).any(|i| is_game_app(&apps.objectAtIndex(i)))
    }

    const DRAW_OPTS: usize = 3; // NSStringDrawingUsesLineFragmentOrigin (1) | UsesFontLeading (2)
    const TASK_WRAP_W: f64 = TASK_W - TP * 2.0 - 34.0;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    fn zone_rect(z: Zone) -> NSRect {
        rect(z.x1, z.y1, z.width(), z.height())
    }

    struct Fonts {
        sm: Retained<NSFont>,
        hdr: Retained<NSFont>,
        btn: Retained<NSFont>,
        btn_sm: Retained<NSFont>,
        scroll: Retained<NSFont>,
    }

    impl Fonts {
        fn load() -> Self {
            Fonts {
                sm: load_font("CourierNewPSMT", "Courier", 17.0),
                hdr: load_font("CourierNewPS-BoldMT", "Courier-Bold", 17.0),
                btn: load_font("CourierNewPS-BoldMT", "Courier-Bold", 18.0),
                btn_sm: load_font("CourierNewPS-BoldMT", "Courier-Bold", 16.0),
                scroll: load_font("CourierNewPSMT", "Courier", 11.0),
            }
        }
    }

    fn load_font(primary: &str, fallback: &str, size: f64) -> Retained<NSFont> {
        let p = NSString::from_str(primary);
        if let Some(f) = NSFont::fontWithName_size(&p, size) {
            return f;
        }
        let fb = NSString::from_str(fallback);
        if let Some(f) = NSFont::fontWithName_size(&fb, size) {
            return f;
        }
        NSFont::systemFontOfSize(size)
    }

    fn rgb((r, g, b): (f64, f64, f64)) -> Retained<NSColor> {
        NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0)
    }

    fn make_attrs(
        font: &Retained<NSFont>,
        color: &Retained<NSColor>,
        align: NSTextAlignment,
    ) -> Retained<NSDictionary<NSString, AnyObject>> {
        let para = NSMutableParagraphStyle::new();
        para.setAlignment(align);
        let keys: &[&NSString] = &[
            ns_string!("NSFont"),
            ns_string!("NSColor"),
            ns_string!("NSParagraphStyle"),
        ];
        let vals: &[&AnyObject] = unsafe {
            &[
                &*(Retained::as_ptr(font).cast::<AnyObject>()),
                &*(Retained::as_ptr(color).cast::<AnyObject>()),
                &*(Retained::as_ptr(&para).cast::<AnyObject>()),
            ]
        };
        NSDictionary::<NSString, AnyObject>::from_slices(keys, vals)
    }

    fn measure_text_height(
        text: &str,
        font: &Retained<NSFont>,
        size: NSSize,
        align: NSTextAlignment,
    ) -> f64 {
        let ns = NSString::from_str(text);
        let col = rgb(COL_TEXT);
        let attrs = make_attrs(font, &col, align);
        let bounds: NSRect = unsafe {
            msg_send![
                &*ns,
                boundingRectWithSize: size,
                options: DRAW_OPTS,
                attributes: &*attrs,
                context: None::<&AnyObject>
            ]
        };
        bounds.size.height.ceil()
    }

    fn draw_text_in_rect(
        text: &str,
        bounds: NSRect,
        font: &Retained<NSFont>,
        color: (f64, f64, f64),
        align: NSTextAlignment,
    ) {
        let ns = NSString::from_str(text);
        let col = rgb(color);
        let attrs = make_attrs(font, &col, align);
        unsafe {
            let _: () = msg_send![
                &*ns,
                drawWithRect: bounds,
                options: DRAW_OPTS,
                attributes: &*attrs,
                context: None::<&AnyObject>
            ];
        }
    }

    fn draw_text_centered(
        text: &str,
        zone: Zone,
        font: &Retained<NSFont>,
        color: (f64, f64, f64),
    ) {
        let th = measure_text_height(
            text,
            font,
            NSSize::new(zone.width(), zone.height()),
            NSTextAlignment::Center,
        );
        let y = zone.y1 + ((zone.height() - th) * 0.5).max(0.0);
        draw_text_in_rect(
            text,
            rect(zone.x1, y, zone.width(), th + 4.0),
            font,
            color,
            NSTextAlignment::Center,
        );
    }

    fn draw_button(
        zone: Zone,
        label: &str,
        outline: (f64, f64, f64),
        fill: (f64, f64, f64),
        text_color: (f64, f64, f64),
        font: &Retained<NSFont>,
    ) {
        let bounds = zone_rect(zone);
        rgb(fill).setFill();
        NSBezierPath::fillRect(bounds);

        rgb(outline).setStroke();
        let border = NSBezierPath::bezierPathWithRect(bounds);
        border.setLineWidth(2.0);
        border.stroke();

        draw_text_centered(label, zone, font, text_color);
    }

    struct HudState {
        ctl: BotController,
        layout: HudLayout,
        fonts: Fonts,
        game_app: Option<Retained<NSRunningApplication>>,
        last_over: Option<bool>,
        last_pin_time: f64,
        placed: bool, // shown once, on the game's desktop; the window then stays on that Space
        pid_file: Option<PathBuf>,
    }

    impl HudState {
        fn recompute_layout(&mut self, w: f64) {
            let heights: Vec<f64> = self
                .ctl
                .tasks
                .iter()
                .map(|t| {
                    measure_text_height(
                        t,
                        &self.fonts.sm,
                        NSSize::new(TASK_WRAP_W, 10_000.0),
                        NSTextAlignment::Left,
                    )
                })
                .collect();
            self.layout = HudLayout::compute(w, &heights, &mut self.ctl.tasks_scroll);
        }

        fn refocus_game(&self) {
            let me = NSRunningApplication::currentApplication();
            if let Some(ref game) = self.game_app {
                if **game != *me {
                    // NSApplicationActivateIgnoringOtherApps = 1 << 1
                    unsafe {
                        let _: bool = msg_send![&**game, activateWithOptions: 2usize];
                    }
                }
            }
        }

        fn track_focus(&mut self, window: &NSWindow, over: bool) {
            if self.last_over != Some(over) {
                window.setIgnoresMouseEvents(!over);
                self.last_over = Some(over);
            }
            let ws = NSWorkspace::sharedWorkspace();
            let me = NSRunningApplication::currentApplication();
            if let Some(front) = ws.frontmostApplication() {
                if *front != *me {
                    self.game_app = Some(front);
                } else if !over {
                    self.refocus_game();
                }
            }
        }

        fn cleanup_pid(&self) {
            if let Some(ref p) = self.pid_file {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    struct HudIvars {
        state: RefCell<HudState>,
    }

    define_class!(
        #[unsafe(super = NSView)]
        #[thread_kind = MainThreadOnly]
        #[name = "BuckshotHudView"]
        #[ivars = HudIvars]
        struct HudView;

        impl HudView {
            #[unsafe(method(isFlipped))]
            fn is_flipped(&self) -> bool {
                true
            }

            #[unsafe(method(acceptsFirstMouse:))]
            fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
                true
            }

            #[unsafe(method(drawRect:))]
            fn draw_rect(&self, _dirty_rect: NSRect) {
                NSColor::clearColor().setFill();
                NSBezierPath::fillRect(self.bounds());

                let st = self.ivars().state.borrow();
                let l = &st.layout;
                let ctl = &st.ctl;
                let fonts = &st.fonts;

                // Top button row
                draw_button(l.ai_btn, "AI", COL_GREEN_HI, COL_BTN_BG, COL_GREEN_HI, &fonts.btn);

                let linked = ctl.auto.is_connected();
                let auto_col = if ctl.autoplay {
                    COL_GREEN_HI
                } else if linked {
                    COL_AMBER_HI
                } else {
                    COL_TEXT_DIM
                };
                let auto_lbl = if ctl.autoplay {
                    "AUTO ON"
                } else if linked {
                    "AUTO OFF"
                } else {
                    "AUTO --"
                };
                draw_button(
                    l.auto_btn,
                    auto_lbl,
                    auto_col,
                    if ctl.autoplay { COL_GREEN } else { COL_BTN_BG },
                    if ctl.autoplay { COL_TEXT_HI } else { auto_col },
                    &fonts.btn_sm,
                );

                let stop_col = if ctl.stop_target > 0 {
                    COL_AMBER_HI
                } else {
                    COL_TEXT_DIM
                };
                let stop_lbl = format!("STOP: {}", fmt_score(ctl.stop_target));
                draw_button(l.stop_btn, &stop_lbl, stop_col, COL_BTN_BG, stop_col, &fonts.btn_sm);

                let name_lbl = format!("NAME: {}", ctl.bot_name);
                draw_button(
                    l.name_btn,
                    &name_lbl,
                    COL_AMBER_HI,
                    COL_BTN_BG,
                    COL_AMBER_HI,
                    &fonts.btn_sm,
                );

                let eta_lbl = ctl.eta_text();
                draw_button(l.score_box, &eta_lbl, COL_TEXT, COL_BTN_BG, COL_TEXT, &fonts.btn_sm);

                draw_button(l.close_btn, "X", COL_RED_HI, COL_BTN_BG, COL_RED_HI, &fonts.btn);

                // Tasks panel
                let ta = l.tasks_area;
                let ta_rect = zone_rect(ta);
                rgb(COL_BG).setFill();
                NSBezierPath::fillRect(ta_rect);
                rgb(COL_BORDER).setStroke();
                let ta_border = NSBezierPath::bezierPathWithRect(ta_rect);
                ta_border.setLineWidth(1.0);
                ta_border.stroke();

                draw_text_in_rect(
                    "── TASKS ──",
                    rect(ta.x1, ta.y1 + TP, ta.width(), 24.0),
                    &fonts.hdr,
                    COL_TEXT_DIM,
                    NSTextAlignment::Center,
                );

                rgb(COL_BORDER).setStroke();
                NSBezierPath::setDefaultLineWidth(1.0);
                NSBezierPath::strokeLineFromPoint_toPoint(
                    NSPoint::new(ta.x1 + TP, ta.y1 + TP + 26.0),
                    NSPoint::new(ta.x2 - TP, ta.y1 + TP + 26.0),
                );

                if ctl.tasks.is_empty() {
                    let empty_zone = Zone::new(
                        ta.x1,
                        ta.y1 + TP + 28.0,
                        ta.x2,
                        ta.y1 + TP + 28.0 + TASK_LH,
                    );
                    draw_text_centered("no tasks", empty_zone, &fonts.sm, COL_TEXT_DIM);
                    return;
                }

                let vis_top = ta.y1 + TP + 32.0;
                let vis_bot = ta.y2 - TP;
                let mut curr_y = vis_top - ctl.tasks_scroll;

                NSGraphicsContext::saveGraphicsState_class();
                let clip_h = (vis_bot - vis_top).max(0.0);
                NSBezierPath::clipRect(rect(
                    ta.x1 + 1.0,
                    vis_top,
                    (ta.width() - 2.0).max(0.0),
                    clip_h,
                ));

                for (i, task) in ctl.tasks.iter().enumerate() {
                    let rh = l.task_heights.get(i).copied().unwrap_or(TASK_LH);
                    if curr_y + rh < vis_top {
                        curr_y += rh;
                        continue;
                    }
                    if curr_y > vis_bot {
                        break;
                    }
                    let pfx_y = (curr_y + rh * 0.5 - 10.0).clamp(vis_top, vis_bot);
                    draw_text_in_rect(
                        "◇",
                        rect(ta.x1 + TP + 4.0, pfx_y, 24.0, 24.0),
                        &fonts.sm,
                        COL_TEXT_DIM,
                        NSTextAlignment::Left,
                    );
                    draw_text_in_rect(
                        task,
                        rect(ta.x1 + TP + 30.0, curr_y + 8.0, TASK_WRAP_W, rh),
                        &fonts.sm,
                        COL_TEXT,
                        NSTextAlignment::Left,
                    );
                    curr_y += rh;
                }

                NSGraphicsContext::restoreGraphicsState_class();

                if l.tasks_max_scroll > 0.0 {
                    if ctl.tasks_scroll > 0.0 {
                        draw_text_in_rect(
                            "▲ scroll",
                            rect(ta.x1, ta.y1 + TP + 28.0, ta.width(), 16.0),
                            &fonts.scroll,
                            COL_TEXT_DIM,
                            NSTextAlignment::Center,
                        );
                    }
                    if ctl.tasks_scroll < l.tasks_max_scroll {
                        draw_text_in_rect(
                            "▼ scroll",
                            rect(ta.x1, ta.y2 - 18.0, ta.width(), 16.0),
                            &fonts.scroll,
                            COL_TEXT_DIM,
                            NSTextAlignment::Center,
                        );
                    }
                }
            }

            #[unsafe(method(mouseDown:))]
            fn mouse_down(&self, event: &NSEvent) {
                let btn = if event.modifierFlags().contains(NSEventModifierFlags::Control) {
                    3
                } else {
                    1
                };
                self.handle_click(event, btn);
            }

            #[unsafe(method(rightMouseDown:))]
            fn right_mouse_down(&self, event: &NSEvent) {
                self.handle_click(event, 3);
            }

            #[unsafe(method(scrollWheel:))]
            fn scroll_wheel(&self, event: &NSEvent) {
                let loc = self.convertPoint_fromView(event.locationInWindow(), None);
                let mut st = self.ivars().state.borrow_mut();
                if st.layout.tasks_area.contains(loc.x, loc.y) && st.layout.tasks_max_scroll > 0.0
                {
                    let dy = event.scrollingDeltaY();
                    let delta = if event.hasPreciseScrollingDeltas() {
                        dy
                    } else {
                        dy * 10.0
                    };
                    let max_s = st.layout.tasks_max_scroll;
                    st.ctl.tasks_scroll = (st.ctl.tasks_scroll - delta).clamp(0.0, max_s);
                    st.ctl.needs_redraw = true;
                    drop(st);
                    self.setNeedsDisplay(true);
                }
            }

            #[unsafe(method(keyDown:))]
            fn key_down(&self, event: &NSEvent) {
                // Escape key (macOS virtual key code 53) closes the HUD.
                if event.keyCode() == 53 {
                    self.quit_app();
                }
            }

            #[unsafe(method(onTick:))]
            fn on_tick(&self, _timer: &NSTimer) {
                let now = now_unix_secs();
                let mut needs_display = false;

                if let Some(window) = self.window() {
                    let mut st = self.ivars().state.borrow_mut();
                    st.ctl.tick(now);

                    let bounds = self.bounds();
                    if st.ctl.needs_redraw || st.layout.screen_w != bounds.size.width {
                        st.ctl.needs_redraw = false;
                        st.recompute_layout(bounds.size.width);
                        needs_display = true;
                    }

                    // Convert NSEvent::mouseLocation (bottom-left primary screen) to top-left HUD coords.
                    let mtm = MainThreadMarker::new().expect("main thread");
                    if let Some(screen) = NSScreen::screens(mtm).firstObject() {
                        let sframe = screen.frame();
                        let pt = NSEvent::mouseLocation();
                        let mx = pt.x - sframe.origin.x;
                        let my = sframe.size.height - (pt.y - sframe.origin.y);
                        let over = st.layout.is_over_hot_zone(mx, my);
                        st.track_focus(&window, over);

                        if now - st.last_pin_time >= 0.5 {
                            st.last_pin_time = now;
                            let wf = window.frame();
                            if wf.origin.x != sframe.origin.x
                                || wf.origin.y != sframe.origin.y
                                || wf.size.width != sframe.size.width
                                || wf.size.height != sframe.size.height
                            {
                                window.setFrame_display(sframe, true);
                                st.recompute_layout(sframe.size.width);
                                needs_display = true;
                            }
                            // First show happens while the game's desktop is active, so the window
                            // joins that Space; afterwards only re-raise it there (never pull it
                            // onto another desktop).
                            if game_or_hud_frontmost() || (!st.placed && !game_running()) {
                                st.placed = true;
                                window.setLevel(MAC_WINDOW_LEVEL);
                                window.orderFrontRegardless();
                            }
                        }
                    }
                }

                if needs_display {
                    self.setNeedsDisplay(true);
                }
            }
        }
    );

    impl HudView {
        fn new(mtm: MainThreadMarker, frame: NSRect, state: HudState) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(HudIvars {
                state: RefCell::new(state),
            });
            unsafe { msg_send![super(this), initWithFrame: frame] }
        }

        fn quit_app(&self) {
            {
                let st = self.ivars().state.borrow();
                // X quits everything: tell the supervisor not to relaunch the overlay.
                if let Some(dir) = st.pid_file.as_ref().and_then(|p| p.parent()) {
                    let _ = std::fs::write(dir.join("stopped"), b"quit via X\n");
                }
                st.cleanup_pid();
            }
            let mtm = MainThreadMarker::new().expect("main thread");
            NSApplication::sharedApplication(mtm).terminate(None);
        }

        fn handle_click(&self, event: &NSEvent, btn: i32) {
            let loc = self.convertPoint_fromView(event.locationInWindow(), None);
            let now = now_unix_secs();
            let mut should_quit = false;

            {
                let mut st = self.ivars().state.borrow_mut();
                st.ctl.log(
                    json!({"kind": "click", "x": loc.x as i64, "y": loc.y as i64, "btn": btn}),
                    now,
                );
                let l = st.layout.clone();
                if btn == 1 && l.ai_btn.contains(loc.x, loc.y) {
                    st.ctl.on_ai_click();
                } else if btn == 1 && l.auto_btn.contains(loc.x, loc.y) {
                    let next = !st.ctl.autoplay;
                    st.ctl.set_autoplay(next, now);
                } else if l.stop_btn.contains(loc.x, loc.y) {
                    st.ctl.step_target(if btn == 1 { 1 } else { -1 }, now);
                } else if btn == 1 && l.name_btn.contains(loc.x, loc.y) {
                    st.ctl.ask_name_async();
                } else if btn == 1 && l.close_btn.contains(loc.x, loc.y) {
                    should_quit = true;
                }
                let b = self.bounds();
                st.ctl.needs_redraw = false;
                st.recompute_layout(b.size.width);
            }

            if should_quit {
                self.quit_app();
                return;
            }
            self.setNeedsDisplay(true);
        }
    }

    pub fn run(ctl: BotController, pid_file: Option<PathBuf>) -> Result<(), String> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| "HUD must be launched on the macOS main thread".to_string())?;

        // Remember who was in front before our app initializes.
        let game_app = NSWorkspace::sharedWorkspace().frontmostApplication();

        let app = NSApplication::sharedApplication(mtm);
        // Accessory app: no Dock icon, never takes the game's Space.
        let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        // Opt out of App Nap (keep activity token alive for process lifetime).
        let _no_nap: Retained<ProtocolObject<dyn NSObjectProtocol>> =
            NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
                    | NSActivityOptions::LatencyCritical,
                ns_string!("Real-time game HUD and autoplay"),
            );

        let frame = NSScreen::screens(mtm)
            .firstObject()
            .map(|s| s.frame())
            .unwrap_or_else(|| NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0)));

        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe {
            window.setReleasedWhenClosed(false);
        }
        window.setLevel(MAC_WINDOW_LEVEL);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::FullScreenAuxiliary,  // one desktop: the game's (not CanJoinAllSpaces)
        );
        window.setHidesOnDeactivate(false);
        window.setOpaque(false);
        let clear = NSColor::clearColor();
        window.setBackgroundColor(Some(&*clear));
        window.setHasShadow(false);
        window.setIgnoresMouseEvents(true);

        let fonts = Fonts::load();
        let mut hud_state = HudState {
            ctl,
            layout: HudLayout::default(),
            fonts,
            game_app,
            last_over: Some(false),
            last_pin_time: now_unix_secs(),
            placed: false,
            pid_file,
        };
        hud_state.recompute_layout(frame.size.width);
        hud_state.refocus_game();

        let view = HudView::new(
            mtm,
            NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
            hud_state,
        );
        let ns_view: &NSView = &view;
        window.setContentView(Some(ns_view));
        // Not shown here: the first tick shows it once the game's desktop is active (see `placed`).
        view.setNeedsDisplay(true);

        let _timer: Retained<NSTimer> = unsafe {
            msg_send![
                class!(NSTimer),
                scheduledTimerWithTimeInterval: 0.04f64,
                target: &*view,
                selector: sel!(onTick:),
                userInfo: None::<&AnyObject>,
                repeats: true
            ]
        };

        app.run();
        Ok(())
    }
}
