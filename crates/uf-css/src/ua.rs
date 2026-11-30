//! User-agent stylesheet — the browser's own default CSS.

use crate::parser::Stylesheet;
use std::sync::OnceLock;

pub const UA_CSS: &str = r#"
html { display: block; }
body { display: block; margin: 8px; }
div, main, section, article, aside, nav, header, footer, details, summary,
hgroup, dialog, search { display: block; }
head, title, meta, link, script, style, template, base, noscript { display: none; }

p { display: block; margin: 1em 0; }
blockquote { display: block; margin: 1em 40px; }
center { display: block; text-align: center; }
figure { display: block; margin: 1em 40px; }
figcaption { display: block; }
address { display: block; font-style: italic; }

h1 { display: block; font-size: 2em; font-weight: bold; margin: 0.67em 0; }
h2 { display: block; font-size: 1.5em; font-weight: bold; margin: 0.75em 0; }
h3 { display: block; font-size: 1.17em; font-weight: bold; margin: 0.83em 0; }
h4 { display: block; font-size: 1em; font-weight: bold; margin: 1.12em 0; }
h5 { display: block; font-size: 0.83em; font-weight: bold; margin: 1.5em 0; }
h6 { display: block; font-size: 0.67em; font-weight: bold; margin: 1.75em 0; }

strong, b { font-weight: bold; }
em, i, cite, var, dfn { font-style: italic; }
u, ins { text-decoration: underline; }
s, strike, del { text-decoration: line-through; }
small { font-size: 0.8em; }
big { font-size: 1.2em; }
sup { font-size: smaller; vertical-align: super; }
sub { font-size: smaller; vertical-align: sub; }
mark { background: yellow; color: black; }

a { color: rgb(0, 0, 238); text-decoration: underline; }

pre, code, kbd, samp, tt { font-family: monospace; }
code, kbd, samp, tt { font-size: 0.9em; }
pre { display: block; margin: 1em 0; white-space: pre; font-size: 0.9em; }

ul, ol, dir, menu { display: block; margin: 1em 0; padding-left: 40px; }
ul { list-style: disc; }
ol { list-style: decimal; }
li { display: list-item; }

dl { display: block; margin: 1em 0; }
dt { display: block; font-weight: bold; }
dd { display: block; margin-left: 40px; }

hr { display: block; margin: 8px auto; border: 1px solid rgb(128,128,128); }

img { display: inline; }
br { display: inline; }

/* Tables: a grid of columns sized by what the cells hold, the cells a
   pixel apart either way (the UA default in browsers too). */
table { display: table; border-collapse: separate; border-spacing: 2px; box-sizing: border-box; }
thead, tbody, tfoot { display: table-row-group; }
tr { display: table-row; }
td, th { display: table-cell; padding: 1px; vertical-align: middle; }
th { font-weight: bold; text-align: center; }
caption { display: table-caption; text-align: center; }

form, fieldset, legend { display: block; }
button, input, select, textarea { display: inline-block; }
button { color: black; background-color: rgb(239, 239, 239); border: 1px solid rgb(118, 118, 118); padding: 2px 6px; }
input, select, textarea { background-color: rgb(255, 255, 255); border: 1px solid rgb(118, 118, 118); }
input { padding: 1px 3px; width: 150px; }
input[type="checkbox"], input[type="radio"], input[type="hidden"], input[type="submit"], input[type="button"], input[type="reset"] { width: auto; }
input[type="submit"], input[type="button"], input[type="reset"] { color: black; background-color: rgb(239, 239, 239); padding: 2px 6px; }
input[type="hidden"] { display: none; }
option { display: block; }
"#;

static UA_SHEET: OnceLock<Stylesheet> = OnceLock::new();

pub fn ua_stylesheet() -> &'static Stylesheet {
    UA_SHEET.get_or_init(|| Stylesheet::parse(UA_CSS))
}
