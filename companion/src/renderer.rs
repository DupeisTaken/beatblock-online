use crate::audio_sessions::AudioIsolationWorker;
use crate::mod_payload::SHARED_MOD_PAYLOAD;
use crate::model::{
    AutoplayAudioState, GameplayState, RenderSample, RendererRequest, RendererSlot, ScoreTotals,
    MAX_RENDER_STREAMS,
};
use anyhow::{bail, Context, Result};
use memmap2::MmapMut;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{File, OpenOptions},
    io::Read,
    mem::size_of,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Mutex,
};

const FRAME_HEADER: usize = 80;
const FRAME_COUNT: usize = 3;
const MAX_FRAME_SIZE: usize = 1920 * 1080 * 4;
// Ten minutes of compact 60 Hz state is under 1.5 MiB per participant and lets
// a delayed cohort retain the first-note origin through ordinary long charts.
const MAX_RENDER_SAMPLES: usize = 60 * 60 * 10;
const MAX_RENDER_TAPS: usize = 4_096;
const MAX_RENDER_SCORES: usize = 4_096;
const SCORE_STATE_SIZE: usize = 48;
const FRAME_VERSION: u32 = 4;
const FRAME_PIXEL_FORMAT_RGBA8_DISPLAY_SRGB: u32 = 1;
const FRAME_SLOT_SEQUENCE_OFFSET: usize = 56;
const AUTOPLAY_SLOT: &str = "AUTOPLAY";

const FLAG_PLAYING: u16 = 1;
const FLAG_RAW_TAP_PRESSED: u16 = 1 << 2;
const FLAG_RAW_TAP_RELEASED: u16 = 1 << 3;
const FLAG_CAPTURE_ENABLED: u16 = 1 << 4;
const FLAG_SYNC_RELEASE: u16 = 1 << 5;
const FLAG_TAP_PRESSED: u16 = 1 << 6;
const FLAG_TAP_RELEASED: u16 = 1 << 7;

/// Lua 5.1's `os.getenv` uses the active Windows code page, while LÖVE paths
/// are UTF-8. Hex keeps user-authored chart paths, variant names, and
/// `%LOCALAPPDATA%` stream paths ASCII-only across that boundary; the renderer
/// decodes the original UTF-8 bytes.
fn utf8_environment_hex(value: &str) -> String {
    hex::encode(value.as_bytes())
}

fn utf8_path_environment_hex(path: &Path) -> String {
    utf8_environment_hex(&path.to_string_lossy())
}

#[derive(Clone)]
struct BufferedRenderSample {
    sample: RenderSample,
    received_at_us: u64,
}

#[derive(Clone, Copy, Debug)]
struct RenderAnchor {
    first_note_beat: f32,
    input_offset_ms: f32,
    source_time_us: Option<u64>,
    received_at_us: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
struct RenderTap {
    sequence: u64,
    beat: f32,
    judgement_beat: f32,
    pressed: bool,
    released: bool,
}

#[derive(Clone, Debug)]
pub struct RenderScoreState {
    pub sequence: u64,
    pub run_time_us: u64,
    pub accuracy: f32,
    pub average_offset: f32,
    pub totals: ScoreTotals,
    pub results: bool,
}

#[derive(Clone, Debug)]
struct SyncEpoch {
    participants: Vec<String>,
    release_at_us: u64,
    released: bool,
}

fn prepare_profile(data_dir: &Path, directory_name: &str) -> Result<PathBuf> {
    let profile = data_dir.join(directory_name);
    let directory = profile.join("Beatblock/Mods/BeatblockOnlineRenderer");
    std::fs::create_dir_all(directory.join("bbt"))?;
    std::fs::create_dir_all(directory.join("lovely"))?;
    for (relative, bytes) in SHARED_MOD_PAYLOAD.iter().copied().chain(std::iter::once((
        "lovely/bootstrap.toml",
        include_bytes!("../../mod/standalone/lovely/bootstrap.toml").as_slice(),
    ))) {
        let target = directory.join(relative);
        // The shared inventory can grow beyond the pre-created bbt/lovely
        // folders (for example assets). Always materialize its full layout.
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, bytes)?;
    }
    Ok(profile)
}

/// Creates an isolated APPDATA tree for spectator Beatblock processes. Keeping
/// this outside the installer avoids pulling installer UI/payload code into the
/// lightweight runtime binary.
pub fn prepare_renderer_profile(data_dir: &Path) -> Result<PathBuf> {
    prepare_profile(data_dir, "renderer-profile")
}

/// Autoplay changes accessibility and audio options in memory to drive native
/// hits. Give it a separate filesystem root as well as the Lua no-save guard so
/// no APPDATA-respecting Beatblock path can contaminate ordinary renderers.
pub fn prepare_autoplay_profile(data_dir: &Path) -> Result<PathBuf> {
    prepare_profile(data_dir, "autoplay-profile")
}

pub struct RendererManager {
    data_dir: PathBuf,
    slots: Mutex<Vec<RendererSlot>>,
    processes: Mutex<HashMap<String, Child>>,
    render_samples: Mutex<HashMap<String, VecDeque<BufferedRenderSample>>>,
    render_anchors: Mutex<HashMap<String, RenderAnchor>>,
    render_taps: Mutex<HashMap<String, VecDeque<RenderTap>>>,
    render_scores: Mutex<HashMap<String, VecDeque<RenderScoreState>>>,
    player_states: Mutex<HashMap<String, VecDeque<GameplayState>>>,
    input_maps: Mutex<HashMap<String, MmapMut>>,
    score_maps: Mutex<HashMap<String, MmapMut>>,
    input_sequences: Mutex<HashMap<String, u32>>,
    score_sequences: Mutex<HashMap<String, u32>>,
    input_sources: Mutex<HashMap<String, String>>,
    tap_cursors: Mutex<HashMap<String, u64>>,
    sample_cursors: Mutex<HashMap<String, u32>>,
    score_cursors: Mutex<HashMap<String, u64>>,
    // A freshly launched child must not consume telemetry retained from the
    // run that just ended. It stays preloaded and parked until begin_run opens
    // a new publication generation.
    awaiting_run_start: Mutex<HashSet<String>>,
    sync_epoch: Mutex<Option<SyncEpoch>>,
    frame_observations: Mutex<HashMap<String, (u64, u64, u64)>>,
    autoplay: Mutex<AutoplayAudioState>,
    audio_isolation: AudioIsolationWorker,
}

/// Publishes one complete renderer input record with the sequence as its final
/// commit marker. The Lua reader validates this field before using the sample.
fn publish_input(
    map: &mut MmapMut,
    input_sequences: &mut HashMap<String, u32>,
    slot_id: &str,
    sample: &RenderSample,
    flags: u16,
    judgement_beat: f32,
    input_offset_ms: f32,
) {
    let mut bytes = sample.encode();
    bytes[12..16].copy_from_slice(&judgement_beat.to_le_bytes());
    bytes[16..20].copy_from_slice(&input_offset_ms.to_le_bytes());
    bytes[30..32].copy_from_slice(&flags.to_le_bytes());

    // Renderer input sequence is a map commit counter, independent of
    // skipped/coalesced source sequence numbers.
    let sequence = input_sequences.entry(slot_id.to_owned()).or_insert(0);
    *sequence = sequence.wrapping_add(1).max(1);
    bytes[8..12].copy_from_slice(&sequence.to_le_bytes());
    map[..8].copy_from_slice(&bytes[..8]);
    map[12..].copy_from_slice(&bytes[12..]);
    std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
    map[8..12].copy_from_slice(&bytes[8..12]);
}

/// Publishes source-authored score state beside the compact motion input. A
/// separate commit counter keeps this richer reliable state out of the stable
/// 32-byte network datagram while giving the hidden Lua child a torn-read guard.
fn publish_score(
    map: &mut MmapMut,
    score_sequences: &mut HashMap<String, u32>,
    slot_id: &str,
    state: &RenderScoreState,
) {
    let sequence = score_sequences.entry(slot_id.to_owned()).or_insert(0);
    *sequence = sequence.wrapping_add(1).max(1);
    let count = |value: u64| value.min(u32::MAX as u64) as u32;
    map[4..8].copy_from_slice(&(state.results as u32).to_le_bytes());
    map[8..12].copy_from_slice(&state.accuracy.to_le_bytes());
    map[12..16].copy_from_slice(&state.average_offset.to_le_bytes());
    for (offset, value) in [
        (16, state.totals.hits),
        (20, state.totals.misses),
        (24, state.totals.barelies),
        (28, state.totals.combo),
        (32, state.totals.max_combo),
        (36, state.totals.current_max_hits),
        (40, state.totals.max_hits),
        (44, state.totals.mine_hits),
    ] {
        map[offset..offset + 4].copy_from_slice(&count(value).to_le_bytes());
    }
    std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
    map[..4].copy_from_slice(&sequence.to_le_bytes());
}

impl RendererManager {
    pub fn new(data_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(data_dir.join("render-streams"))?;
        let slots = (0..MAX_RENDER_STREAMS)
            .map(|index| {
                RendererSlot::defaults(&((b'A' + index as u8) as char).to_string(), index == 0)
            })
            .collect();
        Ok(Self {
            data_dir,
            slots: Mutex::new(slots),
            processes: Mutex::new(HashMap::new()),
            render_samples: Mutex::new(HashMap::new()),
            render_anchors: Mutex::new(HashMap::new()),
            render_taps: Mutex::new(HashMap::new()),
            render_scores: Mutex::new(HashMap::new()),
            player_states: Mutex::new(HashMap::new()),
            input_maps: Mutex::new(HashMap::new()),
            score_maps: Mutex::new(HashMap::new()),
            input_sequences: Mutex::new(HashMap::new()),
            score_sequences: Mutex::new(HashMap::new()),
            input_sources: Mutex::new(HashMap::new()),
            tap_cursors: Mutex::new(HashMap::new()),
            sample_cursors: Mutex::new(HashMap::new()),
            score_cursors: Mutex::new(HashMap::new()),
            awaiting_run_start: Mutex::new(HashSet::new()),
            sync_epoch: Mutex::new(None),
            frame_observations: Mutex::new(HashMap::new()),
            autoplay: Mutex::new(AutoplayAudioState {
                enabled: false,
                healthy: false,
                featured_slot: None,
                error: None,
                audio_isolation: None,
            }),
            audio_isolation: AudioIsolationWorker::new(true),
        })
    }

    pub fn slots(&self) -> Vec<RendererSlot> {
        let mut slots = self.slots.lock().expect("renderer slots poisoned").clone();
        for slot in &mut slots {
            slot.audio_isolation = self.audio_isolation.state(&slot.id);
        }
        slots
    }

    pub fn autoplay_state(&self) -> AutoplayAudioState {
        let mut state = self
            .autoplay
            .lock()
            .expect("autoplay state poisoned")
            .clone();
        state.audio_isolation = self.audio_isolation.state(AUTOPLAY_SLOT);
        state
    }

    pub fn autoplay_enabled(&self) -> bool {
        self.autoplay
            .lock()
            .expect("autoplay state poisoned")
            .enabled
    }

    pub fn set_desktop_mute_enabled(&self, enabled: bool) {
        self.audio_isolation.set_enabled(enabled);
        if enabled {
            let processes = self.processes.lock().expect("renderer processes poisoned");
            for (id, child) in processes.iter() {
                self.audio_isolation.isolate(id, child.id());
            }
        }
    }

    pub fn desktop_mute_enabled(&self) -> bool {
        self.audio_isolation.enabled()
    }

    pub fn slot(&self, slot_id: &str) -> Option<RendererSlot> {
        self.slots()
            .into_iter()
            .find(|slot| slot.id.eq_ignore_ascii_case(slot_id))
    }

