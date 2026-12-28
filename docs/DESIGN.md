# Design

This document describes the code as it is now. Update it in the same commit
that changes the design. The history, with the reasons at the time and the
checks of each step, is in [`PLAN.md`](PLAN.md).

## What this is

A DLNA/UPnP-AV media server: SSDP discovery, a ContentDirectory service, and
HTTP file serving with Range support. Same scope as MiniDLNA, written in
Rust so the memory-safety bug class that produced MiniDLNA's CVEs can't
happen, with two real improvements: it picks up new files without a
restart, and its Albums/Recently Added views are computed live instead of
hardcoded and buggy. No transcoding, no casting, no accounts, no web UI.

## The core seam: protocol mechanics vs. opinion

Two things any DLNA server needs are genuinely universal: SSDP, SOAP
dispatch, Range serving, and correct DIDL-Lite/protocolInfo. Two things
people actually disagree about are how the file tree gets organized for
browsing, and whether bytes get transformed before they're served. The
codebase is structured around that split, not around "core" vs. "plugins"
in the abstract:

- **Core** (protocol mechanics): SSDP, device/SCPD XML, HTTP routing and
  Range primitives, SOAP envelope parsing and dispatch, the DIDL-Lite data
  model and protocolInfo builders, config loading, process lifecycle.
  None of this needs to know how items are grouped or whether their bytes
  are transformed.
- **Extension points**, expressed as traits with default implementations
  shipped in the same binary:
  - `ContentSource` — given a container ID, returns its children. Its
    `library()` gives everything that a `Search` can find. This is
    how "Folders" vs. "Albums/Artists/Recently Added" gets built, and it's
    the seam a downstream consumer would use to organize content
    differently without touching core.
  - `ByteSource` — given a resolved item, exposes a byte stream and a
    `supports_range()` flag. The default (`PassthroughSource`) serves
    files byte-for-byte. This is where a downstream fork would plug in
    transcoding — not something this project builds.
  - `MetadataProvider` — given a file path, returns its title, track
    number, artist, album, genre and audio properties. The scanner calls
    it once per file. `TagMetadata` reads the tags with `lofty`, and takes
    the title and track number from the filename when the tag has none.
    `CachedTagMetadata` puts an optional cache on disk in front of it.
  - `ArtSource` — given a resolved item path, returns its cover art, if
    it has any. The default checks an embedded picture first, then a loose
    `cover.jpg`/`folder.png`-style file or an `Artwork`-style subfolder
    beside the track or one directory above it. It reads from disk for each
    request, so the art of a large library never sits in memory.

It's one crate with modules that mirror this boundary
(`core::{ssdp, http, soap, dispatch, search, didl}`, `content::*`, `transform::*`,
`metadata::*`), not a multi-crate workspace. The trait definitions live in
`core`; implementations depend on `core`, never the reverse. Splitting into
separate published crates is deferred until an actual second consumer shows
up wanting to build a different binary against `core` — doing it
preemptively would be exactly the kind of speculative complexity this
project is trying to avoid.

## Encapsulation rule: core modules must not leak their backend library

Every `core` module wraps some specific third-party crate to do its actual
work — `hyper` for HTTP, `tokio`/`socket2` for the SSDP socket, `if-addrs`
for interface lookup, `quick-xml` for XML. Each of those was a considered
choice but not an irreversible one — the
whole reason to isolate "protocol mechanics" in `core` is so a choice like
that can change later without a ripple effect. That only holds if the
module's *public* API never requires a caller to name the backend's own
types. If it does, swapping the backend means changing every caller too,
and the module was never actually isolating anything — just relocating the
dependency.

**The test, concretely:** could someone rewrite this module's internals
around a different crate entirely, touching only files inside the module,
and have every other file in the project compile unchanged? If the answer
is no, something is leaking.

**Before marking anything `pub`:**

1. Grep for it: `grep -rn "modulename::"` across `src/`, `tests/`, and
   `fuzz/`. If nothing outside the module's own files matches, it doesn't
   need to be `pub` — `pub(crate)` (if a sibling module needs it) or
   nothing at all.
2. For whatever genuinely is consumed from outside, check its
   signature for backend types: `hyper::*`, `tokio::net::*`,
   `socket2::*`, `if_addrs::*`, `quick_xml::*`, `lofty::*`, `redb::*`, and
   so on as new backends get added. If one
   shows up in a `pub fn`'s parameters or return type, or in a `pub`
   struct's `pub` field, that's a leak — narrow the type to something this
   crate owns (a wrapper struct, an enum, plain std types) before it ships.
3. `std` types, `Duration`, `PathBuf`, and this crate's own domain types
   (`uuid::Uuid`, `ServiceType`, `Target`) are fine to share freely — they
   aren't "how do we do the thing" implementation choices, they're shared
   vocabulary every module needs. The rule is about *backend* libraries
   specifically, not about minimizing dependencies in general.

