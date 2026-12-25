//! A meeting deleted on the phone while the Mac is recording more of it.
//! One test function, because it points `MILKRICE_HOME` at a temporary folder.
mod common;
use common::TempDir;
use milkrice_core::{
    paths,
    store::{Meeting, Store},
};
use milkrice_sync::{
    desktop,
    folder::Vault,
    merge::{self, Clock, MeetingState},
};
use serde_json::json;
use std::collections::BTreeMap;

const ID: &str = "0f8b1c52-6a7e-4d1b-9a53-2f6c1f0b7e11";

#[test]
fn a_deletion_waits_for_the_recording_and_takes_the_audio_with_it() {
    let tmp = TempDir::new("desktop-delete");
    std::env::set_var("MILKRICE_HOME", tmp.0.join("home"));
    std::env::set_var("MILKRICE_SYNC_KEYFILE", tmp.0.join("key.hex"));
    let store = Store::open(&paths::db_path()).unwrap();
    store
        .create_meeting(&Meeting { id: ID.into(), title: "Budget review".into(), created_at: chrono::Utc::now(), status: "done".into(), ..Default::default() })
        .unwrap();
    let audio = paths::audio_dir().join(ID);
    std::fs::create_dir_all(&audio).unwrap();
    std::fs::write(audio.join("0.m4a"), b"audio").unwrap();

    let cfg = desktop::init(Some(tmp.0.join("drive"))).unwrap();
    let mac = desktop::open_vault(&cfg).unwrap();
    desktop::sync_pass(&cfg, &mac, &store).unwrap();

    store.mark_started(ID).unwrap();
    let phone = Vault { root: mac.root.clone(), vault_id: mac.vault_id, key_id: mac.key_id, key: mac.key };
    let (recs, _) = phone.read_records("phone").unwrap();
    let (mut clock, mut state) = (Clock::new("phone"), MeetingState::new());
    let wall = chrono::Utc::now().timestamp_millis() as u64;
    let mut fields = merge::merge(ID, &BTreeMap::new(), &mut state, &recs[ID], &mut clock, wall).apply;
    fields.insert("deleted".into(), json!(true));
    phone.write_record(&merge::merge(ID, &fields, &mut state, &recs[ID], &mut clock, wall).record).unwrap();

    let r = desktop::sync_pass(&cfg, &mac, &store).unwrap();
    assert!(r.imported.is_empty() && r.exported == 0, "{r:?}");
    assert!(store.get_meeting(ID).unwrap().is_some(), "the meeting being recorded stays");
    assert!(audio.exists());

    store.mark_stopped(ID, 3000).unwrap();
    desktop::sync_pass(&cfg, &mac, &store).unwrap();
    assert!(store.get_meeting(ID).unwrap().is_none());
    assert!(!audio.exists(), "no audio is left behind");
}