    pub fn active_slots(&self) -> Vec<RendererSlot> {
        self.slots()
            .into_iter()
            .filter(|slot| slot.active)
            .collect()
    }

    /// Returns the fastest configured renderer clock. The runtime uses this to
    /// park the input-alignment task when no stream is active and to avoid
    /// polling twice as fast as a 60 Hz renderer can consume samples.
    pub fn active_input_fps(&self) -> Option<u32> {
        self.slots
            .lock()
            .expect("renderer slots poisoned")
            .iter()
            .filter(|slot| slot.active)
            .map(|slot| slot.fps)
            .max()
    }

    pub fn has_active_featured_slot(&self) -> bool {
        self.slots
            .lock()
            .expect("renderer slots poisoned")
            .iter()
            .any(|slot| slot.active && slot.featured)
    }

    pub fn configure(&self, slot_id: &str, request: RendererRequest) -> Result<RendererSlot> {
        // Build and validate a complete candidate before publishing any field.
        // A rejected width/FPS must not leave a participant or mode half-applied.
        let (index, previous) = {
            let slots = self.slots.lock().expect("renderer slots poisoned");
            let index = slots
                .iter()
                .position(|slot| slot.id.eq_ignore_ascii_case(slot_id))
                .ok_or_else(|| anyhow::anyhow!("unknown renderer slot"))?;
            (index, slots[index].clone())
        };
        let mut configured = previous.clone();
        if let Some(participant_id) = request.participant_id {
            configured.participant_id = if participant_id.is_empty() {
                None
            } else {
                Some(participant_id)
            };
        }
        if let Some(participant_name) = request.participant_name {
            configured.participant_name = if participant_name.is_empty() {
                None
            } else {
                Some(participant_name)
            };
        }
        if let Some(mode) = request.mode {
            configured.mode = mode;
        }
        if let Some(width) = request.width {
            if !(320..=1920).contains(&width) {
                bail!("renderer width must be 320-1920");
            }
            configured.width = width;
        }
        if let Some(height) = request.height {
            if !(180..=1080).contains(&height) {
                bail!("renderer height must be 180-1080");
            }
            configured.height = height;
        }
        if let Some(fps) = request.fps {
            if fps != 30 && fps != 60 {
                bail!("renderer FPS must be 30 or 60");
            }
            configured.fps = fps;
        }
        if let Some(delay) = request.delay_ms {
            configured.delay_ms = delay.clamp(250, 1_500);
        }
        configured.active = configured.participant_id.is_some();
        let render_changed = previous.participant_id != configured.participant_id
            || previous.mode != configured.mode
            || previous.width != configured.width
            || previous.height != configured.height
            || previous.fps != configured.fps
            || previous.delay_ms != configured.delay_ms;
        if render_changed {
            configured.healthy = false;
            configured.last_frame_at_ms = None;
            configured.last_error = None;
            configured.frame_sequence = 0;
            configured.dropped_frames = 0;
            configured.actual_fps = 0.0;
            self.input_sources
                .lock()
                .expect("renderer input sources poisoned")
                .remove(&configured.id);
            self.tap_cursors
                .lock()
                .expect("renderer tap cursors poisoned")
                .remove(&configured.id);
            self.sample_cursors
                .lock()
                .expect("renderer sample cursors poisoned")
                .remove(&configured.id);
            self.score_cursors
                .lock()
                .expect("renderer score cursors poisoned")
                .remove(&configured.id);
            *self
                .sync_epoch
                .lock()
                .expect("renderer sync epoch poisoned") = None;
        }
        if render_changed || !self.frame_path(&configured.id).is_file() {
            self.create_frame_ring(&configured)?;
            // The manager and renderer child can both retain this file mapping.
            // Windows rejects truncating a file with a user-mapped section, so
            // reset the stable pages in place when assigning or unassigning.
            self.reset_input_map(&configured.id)?;
            self.reset_score_map(&configured.id)?;
            self.frame_observations
                .lock()
                .expect("renderer observations poisoned")
                .remove(&configured.id);
        }
        {
            let mut slots = self.slots.lock().expect("renderer slots poisoned");
            if request.featured == Some(true) {
                for slot in slots.iter_mut() {
                    slot.featured = false;
                }
                configured.featured = true;
            }
            slots[index] = configured.clone();
        }
        if !configured.active {
            self.kill_process(&configured.id);
        }
        Ok(configured)
    }

    pub fn set_error(&self, slot_id: &str, message: impl Into<String>) {
        if let Some(slot) = self
            .slots
            .lock()
            .expect("renderer slots poisoned")
            .iter_mut()
            .find(|slot| slot.id.eq_ignore_ascii_case(slot_id))
        {
            slot.healthy = false;
            slot.last_error = Some(message.into());
        }
    }

    pub fn budget_warning(&self) -> Option<String> {
        let pixels_per_second = self
            .slots()
            .into_iter()
            .filter(|slot| slot.active)
            .map(|slot| slot.width as u64 * slot.height as u64 * slot.fps as u64)
            .sum::<u64>();
        let baseline = 4 * 1280u64 * 720 * 60;
        (pixels_per_second > baseline).then(|| {
            format!(
                "Configured renderer load is {:.1}x the tested four-stream 720p60 budget",
                pixels_per_second as f64 / baseline as f64
            )
        })
    }

    pub fn push_sample(&self, participant_id: &str, sample: RenderSample) {
        self.push_sample_at(participant_id, sample, crate::room::unix_ms() * 1_000);
    }

    fn push_sample_at(&self, participant_id: &str, sample: RenderSample, received_at_us: u64) {
        // Source monotonic time is not comparable between players, but it is
        // stable within one player. Receipt time is retained separately only
        // for buffering diagnostics; first-note anchors translate each source
        // into the common presentation epoch.
        let mut buffers = self.render_samples.lock().expect("render buffers poisoned");
        let buffer = buffers.entry(participant_id.into()).or_default();
        if buffer
            .back()
            .is_some_and(|current| sample.sequence <= current.sample.sequence)
        {
            return;
        }
        buffer.push_back(BufferedRenderSample {
            sample,
            received_at_us,
        });
        while buffer.len() > MAX_RENDER_SAMPLES {
            buffer.pop_front();
        }
    }

    pub fn push_render_anchor(
        &self,
        participant_id: &str,
        first_note_beat: f32,
        input_offset_ms: f32,
    ) {
        if !first_note_beat.is_finite() || !input_offset_ms.is_finite() {
            return;
        }
        self.render_anchors
            .lock()
            .expect("renderer anchors poisoned")
            .entry(participant_id.into())
            .and_modify(|anchor| {
                anchor.first_note_beat = first_note_beat;
                anchor.input_offset_ms = input_offset_ms;
                anchor.source_time_us = None;
                anchor.received_at_us = None;
            })
            .or_insert(RenderAnchor {
                first_note_beat,
                input_offset_ms,
                source_time_us: None,
                received_at_us: None,
            });
        *self
            .sync_epoch
            .lock()
            .expect("renderer sync epoch poisoned") = None;
    }

    pub fn push_tap(
        &self,
        participant_id: &str,
        sequence: u64,
        beat: f32,
        judgement_beat: f32,
        pressed: bool,
        released: bool,
    ) {
        if (!pressed && !released) || !beat.is_finite() || !judgement_beat.is_finite() {
            return;
        }
        let mut taps = self.render_taps.lock().expect("renderer taps poisoned");
        let buffer = taps.entry(participant_id.into()).or_default();
        if buffer.iter().any(|event| event.sequence == sequence) {
            return;
        }
        buffer.push_back(RenderTap {
            sequence,
            beat,
            judgement_beat,
            pressed,
            released,
        });
        while buffer.len() > MAX_RENDER_TAPS {
            buffer.pop_front();
        }
    }

    /// Queues authoritative HUD/results totals for the participant's delayed
    /// renderer timeline. This is public so the physical renderer probe can
    /// exercise the same terminal Results handoff as the runtime.
    pub fn push_score_state(&self, participant_id: &str, state: RenderScoreState) {
        if !state.accuracy.is_finite()
            || !(0.0..=100.0).contains(&state.accuracy)
            || !state.average_offset.is_finite()
        {
            return;
        }
        let mut scores = self.render_scores.lock().expect("renderer scores poisoned");
        let buffer = scores.entry(participant_id.into()).or_default();
        if buffer
            .back()
            .is_some_and(|current| state.sequence <= current.sequence)
        {
            return;
        }
        buffer.push_back(state);
        while buffer.len() > MAX_RENDER_SCORES {
            buffer.pop_front();
        }
    }

    /// Clears only run-relative clocks and inputs. Renderer processes remain
    /// loaded so every chart event still starts from the normal pre-roll path.
    pub fn begin_run(&self) {
        self.render_samples
            .lock()
            .expect("render buffers poisoned")
            .clear();
        self.render_anchors
            .lock()
            .expect("renderer anchors poisoned")
            .clear();
        self.render_taps
            .lock()
            .expect("renderer taps poisoned")
            .clear();
        self.render_scores
            .lock()
            .expect("renderer scores poisoned")
            .clear();
        self.tap_cursors
            .lock()
            .expect("renderer tap cursors poisoned")
            .clear();
        self.sample_cursors
            .lock()
            .expect("renderer sample cursors poisoned")
            .clear();
        self.score_cursors
            .lock()
            .expect("renderer score cursors poisoned")
            .clear();
        self.input_sources
            .lock()
            .expect("renderer input sources poisoned")
            .clear();
        self.input_sequences
            .lock()
            .expect("renderer input sequences poisoned")
            .clear();
        self.score_sequences
            .lock()
            .expect("renderer score sequences poisoned")
            .clear();
        self.awaiting_run_start
            .lock()
            .expect("renderer launch barrier poisoned")
            .clear();
        // A renderer process may already be preloading the next chart. Remove
        // the previous run's committed playing/capture flags so that child can
        // only advance again after this run supplies delayed samples.
        for map in self
            .input_maps
            .lock()
            .expect("input maps poisoned")
            .values_mut()
        {
            map.fill(0);
        }
        for map in self
            .score_maps
            .lock()
            .expect("score maps poisoned")
            .values_mut()
        {
            map.fill(0);
        }
        *self
            .sync_epoch
            .lock()
            .expect("renderer sync epoch poisoned") = None;
    }

    pub fn push_player_state(&self, participant_id: &str, state: GameplayState) {
        let mut buffers = self
            .player_states
            .lock()
            .expect("player state buffers poisoned");
        let buffer = buffers.entry(participant_id.into()).or_default();
        buffer.push_back(state);
        while buffer.len() > 30 * 5 {
            buffer.pop_front();
        }
    }

    pub fn aligned_featured_state(&self, now_ms: u64) -> Option<GameplayState> {
        let featured = self.slots().into_iter().find(|slot| slot.featured)?;
        let participant_id = featured.participant_id?;
        let target = now_ms.saturating_sub(featured.delay_ms as u64);
        let buffers = self.player_states.lock().ok()?;
        let buffer = buffers.get(&participant_id)?;
        buffer
            .iter()
            .rev()
            .find(|state| state.updated_at_ms <= target)
            .cloned()
    }

    pub fn frame_path(&self, slot_id: &str) -> PathBuf {
        self.data_dir
            .join("render-streams")
            .join(format!("stream-{}.bbtframe", slot_id.to_ascii_uppercase()))
    }

    pub fn state_path(&self, slot_id: &str) -> PathBuf {
        self.data_dir
            .join("render-streams")
            .join(format!("stream-{}.bbtstate", slot_id.to_ascii_uppercase()))
    }

