//! The Mac's local sync state (`state.json`): a damaged file stops sync instead of letting this
//! Mac overwrite other devices' edits, and state left from an earlier setup isn't reused.
//! One test function, because it points `MILKRICE_HOME` at a temporary folder.
mod common;
use common::TempDir;
use milkrice_core::store::{Meeting, Store};
use milkrice_sync::{
    desktop,
    folder::Vault,
    merge::{self, Clock, MeetingState},
};
use serde_json::json;
use std::collections::BTreeMap;

fn wall() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}

#[test]
fn damaged_or_stale_state_never_overwrites_other_devices() {
    let tmp = TempDir::new("desktop-state");
    std::env::set_var("MILKRICE_HOME", tmp.0.join("home"));
    std::env::set_var("MILKRICE_SYNC_KEYFILE", tmp.0.join("key.hex"));
    let store = Store::open(&milkrice_core::paths::db_path()).unwrap();
    store
        .create_meeting(&Meeting { id: "mac-1".into(), title: "Budget review".into(), created_at: chrono::Utc::now(), status: "done".into(), ..Default::default() })
        .unwrap();

    let cfg = desktop::init(Some(tmp.0.join("drive/one"))).unwrap();
    let mac = desktop::open_vault(&cfg).unwrap();
    let phone = Vault { root: mac.root.clone(), vault_id: mac.vault_id, key_id: mac.key_id, key: mac.key };
    assert_eq!(desktop::sync_pass(&cfg, &mac, &store).unwrap().exported, 1, "no state file yet is a fresh start");

    // The phone renames the Mac's meeting.
    let (recs, _) = phone.read_records("phone").unwrap();
    let mut clock = Clock::new("phone");
    let mut pstate = MeetingState::new();
    let mut local = merge::merge("mac-1", &BTreeMap::new(), &mut pstate, &recs["mac-1"], &mut clock, wall()).apply;
    local.insert("title".into(), json!("Budget review (moved to Friday)"));
    let out = merge::merge("mac-1", &local, &mut pstate, &recs["mac-1"], &mut clock, wall());
    phone.write_record(&out.record).unwrap();

    // state.json is damaged: the pass stops before it stamps or writes anything.
    let state_path = desktop::sync_dir().join("state.json");
    let good = std::fs::read(&state_path).unwrap();
    let mac_rec = mac.root.join("m/mac-1").join(format!("{}.rec", cfg.device_id));
    let rec_before = std::fs::read(&mac_rec).unwrap();
    std::fs::write(&state_path, b"{\"clock\": {\"dev").unwrap();
    let err = desktop::sync_pass(&cfg, &mac, &store).unwrap_err();
    assert!(format!("{err:#}").contains("state.json"), "{err:#}");
    assert_eq!(std::fs::read(&mac_rec).unwrap(), rec_before, "the Mac's record is left as it was");
    assert_eq!(std::fs::read(&state_path).unwrap(), b"{\"clock\": {\"dev", "the damaged file is kept");
    assert!(desktop::sync_pass(&cfg, &mac, &store).is_err(), "and sync stays stopped");

    // With the state back, the phone's newer title wins.
    std::fs::write(&state_path, &good).unwrap();
    let r = desktop::sync_pass(&cfg, &mac, &store).unwrap();
    assert_eq!(r.imported, vec!["mac-1".to_string()]);
    assert_eq!(store.get_meeting("mac-1").unwrap().unwrap().title, "Budget review (moved to Friday)");

    // Sync is turned off and set up again (a new device id), and a pass that was still running
    // saves the old state after leaving removed it. That state must not be reused.
    let stale = std::fs::read(&state_path).unwrap();
    desktop::leave().unwrap();
    assert!(!state_path.exists());
    std::fs::write(&state_path, &stale).unwrap();
    let cfg2 = desktop::init(Some(tmp.0.join("drive/two"))).unwrap();
    assert_ne!(cfg2.device_id, cfg.device_id);
    let mac2 = desktop::open_vault(&cfg2).unwrap();
    assert_eq!(desktop::sync_pass(&cfg2, &mac2, &store).unwrap().exported, 1);
    assert!(mac2.root.join("m/mac-1").join(format!("{}.rec", cfg2.device_id)).exists());
    assert!(!mac2.root.join("m/mac-1").join(format!("{}.rec", cfg.device_id)).exists(), "nothing is written under the old device id");
    assert_eq!(desktop::sync_pass(&cfg2, &mac2, &store).unwrap().exported, 0, "a quiet pass uploads nothing");
}
