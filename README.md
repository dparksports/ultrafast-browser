# ultrafast-browser

A from-scratch HTML/CSS/JS rendering engine in Rust, wrapped in a native Win32-class
shell. No WebView2, no Chromium, no Electron. One window, one URL bar, one engine —
ours.

## Architecture

```
crates/
├── uf-dom       DOM tree (Rc<RefCell<Node>>)
├── uf-html      HTML5 tokenizer + tree builder (the spec's insertion modes; 87.6% of html5lib)
├── uf-css       CSS tokenizer, parser, selectors, cascade, UA stylesheet, custom properties, calc(), media queries
├── uf-text      Text shaping via cosmic-text (word-level, cached)
├── uf-layout    Block + inline layout, inline-block, flexbox, grid, tables, floats, overflow clipping + scroll containers, positioned and sticky boxes
├── uf-svg       An inline <svg> element as a picture: path data, shapes, transforms, viewBox, use/defs/symbol
├── uf-render    CPU rasterizer (tiny-skia): boxes, borders, gradients, text, images, SVG pictures, clipping, stacking
├── uf-net       HTTP (reqwest/rustls), file:// and data: URLs, cookie jar, cache, request API, WebSocket codec + transport, storage
├── uf-js        ES2020 parser + a tree-walking interpreter (lexer, parser, evaluator)
└── shell        winit + softbuffer window, omnibox, scrolling, links, events, focus, DOM, network, history + URL bindings
tools/           local CI for cmd.exe, screenshot regression harness
```

## Build & run