    pub fn score_path(&self, slot_id: &str) -> PathBuf {
        self.data_dir
            .join("render-streams")
            .join(format!("stream-{}.bbtscore", slot_id.to_ascii_uppercase()))
    }

    pub fn error_path(&self, slot_id: &str) -> PathBuf {
        self.data_dir
            .join("render-streams")
            .join(format!("stream-{}.bbterror", slot_id.to_ascii_uppercase()))
    }

    /// Advances every hidden game from its delayed cached pre-roll while OBS
    /// output remains disabled. This lets native background/VFX events and
    /// eases mature normally before the exact first-note cohort release.
    fn write_warmup_inputs(
        &self,
        slots: &[RendererSlot],
        buffers: &HashMap<String, VecDeque<BufferedRenderSample>>,
        anchors: &HashMap<String, RenderAnchor>,
        now_us: u64,
        common_delay_us: u64,
    ) {
        let target_receipt_us = now_us.saturating_sub(common_delay_us);
        let mut maps = self.input_maps.lock().expect("input maps poisoned");
        let mut input_sources = self
            .input_sources
            .lock()
            .expect("renderer input sources poisoned");
        let mut input_sequences = self
            .input_sequences
            .lock()
            .expect("renderer input sequences poisoned");

        for slot in slots {
            let Some(participant) = slot.participant_id.as_deref() else {
                continue;
            };
            let Some(buffered) = buffers.get(participant).and_then(|buffer| {
                buffer
                    .iter()
                    .rev()
                    .find(|buffered| buffered.received_at_us <= target_receipt_us)
            }) else {
                continue;
            };
            let Some(map) = maps.get_mut(&slot.id) else {
                continue;
            };
            input_sources.insert(slot.id.clone(), participant.to_owned());
            let input_offset_ms = anchors
                .get(participant)
                .map(|anchor| anchor.input_offset_ms)
                .unwrap_or(0.0);
            // Preserve only native playing/paused state. Capture and tap edges
            // remain gated until the synchronized first-note release.
            publish_input(
                map,
                &mut input_sequences,
                &slot.id,
                &buffered.sample,
                buffered.sample.flags & 0b11,
                f32::NAN,
                input_offset_ms,
            );
        }
    }

