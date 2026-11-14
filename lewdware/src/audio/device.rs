use std::{
    num::NonZero,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use rodio::{
    DeviceSinkBuilder, MixerDeviceSink, Player,
    buffer::SamplesBuffer,
    cpal::{
        self,
        traits::{DeviceTrait, HostTrait},
    },
    mixer::Mixer,
};

/// How many device opens go by between summaries. Every open is logged at `debug`, but the file
/// and dev-log layers are filtered at `info` (`shared::logging`), so a per-open line at that level
/// is invisible where it would actually be read -- and one each time sound starts after a silence
/// (when the shared stream is opened again, see [`SharedOutput`]) would be noise at info in a
/// normal session. A periodic summary is the compromise: nothing in the log for a pack that plays
/// the occasional sting, real numbers the moment something opens a lot of them.
const DEVICE_OPEN_SUMMARY_EVERY: u64 = 16;

static DEVICE_OPENS: AtomicU64 = AtomicU64::new(0);
static DEVICE_OPEN_TOTAL_US: AtomicU64 = AtomicU64::new(0);
static DEVICE_OPEN_MAX_US: AtomicU64 = AtomicU64::new(0);

/// Note how long one output device open took, and summarise every
/// [`DEVICE_OPEN_SUMMARY_EVERY`] of them.
pub fn record_device_open(elapsed: Duration) {
    let micros = elapsed.as_micros() as u64;

    tracing::debug!(
        elapsed_ms = micros as f64 / 1000.0,
        "opened an output device sink"
    );

    let opens = DEVICE_OPENS.fetch_add(1, Ordering::Relaxed) + 1;
    let total = DEVICE_OPEN_TOTAL_US.fetch_add(micros, Ordering::Relaxed) + micros;
    DEVICE_OPEN_MAX_US.fetch_max(micros, Ordering::Relaxed);

    if opens.is_multiple_of(DEVICE_OPEN_SUMMARY_EVERY) {
        tracing::info!(
            opens,
            mean_ms = (total as f64 / opens as f64) / 1000.0,
            worst_ms = DEVICE_OPEN_MAX_US.load(Ordering::Relaxed) as f64 / 1000.0,
            "output streams opened so far (one each time sound starts after a silence)"
        );
    }
}

/// The device id from `AppConfig::audio_device`, published once at startup by
/// [`set_output_device`].
static CONFIGURED_DEVICE: OnceLock<Option<String>> = OnceLock::new();

/// [`CONFIGURED_DEVICE`] looked up against the host, done once.
static RESOLVED_DEVICE: OnceLock<Option<cpal::Device>> = OnceLock::new();

/// Records which output device sinks should open on. Call once, at startup, before any audio
/// plays; later calls are ignored.
pub fn set_output_device(device: Option<String>) {
    if CONFIGURED_DEVICE.set(device).is_err() {
        tracing::warn!("the output device was already set; ignoring the later choice");
    }
}

/// Looks up a device by its `cpal::DeviceId` string, or `None` for "system default".
fn resolve_device(id: &str) -> Option<cpal::Device> {
    let parsed = match id.parse::<cpal::DeviceId>() {
        Ok(parsed) => parsed,
        Err(err) => {
            tracing::warn!(%id, "could not parse the saved audio device id ({err}); using the default device");
            return None;
        }
    };

    match cpal::default_host().device_by_id(&parsed) {
        Some(device) => Some(device),
        None => {
            tracing::warn!(
                %id,
                "the chosen audio device is not available; using the default device for this session"
            );
            None
        }
    }
}

/// The device to open sinks on, or `None` to let rodio pick the default.
fn output_device() -> Option<&'static cpal::Device> {
    RESOLVED_DEVICE
        .get_or_init(|| {
            let id = CONFIGURED_DEVICE.get()?.as_deref()?;
            let device = resolve_device(id);

            if let Some(device) = &device {
                tracing::info!(
                    %id,
                    name = device.description().ok().map(|d| d.name().to_owned()),
                    "playing audio on the chosen output device"
                );
            }

            device
        })
        .as_ref()
}

