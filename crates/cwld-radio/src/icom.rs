//! Driver for the Icom IC-7300 MK II over CI-V (USB virtual serial port).

use crate::civ::{self, cmd, Frame};
use crate::civ_scope::{self, ScopeAssembler};
use crate::clock::Clock;
use crate::error::RigError;
use crate::keyer::{self, KeyerError, ProsignStyle};
use crate::rig::{Capabilities, CwTextMode, Rig, RigInfo};
use crate::transport::Transport;
use cwld_types::{RadioCommand, RadioMode, RadioStatus, RigEvent, ScopeSweep, SplitState};
use std::collections::VecDeque;

/// CI-V 0x17 takes at most 30 characters per command.
pub const CHUNK: usize = 30;
/// Extra time added to the estimated sending time of a block, in ms.
const MARGIN_MS: u64 = 200;
/// The next block of the same message goes out when the previous one should be finished,
/// without waiting for the radio to report receive. With semi break-in the radio stays on
/// transmit for its break-in delay after the last element, so the next block keeps it there
/// and the message has no receive gap. Only within this time after the estimated end: a radio
/// that still transmits much later is keyed by the paddle, and then we wait as before.
const CHAIN_WINDOW_MS: u64 = 600;
/// The radio must start transmitting within this time after a block was sent.
const TX_START_DEADLINE_MS: u64 = 2_000;
/// No frame from the radio for this long counts as "not connected".
const SILENCE_MS: u64 = 3_000;
/// After CWLD set or cleared split, answers to older reads are ignored for this long, so the
/// split state does not flicker.
const SPLIT_HOLD_MS: u64 = 800;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ack {
    /// The acknowledgement of a CW block.
    Block,
    /// The acknowledgement of anything else we set.
    Other,
    /// A read of the AF level or break-in. The radio answers with data, or with NG when it does
    /// not know the command; either way it takes the place of an acknowledgement, so an NG for
    /// a read is never taken for a refused CW block.
    Read,
}

pub struct IcomRig<T: Transport> {
    t: T,
    clock: Box<dyn Clock>,
    parser: civ::Parser,
    radio: u8,
    pipeline: bool,
    /// Send the next block at the estimated end of the previous one (see `CHAIN_WINDOW_MS`).
    /// Switched off for the session when the radio refuses such a block.
    chain: bool,
    /// The last block went out while the radio still reported transmit.
    chained_send: bool,
    status: RadioStatus,
    events: Vec<RigEvent>,
    queue: VecDeque<String>,
    last_block: Option<String>,
    acks: VecDeque<Ack>,
    busy_until: u64,
    ng_count: u8,
    tx_seen_since_send: bool,
    tx_deadline: Option<u64>,
    last_rx: Option<u64>,
    started: u64,
    scope: ScopeAssembler,
    /// The newest complete scope sweep. Only the newest is passed on, at most one per poll.
    scope_latest: Option<ScopeSweep>,
    audio: crate::AudioControls,
    split_hold_until: u64,
    /// Set while CWLD waits for the answer to "is the scope on?" (`27 10`), with the time asked.
    /// Switching the scope on (`27 10 01`) resets the screen of the radio (meters under the
    /// waterfall disappear), so CWLD only does that when the scope is really off.
    scope_asked_at: Option<u64>,
}

/// How long CWLD waits for the answer to "is the scope on?" before it switches it on anyway.
const SCOPE_ASK_MS: u64 = 1500;

impl<T: Transport> IcomRig<T> {
    pub fn new(t: T, clock: Box<dyn Clock>, radio_address: u8, pipeline: bool) -> Self {
        let started = clock.now_ms();
        IcomRig {
            t,
            clock,
            parser: civ::Parser::default(),
            radio: radio_address,
            pipeline,
            chain: true,
            chained_send: false,
            status: RadioStatus {
                connected: false,
                frequency_hz: 0,
                mode: RadioMode::Cw,
                filter: None,
                cw_wpm: 20,
                transmitting: false,
                s_meter: 0,
                split: Default::default(),
            },
            events: Vec::new(),
            queue: VecDeque::new(),
            last_block: None,
            acks: VecDeque::new(),
            busy_until: 0,
            ng_count: 0,
            tx_seen_since_send: false,
            tx_deadline: None,
            last_rx: None,
            started,
            scope: ScopeAssembler::default(),
            scope_latest: None,
            audio: crate::AudioControls::default(),
            split_hold_until: 0,
            scope_asked_at: None,
        }
    }

