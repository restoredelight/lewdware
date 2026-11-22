//! Freedesktop thumbnailer: input file, output PNG, requested maximum size.
//! Kept outside lewdware_core so opening a directory never loads FFmpeg or a desktop app.
fn main() {
    if let Err(error) = run() {
        eprintln!("lewdware-thumbnailer: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    anyhow::ensure!(args.len() == 3, "Expected input, output and thumbnail size");
    let size: u32 = args[2]
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid size"))?
        .parse()?;
    anyhow::ensure!(
        (1..=4096).contains(&size),
        "Size must be between 1 and 4096"
    );
    anyhow::ensure!(
        std::path::absolute(&args[0])? != std::path::absolute(&args[1])?,
        "Output must differ from input"
    );
    let mut file = std::io::BufReader::new(std::fs::File::open(&args[0])?);
    let png = shared::pack::thumbnail(&mut file, size)?
        .ok_or_else(|| anyhow::anyhow!("Pack has no picture"))?;
    use std::io::Write;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&args[1])?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let source = file.get_ref().metadata()?;
        let destination = output.metadata()?;
        anyhow::ensure!(
            source.dev() != destination.dev() || source.ino() != destination.ino(),
            "Output must differ from input"
        );
    }
    output.set_len(0)?;
    output.write_all(&png)?;
    Ok(())
}
