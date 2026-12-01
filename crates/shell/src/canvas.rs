//! The 2D context of a `<canvas>`: what `canvas.getContext('2d')` hands a
//! script. Its styles live on the canvas's commands — the state a draw is
//! made under, see `uf_layout::CanvasCommands` — and its drawing methods
//! record there, for the renderer to replay.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use uf_css::Color;
use uf_dom::{Node, NodeId, NodeRef};
use uf_js::{Array, Object, Value};
use uf_layout::{
    parse_font, CanvasBitmap, CanvasCommands, CanvasFont, CanvasLineCap, CanvasLineJoin,
    CanvasTextAlign, CanvasTextBaseline, Gradient, GradientKind, Matrix, PaintStyle,
};

use crate::js::{native, text, JsRef, JsState, Proxy};

/// What the page's canvas contexts keep, on the JS state.
#[derive(Default)]
pub(crate) struct Canvases {
    /// a canvas's context façade, by the canvas element's id
    context_of: RefCell<HashMap<NodeId, NodeRef>>,
    /// the gradients the page made, by the number its `CanvasGradient`
    /// object carries
    gradients: RefCell<HashMap<u32, Rc<RefCell<Gradient>>>>,
    next_gradient: Cell<u32>,
    /// the images `drawImage` has painted, by store key: one bitmap each,
    /// however many draws use it
    bitmaps: RefCell<HashMap<String, Rc<CanvasBitmap>>>,
}

impl Canvases {
    /// Forget the previous document's contexts, gradients and bitmaps.
    pub(crate) fn reset(&self) {
        self.context_of.borrow_mut().clear();
        self.gradients.borrow_mut().clear();
        self.bitmaps.borrow_mut().clear();
    }

    /// The bitmap an image was turned into for `drawImage`, by its store key.
    fn bitmap_of(&self, src: &str) -> Option<Rc<CanvasBitmap>> {
        self.bitmaps.borrow().get(src).cloned()
    }

    /// Whether nothing is kept.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.context_of.borrow().is_empty()
            && self.gradients.borrow().is_empty()
            && self.bitmaps.borrow().is_empty()
    }
}

/// `canvas.getContext('2d')`: the canvas's one context. `Err` for any other
/// kind of context.
pub(crate) fn context(js: &JsState, canvas: &NodeRef, kind: &str) -> Result<Value, String> {
    if kind != "2d" {
        return Err(format!("TypeError: {kind:?} contexts are not supported"));
    }
    let id = canvas.borrow().id;
    if let Some(proxy) = js.canvas.context_of.borrow().get(&id).cloned() {
        return Ok(Value::DomNode(proxy));
    }
    let proxy = Node::element("__context2d");
    js.proxies
        .borrow_mut()
        .insert(proxy.borrow().id, Proxy::Context(canvas.clone()));
    js.canvas.context_of.borrow_mut().insert(id, proxy.clone());
    // the canvas's own commands, made on first use. This runs once per canvas,
    // and the first time can be after the boxes were laid out: relayout, so
    // the canvas's box picks the commands up for the renderer
    let mut browser = js.browser.borrow_mut();
    browser
        .canvases
        .entry(id)
        .or_insert_with(|| Rc::new(RefCell::new(CanvasCommands::new())));
    browser.needs_relayout = true;
    Ok(Value::DomNode(proxy))
}

/// An attribute of an element changed: a canvas made a different size starts
/// its drawing over, with its context back to the state it began in.
pub(crate) fn attribute_changed(node: &NodeRef, name: &str, js: &JsState) {
    let resized = matches!(name, "width" | "height") && uf_dom::tag_name(node) == "canvas";
    if !resized {
        return;
    }
    let id = node.borrow().id;
    let browser = js.browser.borrow();
    if let Some(commands) = browser.canvases.get(&id) {
        commands.borrow_mut().clear();
        js.repaint.set(true);
    }
}

/// The commands of the canvas `canvas`'s context draws into.
fn commands_for(js: &JsState, canvas: &NodeRef) -> Option<Rc<RefCell<CanvasCommands>>> {
    let id = canvas.borrow().id;
    js.browser.borrow().canvases.get(&id).cloned()
}

