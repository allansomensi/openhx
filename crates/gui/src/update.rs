use crate::{
    app::{App, BlocksState},
    blocks_view::{DEVICE_TYPE_LIST_ID, MODULE_LIST_ID},
    message::Message,
    state::AppState,
    view::PRESET_LIST_ID,
};
use iced::Task;
use iced::widget::operation::{RelativeOffset, snap_to};
use openhx_core::{
    ActivePreset, BlockCategory, DeviceClient, HxError, PRESET_NAME_MAX_LEN, ParamAddress,
    ParamValue, blocks::models_in, reset_shared_device, validate_preset_name, with_device,
};
use openhx_i18n::fl;
use std::time::Duration;
use tracing::{debug, error, info};

/// How long a slider value must stay unchanged before it is sent without a
/// release.
const PARAM_SETTLE_DELAY: Duration = Duration::from_millis(400);

pub fn handle_message(app: &mut App, message: Message) -> Task<Message> {
    debug!("Received message: {message:?}");

    match message {
        Message::DeviceDetected {
            name,
            setlists,
            presets,
            blocks_supported,
        } => {
            info!(
                "Device connected successfully: {name} ({} setlist(s))",
                setlists.len()
            );
            app.device_name = name;
            app.setlists = setlists;
            app.setlist = 0;
            app.presets = presets;
            app.state = AppState::Connected;
            app.error_log = None;
            app.clear_selection();
            app.blocks_supported = blocks_supported;
            if blocks_supported {
                load_blocks(app, None)
            } else {
                Task::none()
            }
        }
        Message::DeviceDisconnected => {
            info!("Device disconnected");
            reset_shared_device();
            app.state = AppState::Waiting;
            app.device_name.clear();
            app.setlists.clear();
            app.setlist = 0;
            app.presets.clear();
            app.clear_selection();
            app.blocks_supported = false;
            app.blocks = BlocksState::default();
            Task::none()
        }
        Message::SetlistChosen(setlist) => {
            if setlist == app.setlist {
                return Task::none();
            }
            info!("Loading setlist {setlist}");

            device_task(
                move |client| client.read_setlist_presets(setlist),
                move |result| match result {
                    Ok(presets) => Message::SetlistLoaded(setlist, presets),
                    Err(e) => Message::SetlistLoadFailed(setlist, e.to_string()),
                },
            )
        }
        Message::SetlistLoaded(setlist, presets) => {
            info!("Setlist {setlist} loaded ({} presets)", presets.len());
            app.setlist = setlist;
            app.presets = presets;
            app.clear_selection();
            Task::none()
        }
        Message::SetlistLoadFailed(setlist, err) => {
            error!("Failed to load setlist {setlist}: {err}");
            Task::none()
        }
        Message::ConnectionError(err) => {
            error!("Failed to connect to device: {err}");
            app.state = AppState::Error;
            app.error_log = Some(err);
            Task::none()
        }
        Message::PresetSelected(index) => {
            let setlist = app.setlist;
            info!("Preset selected: setlist {setlist}, slot {index:03}");
            app.select_preset(index);

            if !app.blocks_supported {
                select_preset(setlist, index);
                return Task::none();
            }

            // The selected preset becomes the active one, so its blocks are
            // read right after switching.
            load_blocks(app, Some((setlist, index)))
        }
        Message::RenameInputChanged(name) => {
            // Stop typing at the device's limit instead of failing on submit.
            if name.len() <= PRESET_NAME_MAX_LEN {
                app.rename_input = name;
                app.rename_error = None;
            }
            Task::none()
        }
        Message::RenameSubmitted => {
            let Some(preset) = app.selected_preset else {
                return Task::none();
            };
            if app.rename_pending {
                return Task::none();
            }

            let name = app.rename_input.trim_end().to_owned();
            if let Err(e) = validate_preset_name(&name) {
                app.rename_error = Some(e.to_string());
                return Task::none();
            }

            let setlist = app.setlist;
            info!("Renaming setlist {setlist}, slot {preset:03} to {name:?}");
            app.rename_pending = true;
            app.rename_error = None;

            let sent = name.clone();
            device_task(
                move |client| client.rename_preset(setlist, preset, &sent),
                move |result| match result {
                    Ok(()) => Message::PresetRenamed {
                        setlist,
                        preset,
                        name: name.clone(),
                    },
                    Err(e) => Message::RenameFailed(e.to_string()),
                },
            )
        }
        Message::PresetRenamed {
            setlist,
            preset,
            name,
        } => {
            info!("Renamed setlist {setlist}, slot {preset:03} to {name:?}");
            app.rename_pending = false;

            // Saving stores the active preset under `active.name`; keep it in
            // step so a save doesn't bring the old name back.
            if let Some(active) = app
                .blocks
                .active
                .as_mut()
                .filter(|a| (a.setlist, a.preset) == (setlist, preset))
            {
                active.name.clone_from(&name);
            }

            // The user may have switched setlists while the rename ran.
            if setlist != app.setlist {
                return Task::none();
            }
            if let Some(entry) = app.presets.iter_mut().find(|p| p.index == preset) {
                entry.name = name.clone();
            }
            if app.selected_preset == Some(preset) {
                app.rename_input = name;
            }
            Task::none()
        }
        Message::RenameFailed(err) => {
            error!("Failed to rename preset: {err}");
            app.rename_pending = false;
            app.rename_error = Some(err);
            Task::none()
        }
        Message::BlocksRequested => load_blocks(app, None),
        Message::ActivePresetLoaded {
            active,
            chain,
            switched,
        } => {
            info!(
                "Active preset: setlist {}, slot {:03}, {} block(s), split {:?}",
                active.setlist,
                active.preset,
                chain.blocks.len(),
                chain.split
            );
            let scroll = show_active_preset(app, &active);
            let blocks = &mut app.blocks;
            // Re-reading the same preset (Refresh, or after a failed edit)
            // keeps the device's unsaved edits; switching presets drops them.
            let same_preset = blocks
                .active
                .as_ref()
                .is_some_and(|a| (a.setlist, a.preset) == (active.setlist, active.preset));
            if switched || !same_preset {
                blocks.edited = false;
            }
            blocks.chain = chain;
            blocks.active = Some(active);
            blocks.pending = None;
            blocks.loading = false;
            blocks.error = None;
            blocks.menu = None;
            // Keep the selection only if that position still holds a block.
            if blocks.selected_block().is_none() {
                blocks.selected = None;
            }
            blocks.browse_category = None;
            scroll
        }
        Message::BlocksLoadFailed(err) => {
            error!("Failed to read the active preset's blocks: {err}");
            app.blocks.loading = false;
            app.blocks.error = Some(err);
            Task::none()
        }
        Message::BlockSelected(path, position) => {
            app.blocks.menu = None;
            app.blocks.selected = Some((path, position));
            app.blocks.browse_category = None;
            scroll_lists_to_block(app)
        }
        Message::DeviceTypeChosen(category) => {
            app.blocks.browse_category = Some(category);
            scroll_lists_to_block(app)
        }
        Message::ParamChanged {
            address,
            value,
            commit,
        } => {
            let Some(block) = app.blocks.block_mut(address.path, address.position) else {
                return Task::none();
            };
            let params = if address.cab {
                &mut block.cab_params
            } else {
                &mut block.params
            };
            let Some(slot) = params.get_mut(usize::from(address.index)) else {
                return Task::none();
            };
            *slot = value.clone();

            if commit {
                return write_param(app, address, value);
            }

            // A slider sends its value when released. Arrow keys, Ctrl+wheel
            // and Ctrl+click change it without a release, so a value that
            // stops changing is sent after a short pause too.
            let flush = match app.blocks.pending.take() {
                Some((previous, value)) if previous != address => write_param(app, previous, value),
                _ => Task::none(),
            };
            app.blocks.edited = true;
            app.blocks.pending = Some((address, value));
            app.blocks.pending_id = app.blocks.pending_id.wrapping_add(1);
            let id = app.blocks.pending_id;
            let settle = Task::perform(
                async { tokio::time::sleep(PARAM_SETTLE_DELAY).await },
                move |()| Message::ParamSettled(id),
            );
            Task::batch([flush, settle])
        }
        Message::ParamReleased => match app.blocks.pending.take() {
            Some((address, value)) => write_param(app, address, value),
            None => Task::none(),
        },
        Message::ParamSettled(id) => {
            if id != app.blocks.pending_id {
                return Task::none();
            }
            match app.blocks.pending.take() {
                Some((address, value)) => write_param(app, address, value),
                None => Task::none(),
            }
        }
        Message::BlockMenuOpened(path, position) => {
            // Right-clicking a block selects it too, like in HX Edit.
            app.blocks.menu = Some((path, position));
            if app.blocks.selected != Some((path, position)) {
                app.blocks.selected = Some((path, position));
                app.blocks.browse_category = None;
                return scroll_lists_to_block(app);
            }
            Task::none()
        }
        Message::BlockMenuClosed => {
            app.blocks.menu = None;
            Task::none()
        }
        Message::BlockEnabledToggled(path, position, enabled) => {
            app.blocks.menu = None;
            let Some(block) = app.blocks.block_mut(path, position) else {
                return Task::none();
            };
            block.enabled = enabled;
            app.blocks.edited = true;
            app.blocks.edit_error = None;
            info!(
                "Switching block {path}.{position} {}",
                if enabled { "on" } else { "off" }
            );
            device_task(
                move |client| client.set_block_enabled(path, position, enabled),
                |result| Message::EditWritten(result.map_err(|e| e.to_string())),
            )
        }
        Message::EditWritten(Ok(())) => Task::none(),
        Message::EditWritten(Err(err)) => {
            error!("Failed to change the preset: {err}");
            app.blocks.edit_error = Some(fl!("edit-failed", error = err));
            // The shown chain no longer matches the device; read it again.
            load_blocks(app, None)
        }
        Message::ModelChosen(model) => {
            let Some((path, position)) = app.blocks.selected else {
                return Task::none();
            };
            let block = app.blocks.selected_block();
            let adding = block.is_none();
            let Some(kind) = app.blocks.chosen_kind(block, model) else {
                app.blocks.edit_error = Some(fl!("block-amp-cab-needs-cab"));
                return Task::none();
            };
            if block.is_some_and(|b| b.kind == kind) {
                return Task::none();
            }

            info!(
                "{} {kind:?} at {path}.{position}",
                if adding { "Adding" } else { "Setting" }
            );
            app.blocks.edited = true;
            app.blocks.edit_error = None;
            device_task(
                move |client| {
                    if adding {
                        client.add_block(path, position, &kind)
                    } else {
                        client.set_block_model(path, position, &kind)
                    }
                },
                |result| Message::BlockReplaced(result.map_err(|e| e.to_string())),
            )
        }
        Message::BlockReplaced(Ok(block)) => {
            let blocks = &mut app.blocks;
            let (path, position) = (block.path, block.position);
            match blocks.block_mut(path, position) {
                Some(existing) => *existing = block,
                None => {
                    blocks.chain.blocks.push(block);
                    blocks
                        .chain
                        .blocks
                        .sort_unstable_by_key(|b| (b.path, b.position));
                }
            }
            blocks.browse_category = None;
            scroll_lists_to_block(app)
        }
        Message::BlockReplaced(Err(err)) | Message::BlockRemoved(_, _, Err(err)) => {
            error!("Failed to change the preset's blocks: {err}");
            app.blocks.edit_error = Some(fl!("edit-failed", error = err));
            load_blocks(app, None)
        }
        Message::RemoveBlockRequested(path, position) => {
            app.blocks.menu = None;
            if app.blocks.chain.block_at(path, position).is_none() {
                return Task::none();
            }
            info!("Removing block {path}.{position}");
            app.blocks.edited = true;
            app.blocks.edit_error = None;
            device_task(
                move |client| client.remove_block(path, position),
                move |result| {
                    Message::BlockRemoved(path, position, result.map_err(|e| e.to_string()))
                },
            )
        }
        Message::BlockRemoved(path, position, Ok(())) => {
            app.blocks
                .chain
                .blocks
                .retain(|b| (b.path, b.position) != (path, position));
            Task::none()
        }
        Message::SaveRequested => {
            let Some(active) = app.blocks.active.clone() else {
                return Task::none();
            };
            if app.blocks.saving {
                return Task::none();
            }
            info!(
                "Saving setlist {}, slot {:03} as {:?}",
                active.setlist, active.preset, active.name
            );
            app.blocks.saving = true;
            // A slider value still waiting to be sent belongs in the saved
            // preset; send it first, in the same device call.
            let pending = app.blocks.pending.take();
            device_task(
                move |client| {
                    if let Some((address, value)) = &pending {
                        client.set_block_param(*address, value)?;
                    }
                    client.save_preset(active.setlist, active.preset, &active.name)
                },
                |result| Message::PresetSaved(result.map_err(|e| e.to_string())),
            )
        }
        Message::PresetSaved(result) => {
            app.blocks.saving = false;
            match result {
                Ok(()) => {
                    app.blocks.edited = false;
                    app.blocks.edit_error = None;
                }
                Err(err) => {
                    error!("Failed to save the preset: {err}");
                    app.blocks.edit_error = Some(fl!("save-failed", error = err));
                }
            }
            Task::none()
        }
    }
}

