//! Driver for the Yaesu FT-450D (experimental).
//!
//! Source: FT-450D CAT Operation Reference Book (Yaesu, 1710-B) and the FT-450D operating
//! manual. Everything marked **[TEST]** must be checked on a real FT-450D.
//!
//! The FT-450D has no USB port. CAT runs over the RS-232C jack on the back (default 4800 bps),
//! through a USB serial cable or a Yaesu SCU-17. The radio has no command to send free text in
//! CW. It can only play one of its three beacon texts (`KM` to write, `KY6;` to `KY8;` to play),
//! and there is no documented command to stop a beacon text that is playing. For that reason
//! sending text is switched off in this driver until the stop has been proven on a real radio:
//! see [`TEXT_TX_ENABLED`].
//!
//! This driver is separate from the Icom driver on purpose. Nothing here is used by the
//! IC-7300 MK II.

use crate::clock::Clock;
use crate::error::RigError;
use crate::rig::{Capabilities, CwTextMode, Rig, RigInfo};
use crate::transport::Transport;
use cwld_types::{RadioCommand, RadioMode, RadioStatus, RigEvent};
use std::collections::VecDeque;

/// Answer of the FT-450D to `ID;`.
pub const FT450D_ID: &str = "0244";
/// Factory setting of the CAT rate (menu 010 `CATRATE`).
pub const DEFAULT_BAUD: u32 = 4800;
/// Lowest and highest frequency for `FA` (8 digits, Hz).
pub const FREQ_MIN_HZ: u64 = 30_000;
pub const FREQ_MAX_HZ: u64 = 60_000_000;
/// Keyer speed range of `KS`.
pub const WPM_MIN: u8 = 4;
pub const WPM_MAX: u8 = 60;
/// A beacon text holds 40 characters. One is kept free for an end mark, in case the radio
/// needs one over CAT **[TEST]**.
pub const BLOCK_MAX: usize = 39;

/// Sending text through the beacon memory is off until a stop command has been proven on a
/// real FT-450D. Turning this on is the only change needed to try it.
pub const TEXT_TX_ENABLED: bool = false;

/// Beacon text channel CWLD writes to (`KM1`) and the matching play command (`KY6;`).
const CHANNEL: u8 = 1;
const PLAY: &str = "KY6;";
/// When the radio does not report the end of a block, give up waiting after this long.
const BLOCK_TIMEOUT_MS: u64 = 20_000;

/// Commands that CWLD must never send to an FT-450D, whatever calls the driver:
/// * `PS` switches the radio off.
/// * `EX` with a value writes a menu (for example the beacon interval). Reading (`EX004;`) is fine.
/// * `KY` and `KM` with text play or overwrite the beacon memory. Only the text path of this
///   driver may send them, never a raw command.
pub fn is_forbidden(line: &str) -> bool {
    let l = line.trim().to_ascii_uppercase();
    for cmd in l.split(';').map(str::trim).filter(|c| !c.is_empty()) {
        if cmd.starts_with("PS") || cmd.starts_with("KY") {
            return true;
        }
        if cmd.starts_with("EX") && cmd.len() > 5 {
            return true;
        }
        if cmd.starts_with("KM") && cmd.len() > 3 {
            return true;
        }
    }
    false
}

/// Characters the FT-450D beacon memory takes, according to the operating manual: A to Z,
/// 0 to 9, `/` and the space. Whether CAT takes more is not documented **[TEST]**.
fn allowed(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit() || c == '/'
}

/// The result of [`prepare_text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ft450dText {
    /// Blocks of at most [`BLOCK_MAX`] characters, cut between words.
    pub blocks: Vec<String>,
    /// Characters that the radio cannot send and were left out (prosigns count as `<`).
    pub dropped: Vec<char>,
}

