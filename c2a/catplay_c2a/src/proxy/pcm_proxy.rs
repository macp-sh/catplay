use std::sync::{Arc, Mutex};

use catplay_carplay::{
    audio::{
        AudioPlayer, AudioPlayerEvent, AudioRecorder, AudioRecorderControl, AudioRecorderEvent, AudioStreamBasicDescription, RingConsumer,
        RingProducer, RingSegment,
    },
    carplay_tx::TeardownGuard,
    msg::StreamType,
    rtsp_frame::{RtspError, RtspResult},
};
use tokio::{sync::Notify, task::JoinHandle};

#[derive(Default)]
struct ProxyState {
    source: Option<RingConsumer<i16>>,
    destination: Option<RingProducer<i16>>,
    control: Option<AudioRecorderControl>,
    playing: bool,
    recorder_ready: bool,
    /// Mirrors [AudioRecorderControl::is_running], which nobody else changes, without its lock.
    recorder_running: bool,
    stopped: bool,
    mono_to_stereo: bool,
}

/// Like [RingProducer::transfer_from], but writes every sample twice. Returns the number of samples written.
fn transfer_mono_to_stereo(destination: &mut RingProducer<i16>, source: &mut RingConsumer<i16>) -> usize {
    let free = destination
        .capacity()
        .saturating_sub(destination.stat().readable);
    let mut transferred = 0;
    for segment in source.iter_segments(free / 2, false) {
        match segment {
            RingSegment::Data(samples) => {
                let mut stereo = [0; 512];
                for mono in samples.chunks(stereo.len() / 2) {
                    for (frame, sample) in stereo.chunks_exact_mut(2).zip(mono) {
                        frame.fill(*sample);
                    }
                    destination.write(&stereo[..mono.len() * 2]);
                }
            }
            RingSegment::Gap(n) | RingSegment::Overflow(n) => destination.advance_timeline(n * 2),
            RingSegment::Underflow(_) => unreachable!("underflow emission is disabled"),
        }
        transferred += segment.len() * 2;
    }
    transferred
}

impl ProxyState {
    fn pause_recorder(&mut self) {
        self.recorder_running = false;
        if let Some(control) = self.control.as_ref() {
            control.pause();
        }
    }
}

#[derive(Default)]
struct ProxyShared {
    state: Mutex<ProxyState>,
    wake: Notify,
}

impl ProxyShared {
    fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        state.stopped = true;
        state.pause_recorder();
        state.source = None;
        state.destination = None;
        drop(state);
        self.wake.notify_one();
    }

    /// No user callbacks run under this lock. Both ring endpoints are only
    /// accessed here. New audio is moved right away on the thread that received
    /// it; everything else only updates state and wakes the worker.
    fn synchronize(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.stopped {
            return false;
        }
        let ProxyState {
            source,
            destination,
            control,
            playing,
            recorder_ready,
            recorder_running,
            mono_to_stereo,
            ..
        } = &mut *state;
        if let (Some(source), Some(destination), Some(control)) = (source, destination, control) {
            if *playing && *recorder_ready {
                let transferred = if *mono_to_stereo {
                    transfer_mono_to_stereo(destination, source)
                } else {
                    destination.transfer_from(source)
                };
                if transferred > 0 {
                    control.added_data_to_ring();
                }
                if !*recorder_running {
                    *recorder_running = true;
                    control.start();
                }
            }
        }
        true
    }
}

/// Event-driven PCM connection between the player's consumer and the recorder's
/// producer. RTP's recorder owns transmission pacing and backpressure.
pub struct PcmProxyPlayer {
    shared: Arc<ProxyShared>,
    task: JoinHandle<()>,
    pub guard: Arc<Mutex<Option<TeardownGuard<StreamType>>>>,
}

impl PcmProxyPlayer {
    pub fn pair() -> (PcmProxyPlayer, PcmProxyRecorder) {
        Self::new_pair(false)
    }