/// Scrolls the device type and module lists so the browsed type and the
/// selected block's model are in view.
fn scroll_lists_to_block(app: &App) -> Task<Message> {
    let Some(block) = app.blocks.selected_block() else {
        return Task::none();
    };
    let Some(category) = app.blocks.browsed_category(Some(block)) else {
        return Task::none();
    };

    let type_index = BlockCategory::ALL
        .iter()
        .position(|&c| c == category)
        .unwrap_or(0);
    let models = models_in(category);
    // Show the block's model when browsing its type, else the list's top.
    let model_index = models
        .iter()
        .position(|m| m.id == block.model_id())
        .unwrap_or(0);

    Task::batch([
        snap_to(
            DEVICE_TYPE_LIST_ID,
            relative(type_index, BlockCategory::ALL.len()),
        ),
        snap_to(MODULE_LIST_ID, relative(model_index, models.len())),
    ])
}

/// The scroll offset that brings row `index` of `len` rows into view.
fn relative(index: usize, len: usize) -> RelativeOffset {
    let last = len.saturating_sub(1).max(1);
    RelativeOffset {
        x: 0.0,
        y: index as f32 / last as f32,
    }
}

/// Marks `active` as the selected preset, as on the device itself, and
/// scrolls the preset list to it.
///
/// Only presets of the shown setlist can be marked, and a rename in progress
/// keeps its selection.
fn show_active_preset(app: &mut App, active: &ActivePreset) -> Task<Message> {
    if active.setlist != app.setlist
        || app.rename_pending
        || app.selected_preset == Some(active.preset)
    {
        return Task::none();
    }

    app.select_preset(active.preset);
    let Some(position) = app.presets.iter().position(|p| p.index == active.preset) else {
        return Task::none();
    };

    snap_to(PRESET_LIST_ID, relative(position, app.presets.len()))
}

