//! A simulated HX Stomp for developing without a device.
//!
//! Built with the `mock` feature, [`crate::connect_client`] returns a
//! [`MockClient`] instead of opening USB. The simulated device keeps its
//! state in memory for the life of the process: renamed presets, the active
//! preset's working copy with every edit, and saved presets. Each CLI call
//! is a new process and so starts from the same state again; the GUI keeps
//! it while it runs.

use crate::{
    blocks::{
        Block, BlockCategory, BlockKind, ParamAddress, ParamKind, ParamValue, PathSplit,
        PresetChain, model_info, slot_index,
    },
    client::DeviceClient,
    device::{PROFILE_HX_STOMP, profile::DeviceProfile},
    error::HxError,
    models::{ActivePreset, Preset, Setlist, validate_preset_name},
};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard},
};

/// A simulated HX Stomp.
///
/// All instances share one simulated device, so its state survives the
/// GUI reconnecting after an error.
pub struct MockClient;

impl MockClient {
    /// Creates a new `MockClient` targeting the HX Stomp profile.
    #[inline]
    pub fn new() -> Self {
        Self
    }
}

impl Default for MockClient {
    fn default() -> Self {
        Self::new()
    }
}

/// The simulated device's memory.
struct MockState {
    /// Preset names, by slot.
    names: Vec<String>,
    /// Slot of the active preset.
    active: u8,
    /// The active preset's working copy, with its unsaved edits.
    chain: PresetChain,
    /// Presets saved since the process started; the others hold their demo
    /// chain.
    saved: HashMap<u8, PresetChain>,
}

impl MockState {
    fn new() -> Self {
        Self {
            names: MOCK_PRESET_NAMES.iter().map(|&n| n.to_owned()).collect(),
            active: 0,
            chain: demo_chain(0),
            saved: HashMap::new(),
        }
    }

    /// The block at `position` of `path` in the working copy.
    fn block_mut(&mut self, path: u8, position: u8) -> Result<&mut Block, HxError> {
        slot_index(path, position)?;
        self.chain
            .blocks
            .iter_mut()
            .find(|b| b.path == path && b.position == position)
            .ok_or_else(|| HxError::protocol(format!("[mock] no block at {path}.{position}")))
    }
}

static STATE: LazyLock<Mutex<MockState>> = LazyLock::new(|| Mutex::new(MockState::new()));

/// The simulated device's memory, locked for one operation.
fn state() -> MutexGuard<'static, MockState> {
    // A panic while holding the lock leaves consistent data; keep using it.
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