/// What a script hands a style: a colour, or a gradient object it made.
/// `None` for anything the context cannot read (it then keeps its style).
fn paint_style(js: &JsState, value: &Value) -> Option<PaintStyle> {
    match value {
        Value::Object(object) => {
            let Value::Num(number) = object.borrow().get(GRADIENT_ID) else {
                return None;
            };
            // a gradient's number, if it is one
            if !(number.is_finite() && number >= 1.0 && number.fract() == 0.0) {
                return None;
            }
            let number = number as u32;
            js.canvas
                .gradients
                .borrow()
                .get(&number)
                .cloned()
                .map(PaintStyle::Gradient)
        }
        other => canvas_colour(&other.str_value()).map(PaintStyle::Color),
    }
}

/// The property a gradient object carries: the number it was registered as.
const GRADIENT_ID: &str = "__gradient";

/// A colour as a page writes it on a canvas (`#rgb`, a name, a function);
/// `None` for anything else.
fn canvas_colour(value: &str) -> Option<Color> {
    let value = value.trim();
    if value.is_empty() || value == "none" {
        return None;
    }
    uf_css::parse_color(value)
}

/// A style as the context reads it back: `#rrggbb` for an opaque colour,
/// `rgba(...)` otherwise.
fn style_css(style: &PaintStyle) -> String {
    match style {
        PaintStyle::Color(c) => colour_css(*c),
        PaintStyle::Gradient(_) => "[object CanvasGradient]".to_string(),
    }
}

fn colour_css(c: Color) -> String {
    if c.a == 255 {
        format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
    } else {
        format!(
            "rgba({}, {}, {}, {})",
            c.r,
            c.g,
            c.b,
            uf_js::fmt_num(f64::from(c.a) / 255.0)
        )
    }
}

/// The argument `i` as a canvas number. One that is missing or not a number
/// is NaN, which the commands read as nothing to draw.
fn num(args: &[Value], i: usize) -> f32 {
    args.get(i).map(|v| v.num()).unwrap_or(f64::NAN) as f32
}

/// The fill rule an argument asks for: even-odd when it says so, the
/// nonzero rule otherwise.
fn even_odd(args: &[Value]) -> bool {
    args.first().map(|v| v.str_value()).as_deref() == Some("evenodd")
}

/// A method of the context: `call`, on the canvas's commands, when the script
/// calls it. What it reports is the script's error; a frame is asked for.
fn method<F>(js: &JsRef, commands: &Rc<RefCell<CanvasCommands>>, call: F) -> Value
where
    F: Fn(&mut CanvasCommands, &[Value]) -> Result<(), String> + 'static,
{
    let commands = Rc::clone(commands);
    let js = Rc::clone(js);
    native("canvas", move |_it, args| {
        call(&mut commands.borrow_mut(), &args)?;
        js.borrow().repaint.set(true);
        Ok(Value::Undefined)
    })
}

