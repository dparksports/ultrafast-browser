//! ultrafast — native shell: winit window, softbuffer present loop,
//! omnibox, page events (keyboard, mouse, wheel, scroll, resize, load),
//! focus navigation and link navigation.

mod browser;
mod canvas;
mod images;
mod js;
mod net;
mod web;

use std::cell::RefCell;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;

use tiny_skia::Pixmap;
use uf_dom::NodeRef;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Window, WindowId};

use browser::{Browser, ShellEvent, OMNIBOX_H, SCROLLBAR_W, WELCOME_URL};
use js::{EventInit, EventTarget, KeyInfo, KeyLabel, Lifecycle, Modifiers, PointerAttrs};

/// A key the browser acts on itself.
#[derive(Debug, PartialEq)]
enum KeyAction {
    Navigate(String),
    BlurBar,
    FocusBar,
    BarPush(String),
    BarBackspace,
    Scroll(f32),
    ScrollPage(f32),
    ScrollTop,
    ScrollBottom,
    Reload,
    Back,
    Forward,
}

/// What the browser itself does with a key the page left alone.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PageAction {
    Nothing,
    Scroll(f32),
    ScrollPage(f32),
    ScrollTop,
    ScrollBottom,
    FocusNext,
    FocusPrev,
    Activate,
}

/// `(button, bit)`: the `MouseEvent.button` value of a mouse button and the
/// bit it holds in `buttons`.
pub fn button_info(button: MouseButton) -> (f64, u8) {
    match button {
        MouseButton::Left => (0.0, 1),
        MouseButton::Middle => (1.0, 4),
        MouseButton::Right => (2.0, 2),
        _ => (3.0, 8),
    }
}

/// Keys the browser keeps for itself: they never reach the page.
fn reserved_action(info: &KeyInfo) -> Option<KeyAction> {
    let mods = info.modifiers;
    match info.code.as_str() {
        "F5" => Some(KeyAction::Reload),
        "KeyR" if mods.ctrl => Some(KeyAction::Reload),
        "KeyL" if mods.ctrl => Some(KeyAction::FocusBar),
        "ArrowLeft" if mods.alt => Some(KeyAction::Back),
        "ArrowRight" if mods.alt => Some(KeyAction::Forward),
        _ => None,
    }
}

/// The browser's default action for a key press the page did not cancel. A
/// focused text field keeps the keys that move its caret; a focused button
/// takes Space as a click.
fn default_key_action(info: &KeyInfo, text_control: bool, button_focused: bool) -> PageAction {
    let scrolling = !text_control;
    match info.key.as_str() {
        "Tab" => {
            if info.modifiers.shift {
                PageAction::FocusPrev
            } else {
                PageAction::FocusNext
            }
        }
        "Enter" => PageAction::Activate,
        " " if button_focused => PageAction::Activate,
        "ArrowDown" if scrolling => PageAction::Scroll(120.0),
        "ArrowUp" if scrolling => PageAction::Scroll(-120.0),
        "PageDown" if scrolling => PageAction::ScrollPage(1.0),
        "PageUp" if scrolling => PageAction::ScrollPage(-1.0),
        "Home" if scrolling => PageAction::ScrollTop,
        "End" if scrolling => PageAction::ScrollBottom,
        _ => PageAction::Nothing,
    }
}

/// Space scrolls by a page unless something reads it as text (a field, a button).
fn space_action(text_control: bool, button_focused: bool) -> PageAction {
    if text_control || button_focused {
        if button_focused && !text_control {
            PageAction::Activate
        } else {
            PageAction::Nothing
        }
    } else {
        PageAction::ScrollPage(1.0)
    }
}

/// The page's view of the keyboard modifiers.
fn modifiers_of(state: winit::keyboard::ModifiersState) -> Modifiers {
    Modifiers {
        alt: state.alt_key(),
        ctrl: state.control_key(),
        shift: state.shift_key(),
        meta: state.super_key(),
    }
}

/// The platform-independent half of a key press.
struct RawKey<'a> {
    logical: &'a Key,
    physical: &'a PhysicalKey,
    text: Option<&'a str>,
    modifiers: Modifiers,
    repeat: bool,
}

fn describe_key(raw: &RawKey) -> KeyInfo {
    let named = match raw.logical {
        Key::Named(n) => Some(format!("{n:?}")),
        _ => None,
    };
    let label = match raw.logical {
        Key::Character(s) => KeyLabel::Character(s),
        Key::Named(_) => KeyLabel::Named(named.as_deref().unwrap_or("Unidentified")),
        _ => KeyLabel::Unidentified,
    };
    let physical = match raw.physical {
        PhysicalKey::Code(code) => Some(format!("{code:?}")),
        PhysicalKey::Unidentified(_) => None,
    };
    js::key_info(
        label,
        physical.as_deref(),
        raw.text,
        raw.modifiers,
        raw.repeat,
    )
}

