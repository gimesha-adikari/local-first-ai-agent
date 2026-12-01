//! Turn state, bounded queues and counters of one cloud voice session. It does
//! no I/O and holds audio only in memory.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Instant,
};

use agent_core::intelligence::EgressRecord;
use zeroize::{Zeroize, Zeroizing};

use super::{
    CloudAudio, CloudVoiceError, CloudVoiceEvent, CloudVoicePhase, CloudVoiceReceipt,
    audio::Halver, protocol::ServerEvent,
};
use crate::{
    live::voice::{TurnDetector, VoiceActivity, VoiceMode, VoicePhase},
    policy::{GrantId, Operation},
};

/// Microphone chunks waiting to be sent. A full queue drops the new chunk.
pub(super) const MAX_AUDIO_QUEUE: usize = 50;
/// Events waiting for the host. A full queue stops the reader.
pub(super) const MAX_EVENTS: usize = 32;
/// Largest piece of reply audio in one event, in samples.
pub(super) const MAX_PIECE: usize = 16 * 1024;
/// Interrupted responses whose late pieces are recognised.
const REMEMBERED: usize = 8;
/// Pongs waiting to be sent. More pings than this are not all answered.
const MAX_PONGS: usize = 4;

pub(super) enum Outbound {
    /// 24 kHz PCM16.
    Audio(Zeroizing<Vec<i16>>),
    ClearAudio,
    Cancel,
    Pong(Vec<u8>),
}

/// The grants of the session's one socket.
pub(super) struct Held {
    pub operation: Arc<Operation>,
    pub process: GrantId,
    pub share: GrantId,
    pub record: Arc<Mutex<EgressRecord>>,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Counts {
    pub messages_sent: u64,
    pub bytes_sent: u64,
    pub messages_received: u64,
    pub bytes_received: u64,
    /// 24 kHz samples.
    pub audio_sent: u64,
    pub audio_received: u64,
    pub audio_unplayed: u64,
    pub turns: u64,
    pub interruptions: u64,
    pub input_gaps: u64,
    pub unknown_events: u64,
    pub renewals: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// No reply is current.
    None,
    Streaming,
    /// The server finished; the host may still be playing it.
    Finished,
}

pub(super) struct State {
    mode: VoiceMode,
    activity: VoiceActivity,
    detector: TurnDetector,
    halver: Halver,
    /// The host has shown that cloud processing is on.
    indicator: bool,
    connected: bool,
    closed: bool,
    outbound: VecDeque<Outbound>,
    queued_audio: usize,
    events: VecDeque<CloudVoiceEvent>,
    /// Numbers the replies, for the host's playback.
    generation: u64,
    progress: Progress,
    response: Option<String>,
    discarded: VecDeque<String>,
    /// Discard pieces until the next turn or response begins.
    discard_unnamed: bool,
    /// Interrupted before the server named the response.
    cancel_pending: bool,
    pub counts: Counts,
    pub error: Option<CloudVoiceError>,
    pub held: Option<Held>,
    pub receipt: Option<CloudVoiceReceipt>,
    pub receipt_pending: bool,
}

impl State {
    pub fn new(mode: VoiceMode, now: Instant) -> Self {
        Self {
            mode,
            activity: VoiceActivity::new(mode, now),
            detector: TurnDetector::default(),
            halver: Halver::default(),
            indicator: false,
            connected: false,
            closed: false,
            outbound: VecDeque::new(),
            queued_audio: 0,
            events: VecDeque::new(),
            generation: 0,
            progress: Progress::None,
            response: None,
            discarded: VecDeque::new(),
            discard_unnamed: false,
            cancel_pending: false,
            counts: Counts::default(),
            error: None,
            held: None,
            receipt: None,
            receipt_pending: false,
        }
    }

    pub fn phase(&self) -> CloudVoicePhase {
        if self.closed {
            CloudVoicePhase::Stopped
        } else if !self.connected {
            CloudVoicePhase::Connecting
        } else {
            match self.activity.phase {
                VoicePhase::Thinking => CloudVoicePhase::Thinking,
                VoicePhase::Speaking => CloudVoicePhase::Speaking,
                _ => CloudVoicePhase::Listening,
            }
        }
    }

    #[cfg(test)]
    pub fn nothing_queued(&self) -> bool {
        self.outbound.is_empty()
    }

    pub fn connected(&self) -> bool {
        self.connected
    }

    pub fn confirm_indicator(&mut self) {
        self.indicator = true;
    }

    /// Whether microphone audio is being sent now.
    pub fn listens(&self) -> bool {
        !self.closed && self.connected && self.indicator && self.activity.listens()
    }