/// The context's properties and methods.
pub(crate) fn get(canvas: &NodeRef, key: &str, js: &JsRef) -> Result<Value, String> {
    let engine = js.borrow();
    let Some(commands) = commands_for(&engine, canvas) else {
        return Err("TypeError: the canvas is gone".to_string());
    };
    let style = commands.borrow().state().clone();
    Ok(match key {
        "canvas" => Value::DomNode(canvas.clone()),
        "fillStyle" => text(style_css(&style.fill)),
        "strokeStyle" => text(style_css(&style.stroke)),
        "lineWidth" => Value::Num(f64::from(style.line_width)),
        "lineCap" => text(style.line_cap.name()),
        "lineJoin" => text(style.line_join.name()),
        "miterLimit" => Value::Num(f64::from(style.miter_limit)),
        "lineDashOffset" => Value::Num(f64::from(style.line_dash_offset)),
        "font" => text(style.font.css),
        "textAlign" => text(style.text_align.name()),
        "textBaseline" => text(style.text_baseline.name()),
        "globalAlpha" => Value::Num(f64::from(style.global_alpha)),
        "getLineDash" => {
            let dash = Value::Array(Array::new(
                style
                    .line_dash
                    .iter()
                    .map(|d| Value::Num(f64::from(*d)))
                    .collect(),
            ));
            native("getLineDash", move |_it, _args| Ok(dash.clone()))
        }
        "getTransform" => {
            let transform = style.transform;
            native("getTransform", move |_it, _args| {
                Ok(transform_object(&transform))
            })
        }

        // ---- the state `save()` keeps
        "save" => method(js, &commands, |c, _| {
            c.save();
            Ok(())
        }),
        "restore" => method(js, &commands, |c, _| {
            c.restore();
            Ok(())
        }),
        "setLineDash" => method(js, &commands, |c, args| {
            let Some(Value::Array(dash)) = args.first() else {
                return Err("TypeError: The provided value is not of type 'sequence'.".to_string());
            };
            let dash: Vec<f32> = dash.borrow().iter().map(|v| v.num() as f32).collect();
            c.set_line_dash(dash);
            Ok(())
        }),

        // ---- the transform
        "setTransform" | "transform" => {
            let setting = key == "setTransform";
            method(js, &commands, move |c, args| {
                let m = matrix_of(args);
                if setting {
                    c.set_transform(m);
                } else {
                    c.transform(m);
                }
                Ok(())
            })
        }
        "translate" => method(js, &commands, |c, args| {
            c.translate(num(args, 0), num(args, 1));
            Ok(())
        }),
        "scale" => method(js, &commands, |c, args| {
            c.scale(num(args, 0), num(args, 1));
            Ok(())
        }),
        "rotate" => method(js, &commands, |c, args| {
            c.rotate(num(args, 0));
            Ok(())
        }),
        "resetTransform" => method(js, &commands, |c, _| {
            c.reset_transform();
            Ok(())
        }),

        // ---- the path
        "beginPath" => method(js, &commands, |c, _| {
            c.begin_path();
            Ok(())
        }),
        "closePath" => method(js, &commands, |c, _| {
            c.close_path();
            Ok(())
        }),
        "moveTo" => method(js, &commands, |c, args| {
            c.move_to(num(args, 0), num(args, 1));
            Ok(())
        }),
        "lineTo" => method(js, &commands, |c, args| {
            c.line_to(num(args, 0), num(args, 1));
            Ok(())
        }),
        "rect" => method(js, &commands, |c, args| {
            c.rect(num(args, 0), num(args, 1), num(args, 2), num(args, 3));
            Ok(())
        }),
        "arc" => method(js, &commands, |c, args| {
            c.arc(
                num(args, 0),
                num(args, 1),
                num(args, 2),
                num(args, 3),
                num(args, 4),
                flag(args, 5),
            )
        }),
        "ellipse" => method(js, &commands, |c, args| {
            c.ellipse(
                num(args, 0),
                num(args, 1),
                num(args, 2),
                num(args, 3),
                num(args, 4),
                num(args, 5),
                num(args, 6),
                flag(args, 7),
            )
        }),
        "arcTo" => method(js, &commands, |c, args| {
            c.arc_to(
                num(args, 0),
                num(args, 1),
                num(args, 2),
                num(args, 3),
                num(args, 4),
            )
        }),
        "quadraticCurveTo" => method(js, &commands, |c, args| {
            c.quadratic_curve_to(num(args, 0), num(args, 1), num(args, 2), num(args, 3));
            Ok(())
        }),
        "bezierCurveTo" => method(js, &commands, |c, args| {
            c.bezier_curve_to(
                num(args, 0),
                num(args, 1),
                num(args, 2),
                num(args, 3),
                num(args, 4),
                num(args, 5),
            );
            Ok(())
        }),
        // ---- the draws
        "fill" => method(js, &commands, |c, args| {
            c.fill(even_odd(args));
            Ok(())
        }),
        "stroke" => method(js, &commands, |c, _| {
            c.stroke();
            Ok(())
        }),
        "clip" => method(js, &commands, |c, args| {
            c.clip(even_odd(args));
            Ok(())
        }),
        "fillRect" => method(js, &commands, |c, args| {
            c.fill_rect(num(args, 0), num(args, 1), num(args, 2), num(args, 3));
            Ok(())
        }),
        "strokeRect" => method(js, &commands, |c, args| {
            c.stroke_rect(num(args, 0), num(args, 1), num(args, 2), num(args, 3));
            Ok(())
        }),
        "clearRect" => method(js, &commands, |c, args| {
            c.clear_rect(num(args, 0), num(args, 1), num(args, 2), num(args, 3));
            Ok(())
        }),
        "fillText" => method(js, &commands, |c, args| {
            c.fill_text(num(args, 1), num(args, 2), &text_arg(args), max_width(args));
            Ok(())
        }),
        "strokeText" => method(js, &commands, |c, args| {
            c.stroke_text(num(args, 1), num(args, 2), &text_arg(args), max_width(args));
            Ok(())
        }),
        "measureText" => {
            let js = Rc::clone(js);
            let canvas = canvas.clone();
            native("measureText", move |_it, args| {
                let string = text_arg(&args);
                let engine = js.borrow();
                let Some(commands) = commands_for(&engine, &canvas) else {
                    return Ok(Value::Undefined);
                };
                let (font, align) = {
                    let commands = commands.borrow();
                    let state = commands.state();
                    (state.font.clone(), state.text_align)
                };
                let browser = engine.browser.borrow();
                let mut text = browser.text.borrow_mut();
                let metrics = uf_render::measure_text(&mut text, &font, &string, align);
                Ok(metrics_object(&metrics, &font))
            })
        }
        "createLinearGradient" => gradient(js, &commands, linear_kind),
        "createRadialGradient" => gradient(js, &commands, radial_kind),
        "drawImage" => {
            let js = Rc::clone(js);
            let canvas = canvas.clone();
            native("drawImage", move |_it, args| {
                let bitmap = match image_arg(&js, args.first()) {
                    Err(bad) => return Err(bad),
                    Ok(None) => return Ok(Value::Undefined),
                    Ok(Some(bitmap)) => bitmap,
                };
                let engine = js.borrow();
                let Some(commands) = commands_for(&engine, &canvas) else {
                    return Ok(Value::Undefined);
                };
                let mut commands = commands.borrow_mut();
                match args.len() {
                    // (image, dx, dy)
                    0..=3 => commands.draw_image(&bitmap, num(&args, 1), num(&args, 2))?,
                    // (image, dx, dy, dw, dh)
                    4..=5 => commands.draw_image_scaled(
                        &bitmap,
                        num(&args, 1),
                        num(&args, 2),
                        some_num(&args, 3),
                        some_num(&args, 4),
                    )?,
                    // (image, sx, sy, sw, sh, dx, dy, dw, dh)
                    _ => commands.draw_image_part(
                        &bitmap,
                        Some(uf_layout::Rect {
                            x: num(&args, 1),
                            y: num(&args, 2),
                            w: num(&args, 3),
                            h: num(&args, 4),
                        }),
                        num(&args, 5),
                        num(&args, 6),
                        some_num(&args, 7),
                        some_num(&args, 8),
                    )?,
                }
                engine.repaint.set(true);
                Ok(Value::Undefined)
            })
        }
        _ => return Ok(Value::Undefined),
    })
}

