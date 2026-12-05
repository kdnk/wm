// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use toml_edit::{Array, DocumentMut, Item, Table, TableLike};

use super::parse::parse_config_file;
use super::{Config, ConfigSource};

/// Editable source. Runtime normalization never changes this document.
#[derive(Clone)]
pub struct ConfigDocument {
    document: DocumentMut,
}

impl Default for ConfigDocument {
    fn default() -> Self {
        Self {
            document: include_str!("../../../wm.default.toml").parse().unwrap(),
        }
    }
}

impl std::fmt::Display for ConfigDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.document.fmt(f) }
}

/// A validated edit that has not been committed yet.
pub struct Edited {
    pub document: ConfigDocument,
    pub config: Config,
    pub source: ConfigSource,
}

impl ConfigDocument {
    pub fn parse(text: &str) -> anyhow::Result<Self> { Ok(Self::load(text)?.0) }

    /// Parse and validate once, returning the runtime config alongside the document.
    pub fn load(text: &str) -> anyhow::Result<(Self, Config)> {
        let mut document: DocumentMut = text.parse()?;
        if let Some(ui) = document
            .get_mut("settings")
            .and_then(|settings| settings.get_mut("ui"))
            .and_then(Item::as_table_like_mut)
        {
            ui.remove("window_borders");
        }
        let document = Self { document };
        let config = document.runtime()?;
        Ok((document, config))
    }

    pub fn read(path: &Path) -> anyhow::Result<Self> {
        Self::parse(&std::fs::read_to_string(path)?)
    }

    pub fn source(&self) -> anyhow::Result<ConfigSource> {
        Ok(parse_config_file(&self.to_string())?)
    }

    pub fn runtime(&self) -> anyhow::Result<Config> { Config::parse(&self.to_string()) }

    /// Generate from typed source using the handwritten default as the style template.
    #[cfg(test)]
    pub fn from_source(source: ConfigSource) -> anyhow::Result<Self> {
        let mut document = Self::default();
        document.update(|current| *current = source)?;
        Ok(document)
    }

    /// Transactional typed edits, including map insertion/removal and ordered rule lists.
    /// Only semantic differences are patched; omitted defaults remain omitted.
    pub fn update(&mut self, edit: impl FnOnce(&mut ConfigSource)) -> anyhow::Result<Config> {
        let edited = self.edited(|source| {
            edit(source);
            Ok(())
        })?;
        *self = edited.document;
        Ok(edited.config)
    }

    /// Apply and validate `edit` against a copy, leaving `self` untouched.
    pub fn edited(
        &self,
        edit: impl FnOnce(&mut ConfigSource) -> anyhow::Result<()>,
    ) -> anyhow::Result<Edited> {
        self.edited_from(self.source()?, edit)
    }

    /// Reuse a source just read from this document, avoiding another TOML parse.
    pub(crate) fn edited_from(
        &self,
        mut source: ConfigSource,
        edit: impl FnOnce(&mut ConfigSource) -> anyhow::Result<()>,
    ) -> anyhow::Result<Edited> {
        let before = toml::Value::try_from(&source)?;
        edit(&mut source)?;
        let after = toml::Value::try_from(&source)?;
        let mut document = self.clone();
        patch_table(
            document.document.as_table_mut(),
            before.as_table().unwrap(),
            after.as_table().unwrap(),
            "",
            None,
        )?;
        let config = document.runtime()?;
        Ok(Edited { document, config, source })
    }

    /// Apply a CLI setting addressed by its dotted TOML key.
    pub(crate) fn set(&mut self, key: &str, value: &serde_json::Value) -> anyhow::Result<Config> {
        let mut candidate = self.clone();
        let mut parts = key.split('.').peekable();
        let mut table: &mut dyn TableLike = candidate.document.as_table_mut();
        while let Some(part) = parts.next() {
            anyhow::ensure!(!part.is_empty(), "Empty config path component");
            if parts.peek().is_none() {
                let parent = key.rsplit_once('.').map_or("", |(parent, _)| parent);
                let part = document_key(table, parent, part);
                if value.is_null() {
                    remove_value(table, part);
                } else {
                    let new = value.serialize(toml_edit::ser::ValueSerializer::new())?;
                    insert_value(table, part, new);
                }
                break;
            }
            if !table.contains_key(part) {
                table.insert(part, Item::Table(Table::new()));
            }
            table = table
                .get_mut(part)
                .and_then(Item::as_table_like_mut)
                .ok_or_else(|| anyhow::anyhow!("Invalid config path: {key}"))?;
        }
        let runtime = candidate.runtime()?;
        *self = candidate;
        Ok(runtime)
    }