/// Switches the device to a preset without reading its blocks, for devices
/// whose blocks can't be read. A failure is only logged.
fn select_preset(setlist: u8, preset: u8) {
    tokio::task::spawn_blocking(move || {
        match with_device(|client| client.select_preset(setlist, preset)) {
            Ok(()) => {}
            Err(HxError::DeviceNotFound) => {
                error!("Cannot select preset {preset:03}: device not connected");
            }
            Err(e) => error!("Failed to select preset {preset:03}: {e}"),
        }
    });
}

/// Sends a parameter's new value to the device.
fn write_param(app: &mut App, address: ParamAddress, value: ParamValue) -> Task<Message> {
    app.blocks.edited = true;
    app.blocks.edit_error = None;
    debug!("Setting {address:?} to {value:?}");
    device_task(
        move |client| client.set_block_param(address, &value),
        |result| Message::EditWritten(result.map_err(|e| e.to_string())),
    )
}

/// Reads which preset is active and its blocks, first switching to `select`
/// (a `(setlist, slot)` pair) when given.
fn load_blocks(app: &mut App, select: Option<(u8, u8)>) -> Task<Message> {
    app.blocks.loading = true;
    app.blocks.error = None;

    // A slider value still waiting belongs to the shown preset: send it
    // before reading that preset again, drop it when switching presets.
    let pending = app.blocks.pending.take().filter(|_| select.is_none());

    device_task(
        move |client| {
            if let Some((address, value)) = &pending {
                client.set_block_param(*address, value)?;
            }
            if let Some((setlist, preset)) = select {
                client.select_preset(setlist, preset)?;
            }
            let active = client.read_active_preset()?;
            let chain = client.read_active_preset_blocks()?;
            Ok((active, chain))
        },
        move |result| match result {
            Ok((active, chain)) => Message::ActivePresetLoaded {
                active,
                chain,
                switched: select.is_some(),
            },
            Err(e) => Message::BlocksLoadFailed(e.to_string()),
        },
    )
}