impl DeviceClient for MockClient {
    fn profile(&self) -> &'static DeviceProfile {
        &PROFILE_HX_STOMP
    }

    fn read_presets(&self) -> Result<Vec<Preset>, HxError> {
        let presets = state()
            .names
            .iter()
            .enumerate()
            .map(|(i, name)| Preset::new(i as u8, name))
            .collect();
        Ok(presets)
    }

    fn list_setlists(&self) -> Result<Vec<Setlist>, HxError> {
        Ok((0..self.profile().setlist_count)
            .map(|i| Setlist::new(i, format!("MOCK {}", i + 1)))
            .collect())
    }

    fn read_setlist_presets(&self, setlist: u8) -> Result<Vec<Preset>, HxError> {
        self.profile().validate_setlist(setlist)?;
        self.read_presets()
    }

    /// Makes `preset` the active one; its unsaved edits are lost, as on the
    /// device.
    fn select_preset(&self, setlist: u8, preset: u8) -> Result<(), HxError> {
        let profile = self.profile();
        profile.validate_setlist(setlist)?;
        profile.validate_preset(preset)?;

        let mut state = state();
        state.active = preset;
        state.chain = state
            .saved
            .get(&preset)
            .cloned()
            .unwrap_or_else(|| demo_chain(preset));
        eprintln!("[mock] select_preset(setlist={setlist}, preset={preset}) — OK");
        Ok(())
    }

    fn rename_preset(&self, setlist: u8, preset: u8, name: &str) -> Result<(), HxError> {
        let profile = self.profile();
        profile.validate_setlist(setlist)?;
        profile.validate_preset(preset)?;
        validate_preset_name(name)?;

        state().names[usize::from(preset)] = name.to_owned();
        eprintln!("[mock] rename_preset(setlist={setlist}, preset={preset}, name={name:?}) — OK");
        Ok(())
    }

    fn read_active_preset(&self) -> Result<ActivePreset, HxError> {
        let state = state();
        Ok(ActivePreset {
            setlist: 0,
            preset: state.active,
            name: state.names[usize::from(state.active)].clone(),
        })
    }

    fn read_active_preset_blocks(&self) -> Result<PresetChain, HxError> {
        Ok(state().chain.clone())
    }

    /// Checks the value against the parameter's definition, when known,
    /// like openhx's callers do before writing.
    fn set_block_param(&self, address: ParamAddress, value: &ParamValue) -> Result<(), HxError> {
        let mut state = state();
        let block = state.block_mut(address.path, address.position)?;
        let defs = if address.cab {
            block.cab_param_defs()
        } else {
            block.param_defs()
        };
        let index = usize::from(address.index);
        if let Some(def) = defs.and_then(|defs| defs.get(index)) {
            def.check(value)?;
        }
        let params = if address.cab {
            &mut block.cab_params
        } else {
            &mut block.params
        };
        let slot = params.get_mut(index).ok_or_else(|| {
            HxError::protocol(format!("[mock] no parameter {index} at {address:?}"))
        })?;
        *slot = value.clone();
        eprintln!("[mock] set_block_param({address:?}, {value:?}) — OK");
        Ok(())
    }

    fn set_block_enabled(&self, path: u8, position: u8, enabled: bool) -> Result<(), HxError> {
        state().block_mut(path, position)?.enabled = enabled;
        eprintln!("[mock] set_block_enabled(path={path}, position={position}, {enabled}) — OK");
        Ok(())
    }

    /// Gives the block `kind` with its parameters at their defaults, as the
    /// device does.
    fn set_block_model(&self, path: u8, position: u8, kind: &BlockKind) -> Result<Block, HxError> {
        let mut state = state();
        let block = state.block_mut(path, position)?;
        *block = new_block(path, position, kind.clone(), block.enabled);
        eprintln!("[mock] set_block_model(path={path}, position={position}, {kind:?}) — OK");
        Ok(block.clone())
    }

    /// Adds a block, switched on, at an empty position.
    fn add_block(&self, path: u8, position: u8, kind: &BlockKind) -> Result<Block, HxError> {
        slot_index(path, position)?;
        let mut state = state();
        if state.chain.block_at(path, position).is_some() {
            return Err(HxError::protocol(format!(
                "[mock] position {path}.{position} is not empty"
            )));
        }
        let block = new_block(path, position, kind.clone(), true);
        state.chain.blocks.push(block.clone());
        state
            .chain
            .blocks
            .sort_unstable_by_key(|b| (b.path, b.position));
        eprintln!("[mock] add_block(path={path}, position={position}, {kind:?}) — OK");
        Ok(block)
    }

    fn remove_block(&self, path: u8, position: u8) -> Result<(), HxError> {
        let mut state = state();
        state.block_mut(path, position)?;
        state
            .chain
            .blocks
            .retain(|b| (b.path, b.position) != (path, position));
        eprintln!("[mock] remove_block(path={path}, position={position}) — OK");
        Ok(())
    }

    /// Stores the working copy in `preset` under `name`.
    fn save_preset(&self, setlist: u8, preset: u8, name: &str) -> Result<(), HxError> {
        let profile = self.profile();
        profile.validate_setlist(setlist)?;
        profile.validate_preset(preset)?;
        validate_preset_name(name)?;

        let mut state = state();
        let chain = state.chain.clone();
        state.saved.insert(preset, chain);
        state.names[usize::from(preset)] = name.to_owned();
        eprintln!("[mock] save_preset(setlist={setlist}, preset={preset}, name={name:?}) — OK");
        Ok(())
    }
}

