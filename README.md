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
├── uf-layout    Block + inline layout (word-packing line breaker; flexbox subset)
├── uf-render    CPU rasterizer (tiny-skia): boxes, borders, text, images
├── uf-net       HTTP (reqwest/rustls), file:// and data: URLs, cookie jar, cache
├── uf-js        Hand-rolled ES2015-ish interpreter (lexer, parser, evaluator)
└── shell        winit + softbuffer window, omnibox, scrolling, links, JS bindings
tools/           local CI for cmd.exe, screenshot regression harness
```

## Build & run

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

Two standard suites run as ordinary tests. Each has a baseline pass count baked
in, so a change that lowers the number fails CI and a change that raises it is
asked to raise the baseline too.

| Suite | Covers | Run |
|---|---|---|
| html5lib tree-construction (vendored under `crates/uf-html/tests/data`) | HTML parser | `cargo test -p uf-html --test html5lib -- --nocapture` |
| test262 (not vendored, opt-in) | JS engine | `set TEST262_PATH=C:\path\to\test262` then `cargo test --release -p uf-js --test test262 -- --nocapture` |

For test262, unzip `https://github.com/tc39/test262/archive/refs/main.zip` anywhere
and point `TEST262_PATH` at the checkout. It is skipped otherwise: the full suite
takes a quarter of an hour in a debug build.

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
| M5 | Flexbox subset (row/column, gap, justify-content) | ✅ subset |
| M6 | Foundation: document-order scripts, cookies + cache, navigation epochs, script budget, conformance ratchets | ✅ |

## Known limits (by design)

No SVG/video/canvas/WebGL/grid/animations/webfonts/workers/extensions. Single
process. ES2015-ish JS (`async function` parses and runs synchronously, without
Promises; no modules, generators, Proxy). This is an engine, not a Chrome
replacement — the "reading web", not the app web.