/// Which device a sink ended up on, relative to what was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkDevice {
    /// The chosen device, or the system default where that is what was chosen.
    AsRequested,
    /// A device was named but could not be used, so the system default was opened instead.
    FellBack,
}

/// Opens an output sink on the configured device, falling back to the default.
pub fn open_sink() -> Result<(MixerDeviceSink, SinkDevice), rodio::DeviceSinkError> {
    open_sink_with(log_stream_error)
}

fn log_stream_error(err: cpal::Error) {
    tracing::error!("audio stream error: {err}");
}

/// [`open_sink`], reporting the stream's errors to `on_error`.
fn open_sink_with<E>(on_error: E) -> Result<(MixerDeviceSink, SinkDevice), rodio::DeviceSinkError>
where
    E: FnMut(cpal::Error) + Send + Clone + 'static,
{
    let named = CONFIGURED_DEVICE.get().is_some_and(Option::is_some);

    let Some(device) = output_device() else {
        let outcome = if named {
            SinkDevice::FellBack
        } else {
            SinkDevice::AsRequested
        };
        // The default device with `on_error`; failing that, rodio's own search through the
        // others, which has no way to take a callback.
        return DeviceSinkBuilder::from_default_device()
            .and_then(|builder| {
                builder
                    .with_error_callback(on_error)
                    .open_sink_or_fallback()
            })
            .or_else(|_| DeviceSinkBuilder::open_default_sink())
            .map(|stream| (stream, outcome));
    };

    let opened = DeviceSinkBuilder::from_device(device.clone()).and_then(|builder| {
        builder
            .with_error_callback(on_error)
            .open_sink_or_fallback()
    });

    match opened {
        Ok(stream) => Ok((stream, SinkDevice::AsRequested)),
        Err(err) => {
            tracing::warn!("could not open the chosen audio device ({err}); using the default");
            DeviceSinkBuilder::open_default_sink().map(|stream| (stream, SinkDevice::FellBack))
        }
    }
}

/// The one output stream every playing item mixes into.
///
/// Opened by the first player that needs it and closed when the last one using it is dropped, so
/// a session with nothing playing holds no stream open. Each player used to open a stream of its
/// own: a connection to the sound server, with its own threads and its own real-time callback, per
/// video or sound playing, which with a dozen videos open was most of what audio cost.
pub struct SharedOutput {
    mixer: Mixer,
    channels: NonZero<u16>,
    rate: NonZero<u32>,
    /// Set by the stream's error callback once it has failed for good (the device went away, the
    /// sound server restarted). Players already on it carry on with it; the next one to start
    /// opens a fresh stream instead.
    broken: Arc<AtomicBool>,
    /// Never touched again: holding it keeps the stream open. Behind a mutex only so the whole is
    /// `Sync`, which an `Arc` shared between threads needs.
    _stream: Mutex<MixerDeviceSink>,
}

impl SharedOutput {
    pub fn mixer(&self) -> &Mixer {
        &self.mixer
    }

    pub fn channels(&self) -> NonZero<u16> {
        self.channels
    }

    pub fn rate(&self) -> NonZero<u32> {
        self.rate
    }
}

static SHARED_OUTPUT: Mutex<Weak<SharedOutput>> = Mutex::new(Weak::new());

/// The shared output stream, opening it if nothing is using one or the last one broke.
pub fn shared_output() -> Result<Arc<SharedOutput>, rodio::DeviceSinkError> {
    let mut slot = SHARED_OUTPUT.lock().unwrap_or_else(|err| err.into_inner());

    if let Some(output) = slot.upgrade()
        && !output.broken.load(Ordering::Relaxed)
    {
        return Ok(output);
    }

    let broken = Arc::new(AtomicBool::new(false));
    let on_error = {
        let broken = broken.clone();
        move |err: cpal::Error| {
            match err.kind() {
                // Recoverable, or nothing more than a warning: the stream carries on.
                cpal::ErrorKind::Xrun
                | cpal::ErrorKind::DeviceChanged
                | cpal::ErrorKind::RealtimeDenied => {
                    tracing::debug!("audio stream: {err}");
                }
                _ => {
                    tracing::error!("audio stream error: {err}; the next sound opens a new stream");
                    broken.store(true, Ordering::Relaxed);
                }
            }
        }
    };

    let started = Instant::now();
    let (mut stream, _) = open_sink_with(on_error)?;
    record_device_open(started.elapsed());
    stream.log_on_drop(false);

    let config = stream.config();
    let output = Arc::new(SharedOutput {
        mixer: stream.mixer().clone(),
        channels: config.channel_count(),
        rate: config.sample_rate(),
        broken,
        _stream: Mutex::new(stream),
    });
    *slot = Arc::downgrade(&output);

    Ok(output)
}

