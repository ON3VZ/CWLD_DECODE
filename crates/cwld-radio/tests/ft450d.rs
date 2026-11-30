//! Tests for the Yaesu FT-450D driver, with a simulated serial line. The exact text on the
//! wire is checked, because the radio ignores a command with a wrong number of digits.

use cwld_radio::yaesu_ft450d::{is_forbidden, prepare_text, BLOCK_MAX, TEXT_TX_ENABLED};
use cwld_radio::{CwTextMode, Ft450dRig, GuardedRig, ManualClock, MockHandle, MockTransport, Rig, RigError};
use cwld_types::{PolicyHandle, RadioCommand, RadioMode, RigEvent, TxPolicy};

fn rig() -> (Ft450dRig<MockTransport>, MockHandle, ManualClock) {
    let (t, h) = MockTransport::new();
    let clock = ManualClock::default();
    (Ft450dRig::new(t, Box::new(clock.clone())), h, clock)
}

fn rig_with_text() -> (Ft450dRig<MockTransport>, MockHandle, ManualClock) {
    let (t, h) = MockTransport::new();
    let clock = ManualClock::default();
    (Ft450dRig::new(t, Box::new(clock.clone())).enable_text_tx_untested(), h, clock)
}

fn invalid(r: Result<(), RigError>) -> String {
    match r {
        Err(RigError::InvalidArgument(s)) => s,
        other => panic!("expected InvalidArgument, got {other:?}"),
    }
}

// ---------- connecting and status ----------

#[test]
fn first_poll_identifies_switches_on_auto_information_and_reads_the_beacon_interval() {
    let (mut r, h, _c) = rig();
    r.poll();
    let w = h.take_written_text();
    assert!(w.starts_with("ID;AI1;EX004;"), "{w}");
    assert!(w.contains("FA;MD0;TX;KS;SM0;"), "{w}");
    // Text sending is off, so the beacon texts are not even read.
    assert!(!w.contains("KM"), "{w}");
    r.poll();
    assert!(!h.take_written_text().contains("ID;"), "identification is asked once");
}

#[test]
fn status_answers_become_events() {
    let (mut r, h, _c) = rig();
    h.feed_text("ID0244;FA07030000;MD07;TX2;KS025;SM0255;");
    let ev = r.poll();
    assert!(ev.contains(&RigEvent::Connected(true)));
    assert!(ev.contains(&RigEvent::Frequency(7_030_000)));
    assert!(ev.contains(&RigEvent::Mode(RadioMode::CwReverse)));
    assert!(ev.contains(&RigEvent::Tx(true)), "TX2: the radio transmits by itself (paddle)");
    assert!(ev.contains(&RigEvent::CwSpeed(25)));
    assert!(ev.contains(&RigEvent::SMeter(100)));
    assert!(!ev.iter().any(|e| matches!(e, RigEvent::Warning(_))), "{ev:?}");
}

#[test]
fn another_radio_on_the_port_gives_a_warning() {
    let (mut r, h, _c) = rig();
    h.feed_text("ID0800;");
    assert!(r.poll().contains(&RigEvent::Warning("not_a_ft450d".into())));
}

#[test]
fn an_if_push_gives_frequency_and_mode() {
    let (mut r, h, _c) = rig();
    // P1 001, P2 14030000, P3 +0000, P4 0, P5 0, P6 3 (CW), P7 0, P8 0, P9 00, P10 0.
    h.feed_text("IF00114030000+00000030000 0;");
    let ev = r.poll();
    assert!(ev.contains(&RigEvent::Frequency(14_030_000)), "{ev:?}");
    assert!(!ev.iter().any(|e| matches!(e, RigEvent::Mode(_))), "already CW, no change");
    h.feed_text("IF00114030000+00000020000 0;");
    assert!(r.poll().contains(&RigEvent::Mode(RadioMode::Usb)));
}

#[test]
fn answers_split_over_two_reads_are_put_together() {
    let (mut r, h, _c) = rig();
    h.feed_text("FA0703");
    assert!(!r.poll().iter().any(|e| matches!(e, RigEvent::Frequency(_))));
    h.feed_text("0000;");
    assert!(r.poll().contains(&RigEvent::Frequency(7_030_000)));
}

#[test]
fn silence_means_disconnected_and_auto_information_is_asked_again_after_a_return() {
    let (mut r, h, c) = rig();
    h.feed_text("ID0244;");
    r.poll();
    h.take_written_text();
    c.advance(3_500);
    let ev = r.poll();
    assert!(ev.contains(&RigEvent::Connected(false)));
    assert!(ev.contains(&RigEvent::Warning("no_answer".into())));
    // The radio comes back (switched on again): AI is off by then, so it is asked again.
    h.feed_text("FA07030000;");
    let ev = r.poll();
    assert!(ev.contains(&RigEvent::Connected(true)));
    r.poll();
    let w = h.take_written_text();
    assert!(w.contains("AI1;"), "{w}");
}

