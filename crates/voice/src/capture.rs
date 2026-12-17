// Adapted from Serein (https://github.com/ViceVerse-cz/Serein) at commit a0e72cc,
// file `crates/discord-voice/src/capture.rs`.
// Copyright (c) 2026 Serein contributors. Licensed under MIT OR Apache-2.0; Altair's
// modifications are under the same terms. See crates/voice/NOTICE.md.
//! Pace callback batches into 20 ms packets without discarding normal speech.
use crate::Frame;
use std::sync::mpsc::Receiver;

#[derive(Default)]
pub(crate) struct CapturePacer {
    // One frame of lookahead absorbs callback/worker jitter. The input channel
    // remains capped at eight frames: at most nine frames / 34,560 PCM bytes total.
    pending: Option<Frame>,
}

impl CapturePacer {
    /// Local detection while alone: consume audio without retaining it for transmission.
    pub fn preview(&mut self, input: &Receiver<Frame>) -> Option<Frame> {
        self.pending = None;
        let mut latest = None;
        for _ in 0..crate::audio::QUEUE {
            let Ok(frame) = input.try_recv() else {
                break;
            };
            latest = Some(frame);
        }
        latest
    }

    pub fn next(
        &mut self,
        input: &Receiver<Frame>,
        enabled: bool,
        stalled: bool,
        speaking: bool,
    ) -> Option<Frame> {
        if !enabled || stalled {
            self.pending = None;
            for _ in 0..crate::audio::QUEUE {
                if input.try_recv().is_err() {
                    break;
                }
            }
            return None;
        }
        if let Some(frame) = self.pending.take() {
            self.pending = input.try_recv().ok();
            return Some(frame);
        }
        // Mid-speech, emit a newly arrived frame at once rather than injecting silence.
        if speaking {
            return input.try_recv().ok();
        }
        self.pending = input.try_recv().ok();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

    #[test]
    fn holds_lookahead_from_silence_and_avoids_mid_speech_gaps() {
        let (send, receive) = sync_channel(4);
        let mut pacer = CapturePacer::default();
        send.send([0.5; 960]).unwrap();
        assert!(pacer.next(&receive, true, false, false).is_none());
        assert_eq!(pacer.next(&receive, true, false, false), Some([0.5; 960]));
        send.send([0.25; 960]).unwrap();
        assert_eq!(pacer.next(&receive, true, false, true), Some([0.25; 960]));
    }
}
