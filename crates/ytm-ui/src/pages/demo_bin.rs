//! `ytm-pages-demo` — offline visual screenshot / benchmark harness for pages.
//!
//! Renders pages from `DemoApi` with the real page/widget code at a requested
//! size and theme, saves a PNG, measures frame times/statistics, or checks that
//! an idle page does not repaint. Never touches the network or a player host.

#[cfg(debug_assertions)]
#[path = "demo_app.rs"]
mod demo_app;

fn main() {
    #[cfg(debug_assertions)]
    {
        demo_app::main();
    }
    #[cfg(not(debug_assertions))]
    {
        eprintln!("ytm-pages-demo is a development preview and is disabled in release builds");
        std::process::exit(2);
    }
}
