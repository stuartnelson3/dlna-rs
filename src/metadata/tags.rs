//! `TagMetadata`: reads real tags and embedded cover art from an audio
//! file, using `lofty`. Unlike `FilenameMetadata`, this does real file
//! I/O and binary parsing — expensive enough that it must run only once
//! per file, at scan time (see `core::metadata_provider`'s doc comment
//! on why). `lofty` is named only in this file: nothing outside it
//! names a `lofty` type, so a future swap to a different tag library
//! touches only this file — see docs/DESIGN.md's encapsulation rule.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use bytes::Bytes;
use lofty::file::{AudioFile, TaggedFile, TaggedFileExt};
use lofty::picture::{MimeType, PictureType};
use lofty::tag::{Accessor, ItemKey, Tag};

use crate::core::art_source::{Art, ArtSource};
use crate::core::metadata_provider::{Metadata, MetadataProvider};
use crate::metadata::cover_files::{find_cover_file, mime_for_cover_file};
use crate::metadata::filename::FilenameMetadata;

pub struct TagMetadata {
    media_roots: Vec<PathBuf>,
}

impl TagMetadata {
    /// `media_roots` bounds the external-cover-file search: `find_cover_file`'s
    /// "check the directory above, too" step (for a multi-disc album whose
    /// art sits beside its disc subfolders) never returns a path outside
    /// these directories - the same containment property `core::http`'s
    /// `verify_within_roots` enforces for every file this server serves.
    /// A root that can't be canonicalized (already invalid, or gone) is
    /// dropped rather than failing construction - `HttpServer::bind`
    /// independently canonicalizes the same list and fails startup loudly
    /// if a configured directory is genuinely bad; this is only a
    /// best-effort boundary for the lookup above, not that check.
    pub fn new(media_roots: Vec<PathBuf>) -> Self {
        let media_roots = media_roots
            .into_iter()
            .filter_map(|root| std::fs::canonicalize(&root).ok())
            .collect();
        TagMetadata { media_roots }
    }
}

impl MetadataProvider for TagMetadata {
    fn metadata(&self, path: &Path) -> Metadata {
        // title/track_number prefer the tag, falling back to the
        // filename when the tag has none (or only blank text). Real
        // regression: "Artist - Album - 01 - Title.flac" files, whose
        // tags are correct, were showing the whole filename as the
        // title with no track number, because only the filename was
        // ever consulted.
        let filename = FilenameMetadata.metadata(path);
        let tagged_file = open_tagged_file(path);

        // Real audio properties don't depend on a tag existing at all -
        // computed from the same opened file regardless of which branch
        // below runs.
        let duration_millis = tagged_file
            .as_ref()
            .map(|f| f.properties().duration())
            .filter(|d| !d.is_zero())
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let (bitrate, sample_rate, bits_per_sample, channels) = tagged_file
            .as_ref()
            .map(|f| {
                let p = f.properties();
                (
                    // overall_bitrate, not audio_bitrate: the DLNA spec
                    // describes this as the bitrate of the whole
                    // resource, not just its audio payload. lofty
                    // reports kbps; the DLNA res@bitrate convention is
                    // bytes/sec - converted here, once, so nothing
                    // downstream ever sees lofty's unit.
                    p.overall_bitrate().map(|kbps| kbps * 1000 / 8),
                    p.sample_rate(),
                    p.bit_depth(),
                    p.channels(),
                )
            })
            .unwrap_or_default();

        let tag = tagged_file.as_ref().and_then(primary_tag);
        let has_embedded_art = tag.as_ref().is_some_and(|t| !t.pictures().is_empty());
        let has_art = has_embedded_art || find_cover_file(path, &self.media_roots).is_some();

        let title = tag
            .as_ref()
            .and_then(Accessor::title)
            .and_then(|t| trimmed(&t))
            .unwrap_or(filename.title);
        let track_number = tag
            .as_ref()
            .and_then(Accessor::track)
            .or(filename.track_number);

        Metadata {
            title,
            track_number,
            artist: tag
                .as_ref()
                .and_then(Accessor::artist)
                .and_then(|s| trimmed(&s)),
            album_artist: tag
                .as_ref()
                .and_then(|t| t.get_string(ItemKey::AlbumArtist))
                .and_then(trimmed),
            album: tag
                .as_ref()
                .and_then(Accessor::album)
                .and_then(|s| trimmed(&s)),
            genre: tag
                .as_ref()
                .and_then(Accessor::genre)
                .and_then(|s| trimmed(&s)),
            has_art,
            duration_millis,
            bitrate,
            sample_rate,
            bits_per_sample,
            channels,
        }
    }
}

