// Modified by kdnk for wm on 2026-12-03. Original attribution is preserved in LICENSE.
use super::{VirtualWorkspaceId, WorkspaceStore, warn_on_ignored_display_rules};
use crate::common::collections::{BTreeSet, HashMap, HashSet};
use crate::common::config::{
    LayoutSettings, MAX_WORKSPACES, VirtualWorkspaceSettings, WorkspaceMode,
};
use crate::sys::screen::SpaceId;

pub(crate) struct WorkspaceSettingsPlan {
    config: VirtualWorkspaceSettings,
    renames: Vec<(VirtualWorkspaceId, String)>,
    additions: Vec<(SpaceId, usize, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NamePolicy {
    Reload,
    Restore,
    ChangeMode(WorkspaceMode),
}

#[derive(Default)]
struct NamespaceNames {
    existing_count: usize,
    next_index: usize,
    occupied: HashSet<String>,
}

impl NamespaceNames {
    fn exact(&mut self, name: String) -> Result<String, String> {
        if self.occupied.insert(name.clone()) {
            Ok(name)
        } else {
            Err(format!(
                "Duplicate workspace name {name:?}. Workspace names must be unique."
            ))
        }
    }

    fn unique(&mut self, base: String) -> String {
        let name = available_name(base, |name| self.occupied.contains(name));
        self.occupied.insert(name.clone());
        name
    }

    fn existing_name(
        &mut self,
        policy: NamePolicy,
        config: &VirtualWorkspaceSettings,
        current: &str,
    ) -> Result<String, String> {
        let index = self.next_index;
        self.next_index += 1;
        match policy {
            NamePolicy::Restore if index < config.workspace_names.len() => {
                Ok(config.workspace_name(index))
            }
            NamePolicy::Restore | NamePolicy::ChangeMode(WorkspaceMode::Global) => {
                Ok(self.unique(current.to_owned()))
            }
            NamePolicy::Reload if index < config.workspace_names.len() => {
                self.exact(config.workspace_name(index))
            }
            NamePolicy::Reload | NamePolicy::ChangeMode(WorkspaceMode::PerDisplay) => {
                self.exact(current.to_owned())
            }
        }
    }

    fn additional_name(
        &mut self,
        policy: NamePolicy,
        config: &VirtualWorkspaceSettings,
        index: usize,
    ) -> Result<String, String> {
        let name = config.workspace_name(index);
        if policy == NamePolicy::Restore {
            Ok(name)
        } else if config.workspace_names.get(index).is_none_or(String::is_empty) {
            Ok(self.unique(name))
        } else {
            self.exact(name)
        }
    }
}

pub(super) fn available_name(base: String, mut occupied: impl FnMut(&str) -> bool) -> String {
    if !occupied(&base) {
        return base;
    }
    let mut suffix = 2;
    loop {
        let name = format!("{base} ({suffix})");
        if !occupied(&name) {
            return name;
        }
        suffix += 1;
    }
}

impl WorkspaceStore {
    pub(crate) fn plan_settings(
        &self,
        config: &VirtualWorkspaceSettings,
    ) -> Result<WorkspaceSettingsPlan, String> {
        let policy = if self.settings.mode == config.mode {
            NamePolicy::Reload
        } else {
            NamePolicy::ChangeMode(config.mode)
        };
        self.plan_names(config, policy)
    }

    pub(crate) fn plan_restore_settings(
        &self,
        config: &VirtualWorkspaceSettings,
    ) -> Result<WorkspaceSettingsPlan, String> {
        self.plan_names(config, NamePolicy::Restore)
    }

    fn plan_names(
        &self,
        config: &VirtualWorkspaceSettings,
        policy: NamePolicy,
    ) -> Result<WorkspaceSettingsPlan, String> {
        self.validate_persisted_topology()?;
        let issues = config.validate();
        if !issues.is_empty() {
            return Err(issues.join("; "));
        }

        let namespace = |space| self.namespace(config.mode, space);
        let mut scopes: HashMap<_, NamespaceNames> = HashMap::default();
        let mut populated_spaces = BTreeSet::new();
        for id in self.catalog() {
            let space = self[id].space;
            scopes.entry(namespace(space)).or_default().existing_count += 1;
            populated_spaces.insert(space);
        }
        for scope in scopes.values_mut() {
            if scope.existing_count > MAX_WORKSPACES
                && (config.mode != WorkspaceMode::Global
                    || matches!(policy, NamePolicy::ChangeMode(_)))
            {
                return Err(format!("workspace scope exceeds {MAX_WORKSPACES} workspaces"));
            }
            if policy == NamePolicy::Restore {
                // A saved custom name may collide with a configured or still-missing default.
                for index in 0..config.default_workspace_count {
                    if index < config.workspace_names.len() || index >= scope.existing_count {
                        scope.occupied.insert(config.workspace_name(index));
                    }
                }
            }
        }

        let mut renames = Vec::new();
        for id in self.catalog() {
            let workspace = &self[id];
            let scope = scopes.get_mut(&namespace(workspace.space)).unwrap();
            let name = scope.existing_name(policy, config, &workspace.name)?;
            if name != workspace.name {
                renames.push((id, name));
            }
        }
        // One shared namespace fills its deficit on the first populated native Space.
        let mut additions = Vec::new();
        for space in populated_spaces {
            let Some(mut scope) = scopes.remove(&namespace(space)) else {
                continue;
            };
            for index in scope.existing_count..config.default_workspace_count {
                let name = scope.additional_name(policy, config, index)?;
                additions.push((space, index, name));
            }
        }
        Ok(WorkspaceSettingsPlan {
            config: config.clone(),
            renames,
            additions,
        })
    }

    pub(crate) fn apply_settings(
        &mut self,
        layout_settings: &LayoutSettings,
        plan: WorkspaceSettingsPlan,
    ) {
        warn_on_ignored_display_rules(&plan.config);
        self.settings = plan.config;
        self.layout_settings = layout_settings.clone();
        for (id, name) in plan.renames {
            self[id].name = name;
        }
        for (space, index, name) in plan.additions {
            let mode = self.resolve_layout_mode_for_workspace(index, &name);
            self.insert_workspace(space, name, mode);
        }
        for space in self.initialized_spaces() {
            self.repair_activation(space);
        }
    }

    pub(crate) fn normalize_loaded_names(&mut self) {
        self.normalize_names(WorkspaceMode::PerDisplay);
    }

    pub(super) fn normalize_names(&mut self, scope: WorkspaceMode) {
        let mut earlier: HashMap<_, HashSet<String>> = HashMap::default();
        for (index, &id) in self.order.iter().enumerate() {
            let workspace = &self[id];
            let space = workspace.space;
            let names = earlier
                .entry((scope == WorkspaceMode::PerDisplay).then_some(space))
                .or_default();
            if workspace.name.is_empty() || names.contains(&workspace.name) {
                let base = if workspace.name.is_empty() {
                    format!("Workspace {}", index + 1)
                } else {
                    workspace.name.clone()
                };
                self.workspaces[id].name =
                    available_name(base, |name| self.name_exists(space, name));
            }
            names.insert(self[id].name.clone());
        }
    }
}
