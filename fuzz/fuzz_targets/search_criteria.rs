//! Fuzzes the `SearchCriteria` text of the `Search` action —
//! attacker-reachable from any device on the LAN (see
//! docs/THREAT_MODEL.md). The property under test is that neither the
//! reader nor the comparison panics or overflows the stack.

#![no_main]

use dlna_rs::index::{Container, Entry, ObjectId};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    if let Ok(criteria) = dlna_rs::fuzz_support::parse_search_criteria(text) {
        criteria.select(vec![Entry::Container(Container {
            id: ObjectId::root(),
            parent_id: None,
            title: text.chars().take(9).collect(),
            child_count: 0,
            artist: Some("B\u{101}r\u{101}n".to_string()),
        })]);
    }
});