#[test]
fn fast_poll_asks_the_transmit_state() {
    let (mut r, h, _c) = rig();
    r.fast_poll();
    assert_eq!(h.take_written_text(), "TX;");
}

// ---------- commands with a fixed number of digits ----------

#[test]
fn frequency_has_eight_digits_and_a_range() {
    let (mut r, h, _c) = rig();
    r.execute(&RadioCommand::SetFrequency(7_030_000)).unwrap();
    r.execute(&RadioCommand::SetFrequency(50_090_000)).unwrap();
    assert_eq!(h.take_written_text(), "FA07030000;FA50090000;");
    assert_eq!(invalid(r.execute(&RadioCommand::SetFrequency(144_300_000))), "frequency");
    assert_eq!(invalid(r.execute(&RadioCommand::SetFrequency(10_000))), "frequency");
    assert_eq!(h.take_written_text(), "");
}

#[test]
fn mode_and_speed_commands() {
    let (mut r, h, _c) = rig();
    r.execute(&RadioCommand::SetMode(RadioMode::Cw)).unwrap();
    r.execute(&RadioCommand::SetMode(RadioMode::CwReverse)).unwrap();
    r.execute(&RadioCommand::SetCwSpeed(4)).unwrap();
    r.execute(&RadioCommand::SetCwSpeed(28)).unwrap();
    r.execute(&RadioCommand::SetCwSpeed(60)).unwrap();
    assert_eq!(h.take_written_text(), "MD03;MD07;KS004;KS028;KS060;");
    assert_eq!(invalid(r.execute(&RadioCommand::SetCwSpeed(3))), "speed");
    assert_eq!(invalid(r.execute(&RadioCommand::SetCwSpeed(61))), "speed");
}

#[test]
fn transmit_on_by_cat_is_refused_transmit_off_is_allowed() {
    let (mut r, h, _c) = rig();
    assert_eq!(invalid(r.execute(&RadioCommand::SetPtt(true))), "not_supported");
    assert_eq!(invalid(r.execute(&RadioCommand::KeyDown(true))), "not_supported");
    r.execute(&RadioCommand::SetPtt(false)).unwrap();
    assert_eq!(h.take_written_text(), "TX0;");
}

// ---------- safety ----------

#[test]
fn dangerous_commands_are_forbidden() {
    for bad in ["PS0;", "ps0;", "EX004005;", "KY6;", "KM1CQ CQ;", "FA07030000;PS0;", "FA;KY7;"] {
        assert!(is_forbidden(bad), "{bad}");
    }
    for ok in ["FA;", "EX004;", "KM1;", "ID;AI1;EX004;", "TX0;"] {
        assert!(!is_forbidden(ok), "{ok}");
    }
}

#[test]
fn raw_commands_cannot_play_or_write_the_beacon_or_switch_off() {
    let (mut r, h, _c) = rig();
    for bad in ["KY6;", "KM1TEST;", "EX004010;", "PS0;"] {
        assert_eq!(invalid(r.execute(&RadioCommand::Raw(bad.as_bytes().to_vec()))), "forbidden command");
    }
    assert_eq!(h.take_written_text(), "");
}

#[test]
#[allow(clippy::assertions_on_constants)]
fn text_sending_is_off_until_the_stop_is_proven() {
    assert!(!TEXT_TX_ENABLED, "switch on only after the stop has been proven on a real FT-450D");
    let (mut r, h, _c) = rig();
    assert_eq!(r.capabilities().cw_text, CwTextMode::None);
    assert!(!r.capabilities().dtr_keying && !r.capabilities().swr_meter && !r.capabilities().scope);
    let err = r.execute(&RadioCommand::SendCw("CQ CQ DE ON3VZ".into()));
    assert_eq!(err.as_ref().unwrap_err().code(), "ft450d_text_off");
    assert_eq!(invalid(err), "ft450d_text_off");
    r.execute(&RadioCommand::StopCw).unwrap();
    assert_eq!(h.take_written_text(), "");
}

#[test]
fn through_the_guard_nothing_transmits_outside_live() {
    let (t, h) = MockTransport::new();
    let policy = PolicyHandle::new(TxPolicy::default());
    let mut g = GuardedRig::new(Ft450dRig::new(t, Box::new(ManualClock::default())).enable_text_tx_untested(), policy);
    assert!(g.execute(&RadioCommand::SendCw("TEST".into())).is_err());
    assert!(!h.take_written_text().contains("KY"));
}

