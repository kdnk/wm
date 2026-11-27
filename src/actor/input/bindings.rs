// Modified by kdnk for wm on 2026-11-28. Original attribution is preserved in LICENSE.
use std::cell::Cell;
use std::str::FromStr;

use tracing::{trace, warn};

use crate::actor::wm_controller::WmCommand;
use crate::common::collections::HashMap;
use crate::common::config::BindingModeSpecs;
use crate::sys::hotkey::Hotkey;

struct BindingMode {
    name: String,
    specs: Vec<(String, WmCommand)>,
    hotkeys: HashMap<Hotkey, Vec<WmCommand>>,
}

impl BindingMode {
    fn resolve_hotkeys(&mut self) {
        self.hotkeys.clear();
        for (spec, command) in &self.specs {
            let Ok(hotkey) = Hotkey::from_str(spec) else {
                warn!(%spec, mode = %self.name, "Skipping hotkey that no longer resolves for current keyboard layout");
                continue;
            };
            let mut insert = |hotkey| {
                let commands = self.hotkeys.entry(hotkey).or_default();
                if !commands.contains(command) {
                    commands.push(command.clone());
                }
            };
            if hotkey.modifiers.has_generic_modifiers() {
                for modifiers in hotkey.modifiers.expand_to_specific() {
                    insert(Hotkey::new(modifiers, hotkey.key_code));
                }
            } else {
                insert(hotkey);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct BindingModes {
    modes: Vec<BindingMode>,
    active: Cell<usize>,
    enabled: bool,
}

impl BindingModes {
    pub(super) fn update(&mut self, specs: BindingModeSpecs) -> Option<String> {
        if self.modes.len() == specs.len()
            && self
                .modes
                .iter()
                .zip(&specs)
                .all(|(mode, (name, bindings))| mode.name == *name && mode.specs == *bindings)
        {
            return None;
        }
        let initial = specs.first().map_or("default", |(name, _)| name.as_str());
        let changed = (self.active_name() != initial).then(|| initial.to_owned());
        self.modes = specs
            .into_iter()
            .map(|(name, specs)| BindingMode {
                name,
                specs,
                hotkeys: HashMap::default(),
            })
            .collect();
        self.active.set(0);
        self.rebuild();
        changed
    }

    pub(super) fn enable(&mut self) -> bool {
        if self.enabled {
            return false;
        }
        self.enabled = true;
        self.rebuild()
    }

    pub(super) fn rebuild(&mut self) -> bool {
        if !self.enabled {
            return false;
        }
        for mode in &mut self.modes {
            mode.resolve_hotkeys();
        }
        trace!(
            "Updated hotkey maps for current keyboard layout: {}",
            self.modes.len()
        );
        true
    }

    pub(super) fn select(&self, name: &str) -> bool {
        let Some(index) = self.modes.iter().rposition(|mode| mode.name == name) else {
            return false;
        };
        let changed = self.active_name() != name;
        self.active.set(index);
        changed
    }

    pub(super) fn active_name(&self) -> &str {
        self.modes.get(self.active.get()).map_or("default", |mode| mode.name.as_str())
    }

    pub(super) fn commands(&self, key: &Hotkey) -> Option<&[WmCommand]> {
        self.modes.get(self.active.get())?.hotkeys.get(key).map(Vec::as_slice)
    }

    pub(super) fn has_hotkeys(&self) -> bool {
        self.modes.iter().any(|mode| !mode.hotkeys.is_empty())
    }
}