struct App {
    browser: Rc<RefCell<Browser>>,
    window: Option<Rc<Window>>,
    context: Option<softbuffer::Context<Rc<Window>>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    /// pointer position: device pixels, window coordinates
    cursor: (f32, f32),
    /// mouse buttons held down (1 left, 2 right, 4 middle)
    buttons: u8,
    /// element under the pointer, for `mouseover`/`mouseout`
    hover: Option<NodeRef>,
    modifiers: winit::event::Modifiers,
    /// screenshot mode: save the first painted frame and exit (no interaction)
    screenshot: Option<PathBuf>,
    screenshot_done: bool,
    start_url: String,
    exit_requested: bool,
    js: Rc<RefCell<js::JsState>>,
    /// screenshot state machine: wait for load (+ images) before capture
    doc_loaded: bool,
    capture_wait: Option<std::time::Instant>,
    capture_now: bool,
    /// the scroll offset the page was last told about
    last_scroll: f32,
    /// how far the current document has loaded
    lifecycle: Lifecycle,
}

impl App {
    /// Schedule a relayout after JS touched the DOM or styles (applied once
    /// per frame, see `paint_and_present`).
    fn after_js_mutation(&mut self) {
        let dirty = self.js.borrow().dirty.get();
        if dirty {
            self.js.borrow().dirty.set(false);
            self.browser.borrow_mut().needs_relayout = true;
        }
    }

    /// Common tail of a JS turn: act on what the scripts changed.
    fn finish_js_turn(&mut self) {
        // the history went to an entry this document reached without a load
        let popstate = self.browser.borrow_mut().take_popstate();
        if let Some(at) = popstate {
            self.page_event(crate::web::popstate(&self.js, at));
        }
        // script-requested navigation: `location.href = ...` and `assign`
        // (a new entry), `replace` and `reload` (in the current one's place)
        let (nav, replace) = {
            let mut b = self.browser.borrow_mut();
            (b.js_navigate.take(), b.js_replace.take())
        };
        if let Some(url) = nav {
            self.navigate(&url);
        }
        if let Some(url) = replace {
            let before = self.browser.borrow().doc_epoch;
            self.browser.borrow_mut().load(&url);
            self.new_document(before);
        }
        self.after_js_mutation();
        self.sync_title();
        self.request_frame();
    }

    /// Navigate, forgetting the previous page's JS state when a document was
    /// ingested right away (the welcome page).
    fn navigate(&mut self, url: &str) {
        let before = self.browser.borrow().doc_epoch;
        self.browser.borrow_mut().navigate(url);
        self.new_document(before);
    }

    /// A document ingested since `before` is new to the page's JS: nothing
    /// of the previous page may act on it.
    fn new_document(&mut self, before: u64) {
        let (epoch, scroll) = {
            let b = self.browser.borrow();
            (b.doc_epoch, b.scroll)
        };
        if epoch != before {
            self.js.borrow().reset_for_navigation();
            self.hover = None;
            self.last_scroll = scroll;
        }
    }