    /// For a player that gets mono, and a recorder that wants stereo.
    pub fn mono_to_stereo_pair() -> (PcmProxyPlayer, PcmProxyRecorder) {
        Self::new_pair(true)
    }

    fn new_pair(mono_to_stereo: bool) -> (PcmProxyPlayer, PcmProxyRecorder) {
        let shared = Arc::new(ProxyShared {
            state: Mutex::new(ProxyState {
                mono_to_stereo,
                ..Default::default()
            }),
            ..Default::default()
        });
        let worker = shared.clone();
        let task = tokio::spawn(async move {
            loop {
                worker.wake.notified().await;
                if !worker.synchronize() {
                    break;
                }
            }
        });
        (
            Self {
                shared: shared.clone(),
                task,
                guard: Default::default(),
            },
            PcmProxyRecorder {
                shared,
                guard: Default::default(),
            },
        )
    }
}

impl AudioPlayer for PcmProxyPlayer {
    type Sample = i16;

    fn init(&mut self, ring: RingConsumer<i16>, _format: AudioStreamBasicDescription) -> RtspResult<()> {
        let mut state = self.shared.state.lock().unwrap();
        if state.stopped || state.source.is_some() {
            return Err(RtspError::DisconnectNow);
        }
        state.source = Some(ring);
        drop(state);
        self.shared.wake.notify_one();
        Ok(())
    }

    fn on_event(&mut self, event: AudioPlayerEvent) {
        match event {
            AudioPlayerEvent::Stop => {
                self.shared.stop();
                return;
            }
            // Once per packet
            AudioPlayerEvent::AddedDataToRing => {
                self.shared.synchronize();
                return;
            }
            AudioPlayerEvent::Anchor => return,
            AudioPlayerEvent::Start | AudioPlayerEvent::Pause => {}
        }
        let mut state = self.shared.state.lock().unwrap();
        if state.stopped {
            return;
        }
        match event {
            AudioPlayerEvent::Start => state.playing = true,
            AudioPlayerEvent::Pause => {
                state.playing = false;
                state.pause_recorder();
            }
            AudioPlayerEvent::Anchor | AudioPlayerEvent::AddedDataToRing | AudioPlayerEvent::Stop => unreachable!(),
        }
        drop(state);
        self.shared.wake.notify_one();
    }
}

impl Drop for PcmProxyPlayer {
    fn drop(&mut self) {
        self.shared.stop();
        self.task.abort();
    }
}

pub struct PcmProxyRecorder {
    shared: Arc<ProxyShared>,
    pub guard: Arc<Mutex<Option<TeardownGuard<StreamType>>>>,
}

impl AudioRecorder for PcmProxyRecorder {
    type Sample = i16;

    fn init(&mut self, ring: RingProducer<i16>, _format: AudioStreamBasicDescription, control: AudioRecorderControl) -> RtspResult<()> {
        let mut state = self.shared.state.lock().unwrap();
        if state.stopped || state.destination.is_some() {
            return Err(RtspError::DisconnectNow);
        }
        state.destination = Some(ring);
        state.control = Some(control);
        drop(state);
        self.shared.wake.notify_one();
        Ok(())
    }

    fn on_event(&mut self, event: AudioRecorderEvent) {
        if event == AudioRecorderEvent::Stop {
            self.shared.stop();
            return;
        }
        let mut state = self.shared.state.lock().unwrap();
        if state.stopped {
            return;
        }
        match event {
            AudioRecorderEvent::Start => state.recorder_ready = true,
            AudioRecorderEvent::Pause => {
                state.recorder_ready = false;
                state.pause_recorder();
            }
            // Once per packet, but only of use after the destination was too full to take everything
            AudioRecorderEvent::DrainedDataFromRing => {
                let waiting = state
                    .source
                    .as_mut()
                    .is_some_and(|source| source.stat().readable > 0);
                if !waiting {
                    return;
                }
            }
            AudioRecorderEvent::Stop => unreachable!(),
        }
        drop(state);
        self.shared.wake.notify_one();
    }
}