// ---------- text for the beacon memory ----------

#[test]
fn text_is_cleaned_to_what_the_radio_can_send() {
    let p = prepare_text("cq cq de on3vz <AR> qrz? 5nn tu.");
    assert_eq!(p.blocks, vec!["CQ CQ DE ON3VZ QRZ 5NN TU".to_string()]);
    assert_eq!(p.dropped, vec!['<', '?', '.']);
    assert_eq!(prepare_text("ON3VZ/P").blocks, vec!["ON3VZ/P".to_string()]);
}

#[test]
fn long_text_is_cut_between_words_in_blocks_that_fit() {
    let text = "CQ CQ CQ DE ON3VZ ON3VZ ON3VZ PSE K CQ CQ CQ DE ON3VZ ON3VZ ON3VZ PSE K";
    let p = prepare_text(text);
    assert!(p.blocks.len() > 1);
    assert!(p.blocks.iter().all(|b| b.len() <= BLOCK_MAX), "{:?}", p.blocks);
    assert_eq!(p.blocks.join(" "), text);
    let long = "A".repeat(BLOCK_MAX + 5);
    let p = prepare_text(&long);
    assert_eq!(p.blocks, vec!["A".repeat(BLOCK_MAX), "A".repeat(5)]);
}

/// Brings an untested text rig to the point where it may send: CW, beacon interval OFF,
/// beacon texts saved.
fn ready(r: &mut Ft450dRig<MockTransport>, h: &MockHandle) {
    h.feed_text("ID0244;MD03;EX004000;KM1MY BEACON;");
    r.poll();
    h.take_written_text();
}

#[test]
fn untested_text_path_waits_for_beacon_interval_off_and_saved_texts() {
    let (mut r, h, _c) = rig_with_text();
    r.poll();
    let w = h.take_written_text();
    assert!(w.contains("KM1;"), "beacon text 1 is read first: {w}");
    assert!(!w.contains("KM2") && !w.contains("KM3"), "{w}");
    // Nothing known yet: the text waits.
    r.execute(&RadioCommand::SendCw("CQ".into())).unwrap();
    assert!(!h.take_written_text().contains("KY"));
    // Beacon interval on: refused, and a warning.
    h.feed_text("MD03;EX004010;KM1MY BEACON;");
    let ev = r.poll();
    assert!(ev.contains(&RigEvent::Warning("ft450d_beacon_on".into())));
    assert!(!h.take_written_text().contains("KY"));
    let err = r.execute(&RadioCommand::SendCw("CQ".into()));
    assert_eq!(err.as_ref().unwrap_err().code(), "ft450d_beacon_on");
}

#[test]
fn untested_text_path_sends_one_block_at_a_time() {
    let (mut r, h, c) = rig_with_text();
    ready(&mut r, &h);
    let text = "CQ CQ CQ DE ON3VZ ON3VZ ON3VZ PSE K CQ CQ DE ON3VZ K";
    r.execute(&RadioCommand::SendCw(text.into())).unwrap();
    let w = h.take_written_text();
    assert!(w.starts_with("KM1CQ CQ CQ DE ON3VZ ON3VZ ON3VZ PSE K CQ;KY6;"), "{w}");
    assert_eq!(w.matches("KY6;").count(), 1, "one block at a time: {w}");
    // Still playing: the next block waits.
    h.feed_text("TX1;");
    r.poll();
    assert!(!h.take_written_text().contains("KY6;"));
    // The radio is back on receive: next block.
    c.advance(500);
    h.feed_text("TX0;");
    r.poll();
    let w = h.take_written_text();
    assert!(w.contains("KM1CQ DE ON3VZ K;KY6;"), "{w}");
}

#[test]
fn untested_stop_drops_waiting_blocks_and_says_the_block_finishes() {
    let (mut r, h, _c) = rig_with_text();
    ready(&mut r, &h);
    r.execute(&RadioCommand::SendCw("CQ CQ CQ DE ON3VZ ON3VZ ON3VZ PSE K CQ CQ DE ON3VZ K".into())).unwrap();
    h.take_written_text();
    r.execute(&RadioCommand::StopCw).unwrap();
    let ev = r.poll();
    assert!(ev.contains(&RigEvent::Warning("ft450d_stop_after_block".into())), "{ev:?}");
    h.feed_text("TX1;TX0;");
    r.poll();
    assert!(!h.take_written_text().contains("KY6;"), "nothing more after a stop");
}

#[test]
fn untested_beacon_texts_are_put_back_when_the_driver_closes() {
    let (mut r, h, _c) = rig_with_text();
    ready(&mut r, &h);
    r.execute(&RadioCommand::SendCw("TEST".into())).unwrap();
    h.take_written_text();
    drop(r);
    let w = h.take_written_text();
    assert_eq!(w, "KM1MY BEACON;");
}

