// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use std::{fs, thread};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::{info, warn};

use crate::actor::config::{self as config_actor, Event as ConfigEvent};
use crate::common::config::ConfigDocument;

const DEBOUNCE: Duration = Duration::from_millis(250);

fn canonicalize_parent(file: PathBuf) -> PathBuf {
    file.ancestors()
        .skip(1)
        .find_map(|parent| {
            fs::canonicalize(parent)
                .ok()
                .map(|canonical| canonical.join(file.strip_prefix(parent).unwrap()))
        })
        .unwrap_or(file)
}

pub struct ConfigWatcher {
    file: PathBuf,
    real_file: Option<PathBuf>,
    real_file_id: Option<(u64, u64)>,
    watcher: RecommendedWatcher,
    registered_parents: HashSet<PathBuf>,
    config_tx: config_actor::Sender,
}

impl ConfigWatcher {
    pub fn spawn(config_tx: config_actor::Sender, config_path: PathBuf) {
        thread::Builder::new()
            .name("config-watcher".to_string())
            .spawn(move || {
                if let Err(e) = Self::run(config_tx, config_path) {
                    warn!("config-watcher: error: {e:?}");
                }
            })
            .expect("failed to spawn config-watcher thread");
    }

    fn watch(
        config_tx: config_actor::Sender,
        file: PathBuf,
    ) -> notify::Result<(Self, Receiver<Event>)> {
        // FSEvents reports absolute paths; preserve the final symlink itself.
        let file = canonicalize_parent(std::path::absolute(file)?);
        let (tx, rx) = channel();
        let watcher = notify::recommended_watcher(move |event| match event {
            Ok(event) => {
                let _ = tx.send(event);
            }
            Err(error) => warn!("config-watcher: notification error: {error}"),
        })?;
        let mut actor = Self {
            file,
            real_file: None,
            real_file_id: None,
            watcher,
            registered_parents: HashSet::new(),
            config_tx,
        };
        actor.refresh_watches()?;
        actor.reload_if_changed();
        Ok((actor, rx))
    }

    fn run(config_tx: config_actor::Sender, file: PathBuf) -> notify::Result<()> {
        let (mut actor, events) = Self::watch(config_tx, file)?;
        while let Ok(event) = events.recv() {
            actor.handle_event(&events, event);
            if actor.config_tx.is_closed() {
                break;
            }
        }
        Ok(())
    }

    fn handle_event(&mut self, events: &Receiver<Event>, event: Event) {
        if !self.is_relevant(&event) {
            return;
        }
        self.settle(events);
        if let Err(error) = self.refresh_watches() {
            warn!("config-watcher: failed to refresh watches: {error}");
        }
        self.reload_if_changed();
    }