/// A tag without the spaces around it. A blank tag says nothing, so it is
/// the same as no tag.
fn trimmed(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

impl ArtSource for TagMetadata {
    fn art<'a>(&'a self, path: &'a Path) -> Pin<Box<dyn Future<Output = Option<Art>> + Send + 'a>> {
        // `find_art` below is a real disk read plus a `lofty` parse -
        // the same class of blocking work `scanner`/`rescan` already
        // keep off the async runtime via `spawn_blocking`. This is on
        // the per-request HTTP path, not scan time, so blocking here
        // would stall whatever else that Tokio worker thread is doing
        // for the duration of the read.
        let path = path.to_path_buf();
        let media_roots = self.media_roots.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || find_art(&path, &media_roots))
                .await
                .ok()?
        })
    }
}

fn find_art(path: &Path, media_roots: &[PathBuf]) -> Option<Art> {
    if let Some(art) = embedded_picture(path) {
        return Some(art);
    }
    let cover_path = find_cover_file(path, media_roots)?;
    let bytes = std::fs::read(&cover_path).ok()?;
    Some(Art {
        bytes: Bytes::from(bytes),
        mime: mime_for_cover_file(&cover_path),
    })
}

/// The embedded picture from `path`'s own tag, preferred over an
/// external cover file when both exist - an embedded picture was
/// deliberately attached to this exact track, so it wins.
fn embedded_picture(path: &Path) -> Option<Art> {
    let tagged_file = open_tagged_file(path)?;
    let tag = primary_tag(&tagged_file)?;
    let picture = tag
        .get_picture_type(PictureType::CoverFront)
        .or_else(|| tag.pictures().first())?
        .clone();
    Some(Art {
        mime: mime_str(picture.mime_type()),
        bytes: Bytes::from(picture.into_data()),
    })
}

/// Opens `path` with `lofty`, or `None` if the file has no recognizable
/// structure, isn't a format `lofty` understands (it has no WMA
/// support, for one — see docs/PLAN.md), or is malformed. Never
/// panics: every `lofty` call in this chain returns a `Result`, and
/// every error is logged and swallowed here, not propagated — one bad
/// file must never abort a whole scan. Kept separate from tag
/// extraction so a caller can also reach `.properties()` (real audio
/// duration/bitrate/etc.) from the same opened file, not just its tag.
fn open_tagged_file(path: &Path) -> Option<TaggedFile> {
    match lofty::read_from_path(path) {
        Ok(file) => Some(file),
        Err(err) => {
            log::warn!("couldn't read tags from {}: {err}", path.display());
            None
        }
    }
}

/// The tag `open_tagged_file` did or didn't find, preferring the
/// primary tag but falling back to the first one present.
fn primary_tag(tagged_file: &TaggedFile) -> Option<Tag> {
    tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag())
        .cloned()
}