    pub fn connect(&mut self, now: Instant) {
        self.connected = true;
        self.activity = VoiceActivity::new(self.mode, now);
        self.events.push_back(CloudVoiceEvent::Connected);
    }

    /// Nobody has spoken for the idle limit.
    pub fn idle(&self, now: Instant) -> bool {
        self.connected && self.activity.idle(now)
    }

    /// One chunk of 48 kHz capture.
    pub fn hear(&mut self, samples: &[i16], now: Instant) -> CloudAudio {
        let mut heard = CloudAudio::default();
        if !self.listens() {
            return heard;
        }
        let (mut started, mut spoke) = (false, false);
        self.detector.push(samples, |detection| {
            started |= detection.started;
            spoke |= detection.started || detection.turn.is_some();
        });
        if spoke {
            self.activity.heard_speech(now);
        }
        if started && self.activity.phase == VoicePhase::Speaking {
            heard.interrupted = self.interrupt(true, now);
        }
        let halved = self.halver.push(samples);
        if halved.is_empty() {
            return heard;
        }
        if self.queued_audio >= MAX_AUDIO_QUEUE {
            self.counts.input_gaps += 1;
        } else {
            self.queued_audio += 1;
            self.outbound.push_back(Outbound::Audio(halved));
            heard.sent = true;
        }
        heard
    }

    /// Stop the reply: by speaking over it, or by the host's button.
    pub fn interrupt(&mut self, by_voice: bool, now: Instant) -> bool {
        if self.closed || !self.connected || !self.activity.interrupt(by_voice) {
            return false;
        }
        self.counts.interruptions += 1;
        match (self.progress, self.response.take()) {
            (Progress::None, _) => {
                // The reply has not started: cancel it again when it does.
                self.cancel_pending = true;
                self.discard_unnamed = true;
            }
            (_, Some(id)) => self.discard(id),
            (_, None) => self.discard_unnamed = true,
        }
        self.progress = Progress::None;
        self.cancel();
        let current = self.generation;
        let mut unplayed = 0;
        self.events.retain(|event| match event {
            CloudVoiceEvent::Audio {
                generation,
                samples,
            } if *generation == current => {
                unplayed += samples.len() as u64;
                false
            }
            CloudVoiceEvent::Text { generation, .. }
            | CloudVoiceEvent::ResponseFinished { generation } => *generation != current,
            // Only the latest interruption matters.
            CloudVoiceEvent::Interrupted { .. } => false,
            _ => true,
        });
        self.counts.audio_unplayed += unplayed;
        self.events.push_back(CloudVoiceEvent::Interrupted {
            generation: current,
        });
        self.resume(by_voice, now);
        true
    }

    fn resume(&mut self, by_voice: bool, now: Instant) {
        self.activity.phase = VoicePhase::Listening;
        self.activity.heard_speech(now);
        // Speaking over a reply is already part of the next turn. Otherwise,
        // with speakers, nothing heard before now belongs to it.
        if !by_voice && self.mode == VoiceMode::Speakers {
            self.detector = TurnDetector::default();
            self.halver = Halver::default();
            if !matches!(self.outbound.back(), Some(Outbound::ClearAudio)) {
                self.outbound.push_back(Outbound::ClearAudio);
            }
        }
    }

    /// Ahead of any queued audio, and only once.
    fn cancel(&mut self) {
        if !matches!(self.outbound.front(), Some(Outbound::Cancel)) {
            self.outbound.push_front(Outbound::Cancel);
        }
    }

    fn discard(&mut self, id: String) {
        if self.discarded.len() == REMEMBERED {
            self.discarded.pop_front();
        }
        self.discarded.push_back(id);
    }

    fn discards(&self, id: Option<&String>) -> bool {
        id.is_some_and(|id| self.discarded.contains(id))
    }

    fn begin(&mut self, id: Option<String>) {
        self.generation += 1;
        self.progress = Progress::Streaming;
        self.response = id;
    }

    /// Whether a piece of reply belongs to the current one, starting it if it
    /// is the first.
    fn accepts(&mut self, id: Option<String>) -> bool {
        if self.discard_unnamed || self.discards(id.as_ref()) {
            return false;
        }
        match self.progress {
            Progress::Streaming => match (&self.response, id) {
                (Some(current), Some(id)) if *current != id => self.begin(Some(id)),
                (None, Some(id)) => self.response = Some(id),
                _ => {}
            },
            // A piece that follows the end of its own response is late.
            Progress::Finished if id.is_none() || id == self.response => return false,
            _ => self.begin(id),
        }
        true
    }

