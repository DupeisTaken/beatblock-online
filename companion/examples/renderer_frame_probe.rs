//! Physical renderer probe for the isolated `.test` Beatblock build.
//!
//! Run explicitly with `BBT_PROBE_GAME` pointing at Beatblock.exe. The probe
//! launches one hidden renderer, drives a playing sample, and validates the
//! committed RGBA frame instead of treating a rising sequence as useful video.

use anyhow::{bail, Context, Result};
use beatblock_online_companion::{
    model::{RenderSample, RendererMode, RendererRequest, ScoreTotals},
    renderer::{prepare_renderer_profile, RenderScoreState, RendererManager},
    room::unix_ms,
};
use std::{
    collections::HashSet,
    env,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    mem::size_of,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const HEADER_SIZE: usize = 80;
const FRAME_VERSION: u32 = 4;
const FRAME_SLOT_SEQUENCE_OFFSET: usize = 56;
const MAX_FRAME_COUNT: u32 = 3;
type CommittedFrame = (u64, u32, u32, Vec<u8>);

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let value = bytes
        .get(offset..offset + 4)
        .context("renderer frame header is truncated")?;
    Ok(u32::from_le_bytes(value.try_into()?))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64> {
    let value = bytes
        .get(offset..offset + 8)
        .context("renderer frame header is truncated")?;
    Ok(u64::from_le_bytes(value.try_into()?))
}

fn frame_slot_sequence_offset(sequence: u64, frame_count: u32) -> Result<usize> {
    if sequence == 0 || !(1..=MAX_FRAME_COUNT).contains(&frame_count) {
        bail!("renderer frame does not identify a committed slot");
    }
    Ok(FRAME_SLOT_SEQUENCE_OFFSET
        + usize::try_from(sequence % u64::from(frame_count))? * size_of::<u64>())
}

fn header_has_committed_frame(header: &[u8], frame_count: u32, sequence: u64) -> Result<bool> {
    Ok(read_u64(header, 32)? == sequence
        && read_u64(header, frame_slot_sequence_offset(sequence, frame_count)?)? == sequence)
}

fn read_committed_frame(path: &Path) -> Result<Option<CommittedFrame>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let file_len = file.metadata()?.len();
    if file_len < HEADER_SIZE as u64 {
        return Ok(None);
    }
    let mut header = [0u8; HEADER_SIZE];
    file.read_exact(&mut header)?;
    if &header[..8] != b"BBTFRAME"
        || read_u32(&header, 8)? != FRAME_VERSION
        || read_u32(&header, 28)? != 1
    {
        bail!("renderer frame has an unsupported header");
    }
    let width = read_u32(&header, 12)?;
    let height = read_u32(&header, 16)?;
    let stride = read_u32(&header, 20)?;
    let frame_count = read_u32(&header, 24)?;
    let sequence = read_u64(&header, 32)?;
    let frame_size = read_u64(&header, 40)?;
    if sequence < 3 {
        return Ok(None);
    }
    if width == 0
        || width > 1920
        || height == 0
        || height > 1080
        || stride != width * 4
        || !(1..=3).contains(&frame_count)
        || frame_size != u64::from(stride) * u64::from(height)
    {
        bail!("renderer frame metadata is invalid");
    }
    let slot_sequence_offset = frame_slot_sequence_offset(sequence, frame_count)?;
    if !header_has_committed_frame(&header, frame_count, sequence)? {
        return Ok(None);
    }
    let offset = (HEADER_SIZE as u64)
        .checked_add(
            (sequence % u64::from(frame_count))
                .checked_mul(frame_size)
                .context("renderer frame offset overflowed")?,
        )
        .context("renderer frame offset overflowed")?;
    let end = offset
        .checked_add(frame_size)
        .context("renderer frame extent overflowed")?;
    if end > file_len {
        bail!("renderer frame pixels are truncated");
    }

    let mut pixels = vec![0u8; usize::try_from(frame_size)?];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut pixels)?;
    // Mirror the OBS reader's v4 commit check. The per-slot marker detects an
    // N+3 overwrite of the same modulo slot even while the global sequence is
    // still N; both generations must remain stable around the pixel copy.
    file.seek(SeekFrom::Start(slot_sequence_offset as u64))?;
    let mut slot_confirmation = [0u8; 8];
    file.read_exact(&mut slot_confirmation)?;
    file.seek(SeekFrom::Start(32))?;
    let mut confirmation = [0u8; 8];
    file.read_exact(&mut confirmation)?;
    if u64::from_le_bytes(slot_confirmation) != sequence
        || u64::from_le_bytes(confirmation) != sequence
    {
        return Ok(None);
    }
    Ok(Some((sequence, width, height, pixels)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_commit_rejects_in_progress_and_modulo_reuse_generations() {
        let mut header = [0u8; HEADER_SIZE];
        let frame_count = 3;
        let sequence = 1;
        let offset = frame_slot_sequence_offset(sequence, frame_count).unwrap();

        header[32..40].copy_from_slice(&sequence.to_le_bytes());
        header[offset..offset + 8].copy_from_slice(&sequence.to_le_bytes());
        assert!(header_has_committed_frame(&header, frame_count, sequence).unwrap());

        header[offset..offset + 8].copy_from_slice(&0u64.to_le_bytes());
        assert!(!header_has_committed_frame(&header, frame_count, sequence).unwrap());

        let reused = sequence + u64::from(frame_count);
        header[offset..offset + 8].copy_from_slice(&reused.to_le_bytes());
        assert!(!header_has_committed_frame(&header, frame_count, sequence).unwrap());
        assert!(!header_has_committed_frame(&header, frame_count, reused).unwrap());
        header[32..40].copy_from_slice(&reused.to_le_bytes());
        assert!(header_has_committed_frame(&header, frame_count, reused).unwrap());
    }
}

fn push_playing_sample(
    manager: &RendererManager,
    started: &Instant,
    start_beat: f32,
    beats_per_second: f32,
) -> f32 {
    let now_us = unix_ms() * 1_000;
    // Advance from the selected chart's authored pre-roll instead of jumping
    // directly to the capture beat, which would collapse timed VFX events.
    let beat = start_beat + started.elapsed().as_secs_f32() * beats_per_second;
    manager.push_sample(
        "physical-probe",
        RenderSample {
            session_id: 1,
            sequence: started.elapsed().as_millis() as u32 + 1,
            run_time_us: now_us,
            beat,
            paddle_angle: 45.0,
            tap_mask: 0,
            flags: 1,
        },
    );
    manager.write_aligned_inputs(now_us);
    beat
}

fn push_results_if_due(
    manager: &RendererManager,
    beat: f32,
    results_at_beat: Option<f32>,
    results_sent: &mut bool,
) {
    if *results_sent || !results_at_beat.is_some_and(|target| beat >= target) {
        return;
    }
    let now_us = unix_ms() * 1_000;
    // Synthetic but internally consistent totals make the native Results
    // layout visually auditable without pretending that the probe judged a
    // real player's score. Publication still uses the production delay path.
    manager.push_score_state(
        "physical-probe",
        RenderScoreState {
            sequence: 1,
            run_time_us: now_us,
            accuracy: 97.75,
            average_offset: -1.5,
            totals: ScoreTotals {
                hits: 512,
                misses: 8,
                barelies: 3,
                combo: 40,
                max_combo: 180,
                current_max_hits: 523,
                max_hits: 523,
                mine_hits: 2,
            },
            results: true,
        },
    );
    manager.write_aligned_inputs(now_us);
    *results_sent = true;
}

fn write_bmp(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<()> {
    let pixel_bytes = usize::try_from(u64::from(width) * u64::from(height) * 4)?;
    if rgba.len() != pixel_bytes {
        bail!("renderer snapshot length does not match its dimensions");
    }
    let file_size = 54usize
        .checked_add(pixel_bytes)
        .context("renderer BMP size overflowed")?;
    let mut header = [0u8; 54];
    header[0..2].copy_from_slice(b"BM");
    header[2..6].copy_from_slice(&u32::try_from(file_size)?.to_le_bytes());
    header[10..14].copy_from_slice(&54u32.to_le_bytes());
    header[14..18].copy_from_slice(&40u32.to_le_bytes());
    header[18..22].copy_from_slice(&width.to_le_bytes());
    header[22..26].copy_from_slice(&height.to_le_bytes());
    header[26..28].copy_from_slice(&1u16.to_le_bytes());
    header[28..30].copy_from_slice(&32u16.to_le_bytes());
    header[34..38].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());

    let mut file = File::create(path)?;
    file.write_all(&header)?;
    // Windows BMP rows are bottom-up and use BGRA byte order.
    for row in (0..height as usize).rev() {
        for pixel in rgba[row * width as usize * 4..(row + 1) * width as usize * 4]
            .as_chunks::<4>()
            .0
        {
            file.write_all(&[pixel[2], pixel[1], pixel[0], pixel[3]])?;
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let game = env::var_os("BBT_PROBE_GAME")
        .map(PathBuf::from)
        .context("set BBT_PROBE_GAME to the isolated Beatblock.exe")?;
    let mode = match env::var("BBT_PROBE_MODE")
        .unwrap_or_else(|_| "clean".into())
        .to_ascii_lowercase()
        .as_str()
    {
        "clean" => RendererMode::Clean,
        "full" => RendererMode::Full,
        other => bail!("unsupported BBT_PROBE_MODE {other:?}"),
    };
    let root = env::var_os("BBT_PROBE_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("beatblock-online-renderer-probe"));
    let capture_beat = env::var("BBT_PROBE_CAPTURE_BEAT")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| value.is_finite() && (-64.0..=4_096.0).contains(value))
        .unwrap_or(1.0);
    let start_beat = env::var("BBT_PROBE_START_BEAT")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(-8.0);
    let beats_per_second = env::var("BBT_PROBE_BEATS_PER_SECOND")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| value.is_finite() && *value > 0.0 && *value <= 32.0)
        .unwrap_or(2.5);
    // Keep the default tutorial smoke test terse, while allowing a reported
    // chart/variant to exercise its real authored VFX timeline unchanged.
    let chart =
        env::var("BBT_PROBE_CHART").unwrap_or_else(|_| "levels/Finished levels/tutorial/".into());
    let variant = env::var("BBT_PROBE_VARIANT").unwrap_or_else(|_| "easy".into());
    let first_note_beat = env::var("BBT_PROBE_FIRST_NOTE_BEAT")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);
    let timeout_seconds = env::var("BBT_PROBE_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| (5..=300).contains(value))
        .unwrap_or(30);
    let prestart_hold_seconds = env::var("BBT_PROBE_PRESTART_HOLD_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value <= 60)
        .unwrap_or(0);
    let results_at_beat = env::var("BBT_PROBE_RESULTS_AT_BEAT")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|value| value.is_finite());
    std::fs::create_dir_all(&root)?;

    let manager = RendererManager::new(root.clone())?;
    manager.configure(
        "A",
        RendererRequest {
            participant_id: Some("physical-probe".into()),
            participant_name: Some("Physical probe".into()),
            mode: Some(mode),
            width: Some(1280),
            height: Some(720),
            fps: Some(30),
            delay_ms: Some(250),
            featured: Some(true),
        },
    )?;
    let profile = prepare_renderer_profile(&root)?;
    manager.launch_slot("A", &game, &profile, &chart, &variant)?;
    // Production launches renderers while a chart is being prepared, then
    // releases their zeroed input pages when the race starts. Mirror that
    // lifecycle here; otherwise the physical probe remains parked at pre-roll
    // beat -8 and a black OBS frame can be mistaken for a renderer failure.
    manager.begin_run();
    // Production publishes this after parsing Event.hitCount. Supplying the
    // chart's real value exercises the same first-note release barrier.
    manager.push_render_anchor("physical-probe", first_note_beat, 0.0);
    // Reproduce a participant waiting in the room after the hidden chart has
    // loaded. The parked process must not advance Player canvases, eases, or
    // procedural VFX before the first delayed source sample arrives.
    if prestart_hold_seconds > 0 {
        thread::sleep(Duration::from_secs(prestart_hold_seconds));
    }

    let started = Instant::now();
    let mut results_sent = false;
    let frame = loop {
        let beat = push_playing_sample(&manager, &started, start_beat, beats_per_second);
        push_results_if_due(&manager, beat, results_at_beat, &mut results_sent);
        if beat >= capture_beat {
            if let Some(frame) = read_committed_frame(&manager.frame_path("A"))? {
                break frame;
            }
        }
        if let Ok(error) = std::fs::read_to_string(manager.error_path("A")) {
            bail!("renderer reported: {error}");
        }
        if started.elapsed() > Duration::from_secs(timeout_seconds) {
            bail!("renderer did not publish three frames within {timeout_seconds} seconds");
        }
        thread::sleep(Duration::from_millis(50));
    };

    let (sequence, width, height, pixels) = frame;
    let mut non_black = 0usize;
    let mut opaque = 0usize;
    let mut colors = HashSet::new();
    let mut luma_sum = 0f64;
    let mut luma_sq_sum = 0f64;
    let mut tile_min = [255f64; 32];
    let mut tile_max = [0f64; 32];
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let luma = 0.2126 * pixel[0] as f64 + 0.7152 * pixel[1] as f64 + 0.0722 * pixel[2] as f64;
        luma_sum += luma;
        luma_sq_sum += luma * luma;
        non_black += usize::from(pixel[0] > 8 || pixel[1] > 8 || pixel[2] > 8);
        opaque += usize::from(pixel[3] >= 250);
        colors.insert(
            ((pixel[0] as u16 >> 4) << 8) | ((pixel[1] as u16 >> 4) << 4) | (pixel[2] as u16 >> 4),
        );
        let x = index % width as usize;
        let y = index / width as usize;
        let tile = (y * 4 / height as usize) * 8 + x * 8 / width as usize;
        tile_min[tile] = tile_min[tile].min(luma);
        tile_max[tile] = tile_max[tile].max(luma);
    }
    let count = (width as usize * height as usize) as f64;
    let mean = luma_sum / count;
    let stddev = (luma_sq_sum / count - mean * mean).max(0.0).sqrt();
    let non_black_ratio = non_black as f64 / count;
    let opaque_ratio = opaque as f64 / count;
    let active_tiles = tile_min
        .iter()
        .zip(tile_max)
        .filter(|(minimum, maximum)| *maximum - **minimum >= 20.0)
        .count();
    let image_path = root.join(format!("renderer-probe-{mode:?}.bmp").to_ascii_lowercase());
    write_bmp(&image_path, width, height, &pixels)?;

    println!(
        "sequence={sequence} mode={mode:?} size={width}x{height} non_black={non_black_ratio:.4} \
         opaque={opaque_ratio:.4} luma_mean={mean:.2} luma_stddev={stddev:.2} coarse_colors={} \
         active_tiles={active_tiles} image={}",
        colors.len(),
        image_path.display()
    );
    if opaque_ratio < 0.99 {
        bail!("renderer output is not opaque enough for OBS");
    }
    if non_black_ratio < 0.03 || stddev < 8.0 || colors.len() < 2 || active_tiles < 8 {
        bail!("renderer output lacks meaningful visual content");
    }
    let hold_seconds = env::var("BBT_PROBE_HOLD_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_default();
    let hold_started = Instant::now();
    while hold_started.elapsed() < Duration::from_secs(hold_seconds) {
        let beat = push_playing_sample(&manager, &started, start_beat, beats_per_second);
        push_results_if_due(&manager, beat, results_at_beat, &mut results_sent);
        thread::sleep(Duration::from_millis(16));
    }
    manager.stop_all();
    Ok(())
}
