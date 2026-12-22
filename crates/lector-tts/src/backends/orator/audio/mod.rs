//! Platform audio sinks for streaming 24 kHz mono 16-bit PCM from Orator.

use crate::Error;

#[cfg(target_os = "macos")]
mod apple;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

/// A non-blocking streaming 24 kHz mono 16-bit PCM output stream.
pub(super) trait PcmSink {
    /// Writes as many samples from `samples` as currently fit without blocking
    /// indefinitely, returning the number of samples accepted (`0` if full).
    fn write(&mut self, samples: &[i16]) -> Result<usize, Error>;

    /// Returns the number of 24 kHz samples confirmed played by the output
    /// device so far.
    fn played_samples(&mut self) -> Result<u64, Error>;

    /// Signals that no more samples will be written to this stream.
    fn finish_writing(&mut self) -> Result<(), Error>;

    /// Returns `true` once all written samples have finished playing out.
    fn is_drained(&mut self) -> Result<bool, Error>;

    /// Pauses audio playback, retaining queued samples.
    fn pause(&mut self) -> Result<(), Error>;

    /// Resumes previously paused audio playback.
    fn resume(&mut self) -> Result<(), Error>;

    /// Immediately stops playback and discards any queued samples.
    fn stop(&mut self) -> Result<(), Error>;
}

/// Platform audio output factory owned exclusively by the Orator worker thread.
pub(super) trait AudioOutput {
    /// Opens a fresh 24 kHz mono 16-bit PCM stream for an utterance.
    fn open_stream(&mut self) -> Result<Box<dyn PcmSink>, Error>;

    /// Plays a short 24 kHz mono status cue without interrupting active speech.
    fn play_status_cue(&mut self, samples: &[i16]) -> Result<(), Error>;

    /// Releases idle hardware resources when no playback has occurred recently.
    fn idle(&mut self) {}
}

pub(super) fn platform_output() -> Box<dyn AudioOutput> {
    #[cfg(target_os = "macos")]
    {
        Box::new(apple::AppleOutput::new())
    }
    #[cfg(windows)]
    {
        Box::new(windows::WindowsOutput::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxOutput::new())
    }
}
