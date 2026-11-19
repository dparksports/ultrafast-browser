//! ultrafast — native shell (winit + softbuffer).

fn main() {
    let arg = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "about:welcome".into());
    let target = if arg == "about:welcome" {
        arg
    } else {
        url::Url::parse(&arg).map(|u| u.to_string()).unwrap_or(arg)
    };
    println!("ultrafast 0.1.0 — engine scaffolding; would navigate to: {target}");
}
