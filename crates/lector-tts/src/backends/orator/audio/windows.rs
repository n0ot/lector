//! Windows WASAPI shared-mode streaming PCM sink for Orator.

use std::{
    ptr,
    time::{Duration, Instant},
};

use windows::Win32::{
    Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_NOPERSIST, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
        IAudioClock, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
        WAVEFORMATEX, eConsole, eRender,
    },
    System::Com::{
        CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    },
};

use crate::Error;

use super::{AudioOutput, PcmSink};
use crate::backends::orator::mixer::ORATOR_SAMPLE_RATE;

const FRAME_BYTES: u16 = 2;
const WAVE_FORMAT_PCM: u16 = 1;
/// 200 ms shared-mode ring buffer in 100 ns units.
const SPEECH_BUFFER_DURATION: i64 = 2_000_000;
/// 2.5 s buffer for standalone one-shot status cues.
const CUE_BUFFER_DURATION: i64 = 25_000_000;
const DRAIN_STALL_TIMEOUT: Duration = Duration::from_secs(5);

static FORMAT: WAVEFORMATEX = WAVEFORMATEX {
    wFormatTag: WAVE_FORMAT_PCM,
    nChannels: 1,
    nSamplesPerSec: ORATOR_SAMPLE_RATE,
    nAvgBytesPerSec: ORATOR_SAMPLE_RATE * 2,
    nBlockAlign: FRAME_BYTES,
    wBitsPerSample: 16,
    cbSize: 0,
};

struct Apartment;

impl Apartment {
    fn new() -> Result<Self, Error> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(super) struct WindowsOutput {
    // Declared before `apartment` so COM audio objects drop before `CoUninitialize`.
    status_stream: Option<StatusCueStream>,
    apartment: Option<Apartment>,
}

impl WindowsOutput {
    pub(super) fn new() -> Self {
        Self {
            status_stream: None,
            apartment: None,
        }
    }

    fn ensure_apartment(&mut self) -> Result<(), Error> {
        if self.apartment.is_none() {
            self.apartment = Some(Apartment::new()?);
        }
        Ok(())
    }

    fn default_endpoint(&mut self) -> Result<IMMDevice, Error> {
        self.ensure_apartment()?;
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)? };
        Ok(unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)? })
    }
}

impl AudioOutput for WindowsOutput {
    fn open_stream(&mut self) -> Result<Box<dyn PcmSink>, Error> {
        let endpoint = self.default_endpoint()?;
        let stream = WasapiStream::new(&endpoint, SPEECH_BUFFER_DURATION)?;
        Ok(Box::new(stream))
    }

    fn play_status_cue(&mut self, samples: &[i16]) -> Result<(), Error> {
        if samples.is_empty() {
            return Ok(());
        }
        let endpoint = self.default_endpoint()?;
        let mut cue = StatusCueStream::new(&endpoint)?;
        cue.play(samples)?;
        self.status_stream = Some(cue);
        Ok(())
    }

    fn idle(&mut self) {
        if self
            .status_stream
            .as_mut()
            .is_some_and(|stream| !stream.is_playing())
        {
            self.status_stream = None;
        }
    }
}

struct WasapiStream {
    clock: IAudioClock,
    render: IAudioRenderClient,
    client: IAudioClient,
    capacity: u32,
    frequency: u64,
    total_written: u64,
    started: bool,
    paused: bool,
    finished_at: Option<Instant>,
}

impl WasapiStream {
    fn new(endpoint: &IMMDevice, duration_hns: i64) -> Result<Self, Error> {
        unsafe {
            let client: IAudioClient = endpoint.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                    | AUDCLNT_STREAMFLAGS_NOPERSIST,
                duration_hns,
                0,
                &raw const FORMAT,
                None,
            )?;
            let capacity = client.GetBufferSize()?;
            let render = client.GetService()?;
            let clock: IAudioClock = client.GetService()?;
            let frequency = clock.GetFrequency()?;
            if frequency == 0 {
                return Err(Error::OperationFailed(
                    "read Windows Orator clock frequency",
                ));
            }
            Ok(Self {
                clock,
                render,
                client,
                capacity,
                frequency,
                total_written: 0,
                started: false,
                paused: false,
                finished_at: None,
            })
        }
    }
}

