//! C ABI for embedding hosts (mml2vgm IDE).
//!
//! One opaque `SionEngineHandle` owns a [`SiONDriver`] plus the compiled
//! [`SiONData`]. All entry points lock the handle, so the host may compile on
//! one thread and render from an audio callback on another: only one call into
//! the engine is ever active at a time.
//!
//! Strings cross the boundary as UTF-8 byte slices (`*const u8` + `usize`).
//! Returned messages are copies; the caller owns its buffer.
//!
//! The driver itself is `!Send` (it is built on `Rc`/`RefCell`). That is sound
//! here because the mutex serialises every access: no thread observes the
//! engine while another mutates it, and ownership never leaves the handle.

use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::slice;
use std::sync::{Mutex, MutexGuard};

use crate::chip::ref_table as chip_ref_table;
use crate::core::core as sion;
use crate::core::data::SiONData;
use crate::core::driver::SiONDriver;
use crate::sample_data::SampleData;
use crate::error;

const MAX_MESSAGES: usize = 512;
const MAX_MESSAGE_LEN: usize = 4096;

struct Engine {
    driver: SiONDriver,
    data: Option<Rc<RefCell<SiONData>>>,
    mml: String,
    frames_rendered: u64,
    has_error: bool,
}

pub struct SionEngineHandle {
    inner: Mutex<Engine>,
}

// The handle is the only owner of the engine and every access is serialised by
// `inner`; see the module docs.
unsafe impl Send for SionEngineHandle {}

static MESSAGES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Source offsets parallel to `MESSAGES` (UTF-16, -1 = unknown).
static MESSAGE_POS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// Process-global error sink that feeds `MESSAGES`.
///
/// libSiON's `ERR_PRINT`/`ERR_FAIL_*` diagnostics are recoverable: the parser
/// logs them and carries on, and the C++ CLI still plays the song. Hosts like
/// the mml2vgm IDE use the `ERROR:`/`WARNING:` prefix to decide whether a
/// compile blocks playback, so engine diagnostics are surfaced as warnings;
/// only the engine wrapper's own fatal messages (invalid UTF-8, panics) keep
/// the `ERROR:` prefix.
fn install_error_sink() {
    error::set_error_output(Some(Box::new(push_engine_message)));
}

fn push_engine_message(text: &str) {
    let src_pos = error::current_src_pos();
    match text.strip_prefix("ERROR: ") {
        Some(rest) => push_message_at(&format!("WARNING: {rest}"), src_pos),
        None => push_message_at(text, src_pos),
    }
}

fn messages() -> MutexGuard<'static, Vec<String>> {
    MESSAGES.lock().unwrap_or_else(|e| e.into_inner())
}

fn push_message(text: &str) {
    push_message_at(text, -1);
}

fn push_message_at(text: &str, src_pos: i32) {
    let mut list = messages();
    if list.len() >= MAX_MESSAGES {
        return;
    }
    let mut body = text.trim_end().to_string();
    if body.len() > MAX_MESSAGE_LEN {
        let mut cut = MAX_MESSAGE_LEN;
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
    }
    list.push(body);
    drop(list);
    let mut positions = MESSAGE_POS.lock().unwrap_or_else(|e| e.into_inner());
    positions.push(src_pos);
}

/// Per-thread SiON setup. Reference tables and the parser arena are
/// thread-local, so every thread that touches an engine initializes its own.
fn ensure_initialized() {
    // The sink is process-global; (re)install it because embedders and tests
    // may have replaced it. Each C API call comes from the caller thread.
    install_error_sink();
    sion::initialize();
}

fn lock_engine(handle: *mut SionEngineHandle) -> Option<MutexGuard<'static, Engine>> {
    if handle.is_null() {
        return None;
    }
    let handle = unsafe { &*handle };
    Some(handle.inner.lock().unwrap_or_else(|e| e.into_inner()))
}

fn read_utf8(ptr: *const u8, len: usize) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    std::str::from_utf8(bytes).ok().map(|s| s.to_string())
}