    /// Takes a new split state and reports it when it differs.
    fn set_split_state(&mut self, next: SplitState) {
        if next != self.status.split {
            self.status.split = next;
            self.events.push(RigEvent::Split(next));
        }
    }

    fn io_failed(&mut self, e: std::io::Error) -> RigError {
        if self.status.connected {
            self.status.connected = false;
            self.events.push(RigEvent::Connected(false));
        }
        RigError::Io(e.to_string())
    }

    fn send(&mut self, body: &[u8]) -> Result<(), RigError> {
        let frame = civ::encode(self.radio, civ::CONTROLLER, body);
        self.t.write_all(&frame).map_err(|e| self.io_failed(e))
    }

    fn send_set(&mut self, body: &[u8]) -> Result<(), RigError> {
        self.send(body)?;
        self.acks.push_back(Ack::Other);
        Ok(())
    }

    fn queue_event(&mut self) {
        self.events.push(RigEvent::Queue(self.queue.iter().cloned().collect()));
    }

    fn unit_ms(&self) -> u64 {
        1200 / u64::from(self.status.cw_wpm.max(1))
    }

    /// Sends the next block when the radio is free (or nearly free when pipelining).
    fn pump(&mut self) -> Result<(), RigError> {
        let Some(next) = self.queue.front() else { return Ok(()) };
        let now = self.clock.now_ms();
        let near_end = self.pipeline && now + 7 * self.unit_ms() >= self.busy_until;
        // The previous block of this message should be finished just now: send the next one
        // while the radio is still on transmit (break-in delay), not after it went to receive.
        let chained = self.chain && self.last_block.is_some() && now >= self.busy_until && now < self.busy_until + CHAIN_WINDOW_MS;
        let busy = (self.status.transmitting && !chained) || now < self.busy_until;
        if busy && !near_end {
            return Ok(());
        }
        let block = next.clone();
        let mut body = vec![cmd::SEND_CW];
        body.extend_from_slice(block.as_bytes());
        self.chained_send = self.status.transmitting;
        self.send(&body)?;
        self.queue.pop_front();
        self.acks.push_back(Ack::Block);
        let est = keyer::estimate_ms(&block, self.status.cw_wpm, ProsignStyle::Caret) + MARGIN_MS;
        self.busy_until = self.busy_until.max(now) + est;
        self.last_block = Some(block);
        self.tx_seen_since_send = false;
        self.tx_deadline = Some(now + TX_START_DEADLINE_MS);
        self.queue_event();
        Ok(())
    }

