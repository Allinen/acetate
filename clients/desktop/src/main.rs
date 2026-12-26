//! Acetate's desktop client: drawn by egui on the GPU, no webview. It keeps the library
//! (as you may see it) locally, so browsing, sorting and filtering never wait on the
//! network, and plays natively and gapless.
//!
//! - `api`: talking to the server; `account`: who's logged in, what they may do.
//! - `catalog`: the library kept locally, and its lookups.
//! - `details`: everything about one track, album or artist, for their pages.
//! - `gpu`: the GPU drawn with, falling back to the next when one can't be used.
//! - `links`: links to share, and opening the app from one (`acetate://`).
//! - `lyrics`: synced lyrics (LRC).
//! - `mirror`: the server's blobs kept on this machine (admins), also headless
//!   (`acetate-desktop mirror …`).
//! - `playback`: the queue and the audio.
//! - `playlists`: playlists, kept locally like the catalog.
//! - `resume`: the queue kept between runs.
//! - `root`: the folder everything's kept in, and moving it.
//! - `settings`: volume and sound output.
//! - `title_credits`: credits written into titles, found by the rules the user picks.
//! - `together`: keeping the player in step with a shared listening session.
//! - `update`: bringing the app to the server's release.
//! - `ui`: the window, its pages and the pieces they're drawn with.

// Answers from background work arrive in shared slots (`Arc<Mutex<Option<…>>>`), which
// clippy counts as "very complex types"; drawing code takes many plain arguments.
#![allow(clippy::type_complexity, clippy::too_many_arguments)]
// Windows: a window app, not a console one (a release build opens no console window; a
// debug build keeps it, for what's printed).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod gpu;
mod links;
mod mirror;
mod playback;
pub use acetate_core::{account, api, catalog, commandline, details, lyrics, memory, playlists, proposals, resume, review, title_credits};
mod root;
mod settings;
mod together;
mod update;
mod video;
mod ui;

fn main() -> eframe::Result {
    // The mirror without the window (a service, or by hand).
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "mirror") {
        std::process::exit(mirror::cli::run(&args[1..]));
    }
    #[cfg(debug_assertions)]
    let harness = ui::shots::env_active();
    #[cfg(not(debug_assertions))]
    let harness = false;

    // Started for a link (`acetate://…`, see `links`): the app that's running already
    // opens it, if there is one; else this start does, once it's up.
    let link = (!harness).then(|| std::env::args().skip(1).find(|a| a.starts_with("acetate://"))).flatten();
    if let Some(link) = &link
        && links::hand_over(link)
    {
        return Ok(());
    }
    if !harness {
        std::thread::spawn(links::register_if_unclaimed);
        std::thread::spawn(update::clean_up);
    }
    // The simple logo (the full one is for the README, used sparingly).
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/brand/acetate-simple.jpg")).expect("the app icon");
    let title = if harness { "Acetate (UI Harness)" } else { "Acetate" };
    #[cfg(debug_assertions)]
    let inner_size: [f32; 2] = if harness { ui::shots::env_window_size().unwrap_or([1280.0, 820.0]) } else { [1280.0, 820.0] };
    #[cfg(not(debug_assertions))]
    let inner_size: [f32; 2] = [1280.0, 820.0];
    let min_size = if harness { [inner_size[0].min(900.0), inner_size[1].min(560.0)] } else { [900.0, 560.0] };
    let mut options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(title)
            .with_app_id("acetate")
            .with_icon(icon)
            .with_inner_size(inner_size)
            .with_min_inner_size(min_size),
        event_loop_builder: x11_unless_asked_not_to(),
        wgpu_options: gpu::options(),
        ..Default::default()
    };
    if harness {
        options.persist_window = false;
    }
    eframe::run_native(title, options, Box::new(move |cc| Ok(Box::new(ui::App::new(cc, link)))))
}

/// Linux: through X11 (XWayland on a Wayland desktop) unless `ACETATE_WAYLAND=1`: winit has
/// no drag and drop on Wayland (see `ui::files`), and through XWayland it works, with no
/// other difference noticed. `ACETATE_WAYLAND=1` runs natively on Wayland (no dropping
/// files; pasting copied ones and the file dialog still work).
fn x11_unless_asked_not_to() -> Option<eframe::EventLoopBuilderHook> {
    #[cfg(target_os = "linux")]
    if !std::env::var("ACETATE_WAYLAND").is_ok_and(|v| !v.is_empty() && v != "0") {
        return Some(Box::new(|builder| {
            use winit::platform::x11::EventLoopBuilderExtX11;
            builder.with_x11();
        }));
    }
    None
}