    pub fn write_aligned_inputs(&self, now_us: u64) {
        let awaiting_run_start = self
            .awaiting_run_start
            .lock()
            .expect("renderer launch barrier poisoned")
            .clone();
        let mut slots = self
            .slots()
            .into_iter()
            .filter(|slot| slot.active && !awaiting_run_start.contains(&slot.id))
            .collect::<Vec<_>>();
        if self.autoplay_enabled() {
            if let Some(mut featured) = slots.iter().find(|slot| slot.featured).cloned() {
                featured.id = AUTOPLAY_SLOT.into();
                featured.participant_name = Some("Autoplay Mix".into());
                featured.featured = false;
                featured.audio_isolation = None;
                if !awaiting_run_start.contains(AUTOPLAY_SLOT) {
                    slots.push(featured);
                }
            }
        }
        if slots.is_empty() {
            return;
        }
        let common_delay_us = slots
            .iter()
            .map(|slot| slot.delay_ms as u64 * 1_000)
            .max()
            .unwrap_or(500_000);
        let mut participants = slots
            .iter()
            .filter_map(|slot| slot.participant_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        participants.sort();

        let buffers = self.render_samples.lock().expect("render buffers poisoned");
        let mut anchors = self
            .render_anchors
            .lock()
            .expect("renderer anchors poisoned");
        let mut anchor_times = HashMap::new();
        let mut anchor_receipts = Vec::new();
        for participant in &participants {
            let Some(anchor) = anchors.get_mut(participant) else {
                continue;
            };
            if anchor.source_time_us.is_none() {
                if let Some(buffered) = buffers.get(participant).and_then(|buffer| {
                    buffer.iter().find(|buffered| {
                        buffered.sample.flags & FLAG_PLAYING != 0
                            && buffered.sample.beat + 0.0001 >= anchor.first_note_beat
                    })
                }) {
                    anchor.source_time_us = Some(buffered.sample.run_time_us);
                    anchor.received_at_us = Some(buffered.received_at_us);
                }
            }
            if let (Some(source), Some(receipt)) = (anchor.source_time_us, anchor.received_at_us) {
                anchor_times.insert(participant.clone(), source);
                anchor_receipts.push(receipt);
            }
        }

        let release = {
            let mut epoch = self
                .sync_epoch
                .lock()
                .expect("renderer sync epoch poisoned");
            if epoch
                .as_ref()
                .is_some_and(|current| current.participants != participants)
            {
                *epoch = None;
            }
            if epoch.is_none() && anchor_times.len() == participants.len() {
                let last_anchor_receipt = anchor_receipts.into_iter().max().unwrap_or(now_us);
                *epoch = Some(SyncEpoch {
                    participants: participants.clone(),
                    release_at_us: last_anchor_receipt.saturating_add(common_delay_us),
                    released: false,
                });
            }
            epoch
                .as_ref()
                .map(|epoch| (epoch.release_at_us, !epoch.released))
        };
        let Some((release_at_us, first_release)) = release else {
            self.write_warmup_inputs(&slots, &buffers, &anchors, now_us, common_delay_us);
            return;
        };
        if now_us < release_at_us {
            self.write_warmup_inputs(&slots, &buffers, &anchors, now_us, common_delay_us);
            return;
        }

        let mut maps = self.input_maps.lock().expect("input maps poisoned");
        let scores = self.render_scores.lock().expect("renderer scores poisoned");
        let mut score_maps = self.score_maps.lock().expect("score maps poisoned");
        let taps = self.render_taps.lock().expect("renderer taps poisoned");
        let mut tap_cursors = self
            .tap_cursors
            .lock()
            .expect("renderer tap cursors poisoned");
        let mut sample_cursors = self
            .sample_cursors
            .lock()
            .expect("renderer sample cursors poisoned");
        let mut score_cursors = self
            .score_cursors
            .lock()
            .expect("renderer score cursors poisoned");
        let mut input_sources = self
            .input_sources
            .lock()
            .expect("renderer input sources poisoned");
        let mut input_sequences = self
            .input_sequences
            .lock()
            .expect("renderer input sequences poisoned");
        let mut score_sequences = self
            .score_sequences
            .lock()
            .expect("renderer score sequences poisoned");

        for slot in slots {
            let Some(participant) = slot.participant_id.as_deref() else {
                continue;
            };
            let Some(buffer) = buffers.get(participant) else {
                continue;
            };
            let Some(anchor_time_us) = anchor_times.get(participant).copied() else {
                continue;
            };
            let elapsed = now_us.saturating_sub(release_at_us);
            let target_source_us = anchor_time_us.saturating_add(elapsed);
            let Some(buffered) = buffer
                .iter()
                .rev()
                .find(|buffered| buffered.sample.run_time_us <= target_source_us)
            else {
                continue;
            };
            let sample = &buffered.sample;
            let Some(map) = maps.get_mut(&slot.id) else {
                continue;
            };

            let source_changed =
                input_sources.get(&slot.id).map(String::as_str) != Some(participant);
            if source_changed {
                input_sources.insert(slot.id.clone(), participant.to_owned());
                sample_cursors.remove(&slot.id);
                score_cursors.remove(&slot.id);
                let baseline = taps
                    .get(participant)
                    .and_then(|events| {
                        events
                            .iter()
                            .rev()
                            .find(|event| event.beat < sample.beat - 0.05)
                    })
                    .map(|event| event.sequence)
                    .unwrap_or(0);
                tap_cursors.insert(slot.id.clone(), baseline);
            }

            let mut cursor = tap_cursors.get(&slot.id).copied().unwrap_or(0);
            let mut reliable_tap = None;
            if let Some(events) = taps.get(participant) {
                for event in events {
                    if event.sequence <= cursor || event.beat > sample.beat + 0.001 {
                        continue;
                    }
                    cursor = event.sequence;
                    // A late ordered edge older than the current delayed sample
                    // was already represented by its raw 60 Hz flag. Consume it
                    // without judging twice.
                    if event.beat + 0.05 >= sample.beat {
                        reliable_tap = Some(*event);
                        break;
                    }
                }
            }
            tap_cursors.insert(slot.id.clone(), cursor);

            let sample_is_new = sample_cursors.get(&slot.id).copied() != Some(sample.sequence);
            sample_cursors.insert(slot.id.clone(), sample.sequence);
            let raw_pressed =
                reliable_tap.is_none() && sample_is_new && sample.flags & FLAG_RAW_TAP_PRESSED != 0;
            let raw_released = reliable_tap.is_none()
                && sample_is_new
                && sample.flags & FLAG_RAW_TAP_RELEASED != 0;

            let mut mapped_sample = sample.clone();
            if first_release {
                if let Some(anchor) = anchors.get(participant) {
                    mapped_sample.beat = anchor.first_note_beat;
                }
            }
            let mut flags = sample.flags & 0b11;
            flags |= FLAG_CAPTURE_ENABLED;
            if first_release || source_changed {
                flags |= FLAG_SYNC_RELEASE;
            }
            let judgement_beat = reliable_tap
                .map(|event| event.judgement_beat)
                .unwrap_or(f32::NAN);
            let input_offset_ms = anchors
                .get(participant)
                .map(|anchor| anchor.input_offset_ms)
                .unwrap_or(0.0);
            if reliable_tap.is_some_and(|event| event.pressed) || raw_pressed {
                flags |= FLAG_TAP_PRESSED;
            }
            if reliable_tap.is_some_and(|event| event.released) || raw_released {
                flags |= FLAG_TAP_RELEASED;
            }
            publish_input(
                map,
                &mut input_sequences,
                &slot.id,
                &mapped_sample,
                flags,
                judgement_beat,
                input_offset_ms,
            );
            if let (Some(score_map), Some(score)) = (
                score_maps.get_mut(&slot.id),
                scores.get(participant).and_then(|states| {
                    // Live score must not advance beyond the motion frame that
                    // OBS can actually see. Terminal Results is the one valid
                    // exception: Beatblock emits it after gameplay stops
                    // publishing motion, so release it on the delayed source
                    // clock once that final timestamp is due.
                    states.iter().rev().find(|state| {
                        // Ordered room-start control can overtake a coalesced
                        // keyframe from the previous run. The first-note anchor
                        // shares this source clock and forms the run boundary.
                        state.run_time_us >= anchor_time_us
                            && (state.run_time_us <= sample.run_time_us
                                || (state.results && state.run_time_us <= target_source_us))
                    })
                }),
            ) {
                if score_cursors.get(&slot.id).copied() != Some(score.sequence) {
                    publish_score(score_map, &mut score_sequences, &slot.id, score);
                    score_cursors.insert(slot.id.clone(), score.sequence);
                }
            }
        }
        if first_release {
            let mut epoch = self
                .sync_epoch
                .lock()
                .expect("renderer sync epoch poisoned");
            if let Some(epoch) = epoch
                .as_mut()
                .filter(|epoch| epoch.release_at_us == release_at_us)
            {
                epoch.released = true;
            }
        }
    }

    pub fn launch_slot(
        &self,
        slot_id: &str,
        game_executable: &Path,
        renderer_profile: &Path,
        chart_path: &str,
        variant: &str,
    ) -> Result<()> {
        let slot = self
            .slots()
            .into_iter()
            .find(|slot| slot.id.eq_ignore_ascii_case(slot_id))
            .ok_or_else(|| anyhow::anyhow!("unknown renderer slot"))?;
        if !slot.active {
            bail!("assign a participant before launching the renderer");
        }
        self.kill_process(slot_id);
        self.prepare_slot_launch(&slot)?;
        let mut command = self.renderer_command(
            &slot,
            game_executable,
            renderer_profile,
            chart_path,
            variant,
        );
        let child = command
            .spawn()
            .context("launch isolated Beatblock renderer")?;
        let process_id = child.id();
        self.processes
            .lock()
            .expect("renderer processes poisoned")
            .insert(slot.id.clone(), child);
        self.audio_isolation.isolate(&slot.id, process_id);
        if let Some(current) = self
            .slots
            .lock()
            .expect("renderer slots poisoned")
            .iter_mut()
            .find(|current| current.id.eq_ignore_ascii_case(slot_id))
        {
            current.healthy = false;
            current.last_error = None;
        }
        Ok(())
    }

    pub fn launch_autoplay(
        &self,
        game_executable: &Path,
        renderer_profile: &Path,
        chart_path: &str,
        variant: &str,
    ) -> Result<()> {
        let featured = self
            .slots()
            .into_iter()
            .find(|slot| slot.active && slot.featured)
            .context("Autoplay Mix requires an active featured renderer")?;
        self.kill_process(AUTOPLAY_SLOT);
        self.awaiting_run_start
            .lock()
            .expect("renderer launch barrier poisoned")
            .insert(AUTOPLAY_SLOT.into());
        self.reset_input_map(AUTOPLAY_SLOT)?;
        let _ = std::fs::remove_file(self.error_path(AUTOPLAY_SLOT));
        let mut command =
            self.autoplay_command(game_executable, renderer_profile, chart_path, variant);
        let child = command
            .spawn()
            .context("launch isolated Beatblock autoplay renderer")?;
        let process_id = child.id();
        self.processes
            .lock()
            .expect("renderer processes poisoned")
            .insert(AUTOPLAY_SLOT.into(), child);
        self.audio_isolation.isolate(AUTOPLAY_SLOT, process_id);
        *self.autoplay.lock().expect("autoplay state poisoned") = AutoplayAudioState {
            enabled: true,
            healthy: false,
            featured_slot: Some(featured.id),
            error: None,
            audio_isolation: None,
        };
        Ok(())
    }

    fn prepare_slot_launch(&self, slot: &RendererSlot) -> Result<()> {
        // Close the publication gate before resetting stable mappings. Without
        // this barrier the 60 Hz writer can immediately republish the previous
        // match's final input/results into the new child, making it leave Game
        // before threaded initialization has constructed Game.vfx.
        self.awaiting_run_start
            .lock()
            .expect("renderer launch barrier poisoned")
            .insert(slot.id.clone());
        self.create_frame_ring(slot)?;
        // Relaunching an unchanged slot (for a new chart or feature switch)
        // does not pass through configure. Zero the existing mapped section in
        // place: Windows rejects truncating a file while this process still
        // owns its mapping, and the new child will observe these same pages.
        self.reset_input_map(&slot.id)?;
        self.reset_score_map(&slot.id)?;
        Ok(())
    }

    /// Builds the child launch in one testable place. `APPDATA` alone does not
    /// redirect Lovely on Windows because its directory resolver uses the
    /// roaming known-folder API. The explicit Lovely override is what prevents
    /// a renderer from injecting the player's full mod set into a second game.
    fn renderer_command(
        &self,
        slot: &RendererSlot,
        game_executable: &Path,
        renderer_profile: &Path,
        chart_path: &str,
        variant: &str,
    ) -> Command {
        let mut command = Command::new(game_executable);
        if let Some(dir) = game_executable
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
        {
            command.current_dir(dir);
        }
        let frame_path = self.frame_path(&slot.id);
        let state_path = self.state_path(&slot.id);
        let score_path = self.score_path(&slot.id);
        let error_path = self.error_path(&slot.id);
        command
            // Lovely parses Beatblock's process arguments before our Lua
            // bootstrap runs. Keep renderer metadata in the environment so
            // unknown application flags cannot crash the injector.
            .env("BBT_RENDERER_STREAM", &slot.id)
            .env(
                "BBT_RENDERER_MODE",
                format!("{:?}", slot.mode).to_lowercase(),
            )
            .env(
                "BBT_RENDERER_PARTICIPANT",
                slot.participant_id.as_deref().unwrap_or_default(),
            )
            .env("BBT_RENDERER_FRAME_PATH", &frame_path)
            .env("BBT_RENDERER_STATE_PATH", &state_path)
            .env("BBT_RENDERER_SCORE_PATH", &score_path)
            .env("BBT_RENDERER_ERROR_PATH", &error_path)
            .env(
                "BBT_RENDERER_FRAME_PATH_HEX",
                utf8_path_environment_hex(&frame_path),
            )
            .env(
                "BBT_RENDERER_STATE_PATH_HEX",
                utf8_path_environment_hex(&state_path),
            )
            .env(
                "BBT_RENDERER_SCORE_PATH_HEX",
                utf8_path_environment_hex(&score_path),
            )
            .env(
                "BBT_RENDERER_ERROR_PATH_HEX",
                utf8_path_environment_hex(&error_path),
            )
            .env("BBT_RENDERER_WIDTH", slot.width.to_string())
            .env("BBT_RENDERER_HEIGHT", slot.height.to_string())
            .env("BBT_RENDERER_FPS", slot.fps.to_string())
            .env("BBT_RENDERER_DELAY_MS", slot.delay_ms.to_string())
            // Each slot owns the exact song and hitsounds visible in its
            // reconstructed stream. OBS captures this child by its stable
            // per-slot window title instead of attaching to the host game.
            .env("BBT_RENDERER_AUDIO", "1")
            // Retain the legacy values so a runtime/mod version skew remains
            // usable for ASCII charts. Current renderer Lua always prefers the
            // code-page-safe hex transport below.
            .env("BBT_RENDERER_CHART", chart_path)
            .env("BBT_RENDERER_VARIANT", variant)
            .env("BBT_RENDERER_CHART_HEX", utf8_environment_hex(chart_path))
            .env("BBT_RENDERER_VARIANT_HEX", utf8_environment_hex(variant))
            .env("APPDATA", renderer_profile)
            .env("LOVELY_MOD_DIR", renderer_profile.join("Beatblock/Mods"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        command
    }

    fn autoplay_command(
        &self,
        game_executable: &Path,
        renderer_profile: &Path,
        chart_path: &str,
        variant: &str,
    ) -> Command {
        let mut command = Command::new(game_executable);
        if let Some(dir) = game_executable
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
        {
            command.current_dir(dir);
        }
        let state_path = self.state_path(AUTOPLAY_SLOT);
        let error_path = self.error_path(AUTOPLAY_SLOT);
        command
            .env("BBT_RENDERER_STREAM", AUTOPLAY_SLOT)
            .env("BBT_RENDERER_AUTOPLAY", "1")
            .env("BBT_RENDERER_STATE_PATH", &state_path)
            .env("BBT_RENDERER_ERROR_PATH", &error_path)
            .env(
                "BBT_RENDERER_STATE_PATH_HEX",
                utf8_path_environment_hex(&state_path),
            )
            .env(
                "BBT_RENDERER_ERROR_PATH_HEX",
                utf8_path_environment_hex(&error_path),
            )
            .env("BBT_RENDERER_AUDIO", "1")
            .env("BBT_RENDERER_CHART", chart_path)
            .env("BBT_RENDERER_VARIANT", variant)
            .env("BBT_RENDERER_CHART_HEX", utf8_environment_hex(chart_path))
            .env("BBT_RENDERER_VARIANT_HEX", utf8_environment_hex(variant))
            .env("APPDATA", renderer_profile)
            .env("LOVELY_MOD_DIR", renderer_profile.join("Beatblock/Mods"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        command
    }

    fn stop_autoplay(&self, error: Option<String>) {
        self.kill_process(AUTOPLAY_SLOT);
        self.input_maps
            .lock()
            .expect("input maps poisoned")
            .remove(AUTOPLAY_SLOT);
        self.awaiting_run_start
            .lock()
            .expect("renderer launch barrier poisoned")
            .remove(AUTOPLAY_SLOT);
        self.input_sources
            .lock()
            .expect("renderer input sources poisoned")
            .remove(AUTOPLAY_SLOT);
        self.tap_cursors
            .lock()
            .expect("renderer tap cursors poisoned")
            .remove(AUTOPLAY_SLOT);
        self.sample_cursors
            .lock()
            .expect("renderer sample cursors poisoned")
            .remove(AUTOPLAY_SLOT);
        *self.autoplay.lock().expect("autoplay state poisoned") = AutoplayAudioState {
            enabled: false,
            healthy: false,
            featured_slot: None,
            error,
            audio_isolation: None,
        };
        *self
            .sync_epoch
            .lock()
            .expect("renderer sync epoch poisoned") = None;
    }

    pub fn disable_autoplay(&self) {
        self.stop_autoplay(None);
    }

    pub fn disable_autoplay_with_error(&self, error: impl Into<String>) {
        self.stop_autoplay(Some(error.into()));
    }

    pub fn stop_slot(&self, slot_id: &str) {
        self.kill_process(slot_id);
        let reset = {
            let mut slots = self.slots.lock().expect("renderer slots poisoned");
            let Some(slot) = slots
                .iter_mut()
                .find(|slot| slot.id.eq_ignore_ascii_case(slot_id))
            else {
                return;
            };
            slot.participant_id = None;
            slot.participant_name = None;
            slot.active = false;
            slot.healthy = false;
            slot.frame_sequence = 0;
            slot.dropped_frames = 0;
            slot.actual_fps = 0.0;
            slot.last_frame_at_ms = None;
            slot.last_error = None;
            slot.clone()
        };
        if let Err(error) = self.create_frame_ring(&reset) {
            self.set_error(
                &reset.id,
                format!("reset renderer frame ring failed: {error}"),
            );
        }
        self.frame_observations
            .lock()
            .expect("renderer observations poisoned")
            .remove(&reset.id);
        self.input_sources
            .lock()
            .expect("renderer input sources poisoned")
            .remove(&reset.id);
        self.tap_cursors
            .lock()
            .expect("renderer tap cursors poisoned")
            .remove(&reset.id);
        self.sample_cursors
            .lock()
            .expect("renderer sample cursors poisoned")
            .remove(&reset.id);
        self.score_cursors
            .lock()
            .expect("renderer score cursors poisoned")
            .remove(&reset.id);
        self.awaiting_run_start
            .lock()
            .expect("renderer launch barrier poisoned")
            .remove(&reset.id);
        *self
            .sync_epoch
            .lock()
            .expect("renderer sync epoch poisoned") = None;
    }

    /// Stops only the child process while preserving its desired slot config.
    pub fn stop_process(&self, slot_id: &str) {
        self.kill_process(slot_id);
    }

    pub fn stop_participant(&self, participant_id: &str) {
        let slots = self
            .slots()
            .into_iter()
            .filter(|slot| slot.participant_id.as_deref() == Some(participant_id))
            .map(|slot| slot.id)
            .collect::<Vec<_>>();
        for slot in slots {
            self.stop_slot(&slot);
        }
        // A disconnected participant can never supply another delayed frame.
        // Release all bounded renderer history instead of retaining one set for
        // every session id seen over the lifetime of the runtime.
        self.render_samples
            .lock()
            .expect("render buffers poisoned")
            .remove(participant_id);
        self.render_anchors
            .lock()
            .expect("renderer anchors poisoned")
            .remove(participant_id);
        self.render_taps
            .lock()
            .expect("renderer taps poisoned")
            .remove(participant_id);
        self.render_scores
            .lock()
            .expect("renderer scores poisoned")
            .remove(participant_id);
        self.player_states
            .lock()
            .expect("player state buffers poisoned")
            .remove(participant_id);
    }

    fn kill_process(&self, slot_id: &str) {
        let key = slot_id.to_ascii_uppercase();
        self.audio_isolation.restore(&key);
        if let Some(mut child) = self
            .processes
            .lock()
            .expect("renderer processes poisoned")
            .remove(&key)
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Polls renderer children and their frame headers. Dashboard health is
    /// therefore based on frames OBS can actually consume, not assignment state.
    pub fn refresh_health(&self, now_ms: u64) {
        let mut running = HashMap::new();
        let mut exited = Vec::new();
        {
            let mut processes = self.processes.lock().expect("renderer processes poisoned");
            for (id, child) in processes.iter_mut() {
                match child.try_wait() {
                    Ok(None) => {
                        running.insert(id.clone(), true);
                    }
                    Ok(Some(status)) => {
                        exited.push((id.clone(), format!("renderer exited with {status}")))
                    }
                    Err(error) => {
                        exited.push((id.clone(), format!("renderer status failed: {error}")))
                    }
                }
            }
            for (id, _) in &exited {
                processes.remove(id);
            }
        }
        for (id, _) in &exited {
            self.audio_isolation.restore(id);
        }

        let mut observations = self
            .frame_observations
            .lock()
            .expect("renderer observations poisoned");
        let mut slots = self.slots.lock().expect("renderer slots poisoned");
        for slot in slots.iter_mut().filter(|slot| slot.active) {
            if let Ok(error) = std::fs::read_to_string(self.error_path(&slot.id)) {
                slot.healthy = false;
                slot.last_error = Some(format!("renderer capture failed: {error}"));
                continue;
            }
            if let Some((_, error)) = exited.iter().find(|(id, _)| id == &slot.id) {
                slot.healthy = false;
                slot.last_error = Some(error.clone());
                continue;
            }
            let mut header = [0u8; FRAME_HEADER];
            let header_ok = File::open(self.frame_path(&slot.id))
                .and_then(|mut file| file.read_exact(&mut header))
                .is_ok()
                && &header[..8] == b"BBTFRAME"
                && u32::from_le_bytes(header[8..12].try_into().unwrap_or_default())
                    == FRAME_VERSION
                && u32::from_le_bytes(header[28..32].try_into().unwrap_or_default())
                    == FRAME_PIXEL_FORMAT_RGBA8_DISPLAY_SRGB;
            if !header_ok {
                slot.healthy = false;
                continue;
            }
            let sequence = u64::from_le_bytes(header[32..40].try_into().unwrap_or_default());
            let dropped = u64::from_le_bytes(header[48..56].try_into().unwrap_or_default());
            let observation = observations
                .entry(slot.id.clone())
                .or_insert((0, now_ms, now_ms));
            if sequence != observation.0 {
                let elapsed_ms = now_ms.saturating_sub(observation.2);
                if observation.0 > 0 && elapsed_ms > 0 {
                    let measured = (sequence.saturating_sub(observation.0) as f32 * 1_000.0)
                        / elapsed_ms as f32;
                    slot.actual_fps = if slot.actual_fps > 0.0 {
                        slot.actual_fps * 0.75 + measured * 0.25
                    } else {
                        measured
                    };
                }
                *observation = (sequence, now_ms, now_ms);
                slot.last_frame_at_ms = Some(now_ms);
            }
            slot.frame_sequence = sequence;
            slot.dropped_frames = dropped;
            slot.healthy = running.get(&slot.id).copied().unwrap_or(false)
                && sequence > 0
                && now_ms.saturating_sub(observation.1) <= 1_000;
            if !slot.healthy {
                slot.actual_fps = 0.0;
            }
        }
        drop(slots);
        drop(observations);

        let mut autoplay = self.autoplay.lock().expect("autoplay state poisoned");
        if autoplay.enabled {
            if let Ok(error) = std::fs::read_to_string(self.error_path(AUTOPLAY_SLOT)) {
                autoplay.healthy = false;
                autoplay.error = Some(format!("autoplay renderer failed: {error}"));
            } else if let Some((_, error)) = exited.iter().find(|(id, _)| id == AUTOPLAY_SLOT) {
                autoplay.healthy = false;
                autoplay.error = Some(error.clone());
            } else {
                autoplay.healthy = running.get(AUTOPLAY_SLOT).copied().unwrap_or(false);
                autoplay.error = self
                    .audio_isolation
                    .state(AUTOPLAY_SLOT)
                    .and_then(|state| state.error);
            }
        }
    }

    pub fn stop_all(&self) {
        self.disable_autoplay();
        let ids = self
            .slots()
            .into_iter()
            .map(|slot| slot.id)
            .collect::<Vec<_>>();
        for id in ids {
            self.stop_slot(&id);
        }
        // Room/session shutdown is the ownership boundary for every delayed
        // telemetry queue and writable input map.
        self.render_samples
            .lock()
            .expect("render buffers poisoned")
            .clear();
        self.render_anchors
            .lock()
            .expect("renderer anchors poisoned")
            .clear();
        self.render_taps
            .lock()
            .expect("renderer taps poisoned")
            .clear();
        self.render_scores
            .lock()
            .expect("renderer scores poisoned")
            .clear();
        self.player_states
            .lock()
            .expect("player state buffers poisoned")
            .clear();
        self.input_maps.lock().expect("input maps poisoned").clear();
        self.score_maps.lock().expect("score maps poisoned").clear();
        self.input_sequences
            .lock()
            .expect("renderer input sequences poisoned")
            .clear();
        self.score_sequences
            .lock()
            .expect("renderer score sequences poisoned")
            .clear();
        self.input_sources
            .lock()
            .expect("renderer input sources poisoned")
            .clear();
        self.tap_cursors
            .lock()
            .expect("renderer tap cursors poisoned")
            .clear();
        self.sample_cursors
            .lock()
            .expect("renderer sample cursors poisoned")
            .clear();
        self.score_cursors
            .lock()
            .expect("renderer score cursors poisoned")
            .clear();
        self.awaiting_run_start
            .lock()
            .expect("renderer launch barrier poisoned")
            .clear();
        *self
            .sync_epoch
            .lock()
            .expect("renderer sync epoch poisoned") = None;
        self.frame_observations
            .lock()
            .expect("renderer observations poisoned")
            .clear();
    }

    fn create_frame_ring(&self, slot: &RendererSlot) -> Result<()> {
        let stride = slot.width as usize * 4;
        let frame_size = stride * slot.height as usize;
        // Every stream file keeps one stable maximum-size mapping. Resolution
        // changes only reset the header, so OBS can retain a read-only mapping
        // without reopening a multi-megabyte file every video tick.
        let total_size = FRAME_HEADER + MAX_FRAME_SIZE * FRAME_COUNT;
        let path = self.frame_path(&slot.id);
        // A new renderer attempt must not inherit capture diagnostics from a
        // previous child.
        let _ = std::fs::remove_file(self.error_path(&slot.id));
        let file = OpenOptions::new()
            .create(true)
            // Keep the maximum-size mapping stable so an OBS source can retain
            // its read-only view while a stream is reconfigured.
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        // Windows fails `SetEndOfFile` with ERROR_USER_MAPPED_FILE (1224) while
        // OBS holds an active read-only mapping on this file, even when the
        // length is unchanged. Only resize when creating or repairing the ring.
        if file.metadata()?.len() != total_size as u64 {
            file.set_len(total_size as u64)?;
        }
        let mut map = unsafe { MmapMut::map_mut(&file)? };
        // Invalidate every commit before changing dimensions or frame size. OBS
        // may retain this mapping across a slot reconfiguration; leaving the old
        // generation visible during the header rewrite could make old pixels
        // appear valid under new metadata.
        map[32..40].copy_from_slice(&0u64.to_le_bytes());
        for index in 0..FRAME_COUNT {
            let offset = FRAME_SLOT_SEQUENCE_OFFSET + index * size_of::<u64>();
            map[offset..offset + size_of::<u64>()].copy_from_slice(&0u64.to_le_bytes());
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        map[..8].copy_from_slice(b"BBTFRAME");
        map[8..12].copy_from_slice(&FRAME_VERSION.to_le_bytes());
        map[12..16].copy_from_slice(&slot.width.to_le_bytes());
        map[16..20].copy_from_slice(&slot.height.to_le_bytes());
        map[20..24].copy_from_slice(&(stride as u32).to_le_bytes());
        map[24..28].copy_from_slice(&(FRAME_COUNT as u32).to_le_bytes());
        map[28..32].copy_from_slice(&FRAME_PIXEL_FORMAT_RGBA8_DISPLAY_SRGB.to_le_bytes());
        map[40..48].copy_from_slice(&(frame_size as u64).to_le_bytes());
        map[48..56].copy_from_slice(&0u64.to_le_bytes());
        map.flush()?;
        Ok(())
    }

    fn create_input_map(&self, slot_id: &str) -> Result<()> {
        let path = self.state_path(slot_id);
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)?;
        file.set_len(RenderSample::WIRE_SIZE as u64)?;
        let mut map = unsafe { MmapMut::map_mut(&file)? };
        map.fill(0);
        self.input_maps
            .lock()
            .expect("input maps poisoned")
            .insert(slot_id.to_ascii_uppercase(), map);
        Ok(())
    }

    fn create_score_map(&self, slot_id: &str) -> Result<()> {
        let path = self.score_path(slot_id);
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)?;
        file.set_len(SCORE_STATE_SIZE as u64)?;
        let mut map = unsafe { MmapMut::map_mut(&file)? };
        map.fill(0);
        self.score_maps
            .lock()
            .expect("score maps poisoned")
            .insert(slot_id.to_ascii_uppercase(), map);
        Ok(())
    }

    fn reset_input_map(&self, slot_id: &str) -> Result<()> {
        let key = slot_id.to_ascii_uppercase();
        {
            let mut maps = self.input_maps.lock().expect("input maps poisoned");
            if let Some(map) = maps.get_mut(&key) {
                map.fill(0);
                map.flush()?;
                return Ok(());
            }
        }
        self.create_input_map(&key)
    }

    fn reset_score_map(&self, slot_id: &str) -> Result<()> {
        let key = slot_id.to_ascii_uppercase();
        {
            let mut maps = self.score_maps.lock().expect("score maps poisoned");
            if let Some(map) = maps.get_mut(&key) {
                map.fill(0);
                map.flush()?;
                return Ok(());
            }
        }
        self.create_score_map(&key)
    }
}

impl Drop for RendererManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{RendererMode, RendererRequest};
    use std::ffi::OsStr;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn enforces_stream_limits_and_creates_frame_contract() {
        let root = std::env::temp_dir().join(format!("bbt-renderer-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        assert_eq!(manager.slot("A").unwrap().mode, RendererMode::Full);
        let slot = manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(1280),
                    height: Some(720),
                    fps: Some(60),
                    delay_ms: Some(100),
                    featured: Some(true),
                },
            )
            .unwrap();
        assert_eq!(slot.delay_ms, 250);
        assert!(manager.has_active_featured_slot());
        assert_eq!(
            &std::fs::read(manager.frame_path("A")).unwrap()[..8],
            b"BBTFRAME"
        );
        let bytes = std::fs::read(manager.frame_path("A")).unwrap();
        assert_eq!(
            u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            FRAME_VERSION
        );
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            FRAME_PIXEL_FORMAT_RGBA8_DISPLAY_SRGB
        );
        for index in 0..FRAME_COUNT {
            let offset = FRAME_SLOT_SEQUENCE_OFFSET + index * size_of::<u64>();
            assert_eq!(
                u64::from_le_bytes(bytes[offset..offset + size_of::<u64>()].try_into().unwrap()),
                0
            );
        }
        assert_eq!(bytes.len(), FRAME_HEADER + MAX_FRAME_SIZE * FRAME_COUNT);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rejected_renderer_configuration_is_transactional() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-atomic-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        let before = manager.slot("A").unwrap();
        let error = manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("should-not-stick".into()),
                    participant_name: Some("Invalid".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(8_000),
                    height: Some(720),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: Some(true),
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("width"));
        let after = manager.slot("A").unwrap();
        assert_eq!(after.participant_id, before.participant_id);
        assert_eq!(after.participant_name, before.participant_name);
        assert_eq!(after.mode, before.mode);
        assert_eq!(after.featured, before.featured);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn feature_only_updates_do_not_reset_frames_and_stop_deactivates_slot() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-state-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "B",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Clean),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: Some(false),
                },
            )
            .unwrap();
        assert_eq!(manager.active_input_fps(), Some(60));
        let path = manager.frame_path("B");
        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(32)).unwrap();
        file.write_all(&7u64.to_le_bytes()).unwrap();
        drop(file);