/// Cleans text for the FT-450D and cuts it into blocks. Prosigns such as `<AR>` are left out,
/// the radio has no way to send them. A word longer than a block is cut.
pub fn prepare_text(text: &str) -> Ft450dText {
    let mut words = Vec::new();
    let mut dropped = Vec::new();
    for raw in text.split_whitespace() {
        let up = raw.to_ascii_uppercase();
        let mut word = String::new();
        let mut in_prosign = false;
        for c in up.chars() {
            if in_prosign {
                if c == '>' {
                    in_prosign = false;
                }
                continue;
            }
            if c == '<' {
                in_prosign = true;
                dropped.push('<');
                continue;
            }
            if allowed(c) {
                word.push(c);
            } else {
                dropped.push(c);
            }
        }
        if !word.is_empty() {
            words.push(word);
        }
    }
    let mut blocks: Vec<String> = Vec::new();
    let mut cur = String::new();
    for w in words {
        let mut w = w.as_str();
        while w.len() > BLOCK_MAX {
            if !cur.is_empty() {
                blocks.push(std::mem::take(&mut cur));
            }
            blocks.push(w[..BLOCK_MAX].to_string());
            w = &w[BLOCK_MAX..];
        }
        let need = if cur.is_empty() { w.len() } else { cur.len() + 1 + w.len() };
        if need > BLOCK_MAX {
            blocks.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(w);
    }
    if !cur.is_empty() {
        blocks.push(cur);
    }
    Ft450dText { blocks, dropped }
}

/// State of the block that the radio is playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Playing {
    Idle,
    /// `KY6;` sent at this time, the radio has not been seen transmitting yet.
    Started(u64),
    /// The radio is transmitting the block.
    Sending(u64),
}

pub struct Ft450dRig<T: Transport> {
    t: T,
    clock: Box<dyn Clock>,
    rx_buf: String,
    status: RadioStatus,
    events: Vec<RigEvent>,
    last_rx: Option<u64>,
    started: u64,
    /// The start-up commands (`ID;AI1;EX004;`) still have to be sent.
    need_init: bool,
    ever_connected: bool,
    /// Menu 004 `BCN TIM` in seconds. 0 is OFF. `None`: not read yet.
    beacon_time: Option<u16>,
    text_tx: bool,
    /// Beacon text 1 as it was on the radio before CWLD touched it. CWLD only writes
    /// channel 1, texts 2 and 3 stay untouched.
    km_backup: Option<String>,
    /// CWLD wrote to the beacon memory and must put the texts back.
    km_dirty: bool,
    blocks: VecDeque<String>,
    playing: Playing,
    /// `VS`: 0 VFO-A, 1 VFO-B on the display. `None`: not read yet.
    vfo: Option<u8>,
    /// Last `FB` value (VFO-B, the transmit side in split).
    fb_hz: Option<u64>,
}

impl<T: Transport> Ft450dRig<T> {
    pub fn new(t: T, clock: Box<dyn Clock>) -> Self {
        let started = clock.now_ms();
        Ft450dRig {
            t,
            clock,
            rx_buf: String::new(),
            status: RadioStatus {
                connected: false,
                frequency_hz: 0,
                mode: RadioMode::Cw,
                filter: None,
                cw_wpm: 12,
                transmitting: false,
                s_meter: 0,
                split: Default::default(),
            },
            events: Vec::new(),
            last_rx: None,
            started,
            need_init: true,
            ever_connected: false,
            beacon_time: None,
            text_tx: TEXT_TX_ENABLED,
            km_backup: None,
            km_dirty: false,
            blocks: VecDeque::new(),
            playing: Playing::Idle,
            vfo: None,
            fb_hz: None,
        }
    }

    /// Switches on sending text through the beacon memory. **Untested on a real radio**, and
    /// there is no proven stop. Only for tests and for trying it on a dummy load.
    pub fn enable_text_tx_untested(mut self) -> Self {
        self.text_tx = true;
        self
    }

    fn io_failed(&mut self, e: std::io::Error) -> RigError {
        if self.status.connected {
            self.status.connected = false;
            self.events.push(RigEvent::Connected(false));
        }
        RigError::Io(e.to_string())
    }

