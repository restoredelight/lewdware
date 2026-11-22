# Lewdware thumbnailer

Freedesktop thumbnails for `.lwpack` files. Reads a pack's icon directly from its header;
without one, reads the committed SQLite index in memory and uses the splash thumbnail or the
first image thumbnail. No picture leaves the file manager's document icon in place.

```sh
cargo build -p lewdware-thumbnailer --release
target/release/lewdware-thumbnailer input.lwpack output.png 256
```

Build this package separately from the apps. Cargo unifies features in a build invocation,
so building it alongside an encoder or the shared core would pull in FFmpeg. The Linux
installer builds it separately and installs `deploy/linux/lewdware.thumbnailer`.

It needs only the input and output files, including for fallback thumbnails. Index reads are
limited to 64 MiB, picture data to 4 MiB, decoded dimensions to 4096×4096 and output size to
1–4096 pixels. Existing output files can be replaced; input aliases are refused. A damaged
header, unreadable picture or missing thumbnail exits with a nonzero status.

GNOME and other freedesktop thumbnailer hosts can use it. Dolphin needs a separate KIO
plugin, which is not included.