impl PcmSink for WasapiStream {
    fn write(&mut self, samples: &[i16]) -> Result<usize, Error> {
        if samples.is_empty() {
            return Ok(0);
        }
        let padding = unsafe { self.client.GetCurrentPadding()? };
        let available = self.capacity.saturating_sub(padding) as usize;
        if available == 0 {
            return Ok(0);
        }
        let count = samples.len().min(available);
        let frames = u32::try_from(count)
            .map_err(|_| Error::OperationFailed("size Windows Orator audio chunk"))?;
        unsafe {
            let output = self.render.GetBuffer(frames)?;
            ptr::copy_nonoverlapping(
                samples.as_ptr().cast::<u8>(),
                output,
                count * usize::from(FRAME_BYTES),
            );
            self.render.ReleaseBuffer(frames, 0)?;
            if !self.started {
                self.client.Start()?;
                self.started = true;
            }
        }
        self.total_written = self.total_written.saturating_add(count as u64);
        Ok(count)
    }

    fn played_samples(&mut self) -> Result<u64, Error> {
        if !self.started {
            return Ok(0);
        }
        let mut position = 0u64;
        unsafe { self.clock.GetPosition(&raw mut position, None)? };
        let scaled =
            u128::from(position) * u128::from(ORATOR_SAMPLE_RATE) / u128::from(self.frequency);
        let samples = u64::try_from(scaled).unwrap_or(u64::MAX);
        Ok(samples.min(self.total_written))
    }

    fn finish_writing(&mut self) -> Result<(), Error> {
        if self.finished_at.is_none() {
            self.finished_at = Some(Instant::now());
        }
        Ok(())
    }

    fn is_drained(&mut self) -> Result<bool, Error> {
        let Some(finished_at) = self.finished_at else {
            return Ok(false);
        };
        if self.total_written == 0 {
            return Ok(true);
        }
        let played = self.played_samples()?;
        if played >= self.total_written {
            return Ok(true);
        }
        // On non-48 kHz devices (e.g. 44.1 kHz) with AUTOCONVERTPCM, integer
        // truncation in clock conversion can leave `played` 1 sample shy of
        // `total_written` once WASAPI has emptied its entire render buffer.
        let padding = unsafe { self.client.GetCurrentPadding()? };
        if padding == 0 && played.saturating_add(1) >= self.total_written {
            return Ok(true);
        }
        if !self.paused && finished_at.elapsed() >= DRAIN_STALL_TIMEOUT {
            return Err(Error::OperationFailed(
                "drain Windows Orator audio playback",
            ));
        }
        Ok(false)
    }

    fn pause(&mut self) -> Result<(), Error> {
        if self.started && !self.paused {
            unsafe { self.client.Stop()? };
            self.paused = true;
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<(), Error> {
        if self.paused {
            unsafe { self.client.Start()? };
            self.paused = false;
            if self.finished_at.is_some() {
                self.finished_at = Some(Instant::now());
            }
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), Error> {
        if self.started {
            unsafe {
                let _ = self.client.Stop();
                let _ = self.client.Reset();
            }
            self.started = false;
            self.paused = false;
        }
        Ok(())
    }
}

impl Drop for WasapiStream {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct StatusCueStream {
    inner: WasapiStream,
    frames: u64,
    started_at: Instant,
}

impl StatusCueStream {
    fn new(endpoint: &IMMDevice) -> Result<Self, Error> {
        Ok(Self {
            inner: WasapiStream::new(endpoint, CUE_BUFFER_DURATION)?,
            frames: 0,
            started_at: Instant::now(),
        })
    }

    fn play(&mut self, samples: &[i16]) -> Result<(), Error> {
        let written = self.inner.write(samples)?;
        self.frames = written as u64;
        self.started_at = Instant::now();
        Ok(())
    }

    fn is_playing(&mut self) -> bool {
        if self.started_at.elapsed() >= Duration::from_secs(3) {
            return false;
        }
        self.inner
            .played_samples()
            .is_ok_and(|played| played < self.frames)
    }
}