/// `lofty`'s own `MimeType` never leaves this function — the same
/// fallback convention `core::didl::format::mime_for` already uses for
/// an unrecognized audio extension.
fn mime_str(mime: Option<&MimeType>) -> &'static str {
    match mime {
        Some(MimeType::Png) => "image/png",
        Some(MimeType::Jpeg) => "image/jpeg",
        Some(MimeType::Tiff) => "image/tiff",
        Some(MimeType::Bmp) => "image/bmp",
        Some(MimeType::Gif) => "image/gif",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::file::AudioFile;

    /// Writes a minimal real MP3, applies `edit` to its tag, and hands
    /// back the path — every test gets a fresh, disposable file, and
    /// lofty's own write API is what stamps in known tag/picture
    /// values, not hand-built binary tags.
    fn fixture_with(edit: impl FnOnce(&mut Tag)) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.mp3");
        std::fs::write(&path, minimal_mp3()).unwrap();

        let mut tagged_file = lofty::read_from_path(&path).unwrap();
        if tagged_file.primary_tag().is_none() {
            tagged_file.insert_tag(Tag::new(tagged_file.primary_tag_type()));
        }
        let tag = tagged_file.primary_tag_mut().unwrap();
        edit(tag);
        tagged_file
            .save_to_path(&path, lofty::config::WriteOptions::default())
            .unwrap();

        (dir, path)
    }

    /// A minimal, structurally valid MPEG-1 Layer III frame: enough for
    /// `lofty` to recognize the file as MP3 and attach a tag to it. Real
    /// audio content doesn't matter here - only real audio *framing*
    /// does, which is what makes lofty accept the file at all.
    fn minimal_mp3() -> Vec<u8> {
        // 30 repeats of one silent 128kbps 44.1kHz stereo MPEG-1 Layer
        // III frame. A single frame isn't enough for lofty to confirm
        // it's really looking at an MP3 stream (verified directly: one
        // frame fails to parse, thirty parses cleanly) - it wants
        // several consistent, consecutive frame headers before it
        // trusts the file, not just one.
        let mut frame = vec![0xFFu8, 0xFB, 0x90, 0x00];
        frame.resize(417, 0);
        frame.repeat(30)
    }

    /// A `TagMetadata` whose one configured root is `dir` - every test
    /// below keeps its fixture file directly in `dir`, so this is enough
    /// for the external-cover-file lookup to behave exactly as it would
    /// against a real configured media directory.
    fn tags_for(dir: &tempfile::TempDir) -> TagMetadata {
        TagMetadata::new(vec![dir.path().to_path_buf()])
    }

    #[test]
    fn reads_the_album_artist_separately_from_the_track_artist() {
        let (dir, path) = fixture_with(|tag| {
            tag.set_artist("SEED Ensemble; Xana".to_string());
            tag.insert_text(ItemKey::AlbumArtist, "SEED Ensemble".to_string());
        });
        let metadata = tags_for(&dir).metadata(&path);
        assert_eq!(metadata.artist.as_deref(), Some("SEED Ensemble; Xana"));
        assert_eq!(metadata.album_artist.as_deref(), Some("SEED Ensemble"));
    }

    #[test]
    fn spaces_around_a_tag_are_removed_and_a_blank_one_is_missing() {
        for (raw, expected) in [(" Low Tide ", Some("Low Tide")), ("  ", None)] {
            let (dir, path) = fixture_with(|tag| {
                tag.set_artist(raw.to_string());
                tag.set_album(raw.to_string());
                tag.set_genre(raw.to_string());
                tag.insert_text(ItemKey::AlbumArtist, raw.to_string());
            });
            let m = tags_for(&dir).metadata(&path);
            for value in [m.artist, m.album, m.genre, m.album_artist] {
                assert_eq!(value.as_deref(), expected);
            }
        }
    }

    #[test]
    fn reads_artist_album_genre_from_a_real_tag() {
        let (dir, path) = fixture_with(|tag| {
            tag.set_artist("Test Artist".to_string());
            tag.set_album("Test Album".to_string());
            tag.set_genre("Test Genre".to_string());
        });

        let metadata = tags_for(&dir).metadata(&path);
        assert_eq!(metadata.artist.as_deref(), Some("Test Artist"));
        assert_eq!(metadata.album.as_deref(), Some("Test Album"));
        assert_eq!(metadata.genre.as_deref(), Some("Test Genre"));
        assert!(!metadata.has_art);
    }

    #[test]
    fn tag_title_and_track_number_win_over_the_filename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Artist - Album - 01 - Real Title.mp3");
        std::fs::write(&path, minimal_mp3()).unwrap();
        let mut tagged_file = lofty::read_from_path(&path).unwrap();
        tagged_file.insert_tag(Tag::new(tagged_file.primary_tag_type()));
        let tag = tagged_file.primary_tag_mut().unwrap();
        tag.set_title("Real Title".to_string());
        tag.set_track(1);
        tagged_file
            .save_to_path(&path, lofty::config::WriteOptions::default())
            .unwrap();

        let metadata = tags_for(&dir).metadata(&path);
        assert_eq!(metadata.title, "Real Title");
        assert_eq!(metadata.track_number, Some(1));
    }

    #[test]
    fn a_tag_without_a_title_falls_back_to_the_filename() {
        let (dir, path) = fixture_with(|tag| tag.set_artist("A".to_string()));
        let renamed = dir.path().join("07 - From The Name.mp3");
        std::fs::rename(&path, &renamed).unwrap();

        let metadata = tags_for(&dir).metadata(&renamed);
        assert_eq!(metadata.title, "From The Name");
        assert_eq!(metadata.track_number, Some(7));
    }

    #[test]
    fn a_file_with_no_tag_yields_no_metadata_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("untagged.mp3");
        std::fs::write(&path, minimal_mp3()).unwrap();

        let metadata = tags_for(&dir).metadata(&path);
        assert_eq!(metadata.artist, None);
        assert_eq!(metadata.album, None);
        assert_eq!(metadata.genre, None);
        assert!(!metadata.has_art);
    }

    #[test]
    fn an_extension_lofty_does_not_support_yields_no_metadata_without_panicking() {
        // lofty has no WMA support, but core::didl::format still lists
        // .wma as a valid audio extension for byte-serving - a file
        // that reaches this provider with that extension must not
        // crash the scan.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.wma");
        std::fs::write(&path, b"not a real wma file").unwrap();

        let metadata = tags_for(&dir).metadata(&path);
        assert_eq!(metadata.artist, None);
        assert!(!metadata.has_art);
        assert_eq!(metadata.duration_millis, None);
        assert_eq!(metadata.bitrate, None);
        assert_eq!(metadata.sample_rate, None);
        assert_eq!(metadata.bits_per_sample, None);
        assert_eq!(metadata.channels, None);

        assert!(tokio_test_block_on(tags_for(&dir).art(&path)).is_none());
    }

    #[test]
    fn reads_real_audio_properties_from_the_file_itself() {
        // Properties come from the file's real audio framing, not its
        // tag - a file with no tag at all still reports them.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("untagged.mp3");
        std::fs::write(&path, minimal_mp3()).unwrap();

        let metadata = tags_for(&dir).metadata(&path);
        assert_eq!(metadata.sample_rate, Some(44100));
        assert_eq!(metadata.channels, Some(2));
        // lofty computes the overall bitrate empirically (real file
        // size / real duration), not from the nominal 128kbps the
        // frame header declares, so this checks a reasonable range
        // around the expected 16000 bytes/sec (128000 bits / 8) rather
        // than an exact value - close enough confirms the kbps-to-
        // bytes/sec conversion is real and in the right direction,
        // without pinning lofty's own internal rounding.
        let bitrate = metadata
            .bitrate
            .expect("a real audio file should report a bitrate");
        assert!(
            (14000..18000).contains(&bitrate),
            "expected roughly 16000 bytes/sec, got {bitrate}"
        );
    }

    #[test]
    fn reads_a_real_duration_in_milliseconds() {
        // The shared 30-frame fixture's real duration is under one
        // second (each MPEG-1 Layer III frame covers 1152 samples at
        // 44.1kHz, about 26ms) - too short to prove duration_millis
        // is populated at all. This uses enough frames to clear a
        // full second with margin.
        let mut frame = vec![0xFFu8, 0xFB, 0x90, 0x00];
        frame.resize(417, 0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("longer.mp3");
        std::fs::write(&path, frame.repeat(100)).unwrap();

        let metadata = tags_for(&dir).metadata(&path);
        let millis = metadata
            .duration_millis
            .expect("a real audio file should report a non-zero duration");
        assert!(
            (2000..3200).contains(&millis),
            "expected roughly 2.6s for 100 frames, got {millis}ms"
        );
    }

    #[test]
    fn reads_back_an_embedded_picture() {
        let (dir, path) = fixture_with(|tag| {
            tag.push_picture(
                lofty::picture::Picture::unchecked(tiny_png())
                    .pic_type(PictureType::CoverFront)
                    .mime_type(MimeType::Png)
                    .build(),
            );
        });

        let metadata = tags_for(&dir).metadata(&path);
        assert!(metadata.has_art);

        let art = tokio_test_block_on(tags_for(&dir).art(&path)).unwrap();
        assert_eq!(art.mime, "image/png");
        assert_eq!(&art.bytes[..], &tiny_png()[..]);
    }

    #[test]
    fn a_tag_with_no_picture_has_no_art() {
        let (dir, path) = fixture_with(|tag| {
            tag.set_artist("Artist Only".to_string());
        });

        assert!(tokio_test_block_on(tags_for(&dir).art(&path)).is_none());
    }

    #[test]
    fn falls_back_to_an_external_cover_file_when_the_tag_has_no_picture() {
        let (dir, path) = fixture_with(|tag| {
            tag.set_artist("Artist Only".to_string());
        });
        std::fs::write(dir.path().join("cover.jpg"), tiny_png()).unwrap();

        let metadata = tags_for(&dir).metadata(&path);
        assert!(metadata.has_art);

        let art = tokio_test_block_on(tags_for(&dir).art(&path)).unwrap();
        assert_eq!(art.mime, "image/jpeg");
        assert_eq!(&art.bytes[..], &tiny_png()[..]);
    }

    #[test]
    fn an_embedded_picture_wins_over_an_external_cover_file() {
        let (dir, path) = fixture_with(|tag| {
            tag.push_picture(
                lofty::picture::Picture::unchecked(tiny_png())
                    .pic_type(PictureType::CoverFront)
                    .mime_type(MimeType::Png)
                    .build(),
            );
        });
        std::fs::write(dir.path().join("cover.jpg"), b"not the real cover").unwrap();

        let art = tokio_test_block_on(tags_for(&dir).art(&path)).unwrap();
        assert_eq!(art.mime, "image/png");
        assert_eq!(&art.bytes[..], &tiny_png()[..]);
    }

    /// A 1x1 transparent PNG - the smallest real, valid PNG there is.
    fn tiny_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    fn tokio_test_block_on<F: Future>(fut: F) -> F::Output {
        tokio::runtime::Runtime::new().unwrap().block_on(fut)
    }
}