    fn handle(&mut self, f: Frame) {
        if f.from != self.radio || f.body.is_empty() {
            return; // our own echo, or another device on the bus
        }
        let now = self.clock.now_ms();
        self.last_rx = Some(now);
        if !self.status.connected {
            self.status.connected = true;
            self.events.push(RigEvent::Connected(true));
        }
        let b = &f.body;
        match b[0] {
            cmd::FREQ_PUSH | cmd::READ_FREQ => {
                if let Some(hz) = civ::bcd_to_freq(&b[1..]) {
                    // While transmitting in split an Icom shows (and reports) the transmit
                    // frequency. That is not a move of the receive frequency **[TEST]**.
                    let is_tx_side = self.status.split.on && self.status.split.tx_hz == Some(hz);
                    if hz != self.status.frequency_hz && !is_tx_side {
                        self.status.frequency_hz = hz;
                        self.events.push(RigEvent::Frequency(hz));
                    }
                }
            }
            cmd::MODE_PUSH | cmd::READ_MODE => {
                if b.len() >= 2 {
                    let m = civ::mode_from_code(b[1]);
                    if m != self.status.mode {
                        self.status.mode = m;
                        self.events.push(RigEvent::Mode(m));
                    }
                    if b.len() >= 3 {
                        self.status.filter = Some(b[2]);
                    }
                }
            }
            0x14 if b.len() >= 4 && b[1] == 0x0C => {
                if let Some(raw) = civ::from_bcd2(&b[2..]) {
                    let w = civ::raw_to_wpm(raw);
                    if w != self.status.cw_wpm {
                        self.status.cw_wpm = w;
                        self.events.push(RigEvent::CwSpeed(w));
                    }
                }
            }
            0x15 if b.len() >= 4 && b[1] == 0x02 => {
                if let Some(raw) = civ::from_bcd2(&b[2..]) {
                    // 0 to 255 to 0 to 100. The real scale is not the same everywhere **[TEST]**.
                    let v = ((u32::from(raw.min(255)) * 100) / 255) as u8;
                    if v != self.status.s_meter {
                        self.status.s_meter = v;
                        self.events.push(RigEvent::SMeter(v));
                    }
                }
            }
            0x15 if b.len() >= 4 && b[1] == 0x12 => {
                if let Some(raw) = civ::from_bcd2(&b[2..]) {
                    self.events.push(RigEvent::Swr(civ::swr_from_raw(raw)));
                }
            }
            // AF level, 0000 to 0255 in BCD **[TEST]** on the MK II.
            0x14 if b.len() >= 4 && b[1] == 0x01 => {
                self.answered_read();
                if let Some(raw) = civ::from_bcd2(&b[2..]) {
                    self.audio.af_level = Some(raw.min(255));
                }
            }
            // Squelch, 0000 (open) to 0255 (closed) in BCD **[TEST]** on the MK II.
            0x14 if b.len() >= 4 && b[1] == 0x03 => {
                self.answered_read();
                if let Some(raw) = civ::from_bcd2(&b[2..]) {
                    self.audio.squelch = Some(raw.min(255));
                }
            }
            // Twin PBT inner and outer, 0000 to 0255 in BCD **[TEST]** on the MK II.
            0x14 if b.len() >= 4 && (b[1] == 0x07 || b[1] == 0x08) => {
                self.answered_read();
                if let Some(raw) = civ::from_bcd2(&b[2..]) {
                    if b[1] == 0x07 {
                        self.audio.pbt_inner = Some(raw.min(255));
                    } else {
                        self.audio.pbt_outer = Some(raw.min(255));
                    }
                }
            }
            // Automatic notch (41) and manual notch (48): 00 off, 01 on **[TEST]** on the MK II.
            0x16 if b.len() >= 3 && (b[1] == 0x41 || b[1] == 0x48) => {
                self.answered_read();
                if b[1] == 0x41 {
                    self.audio.auto_notch = Some(b[2] != 0);
                } else {
                    self.audio.notch = Some(b[2] != 0);
                }
            }
            // Break-in: 00 off, 01 semi, 02 full **[TEST]** on the MK II.
            0x16 if b.len() >= 3 && b[1] == 0x47 => {
                self.answered_read();
                self.audio.break_in = Some(b[2].min(2));
            }
            // Split state: `0F 00` off, `0F 01` on. The radio does not push it, CWLD reads it.
            cmd::SPLIT if b.len() >= 2 => {
                self.answered_read();
                if now >= self.split_hold_until {
                    let on = b[1] == 0x01;
                    let tx_hz = if on { self.status.split.tx_hz } else { None };
                    self.set_split_state(SplitState { on, tx_hz });
                }
            }
            // Frequency of the unselected VFO: where the radio transmits while split is on.
            cmd::VFO_FREQ if b.len() >= 7 && b[1] == cmd::UNSELECTED => {
                self.answered_read();
                if let Some(hz) = civ::bcd_to_freq(&b[2..]) {
                    if now >= self.split_hold_until && self.status.split.on {
                        self.set_split_state(SplitState { on: true, tx_hz: Some(hz) });
                    }
                }
            }
            0x1C if b.len() >= 3 && b[1] == 0x00 => {
                let tx = b[2] != 0;
                if tx != self.status.transmitting {
                    self.status.transmitting = tx;
                    self.events.push(RigEvent::Tx(tx));
                }
                if tx {
                    self.tx_seen_since_send = true;
                    self.tx_deadline = None;
                }
            }
            civ_scope::SCOPE if b.len() >= 3 && b[1] == civ_scope::SCOPE_ONOFF => {
                // The answer to "is the scope on?". Only switch it on when it is off, so the
                // screen of the radio stays as the operator set it.
                if self.scope_asked_at.take().is_some() && b[2] == 0x00 {
                    let _ = self.send_set(&civ_scope::scope_on(true));
                }
            }
            civ_scope::SCOPE if b.len() >= 2 && b[1] == civ_scope::SCOPE_DATA => {
                if let Some(s) = self.scope.push(b) {
                    self.scope_latest = Some(s);
                }
            }
            civ::OK => {
                self.acks.pop_front();
                self.ng_count = 0;
            }
            civ::NG => {
                if self.acks.pop_front() == Some(Ack::Block) {
                    self.on_block_refused();
                }
            }
            _ => {}
        }
    }