/// A block of `kind` with every parameter at its default.
fn new_block(path: u8, position: u8, kind: BlockKind, enabled: bool) -> Block {
    let (params, cab_params) = match kind {
        BlockKind::Model(id) => (default_params(id), Vec::new()),
        BlockKind::AmpCab { amp, cab } => (default_params(amp), default_params(cab)),
    };
    Block {
        path,
        position,
        block_type: kind.category().and_then(BlockCategory::block_type),
        kind,
        enabled,
        params,
        cab_params,
    }
}

/// The default values of model `id`'s parameters; none for an unknown model.
fn default_params(id: u16) -> Vec<ParamValue> {
    model_info(id).map_or_else(Vec::new, |model| {
        model
            .params
            .iter()
            .map(|def| match def.kind {
                ParamKind::Float { default, .. } => ParamValue::Float(default),
                ParamKind::Int { default, .. } => ParamValue::Int(default),
                ParamKind::Bool { default } => ParamValue::Bool(default),
            })
            .collect()
    })
}

/// The chain a preset holds until it is saved: empty for the presets named
/// "Empty …", otherwise one of three demos — a full path, two paths with a
/// split, or a few blocks with gaps.
fn demo_chain(preset: u8) -> PresetChain {
    if MOCK_PRESET_NAMES[usize::from(preset)].starts_with("Empty") {
        return PresetChain::default();
    }
    let block = |path, position, kind, enabled| new_block(path, position, kind, enabled);
    let model = BlockKind::Model;
    match preset % 3 {
        // Kinky Boost, Deluxe Comp, Brit Plexi Brt with a 4x12 Greenback25,
        // Simple EQ, 70s Chorus (off), Adriatic Delay, Glitz.
        0 => PresetChain {
            blocks: vec![
                block(0, 0, model(388), true),
                block(0, 1, model(119), true),
                block(0, 2, BlockKind::AmpCab { amp: 15, cab: 66 }, true),
                block(0, 3, model(132), true),
                block(0, 4, model(154), false),
                block(0, 5, model(75), true),
                block(0, 6, model(490), true),
            ],
            split: None,
        },
        // Minotaur and US Deluxe Nrm, then Pitch Echo on path 2 beside
        // Simple Delay, and Plateaux once both paths merge.
        1 => PresetChain {
            blocks: vec![
                block(0, 0, model(100), true),
                block(0, 1, model(39), true),
                block(0, 2, model(80), true),
                block(0, 4, model(497), true),
                block(1, 2, model(333), true),
                block(1, 3, model(529), true),
            ],
            split: Some(PathSplit { split: 2, join: 4 }),
        },
        // Horizon Drive, Volume Pedal and a 4x12 Cali V30, with gaps.
        _ => PresetChain {
            blocks: vec![
                block(0, 1, model(582), true),
                block(0, 3, model(261), true),
                block(0, 6, model(64), true),
            ],
            split: None,
        },
    }
}

