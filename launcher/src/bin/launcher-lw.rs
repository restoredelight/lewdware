//! `lw`, the command-line tool. See `../lib.rs`. A console program everywhere: it runs in a
//! terminal, and on Windows keeps the console it was started from.

fn main() {
    lewdware_launcher::launch(lewdware_launcher::App {
        role: "lw",
        name: "lw",
        console: true,
        app_user_model_id: None,
    })
}