    /// Data came for one of our reads: it no longer waits for an answer.
    fn answered_read(&mut self) {
        if let Some(i) = self.acks.iter().position(|a| *a == Ack::Read) {
            self.acks.remove(i);
        }
    }

    fn take_events(&mut self) -> Vec<RigEvent> {
        if let Some(s) = self.scope_latest.take() {
            self.events.push(RigEvent::Scope(s));
        }
        std::mem::take(&mut self.events)
    }

    /// The radio said NG to a block. Put it back, and stop pipelining if that was the cause.
    fn on_block_refused(&mut self) {
        self.ng_count += 1;
        if let Some(b) = self.last_block.take() {
            self.queue.push_front(b);
        }
        self.busy_until = 0;
        if self.chained_send && self.chain {
            // The radio does not take a block while it is still on transmit: from now on wait
            // for receive between blocks, as before.
            self.chain = false;
        }
        if self.pipeline {
            self.pipeline = false;
            self.events.push(RigEvent::Warning("civ_pipeline_off".into()));
        } else if self.ng_count >= 3 {
            self.queue.clear();
            self.events.push(RigEvent::Warning("civ_rejected".into()));
        }
        self.queue_event();
    }
}

impl<T: Transport> Rig for IcomRig<T> {
    fn info(&self) -> RigInfo {
        RigInfo { name: "Icom IC-7300 MK II".to_string(), driver: "icom" }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { cw_text: CwTextMode::Chunked { max: CHUNK }, radio_decoder_text: false, dtr_keying: false, pushes_status: true, swr_meter: true, scope: true }
    }