Building from source is the documented path (Rust stable with MSVC, or the
windows-gnu toolchain as below). A prebuilt Windows x64 zip
(`ultrafast-v<version>-windows-x64.zip`) also ships on the
[releases](https://github.com/dparksports/ultrafast-browser/releases) page.

```bash
cargo run --release -p ultrafast                      # opens about:welcome
cargo run --release -p ultrafast -- https://example.com
cargo run --release -p ultrafast -- file:///C:/path/to/page.html
ultrafast --screenshot <url> <out.png>                # render once and exit
```

## Local CI

```bash
./ci.sh          # bash: fmt --check + clippy -D warnings + tests + build
tools\ci.cmd     # cmd.exe: the same pipeline
```

On Windows without MSVC, point them at a gnu toolchain and a C compiler:

```bat
rustup toolchain install stable-x86_64-pc-windows-gnu
set UF_TOOLCHAIN=stable-x86_64-pc-windows-gnu
set UF_MINGW_BIN=C:\path\to\mingw64\bin
tools\ci.cmd
```

### Conformance ratchets

Standard suites run as ordinary tests. Each has a baseline pass count baked
in, so a change that lowers the number fails CI and a change that raises it is
asked to raise the baseline too.

| Suite | Covers | CI ratchet (baked into the test) | Run |
|---|---|---|---|
| html5lib tree-construction (vendored under `crates/uf-html/tests/data`) | HTML parser | ≥ 1,550 pass (`BASELINE` in `html5lib.rs`) | `cargo test -p uf-html --test html5lib -- --nocapture` |
| real-world JS bundles (opt-in: `UF_JS_CORPUS`) | JS parser | every bundle in the corpus must parse | see below |
| test262, parse (opt-in: `TEST262_PATH`) | JS parser | ≥ 48,300 sources (`PARSE_BASELINE`) | see below |
| test262, run (opt-in: `TEST262_PATH`) | JS engine | ≥ 34,600 sources (`BASELINE`) | see below |

The ratchets are minimums, not current totals; the counts the author last
recorded when shipping v0.17.0 (1,569/1,792 html5lib, 48,839/49,132 parse,
34,684/102,529 run, 22/22 corpus bundles) are noted in the release notes, not
committed as test output here.

For the opt-in suites, unzip
`https://github.com/tc39/test262/archive/refs/main.zip` anywhere and point
`TEST262_PATH` at the checkout; `TEST262_MODE=parse` runs the parse ratchet
instead of the execution one:

```bat
set TEST262_PATH=C:\path\to\test262
cargo test --release -p uf-js --test test262 -- --nocapture
set UF_JS_CORPUS=C:\path\to\corpus
cargo test --release -p uf-js --test corpus -- --nocapture
```

`UF_JS_CORPUS` is a directory of real minified bundles (React, Vue, jQuery,
the TypeScript compiler, ...), fetched from a CDN and parsed, never run. Both
suites are skipped when the variable is unset; use a release build, the
execution suite takes a quarter of an hour in a debug one.

### Screenshot regression

`tools\shots.ps1` renders every demo page at the repo root plus the welcome page
and compares each capture with its baseline pixel by pixel:

```powershell
powershell -File tools\shots.ps1 -Update    # record the baselines
powershell -File tools\shots.ps1            # compare (exit 1 on a difference)
```

Baselines depend on installed fonts, so they live under `target/` and are not
committed.

## Status / milestones

| M | What | Status |
|---|------|--------|
| M0 | DOM + HTML parser + net + window | ✅ |
| M1 | Block layout + paint + scroll + links | ✅ |
| M2 | CSS cascade, selectors, UA sheet | ✅ |
| M3 | Shaped text (cosmic-text), inline layout, images | ✅ |
| M4 | JS interpreter + DOM bindings + events | ✅ |
| M5 | Flexbox: grow/shrink/basis with the automatic minimum, align-items/self, wrap + align-content, order, reversed axes | ✅ |
| M6 | Foundation: document-order scripts, cookies + cache, navigation epochs, script budget, conformance ratchets | ✅ |
| M7 | Spec HTML tree construction, ES2020 grammar, CSS coverage (custom properties, calc(), media queries, clipping, gradients, stacking), events + focus + DOM API, net groundwork (request API, WebSocket codec, storage) | ✅ |
| M8 | Network APIs for pages: XMLHttpRequest, WebSocket (its own TLS transport), localStorage + sessionStorage | ✅ |
| M9 | Positioning to the rule (containing block, shrink to fit, scroll range); inline-block; form controls as boxes; scroll containers (`overflow: auto`) | ✅ |
| M10 | Layout for apps: `text-align: justify`; scroll containers in the window (wheel, hit testing, `scrollTop`); flexbox to the rule; `visibility: hidden` that keeps its room; the static position of absolute boxes | ✅ |
| M11 | Tables (automatic column sizing, spanning cells, row groups, captions); floats and `clear`; `position: sticky` | ✅ |
| M12 | Grid: track templates (`fr`, `minmax`, `repeat` incl. `auto-fill`), placement by lines, spans and the flow, `align`/`justify-self` | ✅ |
| M13 | History API (`pushState`, `replaceState`, `back`/`forward`/`go`, `popstate`), `location` methods and parts, the `URL` class with `URLSearchParams`, `postMessage` | ✅ |
| M14 | Inline SVG: shapes and paths (arcs included), groups with inherited paint, transforms, `viewBox`, `use`/`defs`/`symbol`, `currentColor` | ✅ |
| M15 | Web fonts: `@font-face` fetched and shaped through (data: URLs included), laid out again when they land | ✅ |
| M16 | Performance: image decode off the UI thread, paint-benchmark ratchet, block-level `<img>` draws | ✅ |
| M17 | `<canvas>` 2D: `getContext('2d')` with fills, rects, paths (`moveTo`/`lineTo`/`arc`), strokes and `clearRect` that reveals the page behind, replayed by the renderer at the box's attribute size | ✅ |
| M18 | Canvas 2D for charts: antialiased fills and strokes (curves, ellipses, `arcTo`; caps, joins, dashes), transforms, `save()`/`restore()`, `clip()`, linear and radial gradients, `globalAlpha`, text (`fillText`, `strokeText`, `measureText`, alignment and baselines); draws are cut off at the canvas's edge, and a canvas made a different size starts over | ✅ |
| M19 | Scripted images: `new Image(width?, height?)`, a source set by script fetched like any other, and the element told with `load` or `error` once the script's turn is over; `complete`, `naturalWidth`, `naturalHeight` | ✅ |
| M20 | `drawImage`: an image (an `<img>` the script loaded) painted onto a canvas — at its own size, scaled, or cropped from a source rectangle — under the transform, the clip and the global alpha, bilinearly sampled with its edges fading rather than smearing | ✅ |
| M21 | JS object model: the built-ins reach the page (`Array`/`Object`/`Function`/`Symbol`/`Error` and their prototypes), arrays inherit `Array.prototype`, `Object.keys/values/entries/assign/create/defineProperty/freeze/…`, Symbol with its registry and well-known constants, spec number layout and completion values; test262 execution 9,402 → 32,791 of 102,529 | ✅ |
| M22 | Regular expressions: a backtracking engine (classes, greedy/lazy/counted quantifiers with an empty-loop guard, alternation, capturing and named groups, anchors, backreferences, lookahead, `i m s u y` flags) with a step budget that turns catastrophic backtracking into a plain non-match; the `RegExp` built-in (`exec`/`test` with `lastIndex`, `toString`); regex literals; `String.match/matchAll/search/replace/split` through it; test262 execution 32,791 → 34,684 of 102,529 | ✅ |

## Known limits (by design)

No video/WebGL/animations/workers/extensions. Single
process. Canvas has no patterns, pixel access (`getImageData`/`putImageData`),
shadows or compositing modes yet, `drawImage` takes no `<canvas>` or `<video>`
source (an `<img>` only), a rotated line of text is resampled (slightly
soft), and a dashed line that runs more than a million pixels off the canvas
restarts its pattern where it is cut.
Event listeners added with `addEventListener` run before an `on*` property
handler, where the spec interleaves them by registration order.
The JS engine parses the ES2020 grammar, but
getters/setters, `class` with `extends` or fields, generators, modules and
tagged templates are not evaluated yet, `async` functions run synchronously
and there are no Promises. Regexes have no lookbehind `(?<=)` `(?<!)` or
`\p{…}` (both refuse with a catchable SyntaxError), and indices are code
points, not UTF-16 units.
`Number`/`Boolean` are plain functions (no
wrapper boxes), `Map`/`Set`/`WeakMap`/`Date`/`JSON.parse`'s reviver and
`new Function(body)`'s compilation are still placeholders, and `fetch` is
not wired into the page
yet. Until the
CORS protocol exists, XMLHttpRequest reads only the document's own origin and
data: URLs (anything else is refused without being sent, and a local file
reads nothing); a WebSocket does not report the subprotocol the server
picked and connects directly, without a proxy; a synchronous XMLHttpRequest
blocks the window, as in browsers. A `URL` is a snapshot: changing its
parts or its `searchParams` does not rewrite `href`, and it has no static
side (`canParse`, `createObjectURL`). History traversal happens at once,
not on a later task. An explicit `height`
acts as a floor when a box shows its overflow. An absolutely positioned
child of a flex container sits at the corner the items start from. A table
lays out by the automatic algorithm only (`table-layout: fixed` acts the
same), without `rowspan`, and `border-collapse: collapse` stands the
neighbours' borders side by side instead of merging them. An inline `<svg>`
draws its shapes, groups, transforms, `viewBox` and `<use>` of a `<symbol>`
or `<defs>` — but no text, images, gradients (a paint by `url()` paints
nothing), clipping, masking or filters, and a stylesheet beyond the
element's own `style` reaches nothing inside it. A grid lays out
by `grid-auto-flow: row` whatever it says, knows no named lines, areas or
subgrids, and lays an `inline-grid` out as a block. A scroll container (`overflow: auto` or `scroll`) scrolls
vertically only — by the wheel, or `scrollTop` from a script — without a
scrollbar and without `scroll` events on the element. A form control shows
what its markup says: typing into it changes
nothing. This is an engine, not
a Chrome replacement — the "reading web", not the app web.

---

Copyright © 2026 Dan Park.
Released under the [Apache License 2.0](LICENSE).
Made with ❤️ in California.