    fn settle(&self, events: &Receiver<Event>) {
        let mut deadline = Instant::now() + DEBOUNCE;
        while Instant::now() < deadline {
            match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(event) if self.is_relevant(&event) => {
                    deadline = Instant::now() + DEBOUNCE;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn refresh_watches(&mut self) -> notify::Result<()> {
        let real_file = ConfigDocument::resolve_path(&self.file)
            .map(canonicalize_parent)
            .ok()
            .or_else(|| self.real_file.clone());
        // Watch directories so atomic replacements, deletions, and symlink retargeting stay visible.
        let parents: HashSet<_> = self
            .file
            .parent()
            .into_iter()
            .chain(real_file.as_deref().and_then(|p| p.parent()))
            .filter_map(|parent| parent.ancestors().find(|ancestor| ancestor.is_dir()))
            .map(PathBuf::from)
            .collect();
        for dir in parents.difference(&self.registered_parents).cloned().collect::<Vec<_>>() {
            self.watcher.watch(&dir, RecursiveMode::NonRecursive)?;
            info!("watching {:?}", dir);
            self.registered_parents.insert(dir);
        }
        for dir in self.registered_parents.difference(&parents).cloned().collect::<Vec<_>>() {
            self.watcher.unwatch(&dir)?;
            self.registered_parents.remove(&dir);
        }
        self.real_file_id = real_file
            .as_ref()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| (m.dev(), m.ino()));
        self.real_file = real_file;
        Ok(())
    }

    fn is_relevant(&self, event: &Event) -> bool {
        event.paths.iter().any(|path| {
            self.file.starts_with(path)
                || self.real_file.as_ref().is_some_and(|file| file.starts_with(path))
                || self.registered_parents.contains(path)
                || self
                    .real_file_id
                    .is_some_and(|id| fs::metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == id))
        })
    }

    fn reload_if_changed(&self) {
        let (response, result) = std::sync::mpsc::sync_channel(1);
        if self.config_tx.try_send(ConfigEvent::FileChanged(response)).is_ok()
            && let Ok(Err(error)) = result.recv()
        {
            warn!("Failed to reload config: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::actor::config::StartupConfig;
    use crate::actor::{self, reactor};
    use crate::common::config::{Config, ConfigCommand};

    struct WatchingConfig {
        actor: ConfigWatcher,
        events: Receiver<Event>,
        updates: actor::Receiver<reactor::Event>,
    }

    impl WatchingConfig {
        fn new(path: &Path) -> Self {
            let (reactor_tx, updates) = actor::channel();
            let config_tx = config_actor::ConfigActor::spawn(
                StartupConfig::read(path, true).unwrap(),
                reactor_tx,
                actor::channel().0,
            );
            let (actor, events) = ConfigWatcher::watch(config_tx, path.to_path_buf()).unwrap();
            Self { actor, events, updates }
        }

        fn query_config(&self) -> Config {
            let (response, result) = std::sync::mpsc::sync_channel(1);
            self.actor.config_tx.try_send(ConfigEvent::QueryConfig(response)).unwrap();
            result.recv().unwrap()
        }

        fn await_animate(&mut self, expected: bool) {
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                while let Ok((_, update)) = self.updates.try_recv() {
                    if let reactor::Event::ConfigUpdated(config) = update {
                        assert_eq!(config.settings.animate, expected);
                        return;
                    }
                }
                let event = self
                    .events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("filesystem changes must publish ConfigUpdated");
                self.actor.handle_event(&self.events, event);
            }
        }
    }

    fn write_config(path: &Path, animate: bool) {
        fs::write(path, format!("[settings]\nanimate = {animate}\n[keys]\n")).unwrap();
    }

    #[test]
    fn registration_applies_an_edit_made_before_the_watch_was_installed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        write_config(&path, false);
        let (reactor_tx, updates) = actor::channel();
        let config_tx = config_actor::ConfigActor::spawn(
            StartupConfig::read(&path, false).unwrap(),
            reactor_tx,
            actor::channel().0,
        );
        let (response, result) = std::sync::mpsc::sync_channel(1);
        config_tx.try_send(ConfigEvent::QueryConfig(response)).unwrap();
        assert!(!result.recv().unwrap().settings.animate);
        write_config(&path, true);
        let (actor, events) = ConfigWatcher::watch(config_tx, path.clone()).unwrap();
        let mut watching = WatchingConfig { actor, events, updates };
        watching.await_animate(true);
        write_config(&path, false);
        watching.await_animate(false);
    }

    #[test]
    fn save_notification_preserves_an_edit_made_after_the_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        write_config(&path, false);
        let mut watching = WatchingConfig::new(&path);
        let tx = watching.actor.config_tx.clone();
        let apply = |cmd| {
            let (response, result) = std::sync::mpsc::sync_channel(1);
            tx.try_send(ConfigEvent::ApplyConfig { cmd, response }).unwrap();
            result.recv().unwrap().unwrap();
        };
        apply(ConfigCommand::SetAnimate(true));
        apply(ConfigCommand::SaveConfig);
        apply(ConfigCommand::SetAnimate(false));
        watching.await_animate(true);
        watching.await_animate(false);

        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let event = watching
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if watching.actor.is_relevant(&event) {
                watching.actor.handle_event(&watching.events, event);
                break;
            }
        }
        assert!(!watching.query_config().settings.animate);
        assert!(watching.updates.try_recv().is_err());

        apply(ConfigCommand::ReloadConfig);
        watching.await_animate(true);
    }

    #[test]
    fn reloads_after_missing_parent_directories_are_created() {
        let directory = tempfile::Builder::new()
            .prefix("wm-config-watcher-")
            .tempdir_in("/tmp")
            .unwrap();
        let path = directory.path().join("new/settings/config.toml");
        let mut config = WatchingConfig::new(&path);

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_config(&path, true);
        config.await_animate(true);

        write_config(&path, false);
        config.await_animate(false);
    }

    #[test]
    fn reloads_when_a_dangling_symlink_target_is_created() {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let config_dir = directory.path().join("config");
        let dotfiles = directory.path().join("dotfiles");
        fs::create_dir(&config_dir).unwrap();
        fs::create_dir(&dotfiles).unwrap();
        let link = config_dir.join("config.toml");
        let target = dotfiles.join("wm/config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut config = WatchingConfig::new(&link);

        fs::create_dir(dotfiles.join("wm")).unwrap();
        write_config(&target, true);
        config.await_animate(true);

        write_config(&target, false);
        config.await_animate(false);
        assert!(link.is_symlink());
    }

    #[test]
    fn reloads_atomic_replacements_and_retargeted_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first/config.toml");
        let second = directory.path().join("second/config.toml");
        fs::create_dir(first.parent().unwrap()).unwrap();
        fs::create_dir(second.parent().unwrap()).unwrap();
        write_config(&first, false);
        write_config(&second, false);
        let path = directory.path().join("config.toml");
        std::os::unix::fs::symlink(&first, &path).unwrap();
        let mut config = WatchingConfig::new(&path);

        let replacement = first.with_file_name("replacement.toml");
        write_config(&replacement, true);
        fs::rename(replacement, &first).unwrap();
        config.await_animate(true);

        let replacement = path.with_file_name("replacement-link");
        std::os::unix::fs::symlink(&second, &replacement).unwrap();
        fs::rename(replacement, &path).unwrap();
        config.await_animate(false);

        let replacement = second.with_file_name("replacement.toml");
        write_config(&replacement, true);
        fs::rename(replacement, &second).unwrap();
        config.await_animate(true);
    }
}