impl Drop for PcmProxyRecorder {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::audio::{RingBuffer, RingSegment};
    use std::time::Duration;

    fn format() -> AudioStreamBasicDescription {
        AudioStreamBasicDescription::fill_pcm(48_000, 16, 16, 2, false)
    }

    async fn wait_for(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !condition() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unequal_rings_refill_on_drain_without_new_player_data() {
        for recorder_first in [false, true] {
            let (mut player, mut recorder) = PcmProxyPlayer::pair();
            let (mut input, source) = RingBuffer::spsc(8192);
            let (mut destination, mut output) = RingBuffer::spsc(8);
            let capacity = destination.capacity();
            let samples: Vec<i16> = (0..capacity * 3 + 112).map(|i| i as i16).collect();
            input.write(&samples);
            let control = AudioRecorderControl::default();
            if recorder_first {
                recorder
                    .init(destination, format(), control.clone())
                    .unwrap();
                recorder.on_event(AudioRecorderEvent::Start);
                player.on_event(AudioPlayerEvent::AddedDataToRing);
                player.on_event(AudioPlayerEvent::Start);
                // Start arriving before the consumer is attached must be retained.
                player.init(source, format()).unwrap();
            } else {
                player.init(source, format()).unwrap();
                recorder
                    .init(destination, format(), control.clone())
                    .unwrap();
                recorder.on_event(AudioRecorderEvent::Start);
                player.on_event(AudioPlayerEvent::Anchor);
                player.on_event(AudioPlayerEvent::AddedDataToRing);
                tokio::task::yield_now().await;
                assert_eq!(input.stat().consumed, 0);
                assert_eq!(output.stat().written, 0);
                assert!(!control.is_running());
                player.on_event(AudioPlayerEvent::Start);
            }
            wait_for(|| input.stat().consumed == capacity && control.is_running()).await;
            let mut received = Vec::new();
            loop {
                let readable = output.stat().readable;
                let mut chunk = vec![0; readable];
                output.read(&mut chunk).unwrap();
                received.extend_from_slice(&chunk);
                if received.len() == samples.len() {
                    break;
                }
                let expected_consumed = (received.len() + capacity).min(samples.len());
                recorder.on_event(AudioRecorderEvent::DrainedDataFromRing);
                wait_for(|| input.stat().consumed == expected_consumed).await;
            }
            assert_eq!(received, samples);
            assert_eq!(input.stat().consumed, samples.len());
            recorder.on_event(AudioRecorderEvent::Stop);
            assert!(!control.is_running());
            wait_for(|| player.task.is_finished()).await;
        }
    }

    #[tokio::test]
    async fn missing_timeline_survives_many_partial_transfers() {
        let (mut player, mut recorder) = PcmProxyPlayer::pair();
        let (mut input, source) = RingBuffer::<i16>::spsc(8192);
        let capacity = input.capacity();
        input.advance_timeline(capacity + 32);
        input.write(&[7; 128]);
        let total = capacity + 160;
        let (destination, output) = RingBuffer::spsc(8);
        let control = AudioRecorderControl::default();
        player.init(source, format()).unwrap();
        recorder.init(destination, format(), control).unwrap();
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        let mut missing = 0;
        let mut data = Vec::new();
        while missing + data.len() < total {
            let before = input.stat().consumed;
            wait_for(|| input.stat().consumed > before || input.stat().consumed == total).await;
            for segment in output.iter_segments(usize::MAX, false) {
                match segment {
                    RingSegment::Gap(n) => {
                        assert!(data.is_empty());
                        missing += n;
                    }
                    RingSegment::Data(samples) => data.extend_from_slice(samples),
                    other => panic!("unexpected destination segment: {other:?}"),
                }
            }
            recorder.on_event(AudioRecorderEvent::DrainedDataFromRing);
        }
        assert_eq!(missing, capacity + 32);
        assert_eq!(data, [7; 128]);
        assert_eq!(input.stat().consumed, total);
    }

    #[tokio::test]
    async fn pause_retains_rings_resume_refills_and_stop_is_terminal() {
        let (mut player, mut recorder) = PcmProxyPlayer::pair();
        let (mut input, source) = RingBuffer::spsc(8192);
        let (mut destination, mut output) = RingBuffer::spsc(8);
        let capacity = destination.capacity();
        input.write(&vec![1; capacity * 2]);
        let control = AudioRecorderControl::default();
        player.init(source, format()).unwrap();
        recorder
            .init(destination, format(), control.clone())
            .unwrap();
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        wait_for(|| input.stat().consumed == capacity).await;

        player.on_event(AudioPlayerEvent::Pause);
        assert!(!control.is_running());
        output.read_commit(capacity);
        recorder.on_event(AudioRecorderEvent::DrainedDataFromRing);
        // Explicitly process the same state to verify pause independently of scheduling.
        assert!(player.shared.synchronize());
        assert_eq!(input.stat().consumed, capacity);
        player.on_event(AudioPlayerEvent::Start);
        wait_for(|| input.stat().consumed == capacity * 2 && control.is_running()).await;
        player.on_event(AudioPlayerEvent::Stop);
        assert!(!control.is_running());
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);
        assert!(!player.shared.synchronize());
        assert!(!control.is_running());
        assert_eq!(output.stat().readable, capacity);
    }

