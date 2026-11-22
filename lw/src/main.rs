//! `lw` in development (`cargo run -p lw`). Releases run it from the shared core instead.

fn main() -> anyhow::Result<()> {
    lw::run()
}