    fn request_frame(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn sync_title(&self) {
        if let Some(w) = &self.window {
            let b = self.browser.borrow();
            let prefix = if b.loading { "⏳ " } else { "" };
            let body = if b.omnibox_focus {
                b.url_bar.clone()
            } else if !b.doc_title.is_empty() {
                b.doc_title.clone()
            } else {
                b.status.clone()
            };
            w.set_title(&format!("{prefix}{body} — ultrafast"));
        }
    }

    fn key_modifiers(&self) -> Modifiers {
        modifiers_of(self.modifiers.state())
    }

    /// Where the pointer is for the page: client, page and screen
    /// coordinates, the button involved and the ones held down.
    fn pointer_attrs(&self, target: Option<&NodeRef>, button: f64) -> PointerAttrs {
        let (mx, my) = self.cursor;
        let (scale, scroll_y, origin) = {
            let b = self.browser.borrow();
            let origin = target
                .and_then(|t| b.client_rect(t))
                .map(|r| (f64::from(r.x), f64::from(r.y)));
            (b.css_scale(), f64::from(b.scroll_css()), origin)
        };
        let (client_x, client_y) = js::client_point(mx, my, scale, OMNIBOX_H);
        // the screen position needs the window's own; without it, the
        // window's coordinates stand in
        let (screen_x, screen_y) = self
            .window
            .as_ref()
            .and_then(|w| w.inner_position().ok())
            .map(|p| {
                (
                    f64::from(p.x) + f64::from(mx),
                    f64::from(p.y) + f64::from(my),
                )
            })
            .unwrap_or((f64::from(mx), f64::from(my)));
        PointerAttrs {
            client_x,
            client_y,
            screen_x,
            screen_y,
            scroll_x: 0.0,
            scroll_y,
            target_origin: origin,
            button,
            buttons: self.buttons,
            modifiers: self.key_modifiers(),
            delta: None,
        }
    }

    /// Send an event to the page; what the handlers did.
    fn page_event(&mut self, init: EventInit) -> js::Outcome {
        self.js.borrow().dispatch(init)
    }

    /// The element under the pointer, or `body` when there is none.
    fn pointer_target(&self) -> Option<NodeRef> {
        let (mx, my) = self.cursor;
        let b = self.browser.borrow();
        b.element_at(mx, my).or_else(|| self.js.borrow().body())
    }

    // ---- keyboard

    fn key_event(&mut self, event: winit::event::KeyEvent) {
        let raw = RawKey {
            logical: &event.logical_key,
            physical: &event.physical_key,
            text: event.text.as_deref(),
            modifiers: self.key_modifiers(),
            repeat: event.repeat,
        };
        let info = describe_key(&raw);
        let pressed = event.state == ElementState::Pressed;
        // keys typed into the omnibox are the user's URL, not the page's
        if self.browser.borrow().omnibox_focus {
            if pressed {
                self.omnibox_key(&event.logical_key, &info);
            }
            return;
        }
        if !pressed {
            self.page_key("keyup", &info);
            return;
        }
        if let Some(act) = reserved_action(&info) {
            self.run_action(act);
            return;
        }
        // the page sees keydown, then keypress when the key types something;
        // cancelling either cancels the browser's default action
        if self.page_key("keydown", &info) {
            return;
        }
        if info.character.is_some() && self.page_key("keypress", &info) {
            return;
        }
        self.key_default(&info);
    }

    fn omnibox_key(&mut self, logical: &Key, info: &KeyInfo) {
        let (ctrl, alt) = (info.modifiers.ctrl, info.modifiers.alt);
        let action = match logical {
            Key::Named(NamedKey::Enter) => {
                Some(KeyAction::Navigate(self.browser.borrow().url_bar.clone()))
            }
            Key::Named(NamedKey::Escape) => Some(KeyAction::BlurBar),
            Key::Named(NamedKey::Backspace) => Some(KeyAction::BarBackspace),
            Key::Named(_) => None,
            Key::Character(s) if !ctrl && !alt => Some(KeyAction::BarPush(s.to_string())),
            _ => None,
        };
        if let Some(act) = action {
            self.run_action(act);
        }
    }

    /// Send a key event to the page; whether the page cancelled its default action.
    fn page_key(&mut self, kind: &str, info: &KeyInfo) -> bool {
        let target = self.js.borrow().key_target();
        let out = self.page_event(EventInit::key(kind, target, info));
        self.finish_js_turn();
        out.prevented
    }

    /// The browser's default action for a key the page left alone.
    fn key_default(&mut self, info: &KeyInfo) {
        let (text_control, button) = {
            let js = self.js.borrow();
            (
                js.text_control_focused(),
                js.focused()
                    .is_some_and(|n| uf_dom::tag_name(&n) == "button"),
            )
        };
        let action = if info.key == " " {
            space_action(text_control, button)
        } else {
            default_key_action(info, text_control, button)
        };
        match action {
            PageAction::Nothing => {}
            PageAction::Scroll(dy) => self.run_action(KeyAction::Scroll(dy)),
            PageAction::ScrollPage(dir) => self.run_action(KeyAction::ScrollPage(dir)),
            PageAction::ScrollTop => self.run_action(KeyAction::ScrollTop),
            PageAction::ScrollBottom => self.run_action(KeyAction::ScrollBottom),
            PageAction::FocusNext => self.tab_focus(false),
            PageAction::FocusPrev => self.tab_focus(true),
            PageAction::Activate => self.activate_focused(),
        }
    }

    /// Tab / Shift+Tab: move the focus; the page sees `blur` and `focus`.
    fn tab_focus(&mut self, backward: bool) {
        if self.js.borrow().focus_next(backward) {
            self.finish_js_turn();
        }
    }

    /// Enter (or Space on a button): click the focused element and follow
    /// its link.
    fn activate_focused(&mut self) {
        let target = self
            .js
            .borrow()
            .focused()
            .and_then(|n| js::activation_target(&n));
        let Some(node) = target else {
            return;
        };
        let out = self.js.borrow().click(&node);
        let href = uf_dom::attr(&node, "href");
        self.finish_js_turn();
        if let (false, Some(href)) = (out.prevented, href) {
            self.navigate(&href);
        }
    }

    // ---- mouse

    fn cursor_moved(&mut self, x: f32, y: f32) {
        self.cursor = (x, y);
        let (over_link, target) = {
            let b = self.browser.borrow();
            (b.link_at(x, y), b.element_at(x, y))
        };
        if let Some(w) = &self.window {
            w.set_cursor(if over_link.is_some() {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            });
        }
        // hover feedback: remember link; repaint if it changed
        let changed = {
            let mut b = self.browser.borrow_mut();
            let same = match (&b.hover, &over_link) {
                (Some(a), Some(nl)) => a.href == nl.href && a.node_id == nl.node_id,
                (None, None) => true,
                _ => false,
            };
            if !same {
                b.hover = over_link.clone();
                true
            } else {
                false
            }
        };
        if changed {
            self.request_frame();
        }
        let (moves, enters, leaves) = {
            let js = self.js.borrow();
            (
                js.wants_event("mousemove"),
                js.wants_event("mouseover"),
                js.wants_event("mouseout"),
            )
        };
        if !(moves || enters || leaves) {
            return;
        }
        let previous = std::mem::replace(&mut self.hover, target.clone());
        let moved = !js::same_node(previous.as_ref(), target.as_ref());
        if moved {
            if let Some(old) = &previous {
                let attrs = self.pointer_attrs(target.as_ref(), -1.0);
                let init = EventInit::pointer("mouseout", EventTarget::element(old), &attrs);
                self.page_event(init);
            }
            if let Some(new) = &target {
                let attrs = self.pointer_attrs(previous.as_ref(), -1.0);
                let init = EventInit::pointer("mouseover", EventTarget::element(new), &attrs);
                self.page_event(init);
            }
        }
        if let Some(new) = &target {
            let attrs = self.pointer_attrs(Some(new), -1.0);
            let init = EventInit::pointer("mousemove", EventTarget::element(new), &attrs);
            self.page_event(init);
        }
        self.finish_js_turn();
    }

    fn mouse_button(&mut self, state: ElementState, button: MouseButton) {
        let pressed = state == ElementState::Pressed;
        let (index, bit) = button_info(button);
        self.buttons = if pressed {
            self.buttons | bit
        } else {
            self.buttons & !bit
        };
        let (mx, my) = self.cursor;
        let (scale, in_bar, on_scrollbar) = {
            let b = self.browser.borrow();
            (
                b.scale,
                my < OMNIBOX_H * b.scale,
                mx >= b.viewport.0 as f32 - SCROLLBAR_W * b.scale,
            )
        };
        if in_bar {
            if pressed && index == 0.0 {
                self.browser.borrow_mut().omnibox_focus = true;
                self.sync_title();
                self.request_frame();
            }
            return;
        }
        if pressed && index == 0.0 && on_scrollbar {
            let mut b = self.browser.borrow_mut();
            let content = b.content_height();
            let view = b.page_view_h();
            if content > view {
                let track = view;
                let thumb_h = (view / content * track).clamp(30.0 * scale, track);
                let max_off = (content - view).max(1.0);
                let rel = ((my - OMNIBOX_H * scale) / (track - thumb_h)).clamp(0.0, 1.0);
                b.scroll = rel * max_off;
            }
            self.request_frame();
            return;
        }
        // a click on the page takes the omnibox's focus away
        let blurred = {
            let mut b = self.browser.borrow_mut();
            std::mem::take(&mut b.omnibox_focus)
        };
        if blurred {
            self.sync_title();
        }
        let Some(target) = self.pointer_target() else {
            return;
        };
        // mousedown / mouseup on the element under the pointer
        let kind = if pressed { "mousedown" } else { "mouseup" };
        let attrs = self.pointer_attrs(Some(&target), index);
        let init = EventInit::pointer(kind, EventTarget::element(&target), &attrs);
        let out = self.page_event(init);
        // the default action of a press: the focus follows the click
        if pressed && index == 0.0 && !out.prevented {
            self.js.borrow().focus_from_click(&target);
        }
        // the click follows the release of the left button
        if !pressed && index == 0.0 {
            let attrs = self.pointer_attrs(Some(&target), 0.0);
            let init = EventInit::pointer("click", EventTarget::element(&target), &attrs);
            let out = self.page_event(init);
            let link = {
                let b = self.browser.borrow();
                b.link_at(mx, my)
            };
            if let (false, Some(link)) = (out.prevented, link) {
                self.navigate(&link.href);
            }
        }
        self.finish_js_turn();
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        let dy = match delta {
            MouseScrollDelta::PixelDelta(pos) => pos.y as f32,
            MouseScrollDelta::LineDelta(_, ly) => ly * 48.0,
        };
        let (mx, my) = self.cursor;
        let (target, scale, in_page) = {
            let b = self.browser.borrow();
            let in_page = my >= OMNIBOX_H * b.scale;
            (b.element_at(mx, my), b.css_scale(), in_page)
        };
        // the page may cancel the scroll
        let wanted = self.js.borrow().wants_event("wheel");
        if in_page {
            if let Some(target) = target.filter(|_| wanted) {
                let mut attrs = self.pointer_attrs(Some(&target), -1.0);
                attrs.delta = Some((0.0, f64::from(dy)));
                let init = EventInit::pointer("wheel", EventTarget::element(&target), &attrs);
                let out = self.page_event(init);
                self.finish_js_turn();
                if out.prevented {
                    return;
                }
            }
        }
        // the scroll container under the pointer goes first; the page takes
        // the wheel over when that one is at the end of its range
        let mut b = self.browser.borrow_mut();
        b.wheel_scroll(mx, my, -dy * scale);
        self.request_frame();
    }

    /// The page area changed size: tell the page.
    fn page_resized(&mut self) {
        if self.js.borrow().wants_event("resize") {
            self.page_event(EventInit::new("resize", EventTarget::Window));
            self.finish_js_turn();
        }
    }

    fn paint_and_present(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let Some(surface) = &mut self.surface else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        // the focus ring follows the element the page focused; a window
        // resized since the last frame changes the page area
        let resized = {
            let mut browser = self.browser.borrow_mut();
            browser.focus = self.js.borrow().focused();
            browser.resize(size.width, size.height, window.scale_factor() as f32)
        };
        {
            let mut browser = self.browser.borrow_mut();
            if browser.take_relayout() {
                browser.relayout();
            }

            let mut pixmap = Pixmap::new(size.width, size.height).expect("pixmap");
            browser.paint(&mut pixmap);

            let w = NonZeroU32::new(size.width).unwrap();
            let h = NonZeroU32::new(size.height).unwrap();
            if surface.resize(w, h).is_err() {
                return;
            }
            let mut buffer = match surface.buffer_mut() {
                Ok(b) => b,
                Err(_) => return,
            };
            browser.blit(&pixmap, &mut buffer);
            if buffer.present().is_err() {
                return;
            }

            if self.screenshot.is_some() && !self.screenshot_done && self.capture_now {
                self.screenshot_done = true;
                if let Some(path) = &self.screenshot {
                    match pixmap.encode_png() {
                        Ok(bytes) => {
                            if std::fs::write(path, &bytes).is_ok() {
                                eprintln!("screenshot saved: {}", path.display());
                            } else {
                                eprintln!("failed to write screenshot");
                            }
                        }
                        Err(e) => eprintln!("png encode failed: {e}"),
                    }
                }
                self.exit_requested = true;
            }
        }
        if resized {
            self.page_resized();
        }
        self.sync_title();
    }

    fn run_action(&mut self, act: KeyAction) {
        let before = self.browser.borrow().doc_epoch;
        {
            let mut b = self.browser.borrow_mut();
            match act {
                KeyAction::Navigate(url) => {
                    b.omnibox_focus = false;
                    b.navigate(&url);
                }
                KeyAction::BlurBar => b.omnibox_focus = false,
                KeyAction::FocusBar => b.omnibox_focus = true,
                KeyAction::BarPush(s) => b.url_bar.push_str(&s),
                KeyAction::BarBackspace => {
                    b.url_bar.pop();
                }
                KeyAction::Scroll(dy) => {
                    b.scroll += dy * b.scale;
                    b.clamp_scroll();
                }
                KeyAction::ScrollPage(dir) => {
                    b.scroll += dir * b.page_view_h() * 0.9;
                    b.clamp_scroll();
                }
                KeyAction::ScrollTop => b.scroll = 0.0,
                KeyAction::ScrollBottom => {
                    let bottom = (b.content_height() - b.page_view_h()).max(0.0);
                    b.scroll = bottom;
                }
                KeyAction::Reload => b.reload(),
                KeyAction::Back => {
                    b.go_back();
                }
                KeyAction::Forward => {
                    b.go_forward();
                }
            }
        }
        self.new_document(before);
        // back or forward to an entry this document reached without a load:
        // only the page is told
        let popstate = self.browser.borrow_mut().take_popstate();
        if let Some(at) = popstate {
            self.page_event(crate::web::popstate(&self.js, at));
        }
        self.sync_title();
        self.request_frame();
    }
}

impl ApplicationHandler<ShellEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("ultrafast")
            .with_inner_size(winit::dpi::LogicalSize::new(1024.0, 768.0));
        let window = event_loop.create_window(attrs).expect("create window");
        let window = Rc::new(window);
        let context = softbuffer::Context::new(window.clone()).expect("softbuffer context");
        let surface =
            softbuffer::Surface::new(&context, window.clone()).expect("softbuffer surface");
        self.window = Some(window.clone());
        self.context = Some(context);
        self.surface = Some(surface);