    #[tokio::test]
    async fn new_audio_reaches_the_recorder_without_the_worker() {
        let (mut player, mut recorder) = PcmProxyPlayer::pair();
        let (mut input, source) = RingBuffer::spsc(8192);
        let (destination, mut output) = RingBuffer::spsc(8192);
        let control = AudioRecorderControl::default();
        player.init(source, format()).unwrap();
        recorder
            .init(destination, format(), control.clone())
            .unwrap();
        player.on_event(AudioPlayerEvent::Start);
        recorder.on_event(AudioRecorderEvent::Start);

        // Never yields, so the worker doesn't run
        for round in 1..=3 {
            input.write(&[round; 704]);
            player.on_event(AudioPlayerEvent::AddedDataToRing);
            let mut received = [0; 704];
            output.read(&mut received).unwrap();
            assert_eq!(received, [round; 704]);
            recorder.on_event(AudioRecorderEvent::DrainedDataFromRing);
        }
        assert!(control.is_running());
    }

    #[tokio::test]
    async fn mono_fills_both_channels_and_keeps_its_gaps() {
        let (mut player, mut recorder) = PcmProxyPlayer::mono_to_stereo_pair();
        let (mut input, source) = RingBuffer::spsc(8192);
        let (mut destination, output) = RingBuffer::spsc(8);
        let capacity = destination.capacity();
        // More than fits at once
        let samples: Vec<i16> = (0..capacity as i16).collect();
        input.write(&samples);
        input.advance_timeline(100);
        input.write(&[7; 50]);
        player.init(source, format()).unwrap();
        recorder
            .init(destination, format(), AudioRecorderControl::default())
            .unwrap();
        recorder.on_event(AudioRecorderEvent::Start);
        player.on_event(AudioPlayerEvent::Start);

        let (mut received, mut missing) = (Vec::new(), 0);
        while received.len() + missing < (capacity + 150) * 2 {
            assert!(player.shared.synchronize());
            for segment in output.iter_segments(usize::MAX, false) {
                match segment {
                    RingSegment::Data(data) => received.extend_from_slice(data),
                    RingSegment::Gap(n) => missing += n,
                    other => panic!("unexpected destination segment: {other:?}"),
                }
            }
        }
        let expected: Vec<i16> = samples
            .into_iter()
            .chain([7; 50])
            .flat_map(|sample| [sample; 2])
            .collect();
        assert_eq!(received, expected);
        assert_eq!(missing, 200);
    }
}