**A fuzz target needing a pure function is not an exception.** It's tempting
to make a whole module `pub` because `fuzz/` (a separate crate — see
`fuzz/Cargo.toml`) needs to reach one parsing function inside it. Don't:
that makes everything else in the module externally reachable too, backend
types included, for the sake of one function nothing else needs. Instead,
add a one-line re-export to the `fuzz_support` module in `src/lib.rs`:

```rust
#[doc(hidden)]
pub mod fuzz_support {
    pub use crate::core::search::parse as parse_search_criteria;
    // one line for each function that a fuzz target needs
}
```

The module it re-exports from stays `pub(crate)`. A new fuzz target is one
new line here, not a visibility change there.

**Precedent, if you want the worked example:** `core::http` wraps `hyper`.
`HttpServer::bind`/`serve`/`local_addr` take and return only `std` types,
`Uuid` and implementations of this crate's own traits — no `hyper` type
anywhere. Its
`router`/`description`/`scpd` submodules (where `hyper::Method` and
`quick_xml` actually appear) are `pub(crate)`, reachable only through
`HttpServer`. `core::ssdp` follows the same shape: `Ssdp`'s public API is
backend-free, and `message`/`targets` are `pub(crate)`, with the one
legitimate external need (the `ssdp_parse` fuzz target) going through
`fuzz_support` instead of widening the module. `lofty` is named only in
`metadata::tags`, and `redb` only in `metadata::tag_cache`.

`HttpServer::bind` takes `impl ContentSource`, `impl ByteSource` and
`impl ArtSource`, and makes the trait objects itself. So `main.rs` and
`tests/` name only the concrete types, and the traits stay `pub(crate)`.
`rescan::build_tags` does the same for `MetadataProvider`: it returns an
`Arc` that `main.rs` passes on without naming the trait.

## Start, run and stop

`main.rs` reads the config, finds the IPv4 address of the configured
interface, and binds SSDP and HTTP with an empty index. Clients can find the
server at once, and the first scan fills the library later. That takes
minutes for a large library without a tag cache. Until the scan ends, the
views are empty, and a song or a cover gets 503 with `Retry-After`, and not
404. So a client that holds a URL from before the restart knows that it can
try again. With `on_startup = false`, this lasts until the first scan.

`uuid = "auto"` makes a new UUID at each start, so a client sees a new
server after each restart. Set a fixed UUID to prevent that.

SIGTERM and SIGINT send `ssdp:byebye` and stop the server.

## Discovery (`core::ssdp`, `core::net`, `core::device`)

The server joins `239.255.255.250:1900` on the configured interface. It
answers `M-SEARCH` for the five identities it has: root device, UUID, device
type, `ContentDirectory` and `ConnectionManager`. It sends `ssdp:alive` on an
interval (`[ssdp] notify_interval`). The `max-age` in each message is twice
that interval, so one lost message does no harm. `SO_REUSEADDR` and
`SO_REUSEPORT` (`socket2`) let other UPnP software on the host share the port.

`message.rs` holds the pure functions that read and write messages, and
`mod.rs` holds the socket. `core::device` holds the service types and URL
paths that SSDP and HTTP must agree on.

`examples/ssdp_discover.rs` and `examples/ssdp_monitor.rs` check this on a
real network.

## HTTP (`core::http`)

A plain accept loop on `hyper`, with no framework and one task per
connection. `route()` is a pure function from method and path to one of
these:

| Request | Gives |
|---|---|
| `GET /description.xml` | The device description |
| `GET /{service}/scpd.xml` | The actions of a service. They are files in the program, because they never change |
| `POST /{service}/control` | A SOAP action |
| `GET` or `HEAD /item/{id}` | The file, or the part that `Range` names |
| `GET /art/{id}` | The cover art |

The SCPD files declare only the actions that the server has. There are no
events: a `SUBSCRIBE` gets a 404, which UPnP permits.

Files are streamed in parts, never read into memory whole. An ID in a URL is
only a key for the index, and never becomes part of a path.
`resolve_within_roots` checks before each read that the real path is still
inside a configured media directory. See
[`THREAT_MODEL.md`](THREAT_MODEL.md).

## SOAP actions (`core::soap`, `core::dispatch`, `core::didl`)

`ContentDirectory` has `Browse`, `Search`, `GetSearchCapabilities`,
`GetSortCapabilities` and `GetSystemUpdateID`. `ConnectionManager` has
`GetProtocolInfo`, `GetCurrentConnectionIDs` and `GetCurrentConnectionInfo`.
Everything else gets a fault.

`GetSystemUpdateID` always gives 1, so a client cannot use it to see that
the library changed.

`core::didl` writes index entries as DIDL-Lite. A field that is not known is
left out, never empty or zero. Its table of audio formats is also what the
scanner uses to decide which files are audio. `lofty` gives the bitrate in
kilobits per second and DLNA wants bytes per second. `metadata::tags`
converts it once, so nothing else sees the unit of `lofty`.

