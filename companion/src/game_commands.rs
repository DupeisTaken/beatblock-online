use crate::{
    app_state::{active_chart_identity, AppState, ChartLocation, HostRoomOptions},
    chart_hash::canonical_chart_hash_cached,
    model::{
        ChartLock, ChartTransferMode, Envelope, ParticipantRole, RendererRequest, RoomModifiers,
    },
    room::official_chart_hash,
};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{path::PathBuf, time::Duration};

pub async fn handle(state: &AppState, message: &Envelope) -> Result<bool> {
    if !is_control_command(&message.kind) {
        return Ok(false);
    }
    let result = execute(state, message).await;
    match result {
        Ok(()) => {
            publish(
                state,
                "control.ack",
                json!({"requestId":message.request_id,"command":message.kind}),
            )
            .await
        }
        Err(error) => {
            let (code, stage, retryable) = classify_error(&error.to_string());
            publish(
                state,
                "control.error",
                json!({
                    "requestId":message.request_id,
                    "command":message.kind,
                    "code":code,
                    "stage":stage,
                    "retryable":retryable,
                    "message":error.to_string()
                }),
            )
            .await
        }
    }
    Ok(true)
}

async fn execute(state: &AppState, message: &Envelope) -> Result<()> {
    let result = match message.kind.as_str() {
        "room.host_request" | "lobby.create_request" => {
            progress(state, message, "validating", "Checking room settings").await;
            let name = message
                .payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Beatblock room")
                .to_owned();
            let password = required(&message.payload, "password")?.to_owned();
            let port = parse_host_port(message.payload.get("port"))?;
            let admission = message
                .payload
                .get("hostApproval")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let host_participating = message
                .payload
                .get("hostParticipating")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let validity_checks_enabled = message
                .payload
                .get("validityChecksEnabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let allow_chart_transfers = message
                .payload
                .get("allowChartTransfers")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let auto_request_chart_transfers = message
                .payload
                .get("autoRequestChartTransfers")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let require_same_game_build = message
                .payload
                .get("requireSameGameBuild")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let modifiers = message
                .payload
                .get("modifiers")
                .cloned()
                .map(serde_json::from_value::<RoomModifiers>)
                .transpose()
                .context("room.host_request contains invalid modifiers")?
                .unwrap_or_default();
            modifiers.validate()?;
            if auto_request_chart_transfers && !allow_chart_transfers {
                anyhow::bail!("automatic chart requests require chart transfers to be enabled");
            }
            if let Some(display_name) = message.payload.get("displayName").and_then(Value::as_str) {
                state
                    .save_host_profile(display_name.to_owned(), port)
                    .await?;
            }
            progress(
                state,
                message,
                "starting",
                "Binding UDP and preparing the room",
            )
            .await;
            let hosted = match tokio::time::timeout(
                Duration::from_secs(12),
                state.host_room(HostRoomOptions {
                    room_name: name,
                    password,
                    port,
                    admission_mode: if admission {
                        crate::model::AdmissionMode::HostApproval
                    } else {
                        crate::model::AdmissionMode::PasswordOnly
                    },
                    host_participating,
                    validity_checks_enabled,
                    require_same_game_build,
                    modifiers,
                }),
            )
            .await
            {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(error)) => Err(error),
                Err(_) => {
                    state
                        .cleanup_failed_connection("Room setup timed out")
                        .await;
                    anyhow::bail!("room setup timed out while binding or mapping the host port");
                }
            };
            if hosted.is_ok() {
                let finish = async {
                    let mut room = state.room.write().await;
                    room.snapshot.allow_chart_transfers = allow_chart_transfers;
                    room.set_auto_request_chart_transfers(auto_request_chart_transfers)?;
                    drop(room);
                    state.publish_room().await
                }
                .await;
                if let Err(error) = finish {
                    state.cleanup_failed_connection("Room setup failed").await;
                    return Err(error);
                }
            }
            hosted
        }
        "room.join_request" | "lobby.join_request" => {
            let address = required(&message.payload, "address")?;
            progress(state, message, "resolving", "Resolving the host address").await;
            let address = tokio::time::timeout(Duration::from_secs(5), resolve_address(address))
                .await
                .context("host address resolution timed out")??;
            let password = required(&message.payload, "password")?;
            let display_name = message
                .payload
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or(&state.config.read().await.display_name)
                .to_owned();
            let role = if message
                .payload
                .get("spectator")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                ParticipantRole::Spectator
            } else {
                ParticipantRole::Player
            };
            state
                .save_profile(display_name.clone(), Some(address), role)
                .await?;
            progress(
                state,
                message,
                "connecting",
                "Connecting and authenticating",
            )
            .await;
            match tokio::time::timeout(
                Duration::from_secs(12),
                state.join_room(address, password, &display_name, role),
            )
            .await
            {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(error)) => Err(error),
                Err(_) => {
                    state
                        .cleanup_failed_connection("Room connection timed out")
                        .await;
                    anyhow::bail!("room connection timed out");
                }
            }
        }
        "room.ready_request" | "lobby.ready_request" => {
            let ready = message
                .payload
                .get("ready")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state.set_local_ready(ready).await
        }
        "room.start_request" | "lobby.start_request" => {
            let force = message
                .payload
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state.start_room(force).await.map(|_| ())
        }
        "room.close_request" | "lobby.close_request" => state.close_room().await,
        "room.leave_request" | "lobby.leave_request" => state.leave_room().await,
        "room.chart_select_request"
        | "room.chart_verify_request"
        | "lobby.chart_select_request"
        | "lobby.chart_verify_request" => chart(state, message).await,
        "room.official_chart_select" | "room.official_chart_verify" => {
            official_chart(state, message).await
        }
        "room.admission_set" => {
            let id = required(&message.payload, "sessionId")?;
            let admit = message
                .payload
                .get("admit")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let role = parse_role(message.payload.get("role"))?;
            state.admit(id, admit, role).await
        }
        "room.role_set" => {
            let id = required(&message.payload, "sessionId")?;
            let role = parse_role(message.payload.get("role"))?;
            state.set_participant_role(id, role).await
        }
        "room.host_play_set" => {
            let participating = message
                .payload
                .get("participating")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            state.set_host_participating(participating).await
        }
        "room.validity_checks_set" => {
            let enabled = message
                .payload
                .get("enabled")
                .and_then(Value::as_bool)
                .context("room.validity_checks_set requires a boolean enabled field")?;
            state.set_validity_checks(enabled).await
        }
        "room.game_build_policy_set" => {
            let required = message
                .payload
                .get("required")
                .and_then(Value::as_bool)
                .context("room.game_build_policy_set requires a boolean required field")?;
            state.set_same_game_build_required(required).await
        }
        "room.modifiers_set" => {
            let modifiers = message
                .payload
                .get("modifiers")
                .cloned()
                .context("room.modifiers_set requires a modifiers object")?;
            let modifiers: RoomModifiers =
                serde_json::from_value(modifiers).context("room.modifiers_set is invalid")?;
            modifiers.validate()?;
            state.set_room_modifiers(modifiers).await
        }
        "room.chart_transfer_policy_set" => {
            let enabled = message
                .payload
                .get("autoRequest")
                .and_then(Value::as_bool)
                .context("room.chart_transfer_policy_set requires a boolean autoRequest field")?;
            state.set_auto_request_chart_transfers(enabled).await
        }
        "room.commentator_set" => {
            let id = required(&message.payload, "sessionId")?;
            let enabled = message
                .payload
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state.set_commentator_access(id, enabled).await
        }
        "room.kick" => {
            let id = required(&message.payload, "sessionId")?;
            state.kick(id).await
        }
        "setlist.remove" => {
            state
                .remove_setlist(required_index(&message.payload, "index")?)
                .await
        }
        "setlist.move" => {
            state.require_host_control()?;
            let from = required_index(&message.payload, "from")?;
            let to = required_index(&message.payload, "to")?;
            state.room.write().await.move_setlist(from, to)?;
            state.publish_room().await
        }
        "setlist.advance" => state.advance_setlist().await,
        "renderer.configure" => {
            let slot = required(&message.payload, "slot")?;
            let request: RendererRequest = serde_json::from_value(message.payload.clone())?;
            state.configure_renderer(slot, request).await?;
            publish_snapshots(state).await
        }
        "renderer.stop" => {
            let slot = required(&message.payload, "slot")?;
            state.stop_renderer_slot(slot).await?;
            publish_snapshots(state).await
        }
        "broadcast.mirror_set" => {
            let enabled = message
                .payload
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state.set_local_broadcast_mirror(enabled).await?;
            publish_snapshots(state).await
        }
        "broadcast.autoplay_audio_set" => {
            let enabled = message
                .payload
                .get("enabled")
                .and_then(Value::as_bool)
                .context("broadcast.autoplay_audio_set requires a boolean enabled field")?;
            state.set_autoplay_audio(enabled).await
        }
        "history.list" => publish_snapshots(state).await,
        "history.delete" => {
            let room_id = required(&message.payload, "roomId")?.to_owned();
            let storage = state.storage.clone();
            tokio::task::spawn_blocking(move || storage.delete_history(&room_id))
                .await
                .context("history delete worker stopped")??;
            publish_snapshots(state).await
        }
        "history.prune" => {
            let days = message
                .payload
                .get("days")
                .and_then(Value::as_u64)
                .unwrap_or(30)
                .clamp(1, 365);
            let cutoff = crate::room::unix_ms().saturating_sub(days * 86_400_000);
            let storage = state.storage.clone();
            tokio::task::spawn_blocking(move || storage.prune_raw_events(cutoff))
                .await
                .context("history prune worker stopped")??;
            let journals = state.journals.clone();
            tokio::task::spawn_blocking(move || journals.prune_days(days))
                .await
                .context("journal prune worker stopped")?;
            publish_snapshots(state).await
        }
        "settings.update" => update_settings(state, &message.payload).await,
        "chart.cache_clear" => {
            let active_hash = state
                .room
                .read()
                .await
                .snapshot
                .chart
                .as_ref()
                .map(|chart| chart.hash.clone());
            let cache_dir = state.data_dir.join("chart-cache");
            tokio::task::spawn_blocking(move || {
                crate::transfer::clear_cache(&cache_dir, active_hash.as_deref())
            })
            .await
            .context("chart cache cleanup worker stopped")??;
            publish_snapshots(state).await
        }
        "chart.transfer_request" => {
            state
                .request_chart_transfer(required(&message.payload, "chartHash")?)
                .await
        }
        "chart.transfer_decision" => {
            state
                .decide_chart_transfer(
                    required(&message.payload, "requestId")?,
                    message
                        .payload
                        .get("accept")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    message
                        .payload
                        .get("trustRoom")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    message
                        .payload
                        .get("executableContentConfirmed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
                .await
        }
        "runtime.snapshot_request" | "diagnostics.get" => publish_snapshots(state).await,
        "api.token_rotate" => {
            let token = crate::credentials::rotate_local_token(&state.data_dir)?;
            *state.local_token.write().expect("token lock poisoned") = token;
            publish_snapshots(state).await
        }
        "paths.open_exports" => open::that(state.data_dir.join("exports")).map_err(Into::into),
        "paths.open_logs" => open::that(state.data_dir.join("logs")).map_err(Into::into),
        "runtime.session_end" => {
            if state.is_host.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = state.close_room().await;
            } else {
                state.network.shutdown().await;
            }
            state
                .shutdown_requested
                .store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
        "runtime.restart_request" => {
            state
                .shutdown_requested
                .store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
        // Keep the dispatcher fail-closed if the command inventory and
        // executor ever drift. Panicking here would strand the IPC control
        // guard in its busy state and make every later room action fail.
        _ => anyhow::bail!("unsupported control command {}", message.kind),
    };
    result
}

pub(crate) fn is_control_command(kind: &str) -> bool {
    matches!(
        kind,
        "room.host_request"
            | "lobby.create_request"
            | "room.join_request"
            | "lobby.join_request"
            | "room.ready_request"
            | "lobby.ready_request"
            | "room.start_request"
            | "lobby.start_request"
            | "room.close_request"
            | "lobby.close_request"
            | "room.leave_request"
            | "lobby.leave_request"
            | "room.chart_select_request"
            | "room.chart_verify_request"
            | "lobby.chart_select_request"
            | "lobby.chart_verify_request"
            | "room.official_chart_select"
            | "room.official_chart_verify"
            | "room.admission_set"
            | "room.role_set"
            | "room.host_play_set"
            | "room.validity_checks_set"
            | "room.game_build_policy_set"
            | "room.modifiers_set"
            | "room.chart_transfer_policy_set"
            | "room.commentator_set"
            | "room.kick"
            | "setlist.remove"
            | "setlist.move"
            | "setlist.advance"
            | "renderer.configure"
            | "renderer.stop"
            | "broadcast.mirror_set"
            | "broadcast.autoplay_audio_set"
            | "history.list"
            | "history.delete"
            | "history.prune"
            | "settings.update"
            | "chart.cache_clear"
            | "chart.transfer_request"
            | "chart.transfer_decision"
            | "runtime.snapshot_request"
            | "diagnostics.get"
            | "api.token_rotate"
            | "paths.open_exports"
            | "paths.open_logs"
            | "runtime.session_end"
            | "runtime.restart_request"
    )
}

async fn progress(state: &AppState, message: &Envelope, stage: &str, detail: &str) {
    publish(
        state,
        "control.progress",
        json!({
            "requestId":message.request_id,
            "command":message.kind,
            "stage":stage,
            "message":detail,
        }),
    )
    .await;
}

fn classify_error(message: &str) -> (&'static str, &'static str, bool) {
    let normalized = message.to_ascii_lowercase();
    if normalized.contains("resolve") {
        ("network.resolve_failed", "resolving", true)
    } else if normalized.contains("timed out") {
        ("network.timeout", "connecting", true)
    } else if normalized.contains("password") || normalized.contains("authentication") {
        ("auth.rejected", "authenticating", true)
    } else if normalized.contains("address") || normalized.contains("bind") {
        ("network.bind_failed", "binding", true)
    } else if normalized.contains("protocol") {
        ("protocol.incompatible", "negotiating", false)
    } else {
        ("runtime.command_failed", "runtime", true)
    }
}

fn parse_role(value: Option<&Value>) -> Result<ParticipantRole> {
    match value.and_then(Value::as_str).unwrap_or("player") {
        "player" => Ok(ParticipantRole::Player),
        "spectator" => Ok(ParticipantRole::Spectator),
        "host" => Ok(ParticipantRole::Host),
        other => anyhow::bail!("unsupported participant role {other}"),
    }
}

fn required_index(payload: &Value, field: &str) -> Result<usize> {
    payload
        .get(field)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .with_context(|| format!("{field} is required"))
}

async fn update_settings(state: &AppState, payload: &Value) -> Result<()> {
    let mut config = state.config.write().await;
    let mut next = config.clone();
    if let Some(name) = payload.get("displayName").and_then(Value::as_str) {
        next.display_name = name.trim().to_owned();
    }
    if let Some(port) = payload.get("hostPort").and_then(Value::as_u64) {
        next.host_port = u16::try_from(port)?;
    }
    if let Some(delay) = payload.get("spectatorDelayMs").and_then(Value::as_u64) {
        next.spectator_delay_ms = u32::try_from(delay)?.clamp(250, 1500);
    }
    if let Some(enabled) = payload.get("hudEnabled").and_then(Value::as_bool) {
        next.hud_enabled = enabled;
    }
    if let Some(enabled) = payload.get("rendererDesktopMute").and_then(Value::as_bool) {
        next.renderer_desktop_mute = enabled;
    }
    crate::app_state::write_config_atomically(&state.data_dir, &next)?;
    if next.renderer_desktop_mute != config.renderer_desktop_mute {
        state
            .renderer
            .set_desktop_mute_enabled(next.renderer_desktop_mute);
    }
    *config = next;
    drop(config);
    publish_snapshots(state).await
}

async fn publish_snapshots(state: &AppState) -> Result<()> {
    state.publish_runtime_snapshot().await
}

async fn official_chart(state: &AppState, message: &Envelope) -> Result<()> {
    let chart_id = required(&message.payload, "chartId")?;
    let variant = message
        .payload
        .get("variant")
        .and_then(Value::as_str)
        .unwrap_or("Default");
    let require_same_game_build = state.room.read().await.snapshot.require_same_game_build;
    let client = state.client.read().await;
    let game_build = client
        .get("gameBuildId")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let hash = official_chart_hash(require_same_game_build, game_build, chart_id, variant);
    drop(client);
    let selecting = message.kind.ends_with("select");
    let expected_max_hits = message
        .payload
        .get("expectedMaxHits")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    let append = message
        .payload
        .get("appendToSetlist")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let previous_active = active_chart_identity(&state.room.read().await.snapshot);
    if selecting {
        state
            .lock_chart_with_location(
                ChartLock {
                    hash: hash.clone(),
                    package_name: chart_id.to_owned(),
                    song_name: message
                        .payload
                        .get("songName")
                        .and_then(Value::as_str)
                        .unwrap_or(chart_id)
                        .to_owned(),
                    variant: variant.to_owned(),
                    expected_max_hits,
                    official: true,
                    transfer_mode: ChartTransferMode::VerifyOnly,
                },
                append,
                Some(ChartLocation {
                    package_path: None,
                    level_path: Some(chart_id.to_owned()),
                }),
            )
            .await?;
    }
    let current_active = active_chart_identity(&state.room.read().await.snapshot);
    // Appending a later setlist entry must not replace or invalidate the
    // host's currently selected chart. Only skip verification when the active
    // chart and setlist entry did not change (for example, adding a first
    // setlist entry after a one-off chart replaces the active lock and resets
    // verification, so it MUST still verify the host).
    if selecting && append && previous_active.1.is_some() && current_active == previous_active {
        return Ok(());
    }
    let expected = state.room.read().await.snapshot.chart.clone();
    let reason = chart_mismatch_reason(
        expected.as_ref(),
        &hash,
        variant,
        expected_max_hits,
        "Freeplay",
    );
    let verified = reason.is_none();
    if verified {
        *state.selected_chart_path.write().await = Some(chart_id.to_owned());
        *state.selected_chart_package_path.write().await = None;
        state
            .chart_paths
            .write()
            .await
            .insert(hash.clone(), chart_id.to_owned());
        state.apply_broadcast_plan_locally().await;
    }
    state.set_local_verified(verified, reason.clone()).await?;
    publish(state, "chart.verification", json!({"verified":verified,"hash":hash,"official":true,"chartId":chart_id,"variant":variant,"reason":reason})).await;
    Ok(())
}

async fn chart(state: &AppState, message: &Envelope) -> Result<()> {
    let path = required(&message.payload, "path")?;
    let package_path = PathBuf::from(path);
    let hash_path = package_path.clone();
    let hash_index = state.chart_hash_index_dir();
    let result =
        tokio::task::spawn_blocking(move || canonical_chart_hash_cached(&hash_path, hash_index))
            .await
            .context("chart hashing worker stopped")??;
    let selecting = message.kind.ends_with("chart_select_request");
    let variant = message
        .payload
        .get("variant")
        .and_then(Value::as_str)
        .unwrap_or("Default")
        .to_owned();
    let expected_max_hits = message
        .payload
        .get("expectedMaxHits")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    let append = message
        .payload
        .get("appendToSetlist")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let local_level_path = message
        .payload
        .get("levelPath")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(path)
        .to_owned();
    let previous_active = active_chart_identity(&state.room.read().await.snapshot);
    if selecting {
        let official = message
            .payload
            .get("official")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allow_transfer = state.room.read().await.snapshot.allow_chart_transfers;
        let chart = ChartLock {
            hash: result.hash.clone(),
            package_name: result.package_name.clone(),
            song_name: message
                .payload
                .get("songName")
                .and_then(Value::as_str)
                .unwrap_or(&result.package_name)
                .to_owned(),
            variant: variant.clone(),
            expected_max_hits,
            official,
            transfer_mode: if !official && allow_transfer {
                ChartTransferMode::HostTransfer
            } else {
                ChartTransferMode::VerifyOnly
            },
        };
        state
            .lock_chart_with_location(
                chart,
                append,
                Some(ChartLocation {
                    package_path: Some(package_path.clone()),
                    level_path: Some(local_level_path.clone()),
                }),
            )
            .await?;
    }
    let current_active = active_chart_identity(&state.room.read().await.snapshot);
    if selecting && append && previous_active.1.is_some() && current_active == previous_active {
        return Ok(());
    }
    // Read the lock after a host selection. The previous implementation kept
    // the pre-selection hash, which made changing an existing custom chart
    // report a mismatch against the chart the host had just selected.
    let expected = state.room.read().await.snapshot.chart.clone();
    let reason = chart_mismatch_reason(
        expected.as_ref(),
        &result.hash,
        &variant,
        expected_max_hits,
        "custom chart",
    );
    let verified = reason.is_none();
    if verified {
        *state.selected_chart_path.write().await = Some(local_level_path.clone());
        *state.selected_chart_package_path.write().await = Some(package_path.clone());
        state
            .chart_paths
            .write()
            .await
            .insert(result.hash.clone(), local_level_path);
        state
            .chart_package_paths
            .write()
            .await
            .insert(result.hash.clone(), package_path);
        state.apply_broadcast_plan_locally().await;
    }
    state.set_local_verified(verified, reason.clone()).await?;
    publish(
        state,
        "chart.verification",
        json!({
            "verified": verified,
            "hash": result.hash,
            "path": path,
            "levelPath": message.payload.get("levelPath"),
            "variant": variant,
            "expectedMaxHits": expected_max_hits,
            "reason": reason,
        }),
    )
    .await;
    Ok(())
}

fn chart_mismatch_reason(
    expected: Option<&ChartLock>,
    actual_hash: &str,
    actual_variant: &str,
    actual_max_hits: u64,
    label: &str,
) -> Option<String> {
    let Some(expected) = expected else {
        return Some("The host has not locked a chart".into());
    };
    if expected.hash != actual_hash {
        return Some(format!("Selected {label} package does not match the host"));
    }
    if expected.variant != actual_variant {
        return Some(format!(
            "Selected {label} variant '{}' does not match host variant '{}'",
            actual_variant, expected.variant
        ));
    }
    if expected.expected_max_hits != actual_max_hits {
        return Some(format!(
            "Selected {label} note count {actual_max_hits} does not match host count {}",
            expected.expected_max_hits
        ));
    }
    None
}

async fn publish(state: &AppState, kind: &str, payload: Value) {
    let _ = state.events.send(Envelope::new(kind, 0, payload));
}

fn parse_host_port(value: Option<&Value>) -> Result<u16> {
    match value {
        None | Some(Value::Null) => Ok(crate::model::DEFAULT_HOST_PORT),
        Some(value) => {
            let raw = value
                .as_u64()
                .context("host port must be a valid integer between 1 and 65535")?;
            let port = u16::try_from(raw)
                .ok()
                .filter(|port| *port > 0)
                .context("host port must be between 1 and 65535")?;
            Ok(port)
        }
    }
}

async fn resolve_address(value: &str) -> Result<std::net::SocketAddr> {
    crate::network::resolve_ipv4_address(value).await
}

fn required<'a>(payload: &'a Value, field: &str) -> Result<&'a str> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{field} is required"))
}
