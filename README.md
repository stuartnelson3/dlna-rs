# dlna-rs

[![Crates.io](https://img.shields.io/crates/v/dlna-rs.svg)](https://crates.io/crates/dlna-rs)

A DLNA/UPnP-AV media server for the LAN, written in Rust.

The pitch is basically MiniDLNA: point it at a folder of music, and it
shows up on your TV and speakers. MiniDLNA has two problems this project
fixes. It is unmaintained C code with a history of memory-safety CVEs.
Its Albums and Recently Added views are hardcoded and buggy: Recently
Added silently stops updating past 50 items. This project rewrites that
narrow scope in Rust and fixes those two problems. It is not trying to
be Plex or Jellyfin.

## Status

It works with a real library of about 1,000 albums. It was tried with two
clients: the DTS Play-Fi app, and
[`dlna-ctl`](https://github.com/stuartnelson3/dlna-ctl) with a network
amplifier. Both find it over SSDP, browse the library, and play FLAC with
working seek.

## What it does

- Discovery over SSDP, a ContentDirectory service, and HTTP file serving
  with Range support. That is what a DLNA client needs to find and play
  files.
- Search in the whole library by title, artist and album (`Search`). It
  finds each song and each album once. A class works too, but an album has
  the class of a folder here, `object.container.storageFolder`, so a search
  for `object.container.album` finds nothing.
- Rescans the media directory on a timer or on `SIGHUP`, so new files
  show up without a restart. A file keeps its ID and its URL until it
  moves, also across restarts.
- Folders, All Songs, Albums, Artists, and Recently Added views,
  computed live off the index instead of a stale cache, with configurable
  counts. An artist's albums merge into one Artists entry when their tags agree, even when
  they sit in different real folder shapes on disk.
- Real title, track number, artist, album, and genre tags, read from each
  file at scan time. Cover art too: an embedded picture in the file's own
  tag, or a `cover.jpg`/`folder.png`-style file or `Artwork` folder beside
  it, whichever the album actually uses.
- An optional persistent cache for those tag reads (`[tag_cache]`, off
  by default), so a large library's repeated rescans skip re-parsing a
  file's tags once nothing about it has changed.
- Real duration, bitrate, sample rate, and channel count on every
  track, read the same way as the tags above.

## What it does not do

No transcoding, no codec work, no Chromecast, no AirPlay, no HLS, no
accounts. This is LAN-only. It is not meant to be port-forwarded to the
internet.

## Installing

Published on [crates.io](https://crates.io/crates/dlna-rs):

```
cargo install --locked dlna-rs
curl -o dlna-rs.toml https://raw.githubusercontent.com/stuartnelson3/dlna-rs/main/examples/dlna-rs.example.toml
# edit the paths and the interface in dlna-rs.toml for your setup
dlna-rs --config dlna-rs.toml
```

Prebuilt static binaries (`x86_64`/`aarch64`, musl) are also attached to
each [GitHub release](https://github.com/stuartnelson3/dlna-rs/releases).

## Building from source

```
cargo build --release
cp examples/dlna-rs.example.toml dlna-rs.toml   # edit paths/interface for your setup
./target/release/dlna-rs --config dlna-rs.toml
```

That binary links against the system's glibc. A static build has no such
dependency, so it runs unmodified on another machine, like a NAS or an
old distro. Build against musl instead:

```
sudo pacman -S musl   # musl-tools on Debian/Ubuntu
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
```

No dependency here needs OpenSSL or another C library, so the musl build
needs no extra `RUSTFLAGS`.

`examples/ssdp_discover.rs` and `examples/ssdp_monitor.rs` are small
standalone tools for poking at SSDP traffic on your LAN while developing.
`examples/verify_item_playback.rs` and `examples/verify_music_library.rs`
do the same for browsing and playback against a real running instance.
Run any of them with `cargo run --example <name>`.

To run as a real service, see [`systemd/dlna-rs.service`](systemd/dlna-rs.service).
Its own comments cover installing it and the tradeoffs it makes.

To rescan now, run `systemctl reload dlna-rs`, or send the process
`SIGHUP`. A rescan does not read the config again. After a config change,
restart the service.

After a start, the library is empty until the first scan ends. For a large
library, the tag cache makes this much shorter from the second start on.

## Docs

- [`docs/DESIGN.md`](docs/DESIGN.md): how it works now.
- [`docs/THREAT_MODEL.md`](docs/THREAT_MODEL.md): what an attacker on the
  LAN can reach, and what protects it.
- [`docs/PLAN.md`](docs/PLAN.md): how it was built, phase by phase, and what
  could come next.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE),
your choice. That is the standard for Rust projects.
