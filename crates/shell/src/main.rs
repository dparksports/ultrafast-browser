//! ultrafast — native shell: winit window, softbuffer present loop,
//! omnibox + scroll + link navigation.

mod browser;
mod js;

use std::cell::RefCell;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;

use tiny_skia::Pixmap;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{CursorIcon, Window, WindowId};

use browser::{node_at, Browser, ShellEvent, OMNIBOX_H, SCROLLBAR_W, WELCOME_URL};
use js::JsState;

struct App {
    browser: Rc<RefCell<Browser>>,
    proxy: winit::event_loop::EventLoopProxy<ShellEvent>,
    window: Option<Rc<Window>>,
    context: Option<softbuffer::Context<Rc<Window>>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    cursor: (f32, f32),
    modifiers: winit::event::Modifiers,
    /// screenshot mode: save the first painted frame and exit (no interaction)
    screenshot: Option<PathBuf>,
    screenshot_done: bool,
    start_url: String,
    need_layout: bool,
    exit_requested: bool,
    js: Rc<RefCell<JsState>>,
    /// screenshot state machine: wait for load (+ images) before capture
    doc_loaded: bool,
    capture_wait: Option<std::time::Instant>,
    capture_now: bool,
}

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

impl App {
    /// Relayout + repaint after JS touched the DOM or styles.
    fn after_js_mutation(&mut self) {
        let dirty = self.js.borrow().dirty.get();
        if dirty {
            self.js.borrow().dirty.set(false);
            self.browser.borrow_mut().relayout();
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
        {
            let mut browser = self.browser.borrow_mut();
            browser.resize(size.width, size.height, window.scale_factor() as f32);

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
        self.sync_title();
    }

    fn run_action(&mut self, act: KeyAction) {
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

        let start = self.start_url.clone();
        self.browser.borrow_mut().navigate(&start);
        self.sync_title();
        window.request_redraw();
    }

    fn user_event(&mut self, _loop: &ActiveEventLoop, ev: ShellEvent) {
        {
            let mut b = self.browser.borrow_mut();
            match ev {
                ShellEvent::Loaded {
                    url,
                    body,
                    final_url,
                    status,
                } => {
                    b.ingest_document(&url, body, final_url, status);
                    if self.screenshot.is_some() {
                        self.doc_loaded = true;
                        // grace period for late images
                        self.capture_wait = Some(
                            std::time::Instant::now() + std::time::Duration::from_millis(1200),
                        );
                    }
                }
                ShellEvent::Failed { url, error } => {
                    b.loading = false;
                    b.status = format!("failed: {error}");
                    let page = format!(
                        "<html><body><h1>Couldn't load {url}</h1>\
                         <p><strong>{error}</strong></p>\
                         <p><a href=\"about:welcome\">back to welcome</a></p></body></html>"
                    );
                    b.ingest_document(&url, page.clone(), url.clone(), 0);
                }
                ShellEvent::ImageLoaded { src, bytes } => {
                    b.on_image_loaded(&src, &bytes);
                }
                ShellEvent::ScriptLoaded { code } => {
                    drop(b);
                    if let Err(e) = self.js.borrow().run_code(&code) {
                        eprintln!("[js] external script error: {e}");
                    }
                    self.after_js_mutation();
                    self.sync_title();
                    self.request_frame();
                    return;
                }
                ShellEvent::StylesheetLoaded { css } => {
                    drop(b);
                    let sheet = uf_css::Stylesheet::parse(&css);
                    self.browser.borrow_mut().extra_sheets.push(sheet);
                    self.browser.borrow_mut().relayout();
                    self.request_frame();
                    return;
                }
            }
        }
        // run inline scripts + queue externals and external stylesheets
        let externals = js::run_page_scripts(&self.js, &self.browser);
        for src in externals {
            let proxy = self.proxy.clone();
            std::thread::spawn(move || match uf_net::fetch(&src) {
                Ok(resp) => {
                    let _ = proxy.send_event(ShellEvent::ScriptLoaded { code: resp.body });
                }
                Err(e) => eprintln!("[js] failed to fetch script {src}: {e}"),
            });
        }
        let css_links = {
            let b = self.browser.borrow();
            b.doc
                .as_ref()
                .map(|d| browser::collect_stylesheet_links(&d.dom, &d.url))
                .unwrap_or_default()
        };
        for href in css_links {
            let proxy = self.proxy.clone();
            std::thread::spawn(move || match uf_net::fetch(&href) {
                Ok(resp) => {
                    let _ = proxy.send_event(ShellEvent::StylesheetLoaded { css: resp.body });
                }
                Err(e) => eprintln!("[css] failed to fetch stylesheet {href}: {e}"),
            });
        }
        self.after_js_mutation();
        self.sync_title();
        self.request_frame();
        let _ = _loop;
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                if self.exit_requested {
                    event_loop.exit();
                    return;
                }
                if self.need_layout {
                    self.need_layout = false;
                    self.browser.borrow_mut().relayout();
                }
                self.paint_and_present();
            }
            WindowEvent::Resized(size) => {
                let scale = self
                    .window
                    .as_ref()
                    .map(|w| w.scale_factor())
                    .unwrap_or(1.0);
                self.browser
                    .borrow_mut()
                    .resize(size.width, size.height, scale as f32);
                self.request_frame();
            }
            WindowEvent::ModifiersChanged(mods) => self.modifiers = mods,
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x as f32, position.y as f32);
                if let Some(w) = &self.window {
                    let over_link = self.browser.borrow().link_at(self.cursor.0, self.cursor.1);
                    w.set_cursor(if over_link.is_some() {
                        CursorIcon::Pointer
                    } else {
                        CursorIcon::Default
                    });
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
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if state == ElementState::Pressed && button == MouseButton::Left {
                    let (mx, my) = self.cursor;
                    let (s, in_bar, over_scrollbar, link, target_id) = {
                        let b = self.browser.borrow();
                        let page_y = my - OMNIBOX_H * b.scale + b.scroll;
                        let target = b
                            .doc
                            .as_ref()
                            .and_then(|d| node_at(&d.layout.root, mx, page_y));
                        (
                            b.scale,
                            my < OMNIBOX_H * b.scale,
                            mx >= b.viewport.0 as f32 - SCROLLBAR_W * b.scale,
                            b.link_at(mx, my),
                            target,
                        )
                    };
                    if in_bar {
                        self.browser.borrow_mut().omnibox_focus = true;
                        self.sync_title();
                        self.request_frame();
                    } else if over_scrollbar {
                        let mut b = self.browser.borrow_mut();
                        let content = b.content_height();
                        let view = b.page_view_h();
                        if content > view {
                            let track = view;
                            let thumb_h = (view / content * track).clamp(30.0 * s, track);
                            let max_off = (content - view).max(1.0);
                            let rel = ((my - OMNIBOX_H * s) / (track - thumb_h)).clamp(0.0, 1.0);
                            b.scroll = rel * max_off;
                        }
                        drop(b);
                        self.request_frame();
                    } else {
                        // dispatch click through the DOM (JS may preventDefault)
                        let mut prevent = false;
                        if let Some(id) = target_id {
                            let node = {
                                let b = self.browser.borrow();
                                b.doc.as_ref().and_then(|d| find_node_by_id(&d.dom, id))
                            };
                            if let Some(node) = node {
                                self.js.borrow_mut().dispatch(
                                    "click",
                                    &node,
                                    mx as f64,
                                    my as f64,
                                    &self.browser,
                                );
                                prevent = self.js.borrow().prevent_default.get();
                                self.after_js_mutation();
                            }
                        }
                        if prevent {
                            self.sync_title();
                            self.request_frame();
                        } else if let Some(link) = link {
                            self.browser.borrow_mut().navigate(&link.href);
                            self.sync_title();
                            self.request_frame();
                        } else {
                            let mut b = self.browser.borrow_mut();
                            if b.omnibox_focus {
                                b.omnibox_focus = false;
                                self.sync_title();
                                self.request_frame();
                            }
                        }
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    MouseScrollDelta::PixelDelta(pos) => pos.y as f32,
                    MouseScrollDelta::LineDelta(_, ly) => ly * 48.0,
                };
                {
                    let mut b = self.browser.borrow_mut();
                    b.scroll -= dy * b.scale;
                    b.clamp_scroll();
                }
                self.request_frame();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state != ElementState::Pressed {
                    return;
                }
                let ctrl = self.modifiers.state().control_key();
                let alt = self.modifiers.state().alt_key();
                let omnibox_focus = self.browser.borrow().omnibox_focus;
                let action = if omnibox_focus {
                    match &event.logical_key {
                        Key::Named(NamedKey::Enter) => {
                            Some(KeyAction::Navigate(self.browser.borrow().url_bar.clone()))
                        }
                        Key::Named(NamedKey::Escape) => Some(KeyAction::BlurBar),
                        Key::Named(NamedKey::Backspace) => Some(KeyAction::BarBackspace),
                        Key::Named(_) => None,
                        Key::Character(s) => {
                            if !ctrl && !alt {
                                Some(KeyAction::BarPush(s.to_string()))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                } else {
                    match &event.logical_key {
                        Key::Named(NamedKey::ArrowDown) => Some(KeyAction::Scroll(120.0)),
                        Key::Named(NamedKey::ArrowUp) => Some(KeyAction::Scroll(-120.0)),
                        Key::Named(NamedKey::PageDown) => Some(KeyAction::ScrollPage(1.0)),
                        Key::Named(NamedKey::PageUp) => Some(KeyAction::ScrollPage(-1.0)),
                        Key::Named(NamedKey::Home) => Some(KeyAction::ScrollTop),
                        Key::Named(NamedKey::End) => Some(KeyAction::ScrollBottom),
                        Key::Named(NamedKey::F5) => Some(KeyAction::Reload),
                        Key::Named(NamedKey::ArrowLeft) if alt => Some(KeyAction::Back),
                        Key::Named(NamedKey::ArrowRight) if alt => Some(KeyAction::Forward),
                        Key::Character(c) if c == "l" && ctrl => Some(KeyAction::FocusBar),
                        Key::Character(c) if c == "r" && ctrl => Some(KeyAction::Reload),
                        _ => None,
                    }
                };
                if let Some(act) = action {
                    self.run_action(act);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.exit_requested {
            event_loop.exit();
            return;
        }
        // JS timers
        let due = self.js.borrow_mut().take_due();
        for (_id, interval, func) in &due {
            let f = func.clone();
            let res = self
                .js
                .borrow()
                .interp
                .borrow_mut()
                .call_value(&f, vec![], None);
            if let Err(e) = res {
                eprintln!("[js] timer error: {e}");
            }
            if let Some(ms) = interval {
                self.js.borrow_mut().set_timer(f.clone(), *ms, Some(*ms));
            }
        }
        if !due.is_empty() {
            self.after_js_mutation();
            self.sync_title();
            self.request_frame();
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
            let settled = self.browser.borrow().pending_images.is_empty();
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

// find a DOM node by id (small helper; dom::find_by_id needs the root)
fn find_node_by_id(root: &uf_dom::NodeRef, id: uf_dom::NodeId) -> Option<uf_dom::NodeRef> {
    uf_dom::walk(root).into_iter().find(|n| n.borrow().id == id)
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
    let browser = Rc::new(RefCell::new(Browser::new(proxy.clone())));
    let js = JsState::new(&browser);

    let app = App {
        browser,
        proxy: proxy.clone(),
        window: None,
        context: None,
        surface: None,
        js,
        cursor: (0.0, 0.0),
        modifiers: Default::default(),
        screenshot,
        screenshot_done: false,
        start_url,
        need_layout: false,
        exit_requested: false,
        doc_loaded: false,
        capture_wait: None,
        capture_now: false,
    };

    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = app;
    event_loop.run_app(&mut app).expect("run");
}
