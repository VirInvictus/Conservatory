//! The spectrum audio tap (Phase 12d). libmpv exposes no PCM tap, so the
//! visualizer captures the PipeWire graph (never altering it) on its own thread,
//! runs the core FFT analyzer, and publishes log-spaced band levels into a shared
//! buffer the GTK widget reads on its frame clock.
//!
//! It targets Conservatory's own mpv output node. WirePlumber can link the
//! tap alongside playback. A missing player node must never select another
//! input, including a microphone.
//!
//! PipeWire objects stay on the capture thread. GTK reads a band snapshot and
//! signals shutdown without waiting for that thread.

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use conservatory_core::player::AUDIO_CLIENT_NAME;
use conservatory_core::player::spectrum::{FFT_SIZE, SpectrumAnalyzer};

use pipewire as pw;
use pw::spa;
use pw::spa::pod::Pod;

/// The number of spectrum lines, log-spaced from ~32 Hz to Nyquist. Deliberately
/// high for a dense field of thin lines (a fine foobar2000-style analyzer, not
/// chunky bars); the widget draws one bar per band.
pub const N_BANDS: usize = 320;

/// A running capture. Dropping it requests shutdown and detaches the thread.
pub struct SpectrumTap {
    bands: Arc<Mutex<[f32; N_BANDS]>>,
    terminate: pw::channel::Sender<()>,
    handle: JoinHandle<()>,
}

impl SpectrumTap {
    pub fn start() -> Option<Self> {
        let bands = Arc::new(Mutex::new([0.0; N_BANDS]));
        let (terminate, rx) = pw::channel::channel::<()>();
        let bands_thread = bands.clone();
        let handle = std::thread::Builder::new()
            .name("spectrum-capture".into())
            .spawn(move || {
                if let Err(e) = run_capture(bands_thread, rx) {
                    tracing::warn!("spectrum capture stopped: {e}");
                }
            })
            .inspect_err(|err| tracing::warn!(%err, "could not start spectrum capture"))
            .ok()?;
        Some(Self {
            bands,
            terminate,
            handle,
        })
    }

    pub fn bands(&self) -> [f32; N_BANDS] {
        self.bands.lock().map_or([0.0; N_BANDS], |bands| *bands)
    }

    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
}

impl Drop for SpectrumTap {
    fn drop(&mut self) {
        // The PipeWire loop closes the stream on its own thread. Dropping
        // the JoinHandle detaches it so the GTK thread stays responsive.
        let _ = self.terminate.send(());
    }
}

/// Per-stream state carried through the PipeWire listener callbacks.
struct Capture {
    format: spa::param::audio::AudioInfoRaw,
    analyzer: Option<SpectrumAnalyzer>,
    window: Box<[f32; FFT_SIZE]>,
    bands: Arc<Mutex<[f32; N_BANDS]>>,
}

