//! macOS `AVAudioEngine` streaming PCM sink for Orator.

use std::{
    slice,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use block2::RcBlock;
use objc2::{
    AllocAnyThread,
    rc::{Retained, autoreleasepool},
};
use objc2_avf_audio::{
    AVAudioEngine, AVAudioFormat, AVAudioPCMBuffer, AVAudioPlayerNode,
    AVAudioPlayerNodeBufferOptions, AVAudioPlayerNodeCompletionCallbackType,
};

use crate::Error;

use super::{AudioOutput, PcmSink};
use crate::backends::orator::mixer::ORATOR_SAMPLE_RATE;

/// Keep up to ~1.36 s (16 × 2048 samples @ 24 kHz) queued ahead on the player
/// node so CoreAudio/Bluetooth HAL output latency never starves `DataPlayedBack`
/// completion tracking; `AVAudioPlayerNode::stop` still cancels immediately.
const MAX_IN_FLIGHT_BUFFERS: usize = 16;
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct AppleOutput {
    engine: Option<Retained<AVAudioEngine>>,
    speech_node: Option<Retained<AVAudioPlayerNode>>,
    cue_node: Option<Retained<AVAudioPlayerNode>>,
    format: Option<Retained<AVAudioFormat>>,
    cue_in_flight: Arc<AtomicUsize>,
    channels: u16,
    idle_since: Option<Instant>,
}

struct AppleNodes {
    engine: Retained<AVAudioEngine>,
    speech_node: Retained<AVAudioPlayerNode>,
    cue_node: Retained<AVAudioPlayerNode>,
    format: Retained<AVAudioFormat>,
    channels: u16,
}

impl AppleOutput {
    pub(super) fn new() -> Self {
        Self {
            engine: None,
            speech_node: None,
            cue_node: None,
            format: None,
            cue_in_flight: Arc::new(AtomicUsize::new(0)),
            channels: 1,
            idle_since: None,
        }
    }

    fn reset_engine(&mut self) {
        if let Some(engine) = self.engine.take() {
            unsafe { engine.stop() };
        }
        self.speech_node = None;
        self.cue_node = None;
        self.format = None;
        // Replace the Arc so late completion callbacks from the torn-down
        // engine decrement the discarded counter instead of underflowing.
        self.cue_in_flight = Arc::new(AtomicUsize::new(0));
    }

    fn ensure_engine(&mut self) -> Result<AppleNodes, Error> {
        // Rebuild the audio graph if macOS stopped the engine due to an audio
        // route change (e.g. headphones plugged/unplugged) that altered channels.
        if let Some(engine) = &self.engine
            && !unsafe { engine.isRunning() }
        {
            let desired = desired_channel_count(engine);
            if desired != self.channels {
                self.reset_engine();
            }
        }
        if self.engine.is_none() {
            let engine = unsafe { AVAudioEngine::new() };
            let channels = desired_channel_count(&engine);
            let format = create_format(channels)?;
            let speech_node = unsafe { AVAudioPlayerNode::init(AVAudioPlayerNode::alloc()) };
            let cue_node = unsafe { AVAudioPlayerNode::init(AVAudioPlayerNode::alloc()) };
            unsafe {
                engine.attachNode(&speech_node);
                engine.attachNode(&cue_node);
                engine.connect_to_format(&speech_node, &engine.mainMixerNode(), Some(&format));
                engine.connect_to_format(&cue_node, &engine.mainMixerNode(), Some(&format));
            }
            self.engine = Some(engine);
            self.speech_node = Some(speech_node);
            self.cue_node = Some(cue_node);
            self.format = Some(format);
            self.channels = channels;
        }
        let engine = self.engine.clone().expect("engine initialized");
        let speech_node = self.speech_node.clone().expect("speech node initialized");
        let cue_node = self.cue_node.clone().expect("cue node initialized");
        let format = self.format.clone().expect("format initialized");
        if !unsafe { engine.isRunning() } && unsafe { engine.startAndReturnError() }.is_err() {
            self.reset_engine();
            return Err(Error::OperationFailed("start macOS Orator audio engine"));
        }
        self.idle_since = None;
        Ok(AppleNodes {
            engine,
            speech_node,
            cue_node,
            format,
            channels: self.channels,
        })
    }
}

impl AudioOutput for AppleOutput {
    fn open_stream(&mut self) -> Result<Box<dyn PcmSink>, Error> {
        autoreleasepool(|_| {
            let nodes = self.ensure_engine()?;
            unsafe { nodes.speech_node.stop() };
            Ok(Box::new(AppleStream {
                engine: nodes.engine,
                node: nodes.speech_node,
                format: nodes.format,
                channels: nodes.channels,
                in_flight: Arc::new(AtomicUsize::new(0)),
                total_written: 0,
                started: false,
                paused: false,
                finished_writing: false,
            }) as Box<dyn PcmSink>)
        })
    }

    fn play_status_cue(&mut self, samples: &[i16]) -> Result<(), Error> {
        if samples.is_empty() {
            return Ok(());
        }
        autoreleasepool(|_| {
            let nodes = self.ensure_engine()?;
            let buffer = make_pcm_buffer(samples, &nodes.format, nodes.channels)?;
            self.cue_in_flight.fetch_add(1, Ordering::AcqRel);
            let counter = Arc::clone(&self.cue_in_flight);
            let completion = RcBlock::new(move |_| {
                counter.fetch_sub(1, Ordering::Release);
            });
            unsafe {
                nodes.cue_node.stop();
                nodes
                    .cue_node
                    .scheduleBuffer_atTime_options_completionCallbackType_completionHandler(
                        &buffer,
                        None,
                        AVAudioPlayerNodeBufferOptions::empty(),
                        AVAudioPlayerNodeCompletionCallbackType::DataPlayedBack,
                        RcBlock::as_ptr(&completion),
                    );
                nodes.cue_node.play();
            }
            self.idle_since = Some(Instant::now());
            Ok(())
        })
    }

    fn idle(&mut self) {
        autoreleasepool(|_| {
            let Some(engine) = &self.engine else {
                return;
            };
            let speech_playing = self
                .speech_node
                .as_ref()
                .is_some_and(|node| unsafe { node.isPlaying() });
            let cue_playing = self.cue_in_flight.load(Ordering::Acquire) > 0;
            if speech_playing || cue_playing {
                self.idle_since = None;
                return;
            }
            let since = *self.idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= IDLE_TIMEOUT && unsafe { engine.isRunning() } {
                if let Some(cue_node) = &self.cue_node {
                    unsafe { cue_node.stop() };
                }
                unsafe { engine.pause() };
            }
        });
    }
}

impl Drop for AppleOutput {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            self.reset_engine();
        });
    }
}