    fn execute(&mut self, c: &RadioCommand) -> Result<(), RigError> {
        match c {
            RadioCommand::ReadStatus => {
                for body in [&[cmd::READ_FREQ][..], &[cmd::READ_MODE][..], &cmd::TX_STATUS[..], &cmd::KEYER_SPEED[..], &cmd::S_METER[..]] {
                    self.send(body)?;
                }
                // At most one pair of these reads under way, so a radio that does not answer them
                // never fills the list of expected answers.
                if !self.acks.contains(&Ack::Read) {
                    for body in [&cmd::AF_LEVEL[..], &cmd::BREAK_IN[..], &cmd::SQUELCH[..], &cmd::NOTCH[..], &cmd::AUTO_NOTCH[..], &cmd::PBT_INNER[..], &cmd::PBT_OUTER[..], &[cmd::SPLIT][..], &[cmd::VFO_FREQ, cmd::UNSELECTED][..]] {
                        self.send(body)?;
                        self.acks.push_back(Ack::Read);
                    }
                }
                Ok(())
            }
            RadioCommand::SetFrequency(hz) => {
                let mut body = vec![cmd::SET_FREQ];
                body.extend_from_slice(&civ::freq_to_bcd(*hz));
                self.send_set(&body)
            }
            RadioCommand::SetMode(m) => {
                let code = civ::mode_code(*m).ok_or_else(|| RigError::InvalidArgument("mode".into()))?;
                self.send_set(&[cmd::SET_MODE, code])
            }
            RadioCommand::SetCwSpeed(w) => {
                if !(civ::MIN_WPM..=civ::MAX_WPM).contains(w) {
                    return Err(RigError::InvalidArgument(format!("speed must be {} to {} WPM on this radio", civ::MIN_WPM, civ::MAX_WPM)));
                }
                let raw = civ::bcd2(civ::wpm_to_raw(*w));
                self.send_set(&[cmd::KEYER_SPEED[0], cmd::KEYER_SPEED[1], raw[0], raw[1]])
            }
            RadioCommand::SendCw(text) => {
                let prepared = keyer::prepare(text, ProsignStyle::Caret).map_err(|e| match e {
                    KeyerError::Empty => RigError::InvalidArgument("empty text".into()),
                    KeyerError::WordTooLong { .. } => RigError::InvalidArgument("word_too_long".into()),
                })?;
                let chunks = keyer::chunk_words(&prepared.words, CHUNK).map_err(|_| RigError::InvalidArgument("word_too_long".into()))?;
                let total: u64 = chunks.iter().map(|c| keyer::estimate_ms(c, self.status.cw_wpm, ProsignStyle::Caret)).sum();
                if total > keyer::MAX_MESSAGE_SECONDS * 1000 {
                    return Err(RigError::InvalidArgument("message_too_long".into()));
                }
                if !prepared.dropped.is_empty() {
                    self.events.push(RigEvent::Warning("dropped_chars".into()));
                }
                self.queue.extend(chunks);
                self.queue_event();
                self.pump()
            }
            RadioCommand::StopCw => {
                self.queue.clear();
                self.busy_until = 0;
                self.last_block = None;
                self.queue_event();
                self.send_set(&[cmd::SEND_CW, 0xFF])
            }
            RadioCommand::SetPtt(on) => self.send_set(&[cmd::TX_STATUS[0], cmd::TX_STATUS[1], u8::from(*on)]),
            RadioCommand::KeyDown(_) => Err(RigError::InvalidArgument("key_down is not supported by this driver".into())),
            RadioCommand::Raw(bytes) => self.t.write_all(bytes).map_err(|e| self.io_failed(e)),
            RadioCommand::SetScope(on) => {
                if *on {
                    // Ask first: `27 10 01` resets the screen of the radio even when the scope
                    // is already on. The answer is handled in `handle`, a missing answer in `poll`.
                    self.send(&civ_scope::scope_query())?;
                    self.scope_asked_at = Some(self.clock.now_ms());
                } else {
                    self.scope_asked_at = None;
                }
                self.send_set(&civ_scope::scope_output(*on))
            }
            RadioCommand::SetAfLevel(v) => {
                let raw = civ::bcd2((*v).min(255));
                self.send_set(&[cmd::AF_LEVEL[0], cmd::AF_LEVEL[1], raw[0], raw[1]])?;
                self.audio.af_level = Some((*v).min(255));
                Ok(())
            }
            RadioCommand::SetBreakIn(v) => {
                if *v > 2 {
                    return Err(RigError::InvalidArgument("break_in".into()));
                }
                self.send_set(&[cmd::BREAK_IN[0], cmd::BREAK_IN[1], *v])?;
                self.audio.break_in = Some(*v);
                Ok(())
            }
            RadioCommand::SetSquelch(v) => {
                let raw = civ::bcd2((*v).min(255));
                self.send_set(&[cmd::SQUELCH[0], cmd::SQUELCH[1], raw[0], raw[1]])?;
                self.audio.squelch = Some((*v).min(255));
                Ok(())
            }
            RadioCommand::SetNotch(on) => {
                self.send_set(&[cmd::NOTCH[0], cmd::NOTCH[1], u8::from(*on)])?;
                self.audio.notch = Some(*on);
                Ok(())
            }
            RadioCommand::SetAutoNotch(on) => {
                self.send_set(&[cmd::AUTO_NOTCH[0], cmd::AUTO_NOTCH[1], u8::from(*on)])?;
                self.audio.auto_notch = Some(*on);
                Ok(())
            }
            RadioCommand::CenterPbt => {
                let raw = civ::bcd2(crate::PBT_CENTER);
                self.send_set(&[cmd::PBT_INNER[0], cmd::PBT_INNER[1], raw[0], raw[1]])?;
                self.send_set(&[cmd::PBT_OUTER[0], cmd::PBT_OUTER[1], raw[0], raw[1]])?;
                self.audio.pbt_inner = Some(crate::PBT_CENTER);
                self.audio.pbt_outer = Some(crate::PBT_CENTER);
                Ok(())
            }
            RadioCommand::SetSplit(tx_hz) => {
                // The transmit VFO first (frequency, then the mode of the receive VFO), split
                // last: the radio never transmits on a half set VFO.
                let mut body = vec![cmd::VFO_FREQ, cmd::UNSELECTED];
                body.extend_from_slice(&civ::freq_to_bcd(*tx_hz));
                self.send_set(&body)?;
                if let Some(code) = civ::mode_code(self.status.mode) {
                    let mut body = vec![cmd::VFO_MODE, cmd::UNSELECTED, code];
                    // Data mode off and the same filter, when the radio told which one.
                    if let Some(fil) = self.status.filter.filter(|f| (1..=3).contains(f)) {
                        body.extend_from_slice(&[0x00, fil]);
                    }
                    self.send_set(&body)?;
                }
                self.send_set(&[cmd::SPLIT, 0x01])?;
                self.split_hold_until = self.clock.now_ms() + SPLIT_HOLD_MS;
                self.set_split_state(SplitState { on: true, tx_hz: Some(*tx_hz) });
                Ok(())
            }
            RadioCommand::SplitOff => {
                self.send_set(&[cmd::SPLIT, 0x00])?;
                self.split_hold_until = self.clock.now_ms() + SPLIT_HOLD_MS;
                self.set_split_state(SplitState::default());
                Ok(())
            }
        }
    }