    pub(crate) fn resolve_path(path: &Path) -> io::Result<PathBuf> {
        let mut candidate = path.to_path_buf();
        loop {
            match candidate.canonicalize() {
                Ok(existing) => return Ok(existing),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            match candidate.read_link() {
                Ok(link) => candidate.set_file_name(link),
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(candidate),
                Err(error) => return Err(error),
            }
        }
    }

    /// Atomic replacement in the target directory, including symlink targets.
    /// Documents are validated when created or edited, so saving does not reparse.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let (target, mut file) = loop {
            let target = Self::resolve_path(path)?;
            let parent =
                target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            match tempfile::NamedTempFile::new_in(parent) {
                Ok(file) => break (target, file),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    std::fs::create_dir_all(parent)?
                }
                Err(error) => return Err(error.into()),
            }
        };
        if let Ok(metadata) = std::fs::metadata(&target) {
            file.as_file().set_permissions(metadata.permissions())?;
        }
        file.write_all(self.to_string().as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(target)?;
        Ok(())
    }
}

fn document_key<'a>(table: &dyn TableLike, parent: &str, key: &'a str) -> &'a str {
    let wrapping_keys = ["prevent_wrapping", "prevent_wrapping_around"];
    if parent == "virtual_workspaces" && wrapping_keys.contains(&key) {
        return wrapping_keys
            .into_iter()
            .find(|spelling| table.contains_key(spelling))
            .unwrap_or(key);
    }
    key
}

fn patch_table(
    table: &mut dyn TableLike,
    before: &toml::Table,
    after: &toml::Table,
    path: &str,
    position: Option<isize>,
) -> anyhow::Result<()> {
    for key in before.keys().chain(after.keys().filter(|key| !before.contains_key(*key))) {
        let old = before.get(key);
        let new = after.get(key);
        if old == new {
            continue;
        }
        let actual = document_key(table, path, key);
        let Some(new) = new else {
            remove_value(table, actual);
            continue;
        };
        if (path == "settings" && key == "default_disable" && new.as_bool() == Some(true))
            || (path == "virtual_workspaces"
                && key == "default_workspace"
                && new.as_integer() == Some(0))
        {
            remove_value(table, actual);
            continue;
        }
        if let toml::Value::Table(new_table) = new
            && path != "keys"
            && !(path.starts_with("binding_modes."))
        {
            if table.get(actual).is_none() {
                let mut child = Table::new();
                if let Some(position) = table
                    .iter()
                    .filter_map(|(_, item)| item.as_table()?.position())
                    .max()
                    .or(position)
                {
                    child.set_position(position);
                }
                table.insert(actual, Item::Table(child));
            }
            let child_position = table
                .get(actual)
                .and_then(Item::as_table)
                .and_then(Table::position)
                .or(position);
            if let Some(child) = table.get_mut(actual).and_then(Item::as_table_like_mut) {
                patch_table(
                    child,
                    old.and_then(toml::Value::as_table).unwrap_or(&toml::Table::new()),
                    new_table,
                    &if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    },
                    child_position,
                )?;
                continue;
            }
        }
        let mut value = new.serialize(toml_edit::ser::ValueSerializer::new())?;
        if let Some(array) = value.as_array_mut() {
            patch_array(
                key,
                array,
                table.get(actual).and_then(Item::as_array),
                old.and_then(toml::Value::as_array).map(Vec::as_slice).unwrap_or_default(),
                new.as_array().unwrap(),
            )?;
        }
        value.decor_mut().set_prefix(" ");
        insert_value(table, actual, value);
    }
    Ok(())
}

#[derive(PartialEq)]
enum ArrayKind {
    Inline,
    Multiline,
    WorkspaceRules,
}

fn patch_array(
    key: &str,
    array: &mut Array,
    old_array: Option<&Array>,
    before: &[toml::Value],
    after: &[toml::Value],
) -> anyhow::Result<()> {
    let kind = match key {
        "workspace_rules" => ArrayKind::WorkspaceRules,
        "workspace_names" | "app_rules" => ArrayKind::Multiline,
        _ => ArrayKind::Inline,
    };
    let workspace_sources = (kind == ArrayKind::WorkspaceRules && old_array.is_some())
        .then(|| workspace_rule_sources(before, after));

    for (index, element) in array.iter_mut().enumerate() {
        let new = &after[index];
        let source = old_array.and_then(|old_array| {
            let index = match &workspace_sources {
                Some(sources) => sources[index],
                None => before.iter().position(|old| old == new),
            }?;
            old_array.get(index).map(|element| (&before[index], element))
        });

        if let Some((old, raw)) = source {
            if old == new {
                *element = raw.clone();
                continue;
            }
            if kind == ArrayKind::WorkspaceRules
                && let Some(old_table) = raw.as_inline_table()
            {
                let mut updated = old_table.clone();
                patch_table(
                    &mut updated,
                    old.as_table().unwrap(),
                    new.as_table().unwrap(),
                    "workspace_rules",
                    None,
                )?;
                *element = toml_edit::Value::InlineTable(updated);
                continue;
            }
        }
        if kind != ArrayKind::Inline {
            element.decor_mut().set_prefix("\n\t");
        }
    }

    if kind == ArrayKind::Inline || array.is_empty() {
        return Ok(());
    }
    if let Some(old) = old_array.filter(|old| kind == ArrayKind::WorkspaceRules && !old.is_empty())
    {
        array.set_trailing(old.trailing().clone());
        array.set_trailing_comma(old.trailing_comma());
    } else {
        array.set_trailing("\n");
    }
    // Without a trailing comma, the newline before `]` can belong to the last element.
    // Drop it if a comma or the array's own trailing newline would now follow it.
    let last = array.len() - 1;
    let trailing_newline = array.trailing().as_str().is_some_and(|text| text.contains('\n'));
    for (index, element) in array.iter_mut().enumerate() {
        let blank_line_suffix = element
            .decor()
            .suffix()
            .and_then(|suffix| suffix.as_str())
            .is_some_and(|suffix| suffix.contains('\n') && suffix.chars().all(char::is_whitespace));
        if blank_line_suffix && (index < last || trailing_newline) {
            element.decor_mut().set_suffix("");
        }
    }
    Ok(())
}