/// The number of `args[i]`, or `None` when it is missing or explicitly
/// undefined (`drawImage`'s optional widths).
fn some_num(args: &[Value], i: usize) -> Option<f32> {
    match args.get(i) {
        None | Some(Value::Undefined) => None,
        Some(v) => Some(v.num() as f32),
    }
}

/// The image a `drawImage()` is given: the pixels of the `<img>` element it
/// names, as the store holds them. An element that is not an image, or one
/// whose image is not in (not loaded, or nothing to show), draws nothing, as
/// the spec returns; one that is not an element at all is the spec's
/// TypeError. A canvas as the source is not taken yet — it draws nothing
/// (the canvas's own pixels are not kept in a form this can read).
fn image_arg(js: &JsRef, arg: Option<&Value>) -> Result<Option<Rc<CanvasBitmap>>, String> {
    let Some(Value::DomNode(node)) = arg else {
        return Err(
            "TypeError: The provided value is not of type '(CanvasImageSource or ...)'."
                .to_string(),
        );
    };
    let tag = uf_dom::tag_name(node);
    if tag != "img" {
        return Ok(None);
    }
    let src = uf_dom::attr(node, "src").unwrap_or_default();
    let src = src.trim();
    if src.is_empty() {
        return Ok(None);
    }
    // one bitmap per store key, however many draws and elements use it
    if let Some(bitmap) = js.borrow().canvas.bitmap_of(src) {
        return Ok((!bitmap.is_empty()).then_some(bitmap));
    }
    let engine = js.borrow();
    let (dims, rgba) = {
        let browser = engine.browser.borrow();
        match browser.images.images.get(src) {
            Some(image) if image.width > 0 && image.height > 0 => {
                ((image.width, image.height), image.rgba.clone())
            }
            _ => return Ok(None),
        }
    };
    let bitmap = Rc::new(CanvasBitmap {
        width: dims.0,
        height: dims.1,
        rgba: Rc::new(rgba),
    });
    engine
        .canvas
        .bitmaps
        .borrow_mut()
        .insert(src.to_string(), Rc::clone(&bitmap));
    Ok(Some(bitmap))
}