fn run_capture(
    bands: Arc<Mutex<[f32; N_BANDS]>>,
    rx: pw::channel::Receiver<()>,
) -> Result<(), pw::Error> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;

    // Quit the loop when the GTK side signals (widget unmapped / app closing).
    let _recv = rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |_| mainloop.quit()
    });

    // Target our own mpv output node by name (`target.object` = the player's
    // `audio-client-name`): WirePlumber links this capture to that node's output
    // ports (a fan-out tap; the speakers keep their link), so only Conservatory's
    // audio reaches the analyzer. No `STREAM_CAPTURE_SINK`, which would record the
    // whole device. A playback transition can remove the target at any time.
    // Ask WirePlumber to wait for the defined node instead of falling back.
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Music",
        // `PW_KEY_TARGET_OBJECT`; not exposed as a `pw::keys` const in this binding.
        "target.object" => AUDIO_CLIENT_NAME,
        "node.dont-fallback" => "true",
        "node.linger" => "true",
        *pw::keys::NODE_NAME => "Conservatory Visualizer",
    };

    let stream = pw::stream::StreamBox::new(&core, "conservatory-visualizer", props)?;

    let data = Capture {
        format: Default::default(),
        analyzer: None,
        window: Box::new([0.0; FFT_SIZE]),
        bands,
    };

    let _listener = stream
        .add_local_listener_with_user_data(data)
        .param_changed(|_, data, id, param| {
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            data.analyzer = None;
            data.window.fill(0.0);
            let Some(param) = param else { return };
            let Ok((media_type, media_subtype)) = pw::spa::param::format_utils::parse_format(param)
            else {
                return;
            };
            if media_type != pw::spa::param::format::MediaType::Audio
                || media_subtype != pw::spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            if data.format.parse(param).is_ok() {
                let rate = data.format.rate().max(1);
                data.analyzer = Some(SpectrumAnalyzer::new(N_BANDS, rate));
            }
        })
        .process(|stream, data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(d0) = datas.first_mut() else {
                return;
            };
            let Some(analyzer) = data.analyzer.as_mut() else {
                return;
            };
            let channels = data.format.channels() as usize;
            let offset = d0.chunk().offset() as usize;
            let size = d0.chunk().size() as usize;
            let Some(bytes) = d0.data() else {
                return;
            };
            if append_frames(&mut data.window[..], bytes, offset, size, channels) == 0 {
                return;
            }
            let levels = analyzer.analyze(&data.window[..]);
            // Skip publishing a frame if GTK is taking a snapshot.
            if let Ok(mut shared) = data.bands.try_lock() {
                shared.copy_from_slice(levels);
            }
        })
        .register()?;

    // Request F32 audio; rate / channels are left for the server to fill in (we
    // read them back in `param_changed`).
    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map_err(|_| pw::Error::CreationFailed)?
    .0
    .into_inner();
    let mut params = [Pod::from_bytes(&values).ok_or(pw::Error::CreationFailed)?];

    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;

    mainloop.run();
    Ok(())
}

/// Downmix valid interleaved F32LE frames and keep the newest samples in
/// chronological order. Both buffers are preallocated by the caller.
fn append_frames(
    window: &mut [f32],
    bytes: &[u8],
    offset: usize,
    size: usize,
    channels: usize,
) -> usize {
    let Some(frame_size) = channels.checked_mul(4) else {
        return 0;
    };
    if frame_size == 0 || bytes.is_empty() {
        return 0;
    }
    // SPA specifies the start modulo the buffer size. Only consume complete
    // frames inside the mapped chunk.
    let start = offset % bytes.len();
    let end = start.saturating_add(size).min(bytes.len());
    let frames = bytes[start..end].chunks_exact(frame_size);
    let skip = frames.len().saturating_sub(window.len());
    let count = frames.len() - skip;
    window.copy_within(count.., 0);
    let tail = window.len() - count;
    for (sample, frame) in window[tail..].iter_mut().zip(frames.skip(skip)) {
        let sum: f32 = frame
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .sum();
        *sample = sum / channels as f32;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumes_the_chunk_at_its_offset_and_downmixes_whole_frames() {
        let mut bytes: Vec<u8> = [99.0_f32, 99.0, 2.0, 4.0, 6.0, 8.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        bytes.extend([0xde, 0xad, 0xbe]);
        let mut history = [10.0, 20.0, 30.0];
        assert_eq!(append_frames(&mut history, &bytes, 8, 100, 2), 2);
        assert_eq!(history, [30.0, 3.0, 7.0]);
        assert_eq!(
            append_frames(&mut history, &bytes, bytes.len() + 8, 8, 2),
            1
        );
        assert_eq!(history, [3.0, 7.0, 3.0]);
    }

    #[test]
    fn a_chunk_larger_than_the_window_keeps_the_last_frames() {
        let bytes: Vec<u8> = [1.0_f32, 2.0, 3.0, 4.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let mut history = [0.0; 2];
        assert_eq!(append_frames(&mut history, &bytes, 0, bytes.len(), 1), 2);
        assert_eq!(history, [3.0, 4.0]);
    }
}
