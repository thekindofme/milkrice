//! The Obsidian notes today's exporter writes, byte for byte. `plugin_obsidian.rs` checks that
//! the plugin writes the same.
mod obsidian_cases;

use milkrice_core::obsidian::{export, worth_a_note};
use obsidian_cases::*;

#[test]
fn the_exporter_writes_the_golden_notes() {
    auckland();
    for case in cases() {
        let root = temp(case.name);
        case.seed(&root);
        let opts = case.opts(&root);
        let mut previous = None;
        if let Some(old) = case.renamed_from {
            let m = milkrice_core::store::Meeting { title: old.into(), ..case.meeting.clone() };
            let p = export(&m, &case.segments, &opts, None).unwrap();
            add_before_rename(&p);
            previous = Some(p);
        }
        if worth_a_note(&case.meeting, &case.segments) {
            export(&case.meeting, &case.segments, &opts, previous.as_deref()).unwrap();
        }
        check(case.name, &snapshot(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