/// The text a drawing call is given, as a string.
fn text_arg(args: &[Value]) -> String {
    args.first().map(|v| v.str_value()).unwrap_or_default()
}

/// The width a text call squeezes its text into, when it was given one.
fn max_width(args: &[Value]) -> Option<f32> {
    args.get(3)
        .filter(|v| !matches!(v, Value::Undefined))
        .map(|v| v.num() as f32)
}

/// The context's style writes. A value the context cannot read changes
/// nothing, as the spec has it.
pub(crate) fn set(js: &JsRef, canvas: &NodeRef, key: &str, value: &Value) -> Result<(), String> {
    let engine = js.borrow();
    let Some(commands) = commands_for(&engine, canvas) else {
        return Ok(());
    };
    let mut commands = commands.borrow_mut();
    let number = value.num() as f32;
    let keyword = value.str_value();
    match key {
        "fillStyle" => {
            if let Some(style) = paint_style(&engine, value) {
                commands.set_fill_style(style);
            }
        }
        "strokeStyle" => {
            if let Some(style) = paint_style(&engine, value) {
                commands.set_stroke_style(style);
            }
        }
        "lineWidth" => commands.set_line_width(number),
        "lineCap" => {
            if let Some(cap) = CanvasLineCap::from_name(&keyword) {
                commands.set_line_cap(cap);
            }
        }
        "lineJoin" => {
            if let Some(join) = CanvasLineJoin::from_name(&keyword) {
                commands.set_line_join(join);
            }
        }
        "miterLimit" => commands.set_miter_limit(number),
        "lineDashOffset" => commands.set_line_dash_offset(number),
        "font" => {
            if let Some(font) = parse_font(&keyword) {
                commands.set_font(font);
            }
        }
        "textAlign" => {
            if let Some(align) = CanvasTextAlign::from_name(&keyword) {
                commands.set_text_align(align);
            }
        }
        "textBaseline" => {
            if let Some(baseline) = CanvasTextBaseline::from_name(&keyword) {
                commands.set_text_baseline(baseline);
            }
        }
        "globalAlpha" => commands.set_global_alpha(number),
        _ => {}
    }
    Ok(())
}

/// What `measureText()` reports: the advance and the glyphs' box, and the
/// baselines a text can be placed by (all from the alphabetic one, down
/// positive).
fn metrics_object(metrics: &uf_render::TextMetrics, font: &CanvasFont) -> Value {
    let object = Object::default();
    let em = font.spec.size_px;
    let put = |name: &str, n: f32| object.borrow_mut().set(name, Value::Num(f64::from(n)));
    put("width", metrics.width);
    put("actualBoundingBoxLeft", metrics.left);
    put("actualBoundingBoxRight", metrics.right);
    put("actualBoundingBoxAscent", metrics.ascent);
    put("actualBoundingBoxDescent", metrics.descent);
    put("fontBoundingBoxAscent", metrics.font_ascent);
    put("fontBoundingBoxDescent", metrics.font_descent);
    put("emHeightAscent", -metrics.font_ascent);
    put("emHeightDescent", metrics.font_descent);
    put("hangingBaseline", -0.8 * em);
    put("alphabeticBaseline", 0.0);
    put("ideographicBaseline", metrics.font_descent);
    Value::Object(object)
}

/// The line `createLinearGradient()` is given; `Err` for a point that is not a
/// number.
fn linear_kind(args: &[Value]) -> Result<GradientKind, String> {
    let (x0, y0, x1, y1) = (num(args, 0), num(args, 1), num(args, 2), num(args, 3));
    if ![x0, y0, x1, y1].iter().all(|v| v.is_finite()) {
        return Err("TypeError: The provided double value is non-finite.".to_string());
    }
    Ok(GradientKind::Linear { x0, y0, x1, y1 })
}

/// `createRadialGradient()`'s two circles; `Err` for a negative radius.
fn radial_kind(args: &[Value]) -> Result<GradientKind, String> {
    let (x0, y0, r0, x1, y1, r1) = (
        num(args, 0),
        num(args, 1),
        num(args, 2),
        num(args, 3),
        num(args, 4),
        num(args, 5),
    );
    if ![x0, y0, r0, x1, y1, r1].iter().all(|v| v.is_finite()) {
        return Err("TypeError: The provided double value is non-finite.".to_string());
    }
    if r0 < 0.0 || r1 < 0.0 {
        let negative = if r0 < 0.0 { r0 } else { r1 };
        return Err(format!(
            "IndexSizeError: The radius provided ({negative}) is negative."
        ));
    }
    Ok(GradientKind::Radial {
        x0,
        y0,
        r0,
        x1,
        y1,
        r1,
    })
}