struct AppleStream {
    engine: Retained<AVAudioEngine>,
    node: Retained<AVAudioPlayerNode>,
    format: Retained<AVAudioFormat>,
    channels: u16,
    in_flight: Arc<AtomicUsize>,
    total_written: u64,
    started: bool,
    paused: bool,
    finished_writing: bool,
}

impl PcmSink for AppleStream {
    fn write(&mut self, samples: &[i16]) -> Result<usize, Error> {
        if samples.is_empty() {
            return Ok(0);
        }
        if self.in_flight.load(Ordering::Acquire) >= MAX_IN_FLIGHT_BUFFERS {
            return Ok(0);
        }
        autoreleasepool(|_| {
            if !unsafe { self.engine.isRunning() } {
                return Err(Error::OperationFailed(
                    "keep macOS Orator audio engine running",
                ));
            }
            let buffer = make_pcm_buffer(samples, &self.format, self.channels)?;
            self.in_flight.fetch_add(1, Ordering::AcqRel);
            let counter = Arc::clone(&self.in_flight);
            let completion = RcBlock::new(move |_| {
                counter.fetch_sub(1, Ordering::Release);
            });
            unsafe {
                self.node
                    .scheduleBuffer_atTime_options_completionCallbackType_completionHandler(
                        &buffer,
                        None,
                        AVAudioPlayerNodeBufferOptions::empty(),
                        AVAudioPlayerNodeCompletionCallbackType::DataPlayedBack,
                        RcBlock::as_ptr(&completion),
                    );
                if !self.started {
                    self.node.play();
                    self.started = true;
                }
            }
            self.total_written = self.total_written.saturating_add(samples.len() as u64);
            Ok(samples.len())
        })
    }