fn clear_messages() {
    messages().clear();
    MESSAGE_POS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Writes `text` into the caller buffer (UTF-8, NUL padded). Returns the byte
/// length written, or the required length when the buffer is too small.
fn write_out(text: &str, buf: *mut u8, cap: i32) -> i32 {
    let bytes = text.as_bytes();
    let needed = bytes.len();
    if buf.is_null() || cap <= 0 {
        return needed as i32;
    }
    let cap = cap as usize;
    let n = needed.min(cap - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, n);
        *buf.add(n) = 0;
    }
    n as i32
}

/// One live SiON track (C ABI mirror of `SiMMLTrack`). `src_pos` is a UTF-16
/// offset into the original MML text (macro output points at the invocation),
/// or -1 when the track has not played a note yet.
#[repr(C)]
pub struct SionTrackInfo {
    pub track_id: i32,
    pub track_number: i32,
    pub channel_number: i32,
    pub module_type: i32,
    pub program_number: i32,
    pub note: i32,
    pub velocity: i32,
    pub expression: i32,
    pub src_pos: i32,
    pub is_finished: i32,
    /// `v` command value (0..32, after the velocity shift).
    pub volume: i32,
    /// `@v` master volume (0..128).
    pub master_volume: i32,
    /// `k` detune (-8192..8191, 64 = one semitone).
    pub detune: i32,
    /// `kt` key transpose in semitones (-128..127).
    pub note_shift: i32,
    /// `q` quantize value (0..8).
    pub quantize: i32,
    /// `p`-derived pan (-64..64; -64 = left, 0 = center, 64 = right).
    pub pan: i32,
    /// Last `l` command value (1..1920).
    pub length: i32,
    /// Remaining ticks of the current key-on window (resets on each note).
    pub key_on_counter: i32,
    /// Monotonic key-on count (slurs/portamento do not increment).
    pub key_on_sequence: i32,
    /// UTF-16 offset of the current token inside its macro definition, or -1.
    pub src_pos2: i32,
    /// 1 when pan came from `@p` (fine), 0 when from `p`.
    pub pan_is_fine: i32,
    /// Monotonic count of sequenced notes (includes slurs).
    pub note_on_sequence: i32,
    /// 1 while the channel's current note is keyed on.
    pub is_note_on: i32,
    /// Total compiled length of the track's sequence, in ticks.
    pub tick_count: i32,
    /// Instrument definition family (0=`#@`, 1=OPM, 2=OPN, 3=OPL, 4=OPX,
    /// 5=MA, 6=AL).
    pub voice_kind: i32,
}

/// Idempotent global setup (ref tables + message sink).
#[unsafe(no_mangle)]
pub extern "C" fn sion_initialize() {
    let _ = catch_unwind(AssertUnwindSafe(ensure_initialized));
}

/// Creates an engine. `block_size` must be 2048, 4096 or 8192; `channels` 1 or
/// 2; `sample_rate` 44100. Returns null on invalid arguments.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_create(
    block_size: i32,
    channels: i32,
    sample_rate: i32,
) -> *mut SionEngineHandle {
    ensure_initialized();
    if !(block_size == 2048 || block_size == 4096 || block_size == 8192)
        || !(channels == 1 || channels == 2)
        || sample_rate != 44100
    {
        push_message("ERROR: SiON engine: invalid buffer/channel/sample rate arguments.");
        return std::ptr::null_mut();
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let driver = SiONDriver::new(block_size, channels, sample_rate, 0);
        SionEngineHandle {
            inner: Mutex::new(Engine {
                driver,
                data: None,
                mml: String::new(),
                frames_rendered: 0,
                has_error: false,
            }),
        }
    })) {
        Ok(handle) => Box::into_raw(Box::new(handle)),
        Err(_) => {
            push_message("ERROR: SiON engine: driver construction failed.");
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_destroy(handle: *mut SionEngineHandle) {
    if handle.is_null() {
        return;
    }
    drop(unsafe { Box::from_raw(handle) });
}

/// Compiles MML text. Returns 1 when the source produced no `ERROR:` messages,
/// 0 otherwise (the compiled data is still stored for inspection). Messages are
/// available through `sion_engine_message_*`.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_compile(
    handle: *mut SionEngineHandle,
    mml: *const u8,
    len: usize,
) -> i32 {
    let Some(text) = read_utf8(mml, len) else {
        push_message("ERROR: SiON engine: MML text is not valid UTF-8.");
        return 0;
    };
    let Some(mut engine) = lock_engine(handle) else {
        return 0;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        clear_messages();
        let data = engine.driver.compile(text.clone());
        engine.data = Some(data);
        engine.mml = text;
        engine.frames_rendered = 0;
        let has_error = messages()
            .iter()
            .any(|m| m.starts_with("ERROR:"));
        engine.has_error = has_error;
        if has_error {
            0
        } else {
            1
        }
    }));
    match result {
        Ok(v) => v,
        Err(_) => {
            push_message("ERROR: SiON engine: compilation panicked.");
            0
        }
    }
}