    /// The only way a command leaves this driver, apart from [`Self::send_text_cmd`].
    fn send(&mut self, line: &str) -> Result<(), RigError> {
        if is_forbidden(line) {
            return Err(RigError::InvalidArgument("forbidden command".into()));
        }
        self.t.write_all(line.as_bytes()).map_err(|e| self.io_failed(e))
    }

    /// Writes beacon text or plays it. Only called by the text path, after its checks.
    fn send_text_cmd(&mut self, line: &str) -> Result<(), RigError> {
        if !self.text_tx {
            return Err(RigError::InvalidArgument("not_supported".into()));
        }
        self.t.write_all(line.as_bytes()).map_err(|e| self.io_failed(e))
    }

    fn queue_event(&mut self) {
        self.events.push(RigEvent::Queue(self.blocks.iter().cloned().collect()));
    }

    fn read_incoming(&mut self) -> Result<(), ()> {
        match self.t.read_available() {
            Ok(bytes) => {
                self.rx_buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(end) = self.rx_buf.find(';') {
                    let msg: String = self.rx_buf.drain(..=end).collect();
                    let msg = msg.trim_end_matches(';').trim_start_matches(['\r', '\n']).to_string();
                    self.handle(&msg);
                }
                if self.rx_buf.len() > 512 {
                    self.rx_buf.clear();
                }
                Ok(())
            }
            Err(e) => {
                let _ = self.io_failed(e);
                Err(())
            }
        }
    }

    fn set_frequency(&mut self, hz: u64) {
        if hz != self.status.frequency_hz {
            self.status.frequency_hz = hz;
            self.events.push(RigEvent::Frequency(hz));
        }
    }