An album container carries its artist, as `dc:creator` and `upnp:artist`, so
that a client can tell two albums called "Greatest Hits" apart. It is the
title of the artist the album has in the Artists view, and only if that
artist comes from tags. An album that is grouped by its folder has none,
because a folder such as "Compilations" is not an artist.

Each container has the class `object.container.storageFolder`, albums
included, because real clients depend on it.

### Search (`core::search`)

`parse` turns the criteria into a value, and `matches` tests one entry
against it. Both are pure. The fields are `dc:title`, `upnp:artist`,
`upnp:album` and `upnp:class`. The operators are `contains`, `=`,
`derivedfrom` (class only), `exists`, `and` and `or`, with brackets, and `*`
for everything. Upper and lower case are the same, and so are the two ways
to write an accent in Unicode.

- Only container `0` can be searched.
- A search uses one view: Albums, else Folders, else All Songs. The same
  song has another ID in each view, and must come back once.
- A class is compared with the class that `Browse` sends, so a search for
  `object.container.album` finds nothing.
- A reply has at most 1,000 entries. `TotalMatches` tells the client that
  there is more.

## Index and scans (`index.rs`, `scanner.rs`, `rescan.rs`)

The index is a tree in memory. `IndexBuilder` is the only way to make one.
Each scan walks the media directories with `walkdir`, builds a new index and
puts it in place of the old one. There is no update in place to get wrong.
`SharedIndex` is the handle that all views read through, so a scan updates
all of them at once.

A scan starts at startup (`[rescan] on_startup`), after each `interval`, and
on `SIGHUP`. `main.rs` turns the signal into a `tokio::sync::Notify`, so the
loop knows nothing about signals. This covers media on NFS, where inotify
does not report changes that another machine makes. Scans never overlap.
Requests during a scan give one more scan after it. The config is not read
again.

**Object IDs are stable.** A client keeps stream URLs, which hold IDs, so a
scan during playback must not move an ID to another file. A media
directory's ID is a hash of its full path. Every other ID is a hash of the
parent ID and the file or folder name. The hash is 64-bit FNV-1a, written in
`index.rs`, because the result must not change between builds. The server
stores no ID map. A rename or a move gives a new ID, and so does a change to
a media directory's path in the config.

**The tag cache** (`[tag_cache]`, off by default) keeps the result of each
tag read on disk with `redb`, by path, size and modification time. It is off
because it needs a path that the server can write, and the systemd unit
grants none. Every record can be made again from the file, so a lost or
broken one is only a miss. `CACHE_SCHEMA` goes up when a field is added or
gets another value for the same file. After a scan, `retain_only` drops the
records of files that are gone.

## Library views (`content::*`)

`CompositeContentSource` shows the views in `[library] views` side by side.
Each has a prefix, joined to the ID with `$`, as in `albums$42`. An unknown
prefix or ID gives nothing, which becomes fault 701.

- **`FolderMirror`** shows the folders as they are on disk.
- **`MusicLibraryView`** makes All Songs, Albums, Artists, and the two
  Recently Added views. It computes them from the index for each request.
  `snapshot()` walks the index once per request, because one walk per album
  made a real library too slow to browse.

**An album is the folder that directly holds a track.** Its title is the
album tag if all its tracks that have one agree, else the name of the folder.

**The artist of an album** is the first of these that all its tracks agree
on:

1. the `ALBUMARTIST` tag
2. the `ARTIST` tag
3. the lead artist of the `ARTIST` tag, without guests ("Band feat. Guest")
4. the folder above the album, if it is not a media directory

A folder with the name of an artist from tags joins that artist. So albums
of one artist come together, also when they are in different folders. If the
tracks disagree, the folder decides, and nothing is guessed. An album with
no artist is still in Folders and Albums.

An artist from tags has no folder of its own, so its ID is made from the
name: `tag-artist:` and the name with `%XX` for each byte that is not a plain
letter, digit, `-`, `.` or `_`. The IDs must be pure ASCII, because a real
client changes other text when it sends an ID back.

**Order.** Artists ignore case and a leading "The". Tracks are in the order
of their numbers, after the subfolders. Equal albums and artists are in the
order of their IDs, so that each request gives the same order and a client
can read a list in pages.

## Config

One TOML file, one schema, no partial/silent failures. Every table uses
`#[serde(deny_unknown_fields)]`, so a typo'd key fails startup instead of
getting silently ignored. Where serde's own error messages are already
good enough (an unknown `library.views` entry, for instance, gets
`unknown variant 'x', expected one of ...` for free from the enum
deserializer), we don't duplicate that logic — validation in
`Config::validate()` is reserved for checks serde can't express, like
"pick a port above 1024" or "media.directories can't be empty."