/// Starts playback of the last compiled data.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_play(handle: *mut SionEngineHandle) -> i32 {
    let Some(mut engine) = lock_engine(handle) else {
        return 0;
    };
    let Some(data) = engine.data.clone() else {
        push_message("ERROR: SiON engine: no compiled data to play.");
        return 0;
    };
    match catch_unwind(AssertUnwindSafe(|| {
        engine.driver.play(&data, true);
        // First pump clears the streaming-suspend latch set by prepare_stream.
        engine.driver.update();
        engine.frames_rendered = 0;
        1
    })) {
        Ok(v) => v,
        Err(_) => {
            push_message("ERROR: SiON engine: playback failed.");
            0
        }
    }
}

/// Restarts the last compiled data (same as play after a finished song).
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_replay(handle: *mut SionEngineHandle) -> i32 {
    sion_engine_play(handle)
}

#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_stop(handle: *mut SionEngineHandle) {
    let Some(mut engine) = lock_engine(handle) else {
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| engine.driver.stop()));
}

#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_pause(handle: *mut SionEngineHandle, paused: i32) {
    let Some(mut engine) = lock_engine(handle) else {
        return;
    };
    if paused != 0 {
        engine.driver.pause();
    } else {
        engine.driver.resume();
    }
}

/// Fills `frames * 2` interleaved stereo f32 samples. Returns the frame count.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_render(
    handle: *mut SionEngineHandle,
    out: *mut f32,
    frames: i32,
) -> i32 {
    if out.is_null() || frames <= 0 {
        return 0;
    }
    let Some(mut engine) = lock_engine(handle) else {
        return 0;
    };
    let buffer = unsafe { slice::from_raw_parts_mut(out, frames as usize * 2) };
    match catch_unwind(AssertUnwindSafe(|| {
        engine.driver.update();
        engine.driver.render_chunk(buffer);
        engine.frames_rendered += frames as u64;
    })) {
        Ok(()) => frames,
        Err(_) => {
            for sample in buffer.iter_mut() {
                *sample = 0.0;
            }
            frames
        }
    }
}

/// Pumps the driver's job queue and deferred events.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_update(handle: *mut SionEngineHandle) {
    let Some(mut engine) = lock_engine(handle) else {
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| engine.driver.update()));
}

/// 1 while audio is being produced (streaming and not paused).
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_is_playing(handle: *mut SionEngineHandle) -> i32 {
    let Some(engine) = lock_engine(handle) else {
        return 0;
    };
    if engine.driver.is_streaming() && !engine.driver.is_paused() {
        1
    } else {
        0
    }
}

/// 1 when nothing is streaming (never started, stopped, or auto-stopped after
/// a non-looping sequence ended).
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_is_finished(handle: *mut SionEngineHandle) -> i32 {
    let Some(engine) = lock_engine(handle) else {
        return 1;
    };
    if engine.driver.is_streaming() {
        0
    } else {
        1
    }
}

/// Playback position in beats (monotonic, includes loop passes).
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_position(handle: *mut SionEngineHandle) -> f64 {
    let Some(engine) = lock_engine(handle) else {
        return 0.0;
    };
    engine.driver.get_streaming_position()
}

/// Exact number of passes of looping (`$`) sequences; 0 without `$`.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_repeat_count(handle: *mut SionEngineHandle) -> i32 {
    let Some(engine) = lock_engine(handle) else {
        return 0;
    };
    engine.driver.get_repeat_all_count()
}

/// Frames rendered by this engine since creation (clock for the host UI).
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_frames_rendered(handle: *mut SionEngineHandle) -> u64 {
    let Some(engine) = lock_engine(handle) else {
        return 0;
    };
    engine.frames_rendered
}