    fn handle(&mut self, msg: &str) {
        let now = self.clock.now_ms();
        self.last_rx = Some(now);
        if !self.status.connected {
            self.status.connected = true;
            self.events.push(RigEvent::Connected(true));
            // Auto Information goes off when the radio is switched off: after a lost
            // connection, ask again.
            if self.ever_connected {
                self.need_init = true;
            }
            self.ever_connected = true;
        }
        if msg == "?" {
            self.events.push(RigEvent::Warning("ft450d_rejected".into()));
            return;
        }
        if msg.len() < 2 || !msg.is_char_boundary(2) {
            return;
        }
        let (cmd, arg) = msg.split_at(2);
        match cmd {
            "ID" => {
                if arg != FT450D_ID {
                    self.events.push(RigEvent::Warning("not_a_ft450d".into()));
                }
            }
            // `FA` answer: 8 digits in Hz (the FT-710 uses 9).
            "FA" => {
                if let Some(hz) = arg.get(..8).filter(|d| d.bytes().all(|b| b.is_ascii_digit())).and_then(|d| d.parse::<u64>().ok()) {
                    self.set_frequency(hz);
                }
            }
            // `FB`: VFO-B, 8 digits. In split this is the transmit frequency.
            "FB" => {
                if let Some(hz) = arg.get(..8).filter(|d| d.bytes().all(|b| b.is_ascii_digit())).and_then(|d| d.parse::<u64>().ok()) {
                    self.fb_hz = Some(hz);
                    if self.status.split.on && self.status.split.tx_hz != Some(hz) {
                        self.status.split.tx_hz = Some(hz);
                        self.events.push(RigEvent::Split(self.status.split));
                    }
                }
            }
            // `FT0` transmit on the displayed VFO, `FT1` transmit on the other VFO (split). Also
            // set with the SPLIT key on the radio.
            "FT" => {
                let on = arg == "1";
                if on != self.status.split.on {
                    self.status.split = cwld_types::SplitState { on, tx_hz: if on { self.fb_hz } else { None } };
                    self.events.push(RigEvent::Split(self.status.split));
                }
            }
            "VS" => {
                if let Ok(v) = arg.parse::<u8>() {
                    self.vfo = Some(v);
                }
            }
            // `IF`: memory channel (3 digits), VFO-A frequency (8), clarifier (5), RX and TX
            // clarifier (1 each), mode (1) and more. Only the frequency and the mode are used.
            "IF" => {
                if let Some(hz) = arg.get(3..11).filter(|d| d.bytes().all(|b| b.is_ascii_digit())).and_then(|d| d.parse::<u64>().ok()) {
                    self.set_frequency(hz);
                }
                if let Some(m) = arg.get(18..19) {
                    self.set_mode_code(m);
                }
            }
            // `MD0x`: P1 is fixed 0, P2 the mode.
            "MD" => {
                if let Some(m) = arg.get(1..2) {
                    self.set_mode_code(m);
                }
            }
            // `TX0` nothing, `TX1` transmitting by CAT, `TX2` the radio transmits by itself
            // (paddle or key).
            "TX" => {
                let tx = matches!(arg, "1" | "2");
                if tx != self.status.transmitting {
                    self.status.transmitting = tx;
                    self.events.push(RigEvent::Tx(tx));
                }
                self.track_block(tx);
            }
            "KS" => {
                if let Ok(w) = arg.parse::<u8>() {
                    if (WPM_MIN..=WPM_MAX).contains(&w) && w != self.status.cw_wpm {
                        self.status.cw_wpm = w;
                        self.events.push(RigEvent::CwSpeed(w));
                    }
                }
            }
            // `SM0nnn`: 000 to 255. The scale is not in the manual, so it is spread linearly
            // over 0 to 100 **[TEST]**.
            "SM" => {
                if let Some(v) = arg.get(1..4).and_then(|d| d.parse::<u32>().ok()) {
                    let s = (v.min(255) * 100 / 255) as u8;
                    if s != self.status.s_meter {
                        self.status.s_meter = s;
                        self.events.push(RigEvent::SMeter(s));
                    }
                }
            }
            // `EX004nnn`: beacon interval, 000 is OFF.
            "EX" => {
                if arg.get(..3) == Some("004") {
                    if let Some(v) = arg.get(3..).and_then(|d| d.trim().parse::<u16>().ok()) {
                        let before = self.beacon_time;
                        self.beacon_time = Some(v);
                        if v != 0 && before != Some(v) {
                            self.events.push(RigEvent::Warning("ft450d_beacon_on".into()));
                        }
                    }
                }
            }
            // `KM1<text>`: beacon text 1 read back. Kept to put it back later.
            "KM" if arg.get(..1) == Some("1") && self.km_backup.is_none() => {
                self.km_backup = Some(arg[1..].to_string());
            }
            _ => {}
        }
    }

    fn set_mode_code(&mut self, code: &str) {
        let m = match code {
            "1" => RadioMode::Lsb,
            "2" => RadioMode::Usb,
            "3" => RadioMode::Cw,
            "4" | "B" => RadioMode::Fm,
            "5" => RadioMode::Am,
            "6" | "9" => RadioMode::Fsk,
            "7" => RadioMode::CwReverse,
            _ => RadioMode::Other,
        };
        if m != self.status.mode {
            self.status.mode = m;
            self.events.push(RigEvent::Mode(m));
        }
    }

    /// Follows the block that is playing: started, transmitting, finished.
    fn track_block(&mut self, tx: bool) {
        self.playing = match (self.playing, tx) {
            (Playing::Started(t), true) => Playing::Sending(t),
            (Playing::Sending(_), false) => Playing::Idle,
            (p, _) => p,
        };
    }