    fn poll(&mut self) -> Vec<RigEvent> {
        match self.t.read_available() {
            Ok(bytes) => {
                for f in self.parser.push(&bytes) {
                    self.handle(f);
                }
            }
            Err(e) => {
                let _ = self.io_failed(e);
                return std::mem::take(&mut self.events);
            }
        }
        let now = self.clock.now_ms();
        let silent_since = self.last_rx.unwrap_or(self.started);
        if self.status.connected && now.saturating_sub(silent_since) > SILENCE_MS {
            self.status.connected = false;
            self.events.push(RigEvent::Connected(false));
            self.events.push(RigEvent::Warning("no_answer".into()));
        }
        if let Some(deadline) = self.tx_deadline {
            if now > deadline && !self.tx_seen_since_send {
                self.tx_deadline = None;
                self.events.push(RigEvent::Warning("radio_not_transmitting".into()));
            }
        }
        if let Some(asked) = self.scope_asked_at {
            if now.saturating_sub(asked) > SCOPE_ASK_MS {
                // No answer (older firmware, or the radio was busy): switch it on as before.
                self.scope_asked_at = None;
                let _ = self.send_set(&civ_scope::scope_on(true));
            }
        }
        let _ = self.execute(&RadioCommand::ReadStatus);
        let _ = self.pump();
        self.take_events()
    }

    fn fast_poll(&mut self) -> Vec<RigEvent> {
        if let Ok(bytes) = self.t.read_available() {
            for f in self.parser.push(&bytes) {
                self.handle(f);
            }
        }
        // Ask the transmit state every time, and the SWR only while transmitting.
        let _ = self.send(&cmd::TX_STATUS);
        if self.status.transmitting {
            let _ = self.send(&cmd::SWR_METER);
        }
        // The next block of a message goes out within 100 ms of its time, not up to 500 ms late.
        let _ = self.pump();
        self.take_events()
    }

    fn status(&self) -> RadioStatus {
        self.status.clone()
    }

    fn audio_controls(&self) -> crate::AudioControls {
        self.audio
    }
}
