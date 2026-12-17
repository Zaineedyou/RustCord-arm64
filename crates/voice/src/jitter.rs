// Adapted from Serein (https://github.com/ViceVerse-cz/Serein) at commit a0e72cc,
// file `crates/discord-voice/src/jitter.rs`.
// Copyright (c) 2026 Serein contributors. Licensed under MIT OR Apache-2.0; Altair's
// modifications are under the same terms. See crates/voice/NOTICE.md.
//! Adaptive startup (40–100 ms) with a bounded reorder window for 2.5–120 ms Opus packets.
//!
//! Altair: the window holds 32 packets (640 ms of 20 ms speech) instead of eight. When
//! the media thread wakes late, everything that arrived meanwhile is pushed at once; an
//! eight-packet window treated the ninth as a jump and threw the speech before it away.
//! Late packet arrivals widen the startup cushion up to 100 ms and relax it back to 40 ms
//! once delivery stays clean, explicit Opus silence frames end a talkspurt without
//! phantom packet-loss concealment, and buffered next packets feed Opus in-band FEC.
const SLOTS: usize = 32;
/// Playout starts early once this many packets wait (short packets fill it before 40 ms).
const START: usize = 8;
/// Initial/minimum startup cushion in 20 ms ticks (40 ms), and maximum adaptive cushion (100 ms).
const DEFAULT_WAIT: u8 = 2;
const MAX_WAIT: u8 = 5;
/// Consecutive clean pops (5 s) before the adaptive cushion steps down by one tick.
const CLEAN_DECAY: u16 = 250;
/// More waiting audio than this (48 kHz samples: 160 ms) is delay worth shedding.
const DEEP: usize = 7_680;

pub(crate) enum Popped {
    Packet(Vec<u8>),
    /// Missing packet recoverable via in-band FEC from the next buffered packet.
    Fec(Vec<u8>),
    /// Missing packet with no next packet available: run plain Opus PLC.
    Conceal,
}

