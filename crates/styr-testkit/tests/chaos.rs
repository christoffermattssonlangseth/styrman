//! The fake daemon's chaos mode (the app's crash rehearsal) against a real
//! in-process daemon: the stream lands, deleted sessions go, restarts keep the
//! history, and the pairing link is handed out on request.

use std::time::Duration;
use styr_testkit::TestDaemon;
use styr_testkit::chaos::{Chaos, ChaosConfig, Step};

fn quick(seed: u64) -> ChaosConfig {
    ChaosConfig {
        hook_pause: Duration::ZERO,
        ..ChaosConfig::new(seed)
    }
}

#[test]
fn the_stream_survives_drops_and_deletes() {
    let mut daemon = TestDaemon::start_as_owner_on_port(0);
    let mut chaos = Chaos::new(quick(7), None);
    chaos.begin(&daemon);
    let big = chaos.big_session().to_owned();
    let sides = chaos.side_sessions();
    assert_eq!(sides.len(), 3);

    chaos.apply(&mut daemon, Step::Turns { side: None, turns: 5 });
    let before = daemon.events(&big).len();
    assert!(before >= 5, "the big session got its turns: {before}");
    let shared = daemon.sessions(false);
    assert!(shared.iter().any(|s| s.native_id == big), "shared with the app");

    chaos.apply(&mut daemon, Step::DropConnections);
    // Kept, plus what the daemon adds itself on start (it closes the permission
    // request the restart left open).
    let after = daemon.events(&big).len();
    assert!(after >= before && after <= before + 2, "history kept over the restart: {before} → {after}");

    chaos.apply(&mut daemon, Step::DeleteSide(1));
    assert!(daemon.session_by_native(&sides[1]).is_none(), "deleted");
    let now = chaos.side_sessions();
    assert_ne!(now[1], sides[1], "a new side session took its place");
    assert!(daemon.session_by_native(&now[1]).is_some());

    chaos.apply(&mut daemon, Step::Turns { side: None, turns: 2 });
    assert!(daemon.events(&big).len() > before, "the stream goes on after a drop");
    assert_eq!(chaos.report.drops, 1);
    assert_eq!(chaos.report.deleted, 1);
}

#[test]
fn a_seeded_run_keeps_going_and_pairs_on_request() {
    let control = tempfile::tempdir().unwrap();
    let mut daemon = TestDaemon::start_as_owner_on_port(0);
    let mut chaos = Chaos::new(quick(11), Some(control.path().to_owned()));
    chaos.begin(&daemon);
    std::fs::write(control.path().join("pair-iphone"), "").unwrap();
    chaos.run_steps(&mut daemon, 30);
    let link = std::fs::read_to_string(control.path().join("link-iphone")).unwrap();
    assert!(link.starts_with("styrman://pair?url=ws%3A%2F%2F127.0.0.1%3A"), "{link}");
    assert!(link.contains("&code="), "{link}");
    assert!(!control.path().join("pair-iphone").exists(), "answered once");
    // Right after a link no restart happens: the code must survive until redeemed.
    assert_eq!(chaos.report.drops, 0);
    assert!(chaos.report.turns > 0);
    assert!(daemon.session_by_native(chaos.big_session()).is_some());
}

#[test]
fn the_big_session_can_be_the_lead() {
    let mut daemon = TestDaemon::start_as_owner_on_port(0);
    let mut chaos = Chaos::new(quick(3), None);
    chaos.begin(&daemon);
    chaos.make_lead(&mut daemon);
    let big = daemon.session_by_native(chaos.big_session()).expect("still there");
    assert_eq!(big.role, Some(styr_core::ipc::SessionRole::Lead));
    chaos.apply(&mut daemon, Step::Turns { side: None, turns: 1 });
    let big = daemon.session_by_native(chaos.big_session()).unwrap();
    assert_eq!(big.role, Some(styr_core::ipc::SessionRole::Lead), "stays the Lead");
}