/// 1 when the last compile produced at least one `ERROR:` message.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_has_error(handle: *mut SionEngineHandle) -> i32 {
    let Some(engine) = lock_engine(handle) else {
        return 1;
    };
    if engine.has_error {
        1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_set_volume(handle: *mut SionEngineHandle, volume: f64) {
    let Some(mut engine) = lock_engine(handle) else {
        return;
    };
    engine.driver.set_volume(volume);
}

#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_set_auto_stop(handle: *mut SionEngineHandle, enabled: i32) {
    let Some(mut engine) = lock_engine(handle) else {
        return;
    };
    engine.driver.set_auto_stop(enabled != 0);
}

#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_clear_messages() {
    clear_messages();
}

#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_message_count() -> i32 {
    messages().len() as i32
}

/// Copies message `index` (UTF-8) into `buf`. Returns bytes written, or the
/// required length when the buffer is too small; -1 when out of range.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_message(index: i32, buf: *mut u8, cap: i32) -> i32 {
    if index < 0 {
        return -1;
    }
    let list = messages();
    match list.get(index as usize) {
        Some(text) => write_out(text, buf, cap),
        None => -1,
    }
}

/// UTF-16 source offset of message `index` in the original MML, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_message_src_pos(index: i32) -> i32 {
    if index < 0 {
        return -1;
    }
    let positions = MESSAGE_POS.lock().unwrap_or_else(|e| e.into_inner());
    positions.get(index as usize).copied().unwrap_or(-1)
}

/// Driver version string (`0.7.0.0 beta8`), for the About/log output.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_version(buf: *mut u8, cap: i32) -> i32 {
    let v = format!("{} {}", SiONDriver::get_version(), SiONDriver::get_version_flavor());
    write_out(&v, buf, cap)
}

/// Number of live playback tracks (SiON channels).
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_track_count(handle: *mut SionEngineHandle) -> i32 {
    let Some(engine) = lock_engine(handle) else {
        return 0;
    };
    engine.driver.get_track_count()
}

/// Fills `out` with track `index`. Returns 1 on success, 0 out of range.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_track_info(
    handle: *mut SionEngineHandle,
    index: i32,
    out: *mut SionTrackInfo,
) -> i32 {
    if out.is_null() || index < 0 {
        return 0;
    }
    let Some(engine) = lock_engine(handle) else {
        return 0;
    };
    let tracks = engine.driver.music_tracks();
    let Some(track) = tracks.get(index as usize).cloned() else {
        return 0;
    };
    let info = match track.try_borrow() {
        Ok(track) => SionTrackInfo {
            track_id: track.get_track_id(),
            track_number: track.get_track_number(),
            channel_number: track.get_channel_number(),
            module_type: track.get_module_type(),
            program_number: track.get_program_number(),
            note: track.get_note(),
            velocity: track.get_velocity(),
            expression: track.get_expression(),
            src_pos: track.get_executor().get_last_src_pos(),
            is_finished: if track.is_finished() { 1 } else { 0 },
            volume: track.get_velocity() >> track.get_velocity_shift(),
            master_volume: track.get_master_volume(),
            detune: track.get_pitch_shift(),
            note_shift: track.get_note_shift(),
            quantize: (track.get_quantize_ratio() * 8.0).round() as i32,
            pan: track.get_pan(),
            length: track.get_default_length(),
            key_on_counter: track.get_key_on_counter(),
            key_on_sequence: track.get_key_on_sequence(),
            src_pos2: track.get_executor().get_last_src_pos2(),
            pan_is_fine: if track.is_pan_fine() { 1 } else { 0 },
            note_on_sequence: track.get_note_on_sequence(),
            is_note_on: if track.is_note_on() { 1 } else { 0 },
            tick_count: track.get_sequence_length(),
            voice_kind: track.get_voice_kind(),
        },
        Err(_) => return 0,
    };
    unsafe {
        *out = info;
    }
    1
}

/// Mutes or unmutes one live track by its stable track id. Returns 1 when the
/// track was found. The host computes solo (mute everyone else) itself.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_set_track_mute(
    handle: *mut SionEngineHandle,
    track_id: i32,
    mute: i32,
) -> i32 {
    let Some(engine) = lock_engine(handle) else {
        return 0;
    };
    for track in engine.driver.music_tracks() {
        if let Ok(mut track) = track.try_borrow_mut() {
            if track.get_track_id() == track_id {
                track.set_mute(mute != 0);
                return 1;
            }
        }
    }
    0
}