fn workspace_rule_sources(before: &[toml::Value], after: &[toml::Value]) -> Vec<Option<usize>> {
    let mut matched = vec![None; after.len()];
    let mut used = vec![false; before.len()];

    for (index, new) in after.iter().enumerate() {
        let selector = new.get("workspace");
        let same_selector_count =
            before.iter().filter(|old| old.get("workspace") == selector).count()
                == after.iter().filter(|new| new.get("workspace") == selector).count();
        if let Some(old) = before.iter().enumerate().position(|(i, old)| {
            !used[i]
                && if same_selector_count {
                    old.get("workspace") == selector
                } else {
                    old == new
                        || ["layout", "display"].into_iter().any(|property| {
                            new.get(property).is_none()
                                && old.get(property).is_some()
                                && old
                                    .as_table()
                                    .unwrap()
                                    .iter()
                                    .filter(|(key, _)| key.as_str() != property)
                                    .eq(new.as_table().unwrap().iter())
                        })
                }
        }) {
            matched[index] = Some(old);
            used[old] = true;
        }
    }

    for (matched, new) in matched.iter_mut().zip(after) {
        if matched.is_none()
            && let Some(old) = before
                .iter()
                .enumerate()
                .position(|(i, old)| !used[i] && old.get("workspace") == new.get("workspace"))
        {
            *matched = Some(old);
            used[old] = true;
        }
    }
    matched
}

// Commented examples provide insertion anchors, never semantic values.
fn insert_value(table: &mut dyn TableLike, key: &str, mut value: toml_edit::Value) {
    if let Some(existing) = table.get_mut(key) {
        if let Some(old) = existing.as_value() {
            *value.decor_mut() = old.decor().clone();
        }
        *existing = Item::Value(value);
        return;
    }
    let anchor = table.iter().find_map(|(name, _)| {
        let prefix = table.key(name)?.leaf_decor().prefix()?.as_str()?;
        let mut end = 0;
        for line in prefix.split_inclusive('\n') {
            end += line.len();
            if line.trim_start().strip_prefix('#').is_some_and(|comment| {
                comment
                    .trim_start()
                    .strip_prefix(key)
                    .is_some_and(|rest| rest.trim_start().starts_with('='))
            }) {
                return Some((
                    name.to_string(),
                    prefix[..end].to_string(),
                    prefix[end..].to_string(),
                ));
            }
        }
        None
    });
    if let Some((anchor, leading, remaining)) = anchor {
        let tail: Vec<_> = table
            .iter()
            .skip_while(|(name, _)| *name != anchor)
            .map(|(name, item)| (table.key(name).unwrap().clone(), item.clone()))
            .collect();
        for (key, _) in &tail {
            table.remove(key.get());
        }
        table.insert(key, Item::Value(value));
        table.key_mut(key).unwrap().leaf_decor_mut().set_prefix(leading);
        for (mut old_key, item) in tail {
            if old_key.get() == anchor {
                old_key.leaf_decor_mut().set_prefix(remaining.clone());
            }
            table.entry_format(&old_key).or_insert(item);
        }
        return;
    }
    table.insert(key, Item::Value(value));
}

fn remove_value(table: &mut dyn TableLike, key: &str) {
    let prefix = table
        .key(key)
        .and_then(|key| key.leaf_decor().prefix())
        .and_then(|prefix| prefix.as_str())
        .unwrap_or("")
        .to_string();
    let next = table
        .iter()
        .skip_while(|(name, _)| *name != key)
        .nth(1)
        .map(|(name, _)| name.to_string());
    table.remove(key);
    if let Some(next) = next
        && !prefix.is_empty()
    {
        let mut key = table.key_mut(&next).unwrap();
        let suffix = key.leaf_decor().prefix().and_then(|prefix| prefix.as_str()).unwrap_or("");
        let combined = format!("{prefix}{suffix}");
        key.leaf_decor_mut().set_prefix(combined);
    }
}