/// Prints this process's view of the output devices as JSON, then exits. Driven by
/// `shared::audio::LIST_AUDIO_DEVICES_COMMAND`.
pub fn list_audio_devices() -> Result<()> {
    let host = cpal::default_host();

    let default_id = host
        .default_output_device()
        .and_then(|device| device.id().ok());

    let devices = host
        .output_devices()
        .context("could not list the audio output devices")?
        .filter_map(|device| {
            let id = device.id().ok()?;
            let description = device.description().ok()?;

            if !description.supports_output() {
                return None;
            }

            Some(shared::audio::AudioDeviceInfo {
                is_default: default_id.as_ref() == Some(&id),
                id: id.to_string(),
                name: description.name().to_owned(),
            })
        })
        .collect::<Vec<_>>();

    println!("{}", serde_json::to_string(&devices)?);

    Ok(())
}

/// How loud the test tone is.
const TEST_TONE_AMPLITUDE: f32 = 0.22;

/// Plays a short chime on `device` and returns once it has finished. Driven by
/// `shared::audio::TEST_AUDIO_COMMAND`.
pub fn play_test_tone(device: Option<String>) -> Result<()> {
    set_output_device(device);

    let (mut stream, outcome) = open_sink().context("could not open an audio output device")?;

    stream.log_on_drop(false);

    let config = stream.config();
    let (channels, rate) = (config.channel_count(), config.sample_rate());

    let sink = Player::connect_new(stream.mixer());
    sink.append(test_tone(channels, rate));
    sink.sleep_until_end();

    let result = shared::audio::TestAudioResult {
        fell_back: outcome == SinkDevice::FellBack,
    };
    println!("{}", serde_json::to_string(&result)?);

    Ok(())
}

fn test_tone(channels: NonZero<u16>, rate: NonZero<u32>) -> SamplesBuffer {
    const NOTES: [(f32, f32); 2] = [(587.33, 0.0), (880.0, 0.13)];
    const LENGTH: Duration = Duration::from_millis(650);
    const DECAY: f32 = 7.0;

    let rate_f = rate.get() as f32;
    let frames = (rate.get() as u64 * LENGTH.as_millis() as u64 / 1000) as usize;

    let mut samples = Vec::with_capacity(frames * channels.get() as usize);
    for frame in 0..frames {
        let t = frame as f32 / rate_f;

        let value: f32 = NOTES
            .iter()
            .filter(|(_, start)| t >= *start)
            .map(|(frequency, start)| {
                let age = t - start;
                (age * frequency * std::f32::consts::TAU).sin() * (-age * DECAY).exp()
            })
            .sum();

        let sample = value * TEST_TONE_AMPLITUDE;
        samples.extend(std::iter::repeat_n(sample, channels.get() as usize));
    }

    SamplesBuffer::new(channels, rate, samples)
}

/// Needs a real output device, so ignored by default; run with `--include-ignored`.
#[cfg(test)]
mod shared_output_lifecycle {
    use super::*;

    #[test]
    #[ignore = "opens a real audio output"]
    fn players_share_one_stream_and_a_new_one_opens_after_the_last_goes() {
        let first = shared_output().expect("an output device");
        let second = shared_output().expect("an output device");
        assert!(
            Arc::ptr_eq(&first, &second),
            "a second player opened a stream of its own"
        );

        let old = Arc::downgrade(&first);
        drop((first, second));
        assert!(old.upgrade().is_none(), "the stream outlived every player");

        let _third = shared_output().expect("an output device");
        assert!(old.upgrade().is_none());
    }
}