/// `createLinearGradient()`/`createRadialGradient()`: an object with
/// `addColorStop`, standing for a gradient in the space the context has now.
fn gradient(
    js: &JsRef,
    commands: &Rc<RefCell<CanvasCommands>>,
    kind: fn(&[Value]) -> Result<GradientKind, String>,
) -> Value {
    let js = Rc::clone(js);
    let commands = Rc::clone(commands);
    native("createGradient", move |_it, args| {
        let kind = kind(&args)?;
        // a gradient stays where it was made, whatever the context does after
        let space = commands.borrow().state().transform;
        let gradient = Rc::new(RefCell::new(Gradient {
            kind,
            stops: Vec::new(),
            space,
        }));
        let number = {
            let engine = js.borrow();
            let number = engine.canvas.next_gradient.get() + 1;
            engine.canvas.next_gradient.set(number);
            engine
                .canvas
                .gradients
                .borrow_mut()
                .insert(number, Rc::clone(&gradient));
            number
        };
        let object = Object::default();
        object
            .borrow_mut()
            .set(GRADIENT_ID, Value::Num(f64::from(number)));
        object
            .borrow_mut()
            .set("addColorStop", add_color_stop(&gradient));
        Ok(Value::Object(object))
    })
}

/// A gradient's `addColorStop()`: `Err` for an offset outside 0..1 or a
/// colour it cannot read, as the spec throws.
fn add_color_stop(gradient: &Rc<RefCell<Gradient>>) -> Value {
    let gradient = Rc::clone(gradient);
    native("addColorStop", move |_it, args| {
        let offset = f64::from(num(&args, 0));
        if !(offset.is_finite() && (0.0..=1.0).contains(&offset)) {
            return Err(format!(
                "IndexSizeError: The offset provided ({}) is outside the range [0.0, 1.0].",
                uf_js::fmt_num(offset)
            ));
        }
        let colour = args.get(1).map(|v| v.str_value()).unwrap_or_default();
        let Some(colour) = canvas_colour(&colour) else {
            return Err(format!(
                "SyntaxError: The value provided ('{colour}') could not be parsed as a color."
            ));
        };
        gradient.borrow_mut().add_color_stop(offset as f32, colour);
        Ok(Value::Undefined)
    })
}

/// The argument `i` as a yes or no (missing: no).
fn flag(args: &[Value], i: usize) -> bool {
    args.get(i).map(|v| v.truthy()).unwrap_or(false)
}

/// The transform the arguments give: six numbers in the canvas's order, or
/// an object carrying them under their names (a `DOMMatrix`, or the object
/// another context's `getTransform()` gave).
fn matrix_of(args: &[Value]) -> Matrix {
    if let Some(Value::Object(object)) = args.first() {
        let object = object.borrow();
        let member = |name: &str, default: f32| match object.get(name) {
            Value::Undefined => default,
            v => v.num() as f32,
        };
        return Matrix {
            a: member("a", 1.0),
            b: member("b", 0.0),
            c: member("c", 0.0),
            d: member("d", 1.0),
            e: member("e", 0.0),
            f: member("f", 0.0),
        };
    }
    Matrix {
        a: num(args, 0),
        b: num(args, 1),
        c: num(args, 2),
        d: num(args, 3),
        e: num(args, 4),
        f: num(args, 5),
    }
}

/// A transform as `getTransform()` reports it: a `DOMMatrix`'s numbers, and
/// what it is.
fn transform_object(m: &Matrix) -> Value {
    let object = Object::default();
    for (name, n) in [
        ("a", m.a),
        ("b", m.b),
        ("c", m.c),
        ("d", m.d),
        ("e", m.e),
        ("f", m.f),
    ] {
        object.borrow_mut().set(name, Value::Num(f64::from(n)));
    }
    object.borrow_mut().set("is2D", Value::Bool(true));
    object
        .borrow_mut()
        .set("isIdentity", Value::Bool(*m == Matrix::IDENTITY));
    Value::Object(object)
}
