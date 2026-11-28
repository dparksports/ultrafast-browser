# ultrafast-browser

A from-scratch HTML/CSS/JS rendering engine in Rust, wrapped in a native Win32-class
shell. No WebView2, no Chromium, no Electron. One window, one URL bar, one engine —
ours.

## Architecture

```
crates/
├── uf-dom       DOM tree (Rc<RefCell<Node>>)
├── uf-html      HTML5 tokenizer + tree builder (spec state machine, simplified)
├── uf-css       CSS tokenizer, parser, selectors, cascade, UA stylesheet
├── uf-text      Text shaping via cosmic-text (word-level, cached)
├── uf-layout    Block + inline layout (word-packing line breaker; flexbox WIP)
├── uf-render    CPU rasterizer (tiny-skia): boxes, borders, text, images
├── uf-net       HTTP (reqwest/rustls) + file:// + charset detection
├── uf-js        Hand-rolled ES5-ish interpreter (lexer, parser, evaluator)
└── shell        winit + softbuffer window, omnibox, scrolling, links, JS bindings
```

## Build & run

```bash
cargo run --release -p ultrafast                      # opens about:welcome
cargo run --release -p ultrafast -- https://example.com
cargo run --release -p ultrafast -- file:///C:/path/to/page.html
```

## Local CI

```bash
./ci.sh    # fmt --check + clippy -D warnings + tests + build
```

Same pipeline runs in GitHub Actions on every push (Windows + Ubuntu).

## Status / milestones

| M | What | Status |
|---|------|--------|
| M0 | DOM + HTML parser + net + window | ✅ |
| M1 | Block layout + paint + scroll + links | ✅ |
| M2 | CSS cascade, selectors, UA sheet | ✅ |
| M3 | Shaped text (cosmic-text), inline layout, images | ✅ |
| M4 | JS interpreter + DOM bindings + events | ✅ |
| M5 | Flexbox subset (row/column, gap, justify-content) | ✅ subset |

## Known limits (by design)

No SVG/video/canvas/WebGL/grid/animations/webfonts/workers/extensions. Single
process. ES5-ish-plus JS (`async function` parses and runs synchronously,
without Promises; no modules, generators, Proxy). This is an engine, not a
Chrome replacement — the "reading web", not the app web.