static MOCK_PRESET_NAMES: [&str; 126] = [
    "Clean Tweed",
    "Warm Jazz",
    "Vintage AC",
    "Blackface Clean",
    "Boutique Clean",
    "Crystal Clear",
    "Funk Machine",
    "Sparkle Top",
    "Tweed Crunch",
    "Plexi Crunch",
    "Edge Breakup",
    "Blues Drive",
    "Smooth OD",
    "Dirty Thirty",
    "Texas Blues",
    "Chicago Blues",
    "Hi-Gain Mesa",
    "Double Recto",
    "Modern Metal",
    "Heavy Rhythm",
    "Djent Machine",
    "Thrash Lead",
    "Doom Riff",
    "Death Chunk",
    "Sustain Lead",
    "Screaming Lead",
    "Singing Lead",
    "Violin Lead",
    "Pink Lead",
    "Arena Solo",
    "AOR Lead",
    "Country Lead",
    "Chorus Pad",
    "Vintage Chorus",
    "Lush Chorus",
    "CE-1 Vibe",
    "Rotary Sim",
    "Tremolo Pad",
    "Vibrato Warm",
    "Ring Mod",
    "Long Echo",
    "Ping Pong",
    "Slapback",
    "Tape Echo",
    "Vintage Echo",
    "Reverse Dly",
    "Lofi Delay",
    "Stereo Echo",
    "Hall Reverb",
    "Room Reverb",
    "Plate Reverb",
    "Spring Reverb",
    "Church Verb",
    "Cave Reverb",
    "Arena Verb",
    "Shimmer Pad",
    "Wah Drive",
    "Auto Wah",
    "Envelope Fltr",
    "Tron Vibe",
    "Q Filter",
    "LFO Filter",
    "Step Filter",
    "Cocked Wah",
    "Fuzz Face",
    "Big Muff",
    "OCD Drive",
    "Klon Drive",
    "Tubescreamer",
    "Dist Plus",
    "RAT Drive",
    "Metal Zone",
    "Comp Sustain",
    "Orange Squish",
    "LA-2A Style",
    "1176 Style",
    "Optical Comp",
    "Dyna Comp",
    "Smooth Comp",
    "Studio Limit",
    "Octave Down",
    "Whammy Up",
    "Pitch Harm",
    "Smart Harm",
    "Detune Pad",
    "Drop Tune",
    "Bass Octave",
    "Synth Glide",
    "Synth Bass",
    "Poly Synth",
    "Organ Tones",
    "Keyboard Sim",
    "Acoustic Sim",
    "12-String",
    "Nashville Dbl",
    "Baritone Dn",
    "Studio DI",
    "Broadcast Dry",
    "Lofi Radio",
    "Telephone FX",
    "Megaphone",
    "Cassette Warm",
    "Bass Direct",
    "Amp Sim",
    "Pedalboard 1",
    "Pedalboard 2",
    "Pedalboard 3",
    "Pedalboard 4",
    "Live Rhythm",
    "Live Lead",
    "Live Clean",
    "Live Solo",
    "Studio A",
    "Studio B",
    "Tracking 1",
    "Tracking 2",
    "Mix Ref",
    "Reamp 1",
    "Reamp 2",
    "Scratch Pad",
    "Empty 120",
    "Empty 121",
    "Empty 122",
    "Empty 123",
    "Empty 124",
    "Empty 125",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests share the simulated device; this one serializes them and
    /// starts each from a fresh state.
    fn fresh() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *state() = MockState::new();
        guard
    }

    #[test]
    fn mock_is_an_hx_stomp_with_its_preset_count() {
        let _g = fresh();
        let client = MockClient::new();
        assert_eq!(client.profile().name, "HX Stomp");
        let presets = client.read_presets().unwrap();
        assert_eq!(presets.len(), usize::from(client.profile().preset_count));
        assert!(presets.iter().enumerate().all(|(i, p)| p.index == i as u8));
        assert!(presets.iter().all(|p| !p.name.is_empty()));
    }

    #[test]
    fn mock_validates_setlists_and_presets() {
        let _g = fresh();
        let client = MockClient::new();
        assert_eq!(client.list_setlists().unwrap().len(), 1);
        assert!(client.read_setlist_presets(1).is_err());
        assert!(client.select_preset(0, 125).is_ok());
        assert!(client.select_preset(0, 126).is_err());
        assert!(client.select_preset(1, 0).is_err());
        assert!(client.rename_preset(0, 0, "").is_err());
        assert!(
            client
                .rename_preset(0, 0, "Way Too Long Preset Name")
                .is_err()
        );
    }

    #[test]
    fn mock_keeps_renames() {
        let _g = fresh();
        let client = MockClient::new();
        client.rename_preset(0, 5, "New Name").unwrap();
        assert_eq!(client.read_presets().unwrap()[5].name, "New Name");
    }

    #[test]
    fn demo_presets_hold_blocks_with_matching_definitions() {
        let _g = fresh();
        let client = MockClient::new();
        for preset in 0..3 {
            client.select_preset(0, preset).unwrap();
            let chain = client.read_active_preset_blocks().unwrap();
            assert!(!chain.blocks.is_empty());
            assert!(chain.blocks.iter().all(|b| b.param_defs().is_some()));
        }
        assert!(client.read_active_preset_blocks().unwrap().split.is_none());
        client.select_preset(0, 1).unwrap();
        assert!(
            client
                .read_active_preset_blocks()
                .unwrap()
                .path2_span()
                .is_some()
        );

        client.select_preset(0, 120).unwrap();
        assert_eq!(client.read_active_preset().unwrap().name, "Empty 120");
        assert!(
            client
                .read_active_preset_blocks()
                .unwrap()
                .blocks
                .is_empty()
        );
    }

    #[test]
    fn edits_change_the_working_copy_until_another_preset_is_selected() {
        let _g = fresh();
        let client = MockClient::new();
        let address = ParamAddress {
            path: 0,
            position: 0,
            cab: false,
            index: 0,
        };
        client
            .set_block_param(address, &ParamValue::Float(0.25))
            .unwrap();
        client.set_block_enabled(0, 1, false).unwrap();
        client.remove_block(0, 6).unwrap();
        let added = client.add_block(0, 7, &BlockKind::Model(529)).unwrap();
        assert!(added.enabled && added.param_defs().is_some());

        let chain = client.read_active_preset_blocks().unwrap();
        assert_eq!(chain.blocks[0].params[0], ParamValue::Float(0.25));
        assert!(!chain.block_at(0, 1).unwrap().enabled);
        assert!(chain.block_at(0, 6).is_none());
        assert!(chain.block_at(0, 7).is_some());

        client.select_preset(0, 0).unwrap();
        assert_eq!(client.read_active_preset_blocks().unwrap(), demo_chain(0));
    }

    #[test]
    fn saved_presets_keep_their_edits_and_name() {
        let _g = fresh();
        let client = MockClient::new();
        client.remove_block(0, 0).unwrap();
        client.save_preset(0, 0, "Saved").unwrap();
        client.select_preset(0, 1).unwrap();
        client.select_preset(0, 0).unwrap();

        assert_eq!(client.read_active_preset().unwrap().name, "Saved");
        assert!(
            client
                .read_active_preset_blocks()
                .unwrap()
                .block_at(0, 0)
                .is_none()
        );
    }

    #[test]
    fn model_changes_reset_parameters_and_keep_the_state() {
        let _g = fresh();
        let client = MockClient::new();
        client.set_block_enabled(0, 0, false).unwrap();
        let block = client
            .set_block_model(0, 0, &BlockKind::Model(100))
            .unwrap();
        assert_eq!(block.kind, BlockKind::Model(100));
        assert!(!block.enabled);
        assert_eq!(block.params, default_params(100));

        let amp_cab = BlockKind::AmpCab { amp: 39, cab: 49 };
        let block = client.set_block_model(0, 2, &amp_cab).unwrap();
        assert!(block.cab_param_defs().is_some());
    }

    #[test]
    fn mock_refuses_impossible_edits() {
        let _g = fresh();
        let client = MockClient::new();
        assert!(client.add_block(0, 0, &BlockKind::Model(529)).is_err());
        assert!(client.remove_block(0, 7).is_err());
        assert!(client.set_block_enabled(0, 8, true).is_err());
        let address = ParamAddress {
            path: 0,
            position: 0,
            cab: false,
            index: 0,
        };
        // Kinky Boost's Drive is a 0–1 knob.
        assert!(
            client
                .set_block_param(address, &ParamValue::Float(2.0))
                .is_err()
        );
        assert!(
            client
                .set_block_param(address, &ParamValue::Bool(true))
                .is_err()
        );
    }
}