/// How much audio an Opus packet holds, in 48 kHz samples, from its TOC byte (RFC 6716
/// section 3.1). An unreadable packet counts as the usual 20 ms.
fn duration(opus: &[u8]) -> usize {
    let Some(&toc) = opus.first() else { return 960 };
    let frame = match toc >> 3 {
        config @ 0..=11 => [480, 960, 1_920, 2_880][usize::from(config % 4)],
        config @ 12..=15 => [480, 960][usize::from(config % 2)],
        config => [120, 240, 480, 960][usize::from(config % 4)],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => usize::from(opus.get(1).copied().unwrap_or(1) & 0x3f).max(1),
    };
    (frame * frames).min(5_760)
}
pub(crate) struct Jitter {
    packets: Vec<(u16, Vec<u8>)>,
    next: Option<u16>,
    wait: u8,
    target_wait: u8,
    missing: u8,
    /// Consecutive pops that left the window deeper than `DEEP`.
    deep: u8,
    /// Consecutive clean pops without loss or late arrivals.
    clean: u16,
    /// True once the last popped packet was Discord's explicit Opus silence frame.
    ended_with_silence: bool,
}
impl Default for Jitter {
    fn default() -> Self {
        Self {
            packets: Vec::new(),
            next: None,
            wait: 0,
            target_wait: DEFAULT_WAIT,
            missing: 0,
            deep: 0,
            clean: 0,
            ended_with_silence: false,
        }
    }
}
impl Jitter {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    fn reset_stream(&mut self) {
        self.packets.clear();
        self.next = None;
        self.wait = 0;
        self.missing = 0;
        self.deep = 0;
        self.ended_with_silence = false;
    }
    fn bump_wait(&mut self) {
        self.clean = 0;
        if self.target_wait < MAX_WAIT {
            self.target_wait += 1;
        }
    }
    pub fn push(&mut self, sequence: u16, opus: Vec<u8>) {
        if opus.len() > 1275 {
            return;
        }
        if self.next.is_none() {
            self.next = Some(sequence);
            self.wait = self.target_wait.max(DEFAULT_WAIT);
            self.ended_with_silence = false;
        }
        let distance = sequence.wrapping_sub(self.next.unwrap());
        if distance >= 32768 {
            if distance >= u16::MAX - SLOTS as u16 + 1 {
                self.bump_wait();
            }
            return;
        }
        if self.missing > 0 {
            self.bump_wait();
        }
        if distance >= SLOTS as u16 {
            if !self.packets.is_empty() {
                crate::health::count(&crate::health::JITTER_RESETS);
            }
            self.packets.clear();
            self.next = Some(sequence);
            self.wait = self.target_wait.max(DEFAULT_WAIT);
            self.missing = 0;
            self.ended_with_silence = false;
        }
        if self.packets.len() < SLOTS && !self.packets.iter().any(|(id, _)| *id == sequence) {
            self.packets.push((sequence, opus));
        }
    }
    /// Pop the next packet, an in-band FEC candidate from `seq + 1`, or a PLC request.
    pub fn pop_frame(&mut self) -> Option<Popped> {
        if self.wait > 0 {
            // Short packets can fill the fixed window before 40ms. Start before
            // the next arrival would repeatedly reset a full window.
            if self.packets.len() < START {
                self.wait -= 1;
                return None;
            }
            self.wait = 0;
        }
        let next = self.next?;
        if let Some(index) = self.packets.iter().position(|(id, _)| *id == next) {
            self.next = Some(next.wrapping_add(1));
            self.missing = 0;
            let packet = self.packets.swap_remove(index).1;
            self.ended_with_silence = packet == davey::OPUS_SILENCE_PACKET;
            self.clean = self.clean.saturating_add(1);
            if self.clean >= CLEAN_DECAY {
                self.clean = 0;
                if self.target_wait > DEFAULT_WAIT {
                    self.target_wait -= 1;
                }
            }
            let deep_limit = DEEP.max(usize::from(self.target_wait) * 960 + 4_800);
            if self.packets.iter().map(|(_, opus)| duration(opus)).sum::<usize>() > deep_limit {
                self.deep += 1;
                // Half a second too deep: skip the packet after this one (20 ms of delay).
                if self.deep >= 25 {
                    self.deep = 0;
                    let skipped = next.wrapping_add(1);
                    if let Some(index) = self.packets.iter().position(|(id, _)| *id == skipped) {
                        let removed = self.packets.swap_remove(index).1;
                        self.ended_with_silence = removed == davey::OPUS_SILENCE_PACKET;
                        self.next = Some(skipped.wrapping_add(1));
                        crate::health::count(&crate::health::JITTER_TRIMMED);
                    }
                }
            } else {
                self.deep = 0;
            }
            return Some(Popped::Packet(packet));
        }
        if self.packets.is_empty() && self.ended_with_silence {
            self.reset_stream();
            return None;
        }
        self.next = Some(next.wrapping_add(1));
        self.missing += 1;
        self.clean = 0;
        if self.missing > 3 {
            // Stop concealing the gap, but retain speech that already arrived after it.
            if let Some((index, (sequence, _))) = self
                .packets
                .iter()
                .enumerate()
                .min_by_key(|(_, (sequence, _))| sequence.wrapping_sub(next))
            {
                self.next = Some(sequence.wrapping_add(1));
                self.missing = 0;
                let packet = self.packets.swap_remove(index).1;
                self.ended_with_silence = packet == davey::OPUS_SILENCE_PACKET;
                return Some(Popped::Packet(packet));
            }
            self.reset_stream();
            return None;
        }
        crate::health::count(&crate::health::CONCEALED);
        let lookahead = next.wrapping_add(1);
        if let Some((_, fec_packet)) = self.packets.iter().find(|(id, opus)| {
            *id == lookahead && !opus.is_empty() && opus.as_slice() != davey::OPUS_SILENCE_PACKET
        }) {
            return Some(Popped::Fec(fec_packet.clone()));
        }
        Some(Popped::Conceal)
    }
    /// An empty packet requests Opus packet-loss concealment, at most three consecutive packets.
    #[cfg(test)]
    pub fn pop(&mut self) -> Option<Vec<u8>> {
        match self.pop_frame()? {
            Popped::Packet(packet) => Some(packet),
            Popped::Fec(_) | Popped::Conceal => Some(Vec::new()),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn burst_loss_preserves_buffered_recovery_and_resets_on_far_jump() {
        for first in [0u16, u16::MAX - 2] {
            let mut jitter = Jitter::default();
            jitter.push(first, vec![0]);
            for offset in [7, 5, 6] {
                jitter.push(first.wrapping_add(offset), vec![offset as u8]);
            }
            assert!(jitter.pop().is_none());
            assert!(jitter.pop().is_none());
            assert_eq!(jitter.pop(), Some(vec![0]));
            for _ in 0..3 {
                assert_eq!(jitter.pop(), Some(vec![]));
            }
            for offset in [5, 6, 7] {
                assert_eq!(jitter.pop(), Some(vec![offset]));
            }
            for _ in 0..2 {
                assert_eq!(jitter.pop(), Some(vec![]));
            }
            jitter.push(first.wrapping_add(100), vec![100]);
            assert_eq!(jitter.missing, 0);
            assert!(jitter.pop().is_none());
            assert!(jitter.pop().is_none());
            assert_eq!(jitter.pop(), Some(vec![100]));
        }
    }
    #[test]
    fn bounded_reordering_loss_duplicates_and_wrap() {
        let mut jitter = Jitter::default();
        jitter.push(u16::MAX, vec![1]);
        jitter.push(1, vec![3]);
        jitter.push(0, vec![2]);
        jitter.push(0, vec![9]);
        assert!(jitter.pop().is_none());
        assert!(jitter.pop().is_none());
        assert_eq!(jitter.pop(), Some(vec![1]));
        assert_eq!(jitter.pop(), Some(vec![2]));
        assert_eq!(jitter.pop(), Some(vec![3]));
        for _ in 0..3 {
            assert_eq!(jitter.pop(), Some(vec![]));
        }
        assert!(jitter.pop().is_none());
        assert!(jitter.pop().is_none());
        for sequence in 0..1000 {
            jitter.push(sequence, vec![1; 1275]);
            assert!(jitter.packets.len() <= SLOTS);
        }
        // A late wake-up delivers 300 ms of speech at once: all of it is kept and played
        // in order, and the extra depth is then shed one packet at a time.
        let mut jitter = Jitter::default();
        for sequence in 0..15u16 {
            jitter.push(sequence, vec![sequence as u8]);
        }
        for sequence in 0..15u8 {
            assert_eq!(jitter.pop(), Some(vec![sequence]));
        }
        let mut jitter = Jitter::default();
        let mut played = Vec::new();
        for sequence in 0..200u16 {
            // 0x78: a 20 ms CELT fullband packet.
            jitter.push(sequence, vec![0x78, sequence as u8]);
            // Twelve packets (240 ms) of standing depth: the pop runs that far behind.
            if sequence >= 12 {
                played.extend(jitter.pop());
            }
        }
        assert!(jitter.packets.len() <= 9, "{}", jitter.packets.len());
        assert!(played.len() > 150);
        assert_eq!(duration(&[0x78]), 960);
        assert_eq!(duration(&[0x80]), 120);
        assert_eq!(duration(&[0x0b, 2]), 1_920);
        assert_eq!(duration(&[0x79]), 1_920);
        assert_eq!(duration(&[]), 960);
        jitter.push(1000, vec![0; 1276]);
        assert!(jitter.packets.len() <= SLOTS);
    }

    #[test]
    fn adaptive_cushion_widens_on_late_arrivals_and_silence_ends_without_plc() {
        let mut jitter = Jitter::default();
        jitter.push(0, vec![0x78, 1]);
        jitter.push(1, davey::OPUS_SILENCE_PACKET.to_vec());
        assert!(jitter.pop().is_none());
        assert!(jitter.pop().is_none());
        assert_eq!(jitter.pop(), Some(vec![0x78, 1]));
        assert_eq!(jitter.pop(), Some(davey::OPUS_SILENCE_PACKET.to_vec()));
        // Silence ends the talkspurt immediately instead of running 3 PLC frames.
        assert_eq!(jitter.pop(), None);
        // Late packet arrival widens the adaptive startup cushion.
        jitter.push(10, vec![0x78, 10]);
        assert!(jitter.pop().is_none());
        assert!(jitter.pop().is_none());
        assert_eq!(jitter.pop(), Some(vec![0x78, 10]));
        jitter.push(10, vec![0x78, 10]); // Late behind next=11.
        assert_eq!(jitter.target_wait, DEFAULT_WAIT + 1);
        // Next talkspurt waits the wider cushion before playout.
        jitter.push(100, davey::OPUS_SILENCE_PACKET.to_vec());
        assert!(jitter.pop().is_none());
        assert!(jitter.pop().is_none());
        assert!(jitter.pop().is_none());
        assert_eq!(jitter.pop(), Some(davey::OPUS_SILENCE_PACKET.to_vec()));
        assert_eq!(jitter.pop(), None);
    }
}
