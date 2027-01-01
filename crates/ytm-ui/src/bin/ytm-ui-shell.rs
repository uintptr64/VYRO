//! `ytm-ui-shell` — opens the demo home offline for visual review and screenshots.
//!
//! Uses only synthetic [`ytm_api::DemoApi`] data and generated artwork. No network
//! request, no sign-in, no player host process.

fn main() -> eframe::Result {
    #[cfg(debug_assertions)]
    {
        ytm_ui::shell::run_demo_shell()
    }
    #[cfg(not(debug_assertions))]
    {
        eprintln!("ytm-ui-shell is a development preview and is disabled in release builds");
        std::process::exit(2);
    }
}