        manager
            .configure(
                "B",
                RendererRequest {
                    participant_id: None,
                    participant_name: None,
                    mode: None,
                    width: None,
                    height: None,
                    fps: None,
                    delay_ms: None,
                    featured: Some(true),
                },
            )
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(u64::from_le_bytes(bytes[32..40].try_into().unwrap()), 7);

        manager.stop_slot("B");
        assert_eq!(manager.active_input_fps(), None);
        let stopped = manager.slot("B").unwrap();
        assert!(!stopped.active);
        assert!(stopped.participant_id.is_none());
        assert_eq!(
            u64::from_le_bytes(std::fs::read(&path).unwrap()[32..40].try_into().unwrap()),
            0
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unassign_resets_the_existing_input_mapping_without_recreating_it() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-unassign-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: Some(true),
                },
            )
            .unwrap();
        {
            let mut maps = manager.input_maps.lock().unwrap();
            maps.get_mut("A").unwrap().fill(0xA5);
        }

        let unassigned = manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some(String::new()),
                    participant_name: Some(String::new()),
                    mode: None,
                    width: None,
                    height: None,
                    fps: None,
                    delay_ms: None,
                    featured: None,
                },
            )
            .unwrap();

        assert!(!unassigned.active);
        assert!(unassigned.participant_id.is_none());
        assert!(manager
            .input_maps
            .lock()
            .unwrap()
            .get("A")
            .unwrap()
            .iter()
            .all(|byte| *byte == 0));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn renderer_launch_uses_only_the_isolated_lovely_mod_directory() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-profile-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        let slot = manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("host-session".into()),
                    participant_name: Some("Host".into()),
                    mode: Some(RendererMode::Clean),
                    width: Some(1280),
                    height: Some(720),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: Some(true),
                },
            )
            .unwrap();
        let profile = prepare_renderer_profile(&root).unwrap();
        let chart = "Custom Levels/CBT Custom Charts List/24eeev0-￥/";
        let variant = "超级难度";
        let command =
            manager.renderer_command(&slot, Path::new("Beatblock.exe"), &profile, chart, variant);
        let env = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == OsStr::new(name))
                .and_then(|(_, value)| value)
                .map(PathBuf::from)
        };

        assert_eq!(env("APPDATA"), Some(profile.clone()));
        assert_eq!(env("LOVELY_MOD_DIR"), Some(profile.join("Beatblock/Mods")));
        assert_eq!(env("BBT_RENDERER_STREAM"), Some(PathBuf::from("A")));
        assert_eq!(env("BBT_RENDERER_AUDIO"), Some(PathBuf::from("1")));
        assert_eq!(env("BBT_RENDERER_CHART"), Some(PathBuf::from(chart)));
        assert_eq!(env("BBT_RENDERER_VARIANT"), Some(PathBuf::from(variant)));
        assert_eq!(
            env("BBT_RENDERER_CHART_HEX"),
            Some(PathBuf::from(utf8_environment_hex(chart)))
        );
        assert_eq!(
            env("BBT_RENDERER_VARIANT_HEX"),
            Some(PathBuf::from(utf8_environment_hex(variant)))
        );
        assert_eq!(
            env("BBT_RENDERER_ERROR_PATH"),
            Some(manager.error_path("A"))
        );
        assert!(
            command.get_args().next().is_none(),
            "Lovely owns Beatblock's command-line parser; renderer metadata must use environment variables"
        );
        assert!(profile
            .join("Beatblock/Mods/BeatblockOnlineRenderer/lovely/bootstrap.toml")
            .is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn autoplay_launch_is_audio_only_and_uses_a_stable_obs_title_contract() {
        let root =
            std::env::temp_dir().join(format!("bbt-autoplay-command-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        let renderer_profile = prepare_renderer_profile(&root).unwrap();
        let renderer_state = renderer_profile.join("Beatblock/renderer-state.json");
        std::fs::write(&renderer_state, b"ordinary-renderer-settings").unwrap();
        let profile = prepare_autoplay_profile(&root).unwrap();
        let chart = "Custom Levels/CBT Custom Charts List/24eeev0-￥/";
        let variant = "超级难度";
        let command =
            manager.autoplay_command(Path::new("Beatblock.exe"), &profile, chart, variant);
        let env = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == OsStr::new(name))
                .and_then(|(_, value)| value)
                .map(PathBuf::from)
        };
        assert_eq!(env("BBT_RENDERER_STREAM"), Some(PathBuf::from("AUTOPLAY")));
        assert_eq!(env("BBT_RENDERER_AUTOPLAY"), Some(PathBuf::from("1")));
        assert_eq!(env("BBT_RENDERER_AUDIO"), Some(PathBuf::from("1")));
        assert_eq!(env("BBT_RENDERER_CHART"), Some(PathBuf::from(chart)));
        assert_eq!(env("BBT_RENDERER_VARIANT"), Some(PathBuf::from(variant)));
        assert_eq!(
            env("BBT_RENDERER_CHART_HEX"),
            Some(PathBuf::from(utf8_environment_hex(chart)))
        );
        assert_eq!(
            env("BBT_RENDERER_VARIANT_HEX"),
            Some(PathBuf::from(utf8_environment_hex(variant)))
        );
        assert_eq!(env("APPDATA"), Some(profile.clone()));
        assert_eq!(env("LOVELY_MOD_DIR"), Some(profile.join("Beatblock/Mods")));
        assert_ne!(env("APPDATA"), Some(renderer_profile));
        assert_eq!(
            std::fs::read(&renderer_state).unwrap(),
            b"ordinary-renderer-settings",
            "preparing Autoplay must not alter ordinary renderer profile state"
        );
        assert_eq!(
            env("BBT_RENDERER_STATE_PATH"),
            Some(manager.state_path(AUTOPLAY_SLOT))
        );
        assert!(
            env("BBT_RENDERER_FRAME_PATH").is_none(),
            "autoplay must not allocate or publish video frames"
        );
        assert!(env("BBT_RENDERER_SCORE_PATH").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn autoplay_state_requires_and_records_the_featured_clock_source() {
        let root =
            std::env::temp_dir().join(format!("bbt-autoplay-state-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        assert!(!manager.has_active_featured_slot());
        manager
            .configure(
                "B",
                RendererRequest {
                    participant_id: Some("featured-player".into()),
                    participant_name: Some("Featured".into()),
                    mode: None,
                    width: None,
                    height: None,
                    fps: None,
                    delay_ms: Some(1_500),
                    featured: Some(true),
                },
            )
            .unwrap();
        assert!(manager.has_active_featured_slot());
        let featured = manager
            .slots()
            .into_iter()
            .find(|slot| slot.featured && slot.active)
            .unwrap();
        assert_eq!(featured.id, "B");
        assert_eq!(featured.delay_ms, 1_500);
        manager.reset_input_map(AUTOPLAY_SLOT).unwrap();
        *manager.autoplay.lock().unwrap() = AutoplayAudioState {
            enabled: true,
            healthy: false,
            featured_slot: Some("B".into()),
            error: None,
            audio_isolation: None,
        };
        manager.begin_run();
        manager.push_render_anchor("featured-player", 4.0, 0.0);
        manager.push_sample_at(
            "featured-player",
            RenderSample {
                session_id: 7,
                sequence: 1,
                run_time_us: 1_000_000,
                beat: 4.0,
                paddle_angle: 90.0,
                tap_mask: 0,
                flags: FLAG_PLAYING,
            },
            1_000_000,
        );
        manager.write_aligned_inputs(2_500_000);
        let maps = manager.input_maps.lock().unwrap();
        let video_beat = f32::from_le_bytes(maps["B"][20..24].try_into().unwrap());
        let autoplay_beat = f32::from_le_bytes(maps[AUTOPLAY_SLOT][20..24].try_into().unwrap());
        assert_eq!(autoplay_beat, video_beat);
        assert_eq!(autoplay_beat, 4.0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn participant_and_room_shutdown_release_delayed_renderer_state() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-cleanup-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager.push_sample(
            "old-session",
            RenderSample {
                session_id: 1,
                sequence: 1,
                run_time_us: 0,
                beat: 1.0,
                paddle_angle: 2.0,
                tap_mask: 0,
                flags: 1,
            },
        );
        manager.push_player_state("old-session", GameplayState::default());
        manager.push_score_state(
            "old-session",
            RenderScoreState {
                sequence: 1,
                run_time_us: 0,
                accuracy: 99.0,
                average_offset: 0.0,
                totals: ScoreTotals::default(),
                results: false,
            },
        );
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("old-session".into()),
                    participant_name: Some("Old player".into()),
                    mode: None,
                    width: None,
                    height: None,
                    fps: None,
                    delay_ms: None,
                    featured: None,
                },
            )
            .unwrap();

        manager.stop_participant("old-session");
        assert!(!manager
            .render_samples
            .lock()
            .unwrap()
            .contains_key("old-session"));
        assert!(!manager
            .player_states
            .lock()
            .unwrap()
            .contains_key("old-session"));
        assert!(!manager
            .render_scores
            .lock()
            .unwrap()
            .contains_key("old-session"));

        manager.push_sample(
            "next-session",
            RenderSample {
                session_id: 2,
                sequence: 1,
                run_time_us: 0,
                beat: 3.0,
                paddle_angle: 4.0,
                tap_mask: 1,
                flags: 1,
            },
        );
        manager.push_player_state("next-session", GameplayState::default());
        manager.stop_all();
        assert!(manager.render_samples.lock().unwrap().is_empty());
        assert!(manager.player_states.lock().unwrap().is_empty());
        assert!(manager.input_maps.lock().unwrap().is_empty());
        assert!(manager.score_maps.lock().unwrap().is_empty());
        assert!(manager.frame_observations.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn aligned_input_uses_the_exact_delayed_sixty_hz_sample() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-sync-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Clean),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: None,
                },
            )
            .unwrap();
        manager.push_render_anchor("player-1", 10.0, 0.0);
        manager.push_sample_at(
            "player-1",
            RenderSample {
                session_id: 0,
                sequence: 1,
                run_time_us: 1_000_000,
                beat: 10.0,
                paddle_angle: 20.0,
                tap_mask: 1,
                flags: FLAG_PLAYING,
            },
            2_000_000,
        );
        manager.push_sample_at(
            "player-1",
            RenderSample {
                session_id: 0,
                sequence: 2,
                run_time_us: 1_016_667,
                beat: 10.25,
                paddle_angle: 21.0,
                tap_mask: 2,
                flags: FLAG_PLAYING,
            },
            2_016_667,
        );

        manager.write_aligned_inputs(2_500_000);
        manager.write_aligned_inputs(2_516_667);

        let sample =
            RenderSample::decode(&std::fs::read(manager.state_path("A")).unwrap()).unwrap();
        assert_eq!(sample.sequence, 2);
        assert_eq!(sample.beat, 10.25);
        assert_eq!(sample.paddle_angle, 21.0);
        assert_eq!(sample.tap_mask, 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn source_scores_and_terminal_results_follow_delayed_timeline_after_motion_stops() {
        let root = std::env::temp_dir().join(format!(
            "bbt-renderer-source-score-{}",
            rand::random::<u64>()
        ));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: None,
                },
            )
            .unwrap();
        manager.push_render_anchor("player-1", 10.0, 0.0);
        for (sequence, source_time, receipt, flags) in [
            (1, 1_000_000, 2_000_000, FLAG_PLAYING),
            (2, 1_016_667, 2_016_667, FLAG_PLAYING),
            (3, 1_033_334, 2_033_334, 0),
        ] {
            manager.push_sample_at(
                "player-1",
                RenderSample {
                    session_id: 0,
                    sequence,
                    run_time_us: source_time,
                    beat: 10.0 + sequence as f32 / 4.0,
                    paddle_angle: 90.0,
                    tap_mask: 0,
                    flags,
                },
                receipt,
            );
        }
        manager.push_score_state(
            "player-1",
            RenderScoreState {
                sequence: 41,
                run_time_us: 1_010_000,
                accuracy: 98.75,
                average_offset: -12.5,
                totals: ScoreTotals {
                    hits: 80,
                    misses: 1,
                    barelies: 1,
                    combo: 20,
                    max_combo: 50,
                    current_max_hits: 82,
                    max_hits: 100,
                    mine_hits: 2,
                },
                results: false,
            },
        );
        manager.push_score_state(
            "player-1",
            RenderScoreState {
                sequence: 42,
                // A reliable live keyframe can arrive while the coalesced
                // motion stream remains held on an older sample. It must not
                // make the HUD run ahead of the visible paddle and blocks.
                run_time_us: 1_040_000,
                accuracy: 98.0,
                average_offset: -11.0,
                totals: ScoreTotals {
                    hits: 90,
                    misses: 1,
                    barelies: 1,
                    combo: 30,
                    max_combo: 60,
                    current_max_hits: 92,
                    max_hits: 100,
                    mine_hits: 2,
                },
                results: false,
            },
        );
        manager.push_score_state(
            "player-1",
            RenderScoreState {
                sequence: 43,
                // Native Results is emitted after gameplay motion has already
                // stopped at 1_033_334 us.
                run_time_us: 1_050_000,
                accuracy: 97.75,
                average_offset: -10.25,
                totals: ScoreTotals {
                    hits: 97,
                    misses: 2,
                    barelies: 1,
                    combo: 0,
                    max_combo: 75,
                    current_max_hits: 100,
                    max_hits: 100,
                    mine_hits: 2,
                },
                results: true,
            },
        );

        manager.write_aligned_inputs(2_500_000);
        assert!(std::fs::read(manager.score_path("A"))
            .unwrap()
            .iter()
            .all(|byte| *byte == 0));

        manager.write_aligned_inputs(2_516_667);
        let live = std::fs::read(manager.score_path("A")).unwrap();
        assert_eq!(u32::from_le_bytes(live[4..8].try_into().unwrap()), 0);
        assert_eq!(f32::from_le_bytes(live[8..12].try_into().unwrap()), 98.75);
        assert_eq!(u32::from_le_bytes(live[20..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(live[36..40].try_into().unwrap()), 82);

        manager.write_aligned_inputs(2_533_334);
        let held_live = std::fs::read(manager.score_path("A")).unwrap();
        assert_eq!(u32::from_le_bytes(held_live[4..8].try_into().unwrap()), 0);

        manager.write_aligned_inputs(2_540_000);
        let stalled_live = std::fs::read(manager.score_path("A")).unwrap();
        assert_eq!(
            u32::from_le_bytes(stalled_live[4..8].try_into().unwrap()),
            0
        );
        assert_eq!(
            f32::from_le_bytes(stalled_live[8..12].try_into().unwrap()),
            98.75,
            "live score must remain aligned to the held motion sample"
        );

        manager.write_aligned_inputs(2_550_000);
        let results = std::fs::read(manager.score_path("A")).unwrap();
        assert_eq!(u32::from_le_bytes(results[4..8].try_into().unwrap()), 1);
        assert_eq!(
            f32::from_le_bytes(results[8..12].try_into().unwrap()),
            97.75
        );
        assert_eq!(
            f32::from_le_bytes(results[12..16].try_into().unwrap()),
            -10.25
        );
        assert_eq!(u32::from_le_bytes(results[40..44].try_into().unwrap()), 100);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn late_previous_run_results_cannot_cross_the_new_first_note_boundary() {
        let root = std::env::temp_dir().join(format!(
            "bbt-renderer-late-previous-score-{}",
            rand::random::<u64>()
        ));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(250),
                    featured: None,
                },
            )
            .unwrap();

        manager.begin_run();
        // The IPC worker drains ordered control before coalesced presentation
        // state, so the old terminal keyframe can arrive after begin_run.
        manager.push_score_state(
            "player-1",
            RenderScoreState {
                sequence: 41,
                run_time_us: 1_050_000,
                accuracy: 96.0,
                average_offset: 8.0,
                totals: ScoreTotals {
                    max_hits: 100,
                    current_max_hits: 100,
                    ..ScoreTotals::default()
                },
                results: true,
            },
        );
        manager.push_render_anchor("player-1", 10.0, 0.0);
        manager.push_sample_at(
            "player-1",
            RenderSample {
                session_id: 2,
                sequence: 1,
                run_time_us: 2_000_000,
                beat: 10.0,
                paddle_angle: 90.0,
                tap_mask: 0,
                flags: FLAG_PLAYING,
            },
            3_000_000,
        );

        manager.write_aligned_inputs(3_250_000);
        assert!(
            std::fs::read(manager.score_path("A"))
                .unwrap()
                .iter()
                .all(|byte| *byte == 0),
            "a late keyframe older than this run's source anchor must stay retired"
        );

        manager.push_score_state(
            "player-1",
            RenderScoreState {
                sequence: 42,
                run_time_us: 2_000_000,
                accuracy: 100.0,
                average_offset: 0.0,
                totals: ScoreTotals::default(),
                results: false,
            },
        );
        manager.write_aligned_inputs(3_266_667);
        let current = std::fs::read(manager.score_path("A")).unwrap();
        assert_eq!(u32::from_le_bytes(current[4..8].try_into().unwrap()), 0);
        assert_eq!(
            f32::from_le_bytes(current[8..12].try_into().unwrap()),
            100.0
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn aligned_input_waits_until_the_configured_delay_has_elapsed() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-preroll-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: None,
                },
            )
            .unwrap();
        manager.push_render_anchor("player-1", -8.0, 0.0);
        manager.push_sample_at(
            "player-1",
            RenderSample {
                session_id: 0,
                sequence: 7,
                run_time_us: 1_000_000,
                beat: -8.0,
                paddle_angle: 135.0,
                tap_mask: 0,
                flags: FLAG_PLAYING,
            },
            1_000_000,
        );

        manager.write_aligned_inputs(1_499_999);
        assert!(
            std::fs::read(manager.state_path("A"))
                .unwrap()
                .iter()
                .all(|byte| *byte == 0),
            "the first frame must not bypass the configured spectator delay"
        );

        manager.write_aligned_inputs(1_500_000);
        let sample =
            RenderSample::decode(&std::fs::read(manager.state_path("A")).unwrap()).unwrap();
        assert_eq!(sample.sequence, 1);
        assert_eq!(sample.paddle_angle, 135.0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn delayed_preroll_warms_native_effects_without_publishing_video() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-warmup-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: None,
                },
            )
            .unwrap();
        manager.push_sample_at(
            "player-1",
            RenderSample {
                session_id: 0,
                sequence: 1,
                run_time_us: 1_000_000,
                beat: -4.0,
                paddle_angle: 225.0,
                tap_mask: 0,
                flags: FLAG_PLAYING,
            },
            2_000_000,
        );

        manager.write_aligned_inputs(2_500_000);
        let warmup =
            RenderSample::decode(&std::fs::read(manager.state_path("A")).unwrap()).unwrap();
        assert_eq!(warmup.beat, -4.0);
        assert_eq!(warmup.paddle_angle, 225.0);
        assert_ne!(warmup.flags & FLAG_PLAYING, 0);
        assert_eq!(warmup.flags & FLAG_CAPTURE_ENABLED, 0);
        assert_eq!(warmup.flags & FLAG_SYNC_RELEASE, 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn begin_run_clears_the_previous_committed_input_contract() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-run-reset-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(250),
                    featured: None,
                },
            )
            .unwrap();
        manager.push_render_anchor("player-1", 0.0, 0.0);
        manager.push_sample_at(
            "player-1",
            RenderSample {
                session_id: 0,
                sequence: 1,
                run_time_us: 1_000_000,
                beat: 0.0,
                paddle_angle: 45.0,
                tap_mask: 0,
                flags: FLAG_PLAYING,
            },
            2_000_000,
        );
        manager.push_score_state(
            "player-1",
            RenderScoreState {
                sequence: 1,
                run_time_us: 1_000_000,
                accuracy: 99.5,
                average_offset: 1.25,
                totals: ScoreTotals::default(),
                results: false,
            },
        );
        manager.write_aligned_inputs(2_250_000);
        assert!(std::fs::read(manager.state_path("A"))
            .unwrap()
            .iter()
            .any(|byte| *byte != 0));
        assert!(std::fs::read(manager.score_path("A"))
            .unwrap()
            .iter()
            .any(|byte| *byte != 0));

        manager.reset_input_map("A").unwrap();
        assert!(std::fs::read(manager.state_path("A"))
            .unwrap()
            .iter()
            .all(|byte| *byte == 0));
        manager.write_aligned_inputs(2_266_667);
        assert!(std::fs::read(manager.state_path("A"))
            .unwrap()
            .iter()
            .any(|byte| *byte != 0));

        manager.begin_run();
        assert!(std::fs::read(manager.state_path("A"))
            .unwrap()
            .iter()
            .all(|byte| *byte == 0));
        assert!(std::fs::read(manager.score_path("A"))
            .unwrap()
            .iter()
            .all(|byte| *byte == 0));
        assert!(manager.input_sequences.lock().unwrap().is_empty());
        assert!(manager.score_sequences.lock().unwrap().is_empty());
        assert!(manager.input_sources.lock().unwrap().is_empty());
        assert!(manager.render_samples.lock().unwrap().is_empty());
        assert!(manager.render_scores.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn relaunched_renderer_cannot_republish_previous_results_before_next_run() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-relaunch-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        let slot = manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(250),
                    featured: Some(true),
                },
            )
            .unwrap();
        manager.begin_run();
        manager.push_render_anchor("player-1", 0.0, 0.0);
        manager.push_sample_at(
            "player-1",
            RenderSample {
                session_id: 1,
                sequence: 1,
                run_time_us: 1_000_000,
                beat: 100.0,
                paddle_angle: 45.0,
                tap_mask: 0,
                flags: FLAG_PLAYING,
            },
            2_000_000,
        );
        manager.push_score_state(
            "player-1",
            RenderScoreState {
                sequence: 1,
                run_time_us: 1_000_000,
                accuracy: 99.5,
                average_offset: 1.25,
                totals: ScoreTotals::default(),
                results: true,
            },
        );
        manager.write_aligned_inputs(2_250_000);
        assert_eq!(
            u32::from_le_bytes(
                std::fs::read(manager.score_path("A")).unwrap()[4..8]
                    .try_into()
                    .unwrap()
            ),
            1
        );

        manager.prepare_slot_launch(&slot).unwrap();
        manager.write_aligned_inputs(2_266_667);
        assert!(
            std::fs::read(manager.state_path("A"))
                .unwrap()
                .iter()
                .all(|byte| *byte == 0),
            "a relaunched child must remain parked on a zero input page"
        );
        assert!(
            std::fs::read(manager.score_path("A"))
                .unwrap()
                .iter()
                .all(|byte| *byte == 0),
            "a relaunched child must not receive the previous results marker"
        );

        manager.begin_run();
        assert!(
            !manager.awaiting_run_start.lock().unwrap().contains("A"),
            "the next run must release the relaunch publication barrier"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn first_note_barrier_removes_cross_source_arrival_jitter() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-cohort-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        for (slot, participant, delay) in [("A", "player-1", 250), ("B", "player-2", 500)] {
            manager
                .configure(
                    slot,
                    RendererRequest {
                        participant_id: Some(participant.into()),
                        participant_name: Some(participant.into()),
                        mode: Some(RendererMode::Full),
                        width: Some(320),
                        height: Some(180),
                        fps: Some(60),
                        delay_ms: Some(delay),
                        featured: None,
                    },
                )
                .unwrap();
            manager.push_render_anchor(participant, 10.0, 0.0);
        }
        for (participant, source_time, receipt) in [
            ("player-1", 1_000_000, 10_000_000),
            ("player-2", 5_000_000, 10_120_000),
        ] {
            manager.push_sample_at(
                participant,
                RenderSample {
                    session_id: 0,
                    sequence: 1,
                    run_time_us: source_time,
                    beat: 10.0,
                    paddle_angle: 90.0,
                    tap_mask: 0,
                    flags: FLAG_PLAYING,
                },
                receipt,
            );
        }

        manager.write_aligned_inputs(10_619_999);
        let warmup =
            RenderSample::decode(&std::fs::read(manager.state_path("A")).unwrap()).unwrap();
        assert_eq!(warmup.beat, 10.0);
        assert_ne!(warmup.flags & FLAG_PLAYING, 0);
        assert_eq!(
            warmup.flags & FLAG_CAPTURE_ENABLED,
            0,
            "cached pre-roll must advance the native game without reaching OBS"
        );
        assert!(
            std::fs::read(manager.state_path("B"))
                .unwrap()
                .iter()
                .all(|byte| *byte == 0),
            "a source whose delayed sample has not arrived must remain held"
        );
        manager.write_aligned_inputs(10_620_000);
        for slot in ["A", "B"] {
            let sample =
                RenderSample::decode(&std::fs::read(manager.state_path(slot)).unwrap()).unwrap();
            assert_eq!(sample.beat, 10.0);
            assert_ne!(sample.flags & FLAG_CAPTURE_ENABLED, 0);
            assert_ne!(sample.flags & FLAG_SYNC_RELEASE, 0);
        }

        for (participant, source_time, receipt) in [
            ("player-1", 1_016_667, 10_140_000),
            ("player-2", 5_016_667, 10_260_000),
        ] {
            manager.push_sample_at(
                participant,
                RenderSample {
                    session_id: 0,
                    sequence: 2,
                    run_time_us: source_time,
                    beat: 10.25,
                    paddle_angle: 91.0,
                    tap_mask: 0,
                    flags: FLAG_PLAYING,
                },
                receipt,
            );
        }
        manager.write_aligned_inputs(10_636_667);
        let a = RenderSample::decode(&std::fs::read(manager.state_path("A")).unwrap()).unwrap();
        let b = RenderSample::decode(&std::fs::read(manager.state_path("B")).unwrap()).unwrap();
        assert_eq!(a.beat, 10.25);
        assert_eq!(a.beat, b.beat);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn reliable_tap_uses_source_judgement_and_raw_edge_is_not_repeated() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-taps-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(320),
                    height: Some(180),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: None,
                },
            )
            .unwrap();
        manager.push_render_anchor("player-1", 10.0, 80.0);
        manager.push_sample_at(
            "player-1",
            RenderSample {
                session_id: 0,
                sequence: 1,
                run_time_us: 1_000_000,
                beat: 10.0,
                paddle_angle: 90.0,
                tap_mask: 1,
                flags: FLAG_PLAYING | FLAG_RAW_TAP_PRESSED,
            },
            2_000_000,
        );
        manager.push_tap("player-1", 101, 10.0, 9.84, true, false);

        manager.write_aligned_inputs(2_500_000);
        let first = std::fs::read(manager.state_path("A")).unwrap();
        assert_ne!(
            u16::from_le_bytes(first[30..32].try_into().unwrap()) & FLAG_TAP_PRESSED,
            0
        );
        assert!((f32::from_le_bytes(first[12..16].try_into().unwrap()) - 9.84).abs() < 0.0001);
        assert_eq!(f32::from_le_bytes(first[16..20].try_into().unwrap()), 80.0);

        manager.write_aligned_inputs(2_516_667);
        let repeated = std::fs::read(manager.state_path("A")).unwrap();
        assert_eq!(
            u16::from_le_bytes(repeated[30..32].try_into().unwrap()) & FLAG_TAP_PRESSED,
            0,
            "neither the reliable event nor its raw fallback may judge twice"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn featured_exports_wait_for_the_same_delay_as_video() {
        let root =
            std::env::temp_dir().join(format!("bbt-renderer-exports-{}", rand::random::<u64>()));
        let manager = RendererManager::new(root.clone()).unwrap();
        manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: None,
                    height: None,
                    fps: None,
                    delay_ms: Some(500),
                    featured: Some(true),
                },
            )
            .unwrap();
        manager.player_states.lock().unwrap().insert(
            "player-1".into(),
            VecDeque::from([GameplayState {
                updated_at_ms: 1_000,
                player_name: "Delayed player".into(),
                ..GameplayState::default()
            }]),
        );

        assert!(manager.aligned_featured_state(1_499).is_none());
        assert_eq!(
            manager.aligned_featured_state(1_500).unwrap().player_name,
            "Delayed player"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn create_frame_ring_succeeds_while_read_only_mapping_is_held() {
        let root = std::env::temp_dir().join(format!(
            "bbt-renderer-mapped-ring-{}",
            rand::random::<u64>()
        ));
        let manager = RendererManager::new(root.clone()).unwrap();
        let initial = manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(1280),
                    height: Some(720),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: Some(true),
                },
            )
            .unwrap();
        let path = manager.frame_path("A");
        let obs_file = File::open(&path).unwrap();
        let obs_map = unsafe { memmap2::Mmap::map(&obs_file).unwrap() };

        {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let mut map = unsafe { MmapMut::map_mut(&file).unwrap() };
            map[32..40].copy_from_slice(&42u64.to_le_bytes());
            for index in 0..FRAME_COUNT {
                let offset = FRAME_SLOT_SEQUENCE_OFFSET + index * size_of::<u64>();
                map[offset..offset + size_of::<u64>()].copy_from_slice(&42u64.to_le_bytes());
            }
            map.flush().unwrap();
        }
        assert_eq!(u64::from_le_bytes(obs_map[32..40].try_into().unwrap()), 42);

        let mut resized = initial.clone();
        resized.width = 640;
        resized.height = 360;
        manager.create_frame_ring(&resized).expect(
            "create_frame_ring must not fail with ERROR_USER_MAPPED_FILE while OBS maps it",
        );
        assert_eq!(u32::from_le_bytes(obs_map[12..16].try_into().unwrap()), 640);
        assert_eq!(u32::from_le_bytes(obs_map[16..20].try_into().unwrap()), 360);
        assert_eq!(u64::from_le_bytes(obs_map[32..40].try_into().unwrap()), 0);
        for index in 0..FRAME_COUNT {
            let offset = FRAME_SLOT_SEQUENCE_OFFSET + index * size_of::<u64>();
            assert_eq!(
                u64::from_le_bytes(
                    obs_map[offset..offset + size_of::<u64>()]
                        .try_into()
                        .unwrap()
                ),
                0
            );
        }

        drop(obs_map);
        drop(obs_file);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn renderer_and_autoplay_commands_encode_utf8_paths_and_set_game_working_directory() {
        let root = std::env::temp_dir()
            .join(format!("bbt-renderer-utf8-{}", rand::random::<u64>()))
            .join("用户-José-太郎");
        std::fs::create_dir_all(&root).unwrap();
        let manager = RendererManager::new(root.clone()).unwrap();
        let slot = manager
            .configure(
                "A",
                RendererRequest {
                    participant_id: Some("player-1".into()),
                    participant_name: Some("Player 1".into()),
                    mode: Some(RendererMode::Full),
                    width: Some(1280),
                    height: Some(720),
                    fps: Some(60),
                    delay_ms: Some(500),
                    featured: Some(true),
                },
            )
            .unwrap();
        let profile = prepare_renderer_profile(&root).unwrap();
        let game_dir = root.join("BeatblockGame");
        let game_exe = game_dir.join("Beatblock.exe");

        let renderer_cmd = manager.renderer_command(&slot, &game_exe, &profile, "chart/", "Hard");
        let env_of = |command: &Command, name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == OsStr::new(name))
                .and_then(|(_, value)| value)
                .map(PathBuf::from)
        };
        assert_eq!(renderer_cmd.get_current_dir(), Some(game_dir.as_path()));
        assert_eq!(
            env_of(&renderer_cmd, "BBT_RENDERER_FRAME_PATH_HEX"),
            Some(PathBuf::from(utf8_path_environment_hex(
                &manager.frame_path("A")
            )))
        );
        assert_eq!(
            env_of(&renderer_cmd, "BBT_RENDERER_STATE_PATH_HEX"),
            Some(PathBuf::from(utf8_path_environment_hex(
                &manager.state_path("A")
            )))
        );
        assert_eq!(
            env_of(&renderer_cmd, "BBT_RENDERER_SCORE_PATH_HEX"),
            Some(PathBuf::from(utf8_path_environment_hex(
                &manager.score_path("A")
            )))
        );
        assert_eq!(
            env_of(&renderer_cmd, "BBT_RENDERER_ERROR_PATH_HEX"),
            Some(PathBuf::from(utf8_path_environment_hex(
                &manager.error_path("A")
            )))
        );

        let bare_renderer_cmd = manager.renderer_command(
            &slot,
            Path::new("Beatblock.exe"),
            &profile,
            "chart/",
            "Hard",
        );
        assert_eq!(bare_renderer_cmd.get_current_dir(), None);

        let autoplay_profile = prepare_autoplay_profile(&root).unwrap();
        let autoplay_cmd = manager.autoplay_command(&game_exe, &autoplay_profile, "chart/", "Hard");
        assert_eq!(autoplay_cmd.get_current_dir(), Some(game_dir.as_path()));
        assert_eq!(
            env_of(&autoplay_cmd, "BBT_RENDERER_STATE_PATH_HEX"),
            Some(PathBuf::from(utf8_path_environment_hex(
                &manager.state_path(AUTOPLAY_SLOT)
            )))
        );
        assert_eq!(
            env_of(&autoplay_cmd, "BBT_RENDERER_ERROR_PATH_HEX"),
            Some(PathBuf::from(utf8_path_environment_hex(
                &manager.error_path(AUTOPLAY_SLOT)
            )))
        );
        assert!(env_of(&autoplay_cmd, "BBT_RENDERER_FRAME_PATH_HEX").is_none());
        assert!(env_of(&autoplay_cmd, "BBT_RENDERER_SCORE_PATH_HEX").is_none());

        let bare_autoplay_cmd = manager.autoplay_command(
            Path::new("Beatblock.exe"),
            &autoplay_profile,
            "chart/",
            "Hard",
        );
        assert_eq!(bare_autoplay_cmd.get_current_dir(), None);

        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }
}
