// Adapted from Serein (https://github.com/ViceVerse-cz/Serein) at commit a0e72cc,
// file `crates/discord-voice/src/capture.rs`.
// Copyright (c) 2026 Serein contributors. Licensed under MIT OR Apache-2.0; Altair's
// modifications are under the same terms. See crates/voice/NOTICE.md.
//! Pace callback batches into 20 ms packets without discarding normal speech.
use crate::Frame;
use std::collections::VecDeque;
use std::sync::mpsc::Receiver;

/// Frames of microphone lookahead: 40 ms that absorbs a late media tick or worker wake-up
/// instead of sending an Opus silence frame in the middle of speech.
const LOOKAHEAD: usize = 2;

#[derive(Default)]
pub(crate) struct CapturePacer {
    // Two frames of lookahead absorb callback/worker jitter. The input channel stays
    // capped at `QUEUE` frames.
    pending: VecDeque<Frame>,
}

impl CapturePacer {
    /// Local detection while alone: consume audio without retaining it for transmission.
    pub fn preview(&mut self, input: &Receiver<Frame>) -> Option<Frame> {
        self.pending.clear();
        let mut latest = None;
        for _ in 0..crate::audio::QUEUE {
            let Ok(frame) = input.try_recv() else {
                break;
            };
            latest = Some(frame);
        }
        latest
    }

    pub fn next(&mut self, input: &Receiver<Frame>, enabled: bool, stalled: bool) -> Option<Frame> {
        if !enabled || stalled {
            self.pending.clear();
            for _ in 0..crate::audio::QUEUE {
                if input.try_recv().is_err() {
                    break;
                }
            }
            return None;
        }
        while let Ok(frame) = input.try_recv() {
            if self.pending.len() < crate::audio::QUEUE {
                self.pending.push_back(frame);
            }
        }
        if self.pending.len() > LOOKAHEAD {
            self.pending.pop_front()
        } else {
            None
        }
    }
}