/// Runs `work` on the shared device off the UI thread and turns its result
/// into a message.
fn device_task<T: Send + 'static>(
    work: impl FnOnce(&dyn DeviceClient) -> Result<T, HxError> + Send + 'static,
    to_message: impl Fn(Result<T, HxError>) -> Message + Send + 'static,
) -> Task<Message> {
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || with_device(work))
                .await
                .unwrap_or_else(|e| Err(HxError::Protocol(e.to_string())))
        },
        to_message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use openhx_core::{ParamAddress, ParamValue, PresetChain};

    const ADDRESS: ParamAddress = ParamAddress {
        path: 0,
        position: 0,
        cab: false,
        index: 0,
    };

    /// Delivers a read of preset `preset` of setlist 0, as `load_blocks` does.
    fn load(app: &mut App, preset: u8, switched: bool) {
        let _ = handle_message(
            app,
            Message::ActivePresetLoaded {
                active: ActivePreset {
                    setlist: 0,
                    preset,
                    name: "Clean".into(),
                },
                chain: PresetChain::default(),
                switched,
            },
        );
    }

    #[test]
    fn rereading_the_same_preset_keeps_unsaved_edits() {
        let mut app = App::default();
        load(&mut app, 3, true);
        app.blocks.edited = true;

        load(&mut app, 3, false);

        assert!(app.blocks.edited);
    }

    #[test]
    fn switching_presets_clears_unsaved_edits() {
        let mut app = App::default();
        load(&mut app, 3, true);
        app.blocks.edited = true;

        load(&mut app, 3, true);

        assert!(!app.blocks.edited);
    }

    #[test]
    fn another_active_preset_clears_unsaved_edits() {
        let mut app = App::default();
        load(&mut app, 3, true);
        app.blocks.edited = true;

        // Changed on the device itself, then refreshed.
        load(&mut app, 4, false);

        assert!(!app.blocks.edited);
    }

    #[test]
    fn renaming_the_active_preset_renames_what_save_stores() {
        let mut app = App::default();
        load(&mut app, 3, true);

        let _ = handle_message(
            &mut app,
            Message::PresetRenamed {
                setlist: 0,
                preset: 3,
                name: "Lead".into(),
            },
        );

        assert_eq!(app.blocks.active.as_ref().unwrap().name, "Lead");
    }

    #[test]
    fn renaming_another_preset_keeps_the_active_name() {
        let mut app = App::default();
        load(&mut app, 3, true);

        let _ = handle_message(
            &mut app,
            Message::PresetRenamed {
                setlist: 0,
                preset: 7,
                name: "Lead".into(),
            },
        );

        assert_eq!(app.blocks.active.as_ref().unwrap().name, "Clean");
    }

    #[test]
    fn a_settled_slider_value_is_sent_once_it_stops_changing() {
        let mut app = App::default();
        app.blocks.pending = Some((ADDRESS, ParamValue::Float(0.5)));
        app.blocks.pending_id = 2;

        // A timer started for an earlier change leaves the value waiting.
        let _ = handle_message(&mut app, Message::ParamSettled(1));
        assert!(app.blocks.pending.is_some());

        let _ = handle_message(&mut app, Message::ParamSettled(2));
        assert!(app.blocks.pending.is_none());
        assert!(app.blocks.edited);
    }

    #[test]
    fn switching_presets_drops_a_waiting_slider_value() {
        let mut app = App::default();
        app.blocks.pending = Some((ADDRESS, ParamValue::Float(0.5)));
        app.blocks.pending_id = 1;

        let _ = load_blocks(&mut app, Some((0, 4)));

        // Its timer must not write into the newly selected preset.
        assert!(app.blocks.pending.is_none());
        let _ = handle_message(&mut app, Message::ParamSettled(1));
        assert!(app.blocks.pending.is_none());
    }
}