/// Formats a tick length as an MML note fraction (e.g. `4`, `4.`, `8`),
/// preferring the fewest possible augmentation dots.
fn format_length_fraction(ticks: i32, resolution: i32) -> String {
    if ticks <= 0 || resolution <= 0 {
        return "-".to_string();
    }
    let forms = [(1i64, 1i64), (3, 2), (7, 4), (15, 8)];
    for (dots, (num, den)) in forms.iter().enumerate() {
        let scaled = ticks as i64 * *den;
        if scaled % *num != 0 {
            continue;
        }
        let core = scaled / *num;
        if core <= 0 || resolution as i64 % core != 0 {
            continue;
        }
        let n = resolution as i64 / core;
        if !(1..=1920).contains(&n) {
            continue;
        }
        return format!("{}{}", n, ".".repeat(dots));
    }
    format!("{}t", ticks)
}

/// Current note length as MML fractions, including tie (`&`) segments.
/// Writes a NUL-terminated string into `buffer` and returns its length, or 0
/// when the track is unknown. Pass a 64-byte buffer.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_track_length_text(
    handle: *mut SionEngineHandle,
    track_id: i32,
    buffer: *mut std::os::raw::c_char,
    buffer_length: i32,
) -> i32 {
    let Some(engine) = lock_engine(handle) else {
        return 0;
    };
    let resolution = engine.driver.sequencer.borrow().get_resolution();
    for track in engine.driver.music_tracks() {
        if let Ok(track) = track.try_borrow() {
            if track.get_track_id() != track_id {
                continue;
            }
            let ticks = track.get_note_length_ticks();
            if ticks <= 0 {
                return 0;
            }
            let text = format_length_fraction(ticks, resolution);
            return copy_text_to_buffer(&text, buffer, buffer_length);
        }
    }
    0
}

/// Copies `text` into a caller-provided buffer as NUL-terminated UTF-8.
/// Returns the number of bytes written excluding the terminator (0 = no room).
fn copy_text_to_buffer(
    text: &str,
    buffer: *mut std::os::raw::c_char,
    buffer_length: i32,
) -> i32 {
    if buffer.is_null() || buffer_length <= 0 {
        return 0;
    }
    let bytes = text.as_bytes();
    let capacity = buffer_length as usize;
    let count = bytes.len().min(capacity - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer as *mut u8, count);
        *buffer.add(count) = 0;
    }
    count as i32
}