    /// Hands the next block to the radio when it is free and every check passes.
    fn pump(&mut self) -> Result<(), RigError> {
        if !self.text_tx || self.blocks.is_empty() {
            return Ok(());
        }
        let now = self.clock.now_ms();
        match self.playing {
            Playing::Idle => {}
            Playing::Started(t) | Playing::Sending(t) => {
                if now.saturating_sub(t) < BLOCK_TIMEOUT_MS {
                    return Ok(());
                }
                // No end seen. Do not guess: stop the queue and tell the operator.
                self.playing = Playing::Idle;
                self.blocks.clear();
                self.queue_event();
                self.events.push(RigEvent::Warning("ft450d_block_timeout".into()));
                return Ok(());
            }
        }
        if !self.ready_to_send() {
            return Ok(());
        }
        let Some(block) = self.blocks.pop_front() else { return Ok(()) };
        // The end mark of a beacon text over CAT is not documented **[TEST]**.
        let line = format!("KM{CHANNEL}{block};{PLAY}");
        self.km_dirty = true;
        self.send_text_cmd(&line)?;
        self.playing = Playing::Started(now);
        self.queue_event();
        Ok(())
    }

    /// The radio is in CW, the beacon interval is OFF and beacon text 1 is saved.
    fn ready_to_send(&self) -> bool {
        matches!(self.status.mode, RadioMode::Cw | RadioMode::CwReverse) && self.beacon_time == Some(0) && self.km_backup.is_some()
    }

    /// Writes the saved beacon text 1 back to the radio. An empty text cannot be written back
    /// (`KM1;` is a read): how to clear a beacon text over CAT is not documented **[TEST]**.
    fn restore_beacon_texts(&mut self) {
        if !self.km_dirty {
            return;
        }
        if let Some(text) = self.km_backup.clone().filter(|t| !t.trim().is_empty()) {
            let _ = self.t.write_all(format!("KM{CHANNEL}{text};").as_bytes());
        }
        self.km_dirty = false;
    }
}

impl<T: Transport> Drop for Ft450dRig<T> {
    fn drop(&mut self) {
        self.restore_beacon_texts();
    }
}

impl<T: Transport> Rig for Ft450dRig<T> {
    fn info(&self) -> RigInfo {
        RigInfo { name: "Yaesu FT-450D".to_string(), driver: "ft450d" }
    }

    fn capabilities(&self) -> Capabilities {
        let cw_text = if self.text_tx { CwTextMode::Chunked { max: BLOCK_MAX } } else { CwTextMode::None };
        Capabilities { cw_text, radio_decoder_text: false, dtr_keying: false, pushes_status: true, swr_meter: false, scope: false }
    }