#[test]
fn beacon_texts_are_not_written_back_when_cwld_never_used_them() {
    let (mut r, h, _c) = rig_with_text();
    ready(&mut r, &h);
    drop(r);
    assert_eq!(h.take_written_text(), "");
}

// ---------- split ----------

/// A rig that has read its status: VFO-A on the display, 7030 kHz, CW.
fn on_vfo_a() -> (Ft450dRig<MockTransport>, MockHandle, ManualClock) {
    let (mut r, h, c) = rig();
    h.feed_text("ID0244;FA07030000;MD03;VS0;FT0;FB07030000;");
    r.poll();
    h.take_written_text();
    (r, h, c)
}

#[test]
fn split_state_is_read_every_poll() {
    let (mut r, h, _c) = on_vfo_a();
    r.poll();
    assert!(h.take_written_text().contains("FT;FB;VS;"));
}

#[test]
fn split_copies_vfo_a_sets_vfo_b_and_transmits_on_it() {
    let (mut r, h, _c) = on_vfo_a();
    r.execute(&RadioCommand::SetSplit(7_031_500)).unwrap();
    assert_eq!(h.take_written_text(), "VV;FB07031500;FT1;");
    let want = cwld_types::SplitState { on: true, tx_hz: Some(7_031_500) };
    assert_eq!(r.status().split, want);
    assert!(r.poll().contains(&RigEvent::Split(want)));
    // The radio confirms: no second event.
    h.feed_text("FT1;FB07031500;");
    assert!(!r.poll().iter().any(|e| matches!(e, RigEvent::Split(_))));
}

#[test]
fn split_off_transmits_on_the_displayed_vfo_again() {
    let (mut r, h, _c) = on_vfo_a();
    r.execute(&RadioCommand::SetSplit(7_031_500)).unwrap();
    r.poll();
    h.take_written_text();
    r.execute(&RadioCommand::SplitOff).unwrap();
    assert_eq!(h.take_written_text(), "FT0;");
    assert_eq!(r.status().split, cwld_types::SplitState::default());
    assert!(r.poll().contains(&RigEvent::Split(cwld_types::SplitState::default())));
}

#[test]
fn split_set_on_the_radio_itself_is_seen() {
    let (mut r, h, _c) = on_vfo_a();
    h.feed_text("FB07032000;FT1;");
    let want = cwld_types::SplitState { on: true, tx_hz: Some(7_032_000) };
    assert!(r.poll().contains(&RigEvent::Split(want)));
    // The operator turns VFO-B while in split.
    h.feed_text("FB07033000;");
    assert!(r.poll().contains(&RigEvent::Split(cwld_types::SplitState { on: true, tx_hz: Some(7_033_000) })));
    h.feed_text("FT0;");
    assert!(r.poll().contains(&RigEvent::Split(cwld_types::SplitState::default())));
}

#[test]
fn split_is_refused_on_vfo_b_and_before_the_vfo_is_known() {
    let (mut r, h, _c) = rig();
    assert!(matches!(r.execute(&RadioCommand::SetSplit(7_031_500)), Err(RigError::NotConnected)));
    h.feed_text("ID0244;VS1;");
    r.poll();
    h.take_written_text();
    let err = r.execute(&RadioCommand::SetSplit(7_031_500));
    assert_eq!(err.as_ref().unwrap_err().code(), "ft450d_vfo_b");
    assert_eq!(h.take_written_text(), "", "nothing is copied the wrong way");
    assert!(!r.status().split.on);
}

#[test]
fn split_frequency_has_eight_digits_and_a_range() {
    let (mut r, h, _c) = on_vfo_a();
    r.execute(&RadioCommand::SetSplit(50_091_000)).unwrap();
    assert_eq!(h.take_written_text(), "VV;FB50091000;FT1;");
    assert_eq!(invalid(r.execute(&RadioCommand::SetSplit(144_300_000))), "frequency");
}

#[test]
fn split_through_the_guard_is_allowed_outside_live_like_the_other_radios() {
    // Split does not key the radio by itself. Its class is decided in cwld-types, not here.
    let class = RadioCommand::SetSplit(7_031_500).class();
    let (t, h) = MockTransport::new();
    let mut g = GuardedRig::new(Ft450dRig::new(t, Box::new(ManualClock::default())), PolicyHandle::new(TxPolicy::default()));
    h.feed_text("VS0;");
    g.poll();
    h.take_written_text();
    let r = g.execute(&RadioCommand::SetSplit(7_031_500));
    assert_eq!(r.is_ok(), class != cwld_types::CommandClass::Transmit, "{class:?} {r:?}");
}