        // lay the first document out for the real window size
        {
            let size = window.inner_size();
            self.browser
                .borrow_mut()
                .resize(size.width, size.height, window.scale_factor() as f32);
        }
        let start = self.start_url.clone();
        self.navigate(&start);
        self.sync_title();
        window.request_redraw();
    }

    fn user_event(&mut self, _loop: &ActiveEventLoop, ev: ShellEvent) {
        // a response from an earlier navigation must not touch the current page
        let epoch = match &ev {
            ShellEvent::Document { epoch, .. }
            | ShellEvent::Resource { epoch, .. }
            | ShellEvent::Image { epoch, .. }
            | ShellEvent::Script { epoch, .. } => *epoch,
        };
        if epoch != self.browser.borrow().epoch {
            return;
        }
        let before = self.browser.borrow().doc_epoch;
        match ev {
            ShellEvent::Document { url, result, .. } => {
                {
                    let mut b = self.browser.borrow_mut();
                    match result {
                        Ok(resource) => b.ingest_document(&resource),
                        Err(e) => b.show_error(&url, &e),
                    }
                }
                if self.screenshot.is_some() {
                    self.doc_loaded = true;
                    // grace period for late subresources and timers
                    self.capture_wait =
                        Some(std::time::Instant::now() + std::time::Duration::from_millis(1200));
                }
            }
            ShellEvent::Resource { kind, result, .. } => {
                self.browser.borrow_mut().on_resource(kind, result);
            }
            // an image fetched and decoded off the UI thread: in the store,
            // and every `<img>` waiting for it told
            ShellEvent::Image { key, image, .. } => {
                self.browser.borrow_mut().on_image(&key, image);
                images::fire_due(&self.js.borrow());
            }
            // an XMLHttpRequest's response, or a WebSocket's next event
            ShellEvent::Script { message, .. } => net::deliver(&self.js.borrow(), message),
        }
        self.new_document(before);
        self.js.borrow().run_ready_scripts();
        self.finish_js_turn();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                if self.exit_requested {
                    event_loop.exit();
                    return;
                }
                self.paint_and_present();
            }
            WindowEvent::Resized(size) => {
                let scale = self
                    .window
                    .as_ref()
                    .map(|w| w.scale_factor())
                    .unwrap_or(1.0);
                let changed =
                    self.browser
                        .borrow_mut()
                        .resize(size.width, size.height, scale as f32);
                if changed {
                    self.page_resized();
                }
                self.request_frame();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(w) = &self.window {
                    let size = w.inner_size();
                    let changed = self.browser.borrow_mut().resize(
                        size.width,
                        size.height,
                        scale_factor as f32,
                    );
                    if changed {
                        self.page_resized();
                    }
                    self.request_frame();
                }
            }
            WindowEvent::ModifiersChanged(mods) => self.modifiers = mods,
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_moved(position.x as f32, position.y as f32);
            }
            WindowEvent::MouseInput { state, button, .. } => self.mouse_button(state, button),
            WindowEvent::MouseWheel { delta, .. } => self.wheel(delta),
            WindowEvent::KeyboardInput { event, .. } => self.key_event(event),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.exit_requested {
            event_loop.exit();
            return;
        }
        // every wake-up decides afresh how long to wait
        event_loop.set_control_flow(ControlFlow::Wait);

        // JS timers
        let due = self.js.borrow().take_due();
        for timer in &due {
            if let Err(e) = self.js.borrow().run_callback(&timer.func, timer.stamped) {
                eprintln!("[js] timer error: {e}");
            }
            if timer.interval_ms.is_some() {
                self.js.borrow().rearm(timer);
            }
        }
        if !due.is_empty() {
            self.finish_js_turn();
        }

        // what `postMessage` queued: one message per wake-up, each on a
        // turn of its own (the frame the turn asks for wakes the loop again)
        if let Some(init) = crate::web::message(&self.js) {
            self.page_event(init);
            self.finish_js_turn();
        }

        // scripts that finished downloading run in document order
        if self.js.borrow().run_ready_scripts() {
            self.finish_js_turn();
        }

        // the page scrolled: `scroll` on the document
        let scroll = self.browser.borrow().scroll;
        if scroll != self.last_scroll {
            self.last_scroll = scroll;
            if self.js.borrow().wants_event("scroll") {
                self.page_event(EventInit::new("scroll", EventTarget::Document));
                self.finish_js_turn();
            }
        }

        // `DOMContentLoaded` once the scripts ran, then `load`
        let advanced = self.js.borrow().advance_lifecycle(&mut self.lifecycle);
        if advanced {
            self.finish_js_turn();
        }

        if let Some(next) = self.js.borrow().next_due() {
            event_loop.set_control_flow(ControlFlow::WaitUntil(next));
        }
        // screenshot mode: fire capture once the doc (and best-effort images) settled
        if self.browser.borrow().just_ingested && !self.doc_loaded {
            self.doc_loaded = true;
            self.browser.borrow_mut().just_ingested = false;
            // grace period for late images and timers
            self.capture_wait =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1200));
        }
        if self.screenshot.is_some() && self.doc_loaded && !self.capture_now {
            let settled = self.browser.borrow().subresources_settled();
            let expired = self
                .capture_wait
                .map(|t| std::time::Instant::now() >= t)
                .unwrap_or(true);
            // require the full grace period: covers late images AND timers
            if settled && expired {
                self.capture_now = true;
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            } else {
                let next = self.capture_wait.unwrap();
                event_loop.set_control_flow(ControlFlow::WaitUntil(next));
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut start_url = WELCOME_URL.to_string();
    let mut screenshot: Option<PathBuf> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--screenshot" if i + 2 < args.len() => {
                start_url = args[i + 1].clone();
                screenshot = Some(PathBuf::from(&args[i + 2]));
                i += 2;
            }
            "--help" | "-h" => {
                println!("ultrafast — a from-scratch browser engine");
                println!("usage: ultrafast [url]");
                println!("       ultrafast --screenshot <url> <out.png>");
                return;
            }
            other => start_url = other.to_string(),
        }
        i += 1;
    }

    let event_loop: EventLoop<ShellEvent> =
        EventLoop::with_user_event().build().expect("event loop");
    let proxy = event_loop.create_proxy();
    let browser = Rc::new(RefCell::new(Browser::new(Some(proxy))));
    let js = js::JsState::new(&browser);

    let app = App {
        browser,
        window: None,
        context: None,
        surface: None,
        cursor: (0.0, 0.0),
        buttons: 0,
        hover: None,
        modifiers: Default::default(),
        screenshot,
        screenshot_done: false,
        start_url,
        exit_requested: false,
        js,
        doc_loaded: false,
        capture_wait: None,
        capture_now: false,
        last_scroll: 0.0,
        lifecycle: Lifecycle::default(),
    };

    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = app;
    event_loop.run_app(&mut app).expect("run");
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::{KeyCode, ModifiersState};

    fn pressed(
        logical: Key,
        physical: PhysicalKey,
        text: Option<&str>,
        mods: ModifiersState,
    ) -> KeyInfo {
        describe_key(&RawKey {
            logical: &logical,
            physical: &physical,
            text,
            modifiers: modifiers_of(mods),
            repeat: false,
        })
    }

    fn named(key: NamedKey, code: KeyCode, mods: ModifiersState) -> KeyInfo {
        pressed(Key::Named(key), PhysicalKey::Code(code), None, mods)
    }

    #[test]
    fn mouse_buttons_map_to_their_event_values() {
        assert_eq!(button_info(MouseButton::Left), (0.0, 1));
        assert_eq!(button_info(MouseButton::Middle), (1.0, 4));
        assert_eq!(button_info(MouseButton::Right), (2.0, 2));
        assert_eq!(button_info(MouseButton::Back), (3.0, 8));
    }

    #[test]
    fn key_events_are_described_for_the_page() {
        let (none, shift, ctrl, meta) = (
            ModifiersState::empty(),
            ModifiersState::SHIFT,
            ModifiersState::CONTROL,
            ModifiersState::SUPER,
        );
        let code = |c: KeyCode| PhysicalKey::Code(c);
        let a = pressed(
            Key::Character("a".into()),
            code(KeyCode::KeyA),
            Some("a"),
            none,
        );
        assert_eq!(
            (a.key.as_str(), a.code.as_str(), a.character),
            ("a", "KeyA", Some('a'))
        );
        // the platform applies Shift: the key is the typed character
        let caps = describe_key(&RawKey {
            logical: &Key::Character("A".into()),
            physical: &code(KeyCode::KeyA),
            text: Some("A"),
            modifiers: modifiers_of(shift),
            repeat: true,
        });
        assert_eq!(
            (caps.key.as_str(), caps.modifiers.shift, caps.repeat),
            ("A", true, true)
        );
        // a command combo reports the unmodified key and types nothing
        let ctrl_c = pressed(Key::Character("c".into()), code(KeyCode::KeyC), None, ctrl);
        assert_eq!((ctrl_c.key.as_str(), ctrl_c.character), ("c", None));
        assert!(ctrl_c.modifiers.ctrl && !ctrl_c.modifiers.shift && !ctrl_c.modifiers.meta);
        assert!(modifiers_of(meta).meta);
        let enter = pressed(
            Key::Named(NamedKey::Enter),
            code(KeyCode::NumpadEnter),
            Some("\r"),
            none,
        );
        assert_eq!(
            (enter.key.as_str(), enter.code.as_str()),
            ("Enter", "NumpadEnter")
        );
        // the Windows key is `Meta`, and its code names `MetaLeft`
        let win = named(NamedKey::Super, KeyCode::SuperLeft, none);
        assert_eq!((win.key.as_str(), win.code.as_str()), ("Meta", "MetaLeft"));
        let unidentified = pressed(
            Key::Dead(Some('^')),
            PhysicalKey::Unidentified(winit::keyboard::NativeKeyCode::Unidentified),
            None,
            none,
        );
        assert_eq!(unidentified.key, "Unidentified");
        assert_eq!(unidentified.code, "Unidentified");
    }

    #[test]
    fn browser_shortcuts_never_reach_the_page() {
        let (none, ctrl, alt) = (
            ModifiersState::empty(),
            ModifiersState::CONTROL,
            ModifiersState::ALT,
        );
        let letter = |text: &str, code: KeyCode, mods: ModifiersState| {
            pressed(
                Key::Character(text.into()),
                PhysicalKey::Code(code),
                None,
                mods,
            )
        };
        let is = |info: &KeyInfo, name: &str| {
            let action = reserved_action(info).expect("a reserved key");
            format!("{action:?}").starts_with(name)
        };
        assert!(is(&named(NamedKey::F5, KeyCode::F5, none), "Reload"));
        assert!(is(&letter("r", KeyCode::KeyR, ctrl), "Reload"));
        assert!(is(&letter("l", KeyCode::KeyL, ctrl), "FocusBar"));
        assert!(is(
            &named(NamedKey::ArrowLeft, KeyCode::ArrowLeft, alt),
            "Back"
        ));
        assert!(is(
            &named(NamedKey::ArrowRight, KeyCode::ArrowRight, alt),
            "Forward"
        ));
        // without their modifier, the same keys belong to the page
        for (text, code) in [
            ("r", KeyCode::KeyR),
            ("l", KeyCode::KeyL),
            ("a", KeyCode::KeyA),
        ] {
            assert!(
                reserved_action(&letter(text, code, none)).is_none(),
                "{text}"
            );
        }
        assert!(reserved_action(&named(NamedKey::ArrowLeft, KeyCode::ArrowLeft, none)).is_none());
        assert!(reserved_action(&named(NamedKey::Tab, KeyCode::Tab, none)).is_none());
    }

    #[test]
    fn default_key_actions_scroll_focus_or_activate() {
        use PageAction::*;
        let none = ModifiersState::empty();
        let at = |key: NamedKey, code: KeyCode, text_control: bool, button: bool| {
            default_key_action(&named(key, code, none), text_control, button)
        };
        assert_eq!(at(NamedKey::Tab, KeyCode::Tab, false, false), FocusNext);
        assert_eq!(at(NamedKey::Tab, KeyCode::Tab, true, false), FocusNext);
        assert_eq!(at(NamedKey::Enter, KeyCode::Enter, false, false), Activate);
        assert_eq!(at(NamedKey::Enter, KeyCode::Enter, true, true), Activate);
        assert_eq!(
            at(NamedKey::ArrowDown, KeyCode::ArrowDown, false, false),
            Scroll(120.0)
        );
        assert_eq!(
            at(NamedKey::ArrowUp, KeyCode::ArrowUp, false, false),
            Scroll(-120.0)
        );
        assert_eq!(
            at(NamedKey::PageDown, KeyCode::PageDown, false, false),
            ScrollPage(1.0)
        );
        assert_eq!(
            at(NamedKey::PageUp, KeyCode::PageUp, false, false),
            ScrollPage(-1.0)
        );
        assert_eq!(at(NamedKey::Home, KeyCode::Home, false, false), ScrollTop);
        assert_eq!(at(NamedKey::End, KeyCode::End, false, false), ScrollBottom);
        // a focused text field keeps the keys that move its caret
        for (key, code) in [
            (NamedKey::ArrowDown, KeyCode::ArrowDown),
            (NamedKey::ArrowUp, KeyCode::ArrowUp),
            (NamedKey::PageDown, KeyCode::PageDown),
            (NamedKey::PageUp, KeyCode::PageUp),
            (NamedKey::Home, KeyCode::Home),
            (NamedKey::End, KeyCode::End),
        ] {
            assert_eq!(at(key, code, true, false), Nothing, "{key:?}");
        }
        // keys with no default action
        for (key, code) in [
            (NamedKey::Escape, KeyCode::Escape),
            (NamedKey::F1, KeyCode::F1),
            (NamedKey::Backspace, KeyCode::Backspace),
            (NamedKey::Delete, KeyCode::Delete),
        ] {
            assert_eq!(at(key, code, false, false), Nothing, "{key:?}");
        }
        // Space scrolls by a page, presses a focused button, or types a space
        assert_eq!(space_action(false, false), ScrollPage(1.0));
        assert_eq!(space_action(false, true), Activate);
        assert_eq!(space_action(true, false), Nothing);
        assert_eq!(space_action(true, true), Nothing);
        // Shift+Tab goes backwards
        let shift_tab = pressed(
            Key::Named(NamedKey::Tab),
            PhysicalKey::Code(KeyCode::Tab),
            None,
            ModifiersState::SHIFT,
        );
        assert_eq!(default_key_action(&shift_tab, false, false), FocusPrev);
    }

    #[test]
    fn same_node_compares_identity() {
        let a = uf_dom::Node::element("p");
        let b = uf_dom::Node::element("p");
        assert!(js::same_node(Some(&a), Some(&a)));
        assert!(js::same_node(None, None));
        assert!(!js::same_node(Some(&a), Some(&b)));
        assert!(!js::same_node(Some(&a), None));
        assert!(!js::same_node(None, Some(&a)));
        // the page point removes the omnibox and the scale
        let (x, y) = js::client_point(204.0, 288.0, 2.0, OMNIBOX_H);
        assert!(
            (x - 102.0).abs() < 1e-9 && (y - 100.0).abs() < 1e-9,
            "{x},{y}"
        );
    }
}
