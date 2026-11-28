#![recursion_limit = "256"]
//! The pack editor. See `README.md`.

mod app;
mod editor;
mod imports;
mod keep_awake;
mod key_repeat;
mod menu;
mod shell;
mod views;

use shared_gpui::{icons, runtime, theme, ui};

use gpui_kit::{
    px, size, App, AppContext, Bounds, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions,
};

/// Runs the app. Its executable (`src/main.rs` in development, a launcher loading the shared core
/// in releases; see `core/`) does nothing else.
pub fn run() {
    // First, because encode workers need it too: an image's encode runs avifenc.
    use_bundled_binaries();
    // Then, before anything else: as an encode worker this process does one encode and exits.
    shared::encode::serve_encode_worker_if_requested();
    let _log_guard = shared::logging::init("pack-editor").expect("Couldn't start logs");
    editor::detect_encoder();

    let paths: Vec<_> = shared_gpui::documents::arguments()
        .into_iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lwpack"))
        })
        .collect();
    let (document_tx, document_rx) = async_channel::unbounded();
    let application = gpui_kit::application();
    application.on_open_urls(move |urls| {
        let _ = document_tx.try_send(shared_gpui::documents::urls(urls));
    });
    application
        .with_assets(shared_gpui::icons::AppAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            theme::install(cx);
            bind_keys(cx);
            ui::init(cx);
            let (window, root) = open_editor_window(None, cx);
            if let Some(path) = paths.into_iter().last() {
                let _ = window.update(cx, |_, window, cx| {
                    root.update(cx, |root, cx| root.open_path(path, window, cx))
                });
            }
            cx.spawn(async move |cx| {
                while let Ok(paths) = document_rx.recv().await {
                    if let Some(path) = paths
                        .into_iter()
                        .filter(|path| {
                            path.extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("lwpack"))
                        })
                        .last()
                    {
                        let _ = window.update(cx, |_, window, cx| {
                            root.update(cx, |root, cx| root.open_path(path, window, cx));
                            window.activate_window();
                        });
                    }
                }
            })
            .detach();
        });
}

fn open_editor_window(
    path: Option<std::path::PathBuf>,
    cx: &mut App,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<app::Root>) {
    let bounds = Bounds::centered(None, size(px(1200.), px(800.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(800.), px(520.))),
        titlebar: Some(TitlebarOptions {
            title: Some(app::APP_TITLE.into()),
            ..Default::default()
        }),
        app_id: Some("com.lewdware.pack-editor".into()),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, |window, cx| {
        let root = cx.new(|cx| app::Root::new(window, cx));
        if let Some(path) = path {
            root.update(cx, |root, cx| root.open_path(path, window, cx));
        }
        root
    })
    .expect("failed to open the window")
}

/// Cmd on macOS, Ctrl elsewhere. (gpui's `secondary-` only resolves when parsed with the OS,
/// which `KeyBinding::new` doesn't pass.)
fn bind_keys(cx: &mut App) {
    let modifier = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    // Bindings borrow their keystroke for `'static`; these few are made once, at startup.
    let key = |keys: &str| -> &'static str { format!("{modifier}-{keys}").leak() };
    let context = Some(app::KEY_CONTEXT);
    let mut bindings = vec![
        KeyBinding::new(key("z"), app::Undo, context),
        KeyBinding::new(key("shift-z"), app::Redo, context),
        KeyBinding::new(key("s"), app::Save, context),
        KeyBinding::new(key("shift-s"), app::SaveAs, context),
        KeyBinding::new(key("w"), app::ClosePack, context),
        KeyBinding::new(key("n"), app::NewPack, context),
        KeyBinding::new(key("o"), app::OpenPack, context),
        KeyBinding::new(key("i"), app::ImportFiles, context),
        KeyBinding::new(key("shift-i"), app::ImportFolder, context),
    ];
    if !cfg!(target_os = "macos") {
        bindings.push(KeyBinding::new("ctrl-y", app::Redo, context));
    }
    cx.bind_keys(bindings);
}

/// Encodes run in a child copy of this executable (see `shared::encode::use_encode_worker`), so a
/// file that crashes a decoder fails its import instead of closing the editor. Images are encoded
/// by the avifenc sidecar (`shared::binaries::use_bundled_avifenc`).
fn use_bundled_binaries() {
    if let Ok(exe) = std::env::current_exe() {
        shared::encode::use_encode_worker(exe);
    }
    shared::binaries::use_bundled_avifenc();
}