/// Registers a decoded sample under its SiON MML wave ID. `samples` is
/// interleaved float32 at 44100 Hz (mono is duplicated to stereo). Must be
/// called before compile: `#SAMPLER`/`#PCMWAVE` resolve IDs at compile time.
#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_set_sound_reference(
    handle: *mut SionEngineHandle,
    id: *const u8,
    id_len: usize,
    samples: *const f32,
    frames: i32,
    channels: i32,
) -> i32 {
    if samples.is_null() || frames <= 0 || !(channels == 1 || channels == 2) {
        return 0;
    }
    let Some(id) = read_utf8(id, id_len) else {
        return 0;
    };
    let Some(_engine) = lock_engine(handle) else {
        return 0;
    };

    let src = unsafe { slice::from_raw_parts(samples, frames as usize * channels as usize) };
    let mut data = Vec::with_capacity(frames as usize * 2);
    if channels == 1 {
        for &v in src {
            data.push(v);
            data.push(v);
        }
    } else {
        data.extend_from_slice(src);
    }

    let sample = SampleData::from_floats(data);
    chip_ref_table::instance()
        .borrow_mut()
        .sound_reference
        .insert(id, Rc::new(RefCell::new(sample)));
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn sion_engine_clear_sound_references(handle: *mut SionEngineHandle) {
    let Some(_engine) = lock_engine(handle) else {
        return;
    };
    chip_ref_table::instance()
        .borrow_mut()
        .sound_reference
        .clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_compiles_and_renders() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        ensure_initialized();
        let handle = sion_engine_create(2048, 2, 44100);
        assert!(!handle.is_null());
        let mml = "%0,0 @4 v15 o5 q0 l8 cdefgab >c";
        assert_eq!(
            sion_engine_compile(handle, mml.as_ptr(), mml.len()),
            1,
            "messages: {:?}",
            *messages()
        );
        assert_eq!(sion_engine_play(handle), 1);
        let mut buf = vec![0.0f32; 2048 * 2];
        let mut peak = 0.0f32;
        for _ in 0..8 {
            assert_eq!(sion_engine_render(handle, buf.as_mut_ptr(), 2048), 2048);
            for v in &buf {
                peak = peak.max(v.abs());
            }
        }
        assert!(peak > 0.0001, "expected audible output, peak={peak}");
        sion_engine_stop(handle);
        sion_engine_destroy(handle);
    }

    #[test]
    fn track_info_reports_macro_call_site() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        ensure_initialized();
        let handle = sion_engine_create(2048, 2, 44100);
        let mml = "#A=cdef;%6,0 @4 v15 q0 l8 A;";
        assert_eq!(
            sion_engine_compile(handle, mml.as_ptr(), mml.len()),
            1,
            "messages: {:?}",
            *messages()
        );
        assert_eq!(sion_engine_play(handle), 1);
        let mut buf = vec![0.0f32; 2048 * 2];
        let mut info = SionTrackInfo {
            track_id: 0,
            track_number: 0,
            channel_number: 0,
            module_type: 0,
            program_number: 0,
            note: 0,
            velocity: 0,
            expression: 0,
            src_pos: -1,
            is_finished: 0,
            volume: 0,
            master_volume: 0,
            detune: 0,
            note_shift: 0,
            quantize: 0,
            pan: 0,
            length: 0,
            key_on_counter: 0,
            key_on_sequence: 0,
            src_pos2: -1,
            pan_is_fine: 0,
            note_on_sequence: 0,
            is_note_on: 0,
            tick_count: 0,
            voice_kind: 0,
        };
        let mut found = -1;
        for _ in 0..32 {
            sion_engine_render(handle, buf.as_mut_ptr(), 2048);
            let count = sion_engine_track_count(handle);
            assert!(count >= 1, "expected at least one track");
            if sion_engine_track_info(handle, 0, &mut info) == 1 {
                found = info.src_pos;
                if found >= 0 {
                    break;
                }
            }
        }
        let call_site = mml.rfind('A').expect("macro invocation") as i32;
        assert_eq!(found, call_site, "playhead should point at the macro call");
        assert_eq!(info.module_type, crate::sion_enums::MODULE_FM);
        sion_engine_destroy(handle);
    }

    #[test]
    fn track_info_reports_mml_channel_parameters() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        ensure_initialized();
        let handle = sion_engine_create(2048, 2, 44100);
        // v12, q4, l8, k-128, kt7, p2 are all channel settings.
        let mml = "%6 @2 v12 q4 l8 k-128 kt7 p2 c;";
        assert_eq!(
            sion_engine_compile(handle, mml.as_ptr(), mml.len()),
            1,
            "messages: {:?}",
            *messages()
        );
        assert_eq!(sion_engine_play(handle), 1);
        let mut buf = vec![0.0f32; 2048 * 2];
        let mut info = SionTrackInfo {
            track_id: 0,
            track_number: 0,
            channel_number: 0,
            module_type: 0,
            program_number: 0,
            note: 0,
            velocity: 0,
            expression: 0,
            src_pos: -1,
            is_finished: 0,
            volume: 0,
            master_volume: 0,
            detune: 0,
            note_shift: 0,
            quantize: 0,
            pan: 0,
            length: 0,
            key_on_counter: 0,
            key_on_sequence: 0,
            src_pos2: -1,
            pan_is_fine: 0,
            note_on_sequence: 0,
            is_note_on: 0,
            tick_count: 0,
            voice_kind: 0,
        };
        for _ in 0..8 {
            sion_engine_render(handle, buf.as_mut_ptr(), 2048);
        }
        assert_eq!(sion_engine_track_count(handle), 1);
        assert_eq!(sion_engine_track_info(handle, 0, &mut info), 1);
        assert_eq!(info.volume, 12, "v12");
        assert_eq!(info.master_volume, 64, "@v default");
        assert_eq!(info.detune, -128, "k-128");
        assert_eq!(info.note_shift, 7, "kt7");
        assert_eq!(info.quantize, 4, "q4");
        assert_eq!(info.pan, -32, "p2 -> (2-4)*16");
        assert_eq!(info.length, 8, "l8");
        assert!(info.expression >= 0 && info.expression <= 128);
        sion_engine_destroy(handle);
    }

    #[test]
    fn length_fraction_formatting() {
        assert_eq!(format_length_fraction(120, 480), "4");
        assert_eq!(format_length_fraction(180, 480), "4.");
        assert_eq!(format_length_fraction(60, 480), "8");
        assert_eq!(format_length_fraction(40, 480), "12");
    }

    #[test]
    fn track_info_reports_voice_kind() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        let handle = sion_engine_create(2048, 2, 44100);
        let mml = "#OPM@0{0,0,0,0,0,0,0,0,0,0,0,0,0};%6 @0 c;";
        assert_eq!(sion_engine_compile(handle, mml.as_ptr(), mml.len()), 1);
        assert_eq!(sion_engine_play(handle), 1);
        let mut buf = vec![0.0f32; 2048 * 2];
        for _ in 0..4 {
            sion_engine_render(handle, buf.as_mut_ptr(), 2048);
        }
        let mut info: SionTrackInfo = unsafe { std::mem::zeroed() };
        assert_eq!(sion_engine_track_info(handle, 0, &mut info), 1);
        sion_engine_destroy(handle);
        assert_eq!(info.voice_kind, 1, "OPM voice");
    }

    #[test]
    fn track_info_reports_compiled_tick_count() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        let handle = sion_engine_create(2048, 2, 44100);
        let mml = "%6 l4 c;%6 l8 d;";
        assert_eq!(sion_engine_compile(handle, mml.as_ptr(), mml.len()), 1);
        assert_eq!(sion_engine_play(handle), 1);
        let mut buf = vec![0.0f32; 2048 * 2];
        for _ in 0..4 {
            sion_engine_render(handle, buf.as_mut_ptr(), 2048);
        }
        let mut ticks = Vec::new();
        for i in 0..sion_engine_track_count(handle) {
            let mut info: SionTrackInfo = unsafe { std::mem::zeroed() };
            assert_eq!(sion_engine_track_info(handle, i, &mut info), 1);
            ticks.push(info.tick_count);
        }
        sion_engine_destroy(handle);
        ticks.sort_unstable();
        assert_eq!(ticks, vec![240, 480]);
    }

    #[test]
    fn track_length_text_reports_note_and_ties() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        let handle = sion_engine_create(2048, 2, 44100);
        let mml = "%6 l4 c4.;";
        assert_eq!(sion_engine_compile(handle, mml.as_ptr(), mml.len()), 1);
        assert_eq!(sion_engine_play(handle), 1);
        let mut text = String::new();
        let mut buf_samples = vec![0.0f32; 2048 * 2];
        for _ in 0..30 {
            sion_engine_render(handle, buf_samples.as_mut_ptr(), 2048);
            for id in 0..8 {
                let mut buf = [0i8; 64];
                let n = sion_engine_track_length_text(handle, id, buf.as_mut_ptr(), 64);
                if n > 0 {
                    text = unsafe {
                        std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
                    };
                    break;
                }
            }
            if text == "4." {
                break;
            }
        }
        sion_engine_destroy(handle);
        assert_eq!(text, "4.");
    }

    #[test]
    fn recoverable_engine_diagnostics_are_warnings() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        ensure_initialized();
        let handle = sion_engine_create(2048, 2, 44100);
        // '/' is not an MML event: libSiON logs it and keeps parsing, so the
        // compile must succeed and expose a WARNING (the mml2vgm IDE blocks
        // playback on ERROR lines).
        let mml = "%0 @4 / c;";
        let ok = sion_engine_compile(handle, mml.as_ptr(), mml.len());
        assert_eq!(
            ok,
            1,
            "recoverable diagnostics must not fail compilation: {:?}",
            *messages()
        );
        {
            let list = messages();
            assert!(
                list.iter().any(|m| m.starts_with("WARNING:")
                    && m.contains("Unknown standard event")),
                "expected a warning, got {:?}",
                *list
            );
            assert!(
                !list.iter().any(|m| m.starts_with("ERROR:")),
                "engine diagnostics must not be errors: {:?}",
                *list
            );
        }
        assert_eq!(sion_engine_play(handle), 1);
        let mut buf = vec![0.0f32; 2048 * 2];
        let mut peak = 0.0f32;
        for _ in 0..8 {
            sion_engine_render(handle, buf.as_mut_ptr(), 2048);
            for v in &buf {
                peak = peak.max(v.abs());
            }
        }
        assert!(peak > 0.001, "expected playback after warnings, peak={peak}");
        sion_engine_destroy(handle);
    }

    #[test]
    fn pcm_wave_plays_registered_sample() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        ensure_initialized();
        let handle = sion_engine_create(2048, 2, 44100);

        let frames = 22050usize;
        let mut sample = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = (i as f32 * 330.0 * 2.0 * std::f32::consts::PI / 44100.0).sin() * 0.7;
            sample.push(v);
            sample.push(v);
        }
        let id = b"pcmwave";
        assert_eq!(
            sion_engine_set_sound_reference(
                handle,
                id.as_ptr(),
                id.len(),
                sample.as_ptr(),
                frames as i32,
                2
            ),
            1
        );

        let mml = "#PCMWAVE0{pcmwave,60,0,127,1};%7,0 @0 v15 q0 o5 l8 c;";
        assert_eq!(
            sion_engine_compile(handle, mml.as_ptr(), mml.len()),
            1,
            "messages: {:?}",
            *messages()
        );
        assert_eq!(sion_engine_play(handle), 1);
        let mut buf = vec![0.0f32; 2048 * 2];
        let mut peak = 0.0f32;
        for _ in 0..16 {
            sion_engine_render(handle, buf.as_mut_ptr(), 2048);
            for v in &buf {
                peak = peak.max(v.abs());
            }
        }
        assert!(peak > 0.001, "expected PCM audio, peak={peak}");
        sion_engine_destroy(handle);
    }

    #[test]
    fn sampler_wave_plays_registered_sample() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        ensure_initialized();
        let handle = sion_engine_create(2048, 2, 44100);

        // 0.1 s stereo sine.
        let frames = 4410usize;
        let mut sample = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = (i as f32 * 440.0 * 2.0 * std::f32::consts::PI / 44100.0).sin() * 0.8;
            sample.push(v);
            sample.push(v);
        }
        let id = b"testwave";
        assert_eq!(
            sion_engine_set_sound_reference(
                handle,
                id.as_ptr(),
                id.len(),
                sample.as_ptr(),
                frames as i32,
                2
            ),
            1
        );

        let mml = "#SAMPLER60{testwave,1,0,1};%10,0 v15 q8 o5 l8 c;";
        assert_eq!(
            sion_engine_compile(handle, mml.as_ptr(), mml.len()),
            1,
            "messages: {:?}",
            *messages()
        );
        assert_eq!(sion_engine_play(handle), 1);
        let mut buf = vec![0.0f32; 2048 * 2];
        let mut peak = 0.0f32;
        for _ in 0..16 {
            sion_engine_render(handle, buf.as_mut_ptr(), 2048);
            for v in &buf {
                peak = peak.max(v.abs());
            }
        }
        assert!(peak > 0.001, "expected sampler audio, peak={peak}");
        sion_engine_destroy(handle);
    }

    #[test]
    fn repeat_count_tracks_dollar_passes() {
        let _sink_guard = crate::error::SINK_TEST_LOCK.lock().unwrap();
        ensure_initialized();
        let handle = sion_engine_create(2048, 2, 44100);
        // One 8th-note loop that wraps every ~0.5s.
        let mml = "%0,0 @4 v15 o5 q0 l8 $cdefgab>c";
        assert_eq!(sion_engine_compile(handle, mml.as_ptr(), mml.len()), 1);
        assert_eq!(sion_engine_play(handle), 1);
        let mut buf = vec![0.0f32; 2048 * 2];
        let mut seen = 0;
        for _ in 0..256 {
            sion_engine_render(handle, buf.as_mut_ptr(), 2048);
            seen = sion_engine_repeat_count(handle);
            if seen >= 2 {
                break;
            }
        }
        assert!(seen >= 2, "expected looping passes, got {seen}");
        sion_engine_destroy(handle);
    }
}