    /// Apply a server event other than session setup and errors. The caller
    /// has made room for any event it produces.
    pub fn server(&mut self, event: ServerEvent, now: Instant) {
        if self.closed {
            return;
        }
        match event {
            ServerEvent::InputCommitted => {
                self.counts.turns += 1;
                self.cancel_pending = false;
                self.discard_unnamed = false;
                if self.activity.phase == VoicePhase::Listening {
                    self.activity.phase = VoicePhase::Thinking;
                    self.progress = Progress::None;
                    self.response = None;
                    // The server ended the turn, perhaps while the local
                    // detector was still in it. Speech from now on is new.
                    self.detector = TurnDetector::default();
                }
            }
            ServerEvent::ResponseStarted { id } => {
                if std::mem::take(&mut self.cancel_pending) {
                    if let Some(id) = id {
                        self.discard(id);
                        self.discard_unnamed = false;
                    }
                    self.cancel();
                } else if !self.discards(id.as_ref()) {
                    self.discard_unnamed = false;
                    self.begin(id);
                }
            }
            ServerEvent::AudioDelta { id, samples } => {
                let length = samples.len() as u64;
                self.counts.audio_received += length;
                if !self.accepts(id) {
                    self.counts.audio_unplayed += length;
                    return;
                }
                if matches!(
                    self.activity.phase,
                    VoicePhase::Listening | VoicePhase::Thinking
                ) {
                    self.activity.phase = VoicePhase::Speaking;
                    self.detector = TurnDetector::default();
                }
                self.events.push_back(CloudVoiceEvent::Audio {
                    generation: self.generation,
                    samples,
                });
            }
            ServerEvent::TextDelta { id, text } => {
                if self.accepts(id) {
                    self.events.push_back(CloudVoiceEvent::Text {
                        generation: self.generation,
                        text,
                    });
                }
            }
            ServerEvent::ResponseDone { id } => {
                if self.discards(id.as_ref()) {
                    return;
                }
                if std::mem::take(&mut self.discard_unnamed) {
                    self.cancel_pending = false;
                    return;
                }
                let other = id.is_some() && self.response.is_some() && id != self.response;
                match self.progress {
                    Progress::Streaming if !other => {
                        self.progress = Progress::Finished;
                        self.events.push_back(CloudVoiceEvent::ResponseFinished {
                            generation: self.generation,
                        });
                        if self.activity.phase == VoicePhase::Thinking {
                            self.resume(false, now);
                        }
                    }
                    // A reply with nothing in it.
                    Progress::None if self.activity.phase == VoicePhase::Thinking => {
                        self.resume(false, now);
                    }
                    _ => {}
                }
            }
            ServerEvent::Unknown => self.counts.unknown_events += 1,
            ServerEvent::SessionCreated | ServerEvent::Error(_) => {}
        }
    }

    /// The host played all of reply `generation`.
    pub fn drained(&mut self, generation: u64, now: Instant) {
        if !self.closed
            && generation == self.generation
            && self.progress == Progress::Finished
            && self.activity.phase == VoicePhase::Speaking
        {
            self.resume(false, now);
        }
    }

    /// Whether the host may still play reply `generation`.
    pub fn is_current(&self, generation: u64) -> bool {
        !self.closed && generation == self.generation && self.progress != Progress::None
    }

    pub fn has_room(&self) -> bool {
        self.events.len() < MAX_EVENTS
    }

    pub fn take_event(&mut self) -> Option<CloudVoiceEvent> {
        self.events.pop_front()
    }

    pub fn take_outbound(&mut self) -> Option<Outbound> {
        let next = self.outbound.pop_front();
        if matches!(next, Some(Outbound::Audio(_))) {
            self.queued_audio -= 1;
        }
        next
    }

    pub fn pong(&mut self, payload: Vec<u8>) {
        let waiting = self
            .outbound
            .iter()
            .filter(|item| matches!(item, Outbound::Pong(_)))
            .count();
        if !self.closed && waiting < MAX_PONGS {
            self.outbound.push_front(Outbound::Pong(payload));
        }
    }

    /// Drop everything queued. Nothing is accepted or delivered afterwards.
    pub fn close(&mut self) {
        self.closed = true;
        for event in self.events.drain(..) {
            if let CloudVoiceEvent::Audio { samples, .. } = event {
                self.counts.audio_unplayed += samples.len() as u64;
            }
        }
        self.outbound.clear();
        self.queued_audio = 0;
        self.detector = TurnDetector::default();
        self.halver = Halver::default();
        if let Some(mut id) = self.response.take() {
            id.zeroize();
        }
    }
}