    fn played_samples(&mut self) -> Result<u64, Error> {
        if !self.started {
            return Ok(0);
        }
        autoreleasepool(|_| {
            if !self.paused && !unsafe { self.engine.isRunning() } {
                return Err(Error::OperationFailed("advance macOS Orator audio clock"));
            }
            let frame = unsafe {
                self.node
                    .lastRenderTime()
                    .and_then(|time| self.node.playerTimeForNodeTime(&time))
                    .map(|time| time.sampleTime())
            };
            let played = frame
                .and_then(|sample| u64::try_from(sample.max(0)).ok())
                .unwrap_or(0);
            Ok(played.min(self.total_written))
        })
    }

    fn finish_writing(&mut self) -> Result<(), Error> {
        self.finished_writing = true;
        Ok(())
    }

    fn is_drained(&mut self) -> Result<bool, Error> {
        if !self.finished_writing {
            return Ok(false);
        }
        autoreleasepool(|_| {
            if !self.paused && !unsafe { self.engine.isRunning() } {
                return Err(Error::OperationFailed("drain macOS Orator audio playback"));
            }
            Ok(self.in_flight.load(Ordering::Acquire) == 0)
        })
    }

    fn pause(&mut self) -> Result<(), Error> {
        autoreleasepool(|_| {
            if self.started && !self.paused {
                unsafe { self.node.pause() };
                self.paused = true;
            }
            Ok(())
        })
    }

    fn resume(&mut self) -> Result<(), Error> {
        autoreleasepool(|_| {
            if self.paused {
                if !unsafe { self.engine.isRunning() } {
                    unsafe { self.engine.startAndReturnError() }
                        .map_err(|_| Error::OperationFailed("resume macOS Orator audio engine"))?;
                }
                unsafe { self.node.play() };
                self.paused = false;
            }
            Ok(())
        })
    }

    fn stop(&mut self) -> Result<(), Error> {
        autoreleasepool(|_| {
            unsafe { self.node.stop() };
            self.started = false;
            self.paused = false;
            self.finished_writing = true;
            Ok(())
        })
    }
}

impl Drop for AppleStream {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            if self.started || self.in_flight.load(Ordering::Acquire) > 0 {
                unsafe { self.node.stop() };
            }
        });
    }
}

fn desired_channel_count(engine: &AVAudioEngine) -> u16 {
    let (hardware_channels, mixer_channels) = unsafe {
        (
            engine.outputNode().outputFormatForBus(0).channelCount(),
            engine.mainMixerNode().outputFormatForBus(0).channelCount(),
        )
    };
    // Duplicate mono onto both stereo channels when connected to a stereo
    // mixer to avoid equal-power mono pan attenuation.
    if hardware_channels == 2 && mixer_channels == 2 {
        2
    } else {
        1
    }
}

fn create_format(channels: u16) -> Result<Retained<AVAudioFormat>, Error> {
    unsafe {
        AVAudioFormat::initStandardFormatWithSampleRate_channels(
            AVAudioFormat::alloc(),
            f64::from(ORATOR_SAMPLE_RATE),
            u32::from(channels),
        )
    }
    .ok_or(Error::OperationFailed("create macOS Orator PCM format"))
}

fn make_pcm_buffer(
    samples: &[i16],
    format: &AVAudioFormat,
    channels: u16,
) -> Result<Retained<AVAudioPCMBuffer>, Error> {
    let frames = u32::try_from(samples.len())
        .map_err(|_| Error::OperationFailed("size macOS Orator PCM buffer"))?;
    let buffer = unsafe {
        AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(AVAudioPCMBuffer::alloc(), format, frames)
    }
    .ok_or(Error::OperationFailed("allocate macOS Orator PCM buffer"))?;
    unsafe {
        buffer.setFrameLength(frames);
        let data = buffer.floatChannelData();
        if data.is_null() {
            return Err(Error::OperationFailed("access macOS Orator PCM buffer"));
        }
        for channel in 0..usize::from(channels) {
            let dest = slice::from_raw_parts_mut((*data.add(channel)).as_ptr(), samples.len());
            for (dst, &src) in dest.iter_mut().zip(samples) {
                *dst = f32::from(src) / 32_768.0;
            }
        }
    }
    Ok(buffer)
}
