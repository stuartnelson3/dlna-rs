//! `FolderMirror`: a 1:1 mirror of the filesystem, exactly as scanned.
//! The true minimal baseline `ContentSource` — no grouping, no
//! heuristics, just what's on disk.

use crate::content::music_library::sort_children;
use crate::core::content_source::ContentSource;
use crate::index::{Entry, ObjectId, SharedIndex};

pub struct FolderMirror {
    index: SharedIndex,
}

impl FolderMirror {
    /// Takes a `SharedIndex`, not an owned `Index` — the rescan timer
    /// (`rescan::run`) replaces its contents wholesale on a schedule, and
    /// this is how `FolderMirror` sees that without needing to be
    /// reconstructed or handed a new value each time.
    pub fn new(index: SharedIndex) -> FolderMirror {
        FolderMirror { index }
    }
}

impl ContentSource for FolderMirror {
    fn children(&self, id: &ObjectId) -> Option<Vec<Entry>> {
        let mut children = self.index.children(id)?;
        sort_children(&mut children);
        Some(children)
    }

    fn entry(&self, id: &ObjectId) -> Option<Entry> {
        self.index.entry(id)
    }

    fn is_ready(&self) -> bool {
        self.index.is_scanned()
    }

    /// Every folder and every file below the root.
    fn library(&self) -> Option<Vec<Entry>> {
        let mut found = Vec::new();
        let mut folders = vec![ObjectId::root()];
        while let Some(id) = folders.pop() {
            for entry in self.index.children(&id).unwrap_or_default() {
                if let Entry::Container(folder) = &entry {
                    folders.push(folder.id.clone());
                }
                found.push(entry);
            }
        }
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::IndexBuilder;

    #[test]
    fn delegates_to_the_underlying_index() {
        let mut builder = IndexBuilder::new();
        let id = builder.add_container(&ObjectId::root(), "Music".to_string());
        let mirror = FolderMirror::new(SharedIndex::new(builder.build()));

        assert_eq!(mirror.entry(&id).unwrap().id(), &id);
        assert_eq!(mirror.children(&ObjectId::root()).unwrap().len(), 1);
    }

    #[test]
    fn root_of_an_empty_index_is_an_empty_container() {
        let mirror = FolderMirror::new(SharedIndex::new(IndexBuilder::new().build()));
        assert_eq!(mirror.children(&ObjectId::root()), Some(Vec::new()));
    }

    #[test]
    fn children_are_sorted_by_track_number_not_insertion_order() {
        use crate::index::TrackTags;
        use std::path::PathBuf;
        use std::time::SystemTime;

        let mut builder = IndexBuilder::new();
        let album = builder.add_container(&ObjectId::root(), "Album".to_string());
        // Inserted out of order, with titles that sort differently from
        // their track numbers, the way tag titles do.
        for (title, track) in [
            ("Zebra", Some(1)),
            ("Apple", Some(3)),
            ("Mango", Some(2)),
            ("Loose", None),
        ] {
            builder.add_item_with_tags(
                &album,
                title.to_string(),
                PathBuf::from(format!("/music/{title}.flac")),
                1,
                SystemTime::UNIX_EPOCH,
                TrackTags {
                    track_number: track,
                    ..Default::default()
                },
            );
        }
        let mirror = FolderMirror::new(SharedIndex::new(builder.build()));

        let titles: Vec<String> = mirror
            .children(&album)
            .unwrap()
            .into_iter()
            .map(|e| match e {
                Entry::Item(i) => i.title,
                Entry::Container(c) => c.title,
            })
            .collect();
        assert_eq!(titles, ["Zebra", "Mango", "Apple", "Loose"]);
    }

    #[test]
    fn subfolders_come_first_then_tracks_in_track_order() {
        use crate::index::TrackTags;
        use std::path::PathBuf;
        use std::time::SystemTime;

        let mut builder = IndexBuilder::new();
        let album = builder.add_container(&ObjectId::root(), "Album".to_string());
        builder.add_container(&album, "CD2".to_string());
        builder.add_container(&album, "CD1".to_string());
        for (title, track) in [("Bonus B", Some(2)), ("Bonus A", Some(1))] {
            builder.add_item_with_tags(
                &album,
                title.to_string(),
                PathBuf::from(format!("/music/{title}.flac")),
                1,
                SystemTime::UNIX_EPOCH,
                TrackTags {
                    track_number: track,
                    ..Default::default()
                },
            );
        }
        let mirror = FolderMirror::new(SharedIndex::new(builder.build()));

        let titles: Vec<String> = mirror
            .children(&album)
            .unwrap()
            .into_iter()
            .map(|e| match e {
                Entry::Item(i) => i.title,
                Entry::Container(c) => c.title,
            })
            .collect();
        assert_eq!(titles, ["CD1", "CD2", "Bonus A", "Bonus B"]);
    }

    #[test]
    fn reflects_a_rescan_replacing_the_shared_index() {
        let shared = SharedIndex::new(IndexBuilder::new().build());
        let mirror = FolderMirror::new(shared.clone());
        assert_eq!(mirror.children(&ObjectId::root()), Some(Vec::new()));

        let mut builder = IndexBuilder::new();
        builder.add_container(&ObjectId::root(), "New".to_string());
        shared.replace(builder.build());

        assert_eq!(mirror.children(&ObjectId::root()).unwrap().len(), 1);
    }
}