    fn execute(&mut self, c: &RadioCommand) -> Result<(), RigError> {
        match c {
            RadioCommand::ReadStatus => self.send("FA;MD0;TX;KS;SM0;FT;FB;VS;"),
            RadioCommand::SetFrequency(hz) => {
                if !(FREQ_MIN_HZ..=FREQ_MAX_HZ).contains(hz) {
                    return Err(RigError::InvalidArgument("frequency".into()));
                }
                self.send(&format!("FA{hz:08};"))
            }
            RadioCommand::SetMode(m) => {
                let d = match m {
                    RadioMode::Lsb => '1',
                    RadioMode::Usb => '2',
                    RadioMode::Cw => '3',
                    RadioMode::Fm => '4',
                    RadioMode::Am => '5',
                    RadioMode::Fsk => '6',
                    RadioMode::CwReverse => '7',
                    RadioMode::Other => return Err(RigError::InvalidArgument("mode".into())),
                };
                self.send(&format!("MD0{d};"))
            }
            RadioCommand::SetCwSpeed(w) => {
                if !(WPM_MIN..=WPM_MAX).contains(w) {
                    return Err(RigError::InvalidArgument("speed".into()));
                }
                self.send(&format!("KS{w:03};"))
            }
            RadioCommand::SendCw(text) => {
                if !self.text_tx {
                    return Err(RigError::InvalidArgument("ft450d_text_off".into()));
                }
                if self.beacon_time.is_some_and(|v| v != 0) {
                    return Err(RigError::InvalidArgument("ft450d_beacon_on".into()));
                }
                let prepared = prepare_text(text);
                if prepared.blocks.is_empty() {
                    return Err(RigError::InvalidArgument("empty text".into()));
                }
                if !prepared.dropped.is_empty() {
                    self.events.push(RigEvent::Warning("dropped_chars".into()));
                }
                self.blocks.extend(prepared.blocks);
                self.queue_event();
                self.pump()
            }
            RadioCommand::StopCw => {
                // Waiting blocks are dropped. A block that is already playing cannot be stopped:
                // the CAT manual has no stop command **[TEST]**.
                let had_work = !self.blocks.is_empty() || self.playing != Playing::Idle;
                self.blocks.clear();
                self.queue_event();
                if had_work {
                    self.events.push(RigEvent::Warning("ft450d_stop_after_block".into()));
                }
                Ok(())
            }
            // Keying by CAT is not used on the FT-450D. Only "transmit off" is allowed.
            RadioCommand::SetPtt(false) => self.send("TX0;"),
            RadioCommand::SetPtt(true) | RadioCommand::KeyDown(_) => Err(RigError::InvalidArgument("not_supported".into())),
            RadioCommand::Raw(bytes) => {
                let line = String::from_utf8_lossy(bytes).to_string();
                self.send(&line)
            }
            // The FT-450D has no band scope.
            RadioCommand::SetScope(_) => Ok(()),
            // Split: receive on VFO-A, transmit on VFO-B. `VV` copies VFO-A (with its mode) to
            // VFO-B, `FB` sets the transmit frequency, `FT1` transmits on VFO-B. Only when VFO-A
            // is on the display, otherwise `VV` would copy the wrong way.
            RadioCommand::SetSplit(tx_hz) => {
                if !(FREQ_MIN_HZ..=FREQ_MAX_HZ).contains(tx_hz) {
                    return Err(RigError::InvalidArgument("frequency".into()));
                }
                match self.vfo {
                    Some(0) => {}
                    Some(_) => return Err(RigError::InvalidArgument("ft450d_vfo_b".into())),
                    None => return Err(RigError::NotConnected),
                }
                self.send(&format!("VV;FB{tx_hz:08};FT1;"))?;
                self.fb_hz = Some(*tx_hz);
                self.status.split = cwld_types::SplitState { on: true, tx_hz: Some(*tx_hz) };
                self.events.push(RigEvent::Split(self.status.split));
                Ok(())
            }
            RadioCommand::SplitOff => {
                self.send("FT0;")?;
                if self.status.split.on {
                    self.status.split = cwld_types::SplitState::default();
                    self.events.push(RigEvent::Split(self.status.split));
                }
                Ok(())
            }
            // Not built yet: the settings practice mode changes.
            RadioCommand::SetAfLevel(_) | RadioCommand::SetBreakIn(_) | RadioCommand::SetSquelch(_) | RadioCommand::SetNotch(_) | RadioCommand::SetAutoNotch(_) | RadioCommand::CenterPbt => Err(RigError::InvalidArgument("not_supported".into())),
        }
    }

    fn fast_poll(&mut self) -> Vec<RigEvent> {
        if self.read_incoming().is_err() {
            return std::mem::take(&mut self.events);
        }
        let _ = self.send("TX;");
        std::mem::take(&mut self.events)
    }

    fn poll(&mut self) -> Vec<RigEvent> {
        if self.read_incoming().is_err() {
            return std::mem::take(&mut self.events);
        }
        let now = self.clock.now_ms();
        let silent_since = self.last_rx.unwrap_or(self.started);
        if self.status.connected && now.saturating_sub(silent_since) > 3_000 {
            self.status.connected = false;
            self.events.push(RigEvent::Connected(false));
            self.events.push(RigEvent::Warning("no_answer".into()));
        }
        if self.need_init {
            self.need_init = false;
            // Identify, switch on Auto Information, read the beacon interval. Beacon text 1 is
            // only read when this driver may send text.
            let _ = self.send("ID;AI1;EX004;");
            if self.text_tx && self.km_backup.is_none() {
                let _ = self.send("KM1;");
            }
        }
        let _ = self.execute(&RadioCommand::ReadStatus);
        let _ = self.pump();
        std::mem::take(&mut self.events)
    }

    fn status(&self) -> RadioStatus {
        self.status.clone()
    }
}
