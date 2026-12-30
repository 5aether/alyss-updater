use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    Context, Div, FontWeight, IntoElement, Render, ScrollHandle, Stateful, Window, div, img,
    linear_color_stop, linear_gradient, px, relative, rgb, rgba,
};

use crate::assets::{AppImage, rendered_image};
use crate::progress::{TaskProgress, format_bytes, format_eta, format_speed};
use crate::releases::{ReleasesState, fetch_releases};
use crate::runner::{
    ImageCheck, RunControl, RunEvent, check_image_update, kill_group, run_update,
};
use crate::sources::{Container, Source, SourceKey, build_sources, distrobox_containers, which};
use crate::theme::{Theme, read_mandara_theme, refresh_theme, t};
use crate::ui::{ButtonKind, button, overlay};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Screen {
    Main,
    Settings,
    ImageStaged,
    ImageLatest,
    Select,
    Progress,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RunStatus {
    Idle,
    Running,
    Finished,
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SourceRunState {
    Pending,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Clone)]
pub(crate) struct JobSource {
    pub(crate) key: SourceKey,
    pub(crate) name: String,
    pub(crate) desc: String,
    pub(crate) state: SourceRunState,
    pub(crate) progress: TaskProgress,
    pub(crate) changed: bool,
    pub(crate) error: Option<String>,
}

impl JobSource {
    fn pending(key: SourceKey, name: String, desc: String) -> Self {
        Self {
            key,
            name,
            desc,
            state: SourceRunState::Pending,
            progress: TaskProgress::default(),
            changed: false,
            error: None,
        }
    }
}

pub(crate) struct AppView {
    pub(crate) screen: Screen,
    pub(crate) checking: bool,
    /// When true the system image cannot be selected in the checklist.
    pub(crate) image_locked: bool,
    image_lock_status: String,
    sources: Vec<Source>,
    selected: Vec<bool>,
    containers: Vec<Container>,
    select_scroll: ScrollHandle,
    status: RunStatus,
    logs: Vec<String>,
    job_title: String,
    pub(crate) job_sources: Vec<JobSource>,
    show_details: bool,
    job_started: Instant,
    job_scroll: ScrollHandle,
    last_result: Option<String>,
    reboot_needed: bool,
    reboot_prompt: bool,
    expanded_release: Option<usize>,
    settings_auto_updates: bool,
    settings_auto_check: bool,
    settings_stable: bool,
    settings_orig_auto_updates: bool,
    settings_orig_auto_check: bool,
    settings_orig_stable: bool,
    settings_loaded: bool,
    /// Channel before a switch job started, restored if the switch is cancelled or fails.
    switch_previous_stable: Option<bool>,
    releases: ReleasesState,
    releases_scroll: ScrollHandle,
    scroll: ScrollHandle,
    ctrl: Arc<RunControl>,
}

impl AppView {
    pub(crate) fn new() -> Self {
        Self {
            screen: Screen::Main,
            checking: false,
            image_locked: false,
            image_lock_status: String::new(),
            sources: Vec::new(),
            selected: Vec::new(),
            containers: Vec::new(),
            select_scroll: ScrollHandle::new(),
            status: RunStatus::Idle,
            logs: Vec::new(),
            job_title: String::new(),
            job_sources: Vec::new(),
            show_details: false,
            job_started: Instant::now(),
            job_scroll: ScrollHandle::new(),
            last_result: None,
            reboot_needed: false,
            reboot_prompt: false,
            expanded_release: None,
            settings_auto_updates: false,
            settings_auto_check: true,
            settings_stable: true,
            settings_orig_auto_updates: false,
            settings_orig_auto_check: true,
            settings_orig_stable: true,
            settings_loaded: false,
            switch_previous_stable: None,
            releases: ReleasesState::Loading,
            releases_scroll: ScrollHandle::new(),
            scroll: ScrollHandle::new(),
            ctrl: Arc::new(RunControl {
                cancel: AtomicBool::new(false),
                pgid: Mutex::new(None),
            }),
        }
    }

    fn source_selectable(&self, source: &Source) -> bool {
        source.available && !(source.key == SourceKey::Image && self.image_locked)
    }

    fn open_select(&mut self, cx: &mut Context<Self>) {
        self.image_locked = false;
        self.image_lock_status.clear();
        self.open_select_inner(cx);
    }

    /// Open the checklist with the system image locked (not selectable).
    fn open_select_locked(&mut self, status: &str, cx: &mut Context<Self>) {
        self.image_locked = true;
        self.image_lock_status = status.to_string();
        self.open_select_inner(cx);
    }

    fn open_select_inner(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, RunStatus::Idle) {
            return;
        }
        self.sources = build_sources(&self.containers);
        self.selected = self
            .sources
            .iter()
            .map(|s| self.source_selectable(s))
            .collect();
        self.select_scroll = ScrollHandle::new();
        self.screen = Screen::Select;
        cx.notify();
        // Pick up containers added or removed since the last check.
        self.load_containers(cx);
    }

    /// Check the system image first, then show the right popup or checklist.
    fn check_updates(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, RunStatus::Idle) || self.checking {
            return;
        }
        if which("bootc").is_none() {
            self.open_select(cx);
            return;
        }
        self.checking = true;
        self.last_result = None;
        cx.notify();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(check_image_update());
        });
        cx.spawn(async move |this, cx| {
            let mut result: Option<Result<ImageCheck, String>> = None;
            while result.is_none() {
                match rx.try_recv() {
                    Ok(r) => result = Some(r),
                    Err(TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                    }
                    Err(TryRecvError::Disconnected) => {
                        result = Some(Err("Could not check the system image.".to_string()));
                    }
                }
            }
            let result = result.unwrap();
            let _ = this.update(cx, |view, cx| {
                view.checking = false;
                match result {
                    Ok(ImageCheck::Staged) => {
                        view.screen = Screen::ImageStaged;
                        cx.notify();
                    }
                    Ok(ImageCheck::Available) => view.open_select(cx),
                    Ok(ImageCheck::UpToDate) => {
                        view.screen = Screen::ImageLatest;
                        cx.notify();
                    }
                    Err(err) => {
                        view.last_result = Some(err);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Rebuild the source list, keeping the current selections by key.
    fn rebuild_select_sources(&mut self) {
        let old: Vec<(SourceKey, bool)> = self
            .sources
            .iter()
            .zip(self.selected.iter())
            .filter(|(s, _)| s.available)
            .map(|(s, sel)| (s.key, *sel))
            .collect();
        let sources = build_sources(&self.containers);
        let locked = self.image_locked;
        let selected = sources
            .iter()
            .map(|s| {
                let selectable = s.available && !(s.key == SourceKey::Image && locked);
                match old.iter().find(|(key, _)| *key == s.key) {
                    Some((_, was_selected)) => *was_selected && selectable,
                    None => selectable,
                }
            })
            .collect();
        self.sources = sources;
        self.selected = selected;
    }

    /// List distrobox containers and their package managers in the background.
    pub(crate) fn load_containers(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(distrobox_containers());
        });
        cx.spawn(async move |this, cx| {
            let mut result: Option<Vec<Container>> = None;
            while result.is_none() {
                match rx.try_recv() {
                    Ok(list) => result = Some(list),
                    Err(TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(100))
                            .await;
                    }
                    Err(TryRecvError::Disconnected) => result = Some(Vec::new()),
                }
            }
            let containers = result.unwrap();
            let _ = this.update(cx, |view, cx| {
                let changed = view.containers.len() != containers.len()
                    || view
                        .containers
                        .iter()
                        .zip(containers.iter())
                        .any(|(a, b)| a.name != b.name || a.pm != b.pm || a.status != b.status);
                view.containers = containers;
                if changed && matches!(view.screen, Screen::Select) {
                    view.rebuild_select_sources();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_select(&mut self, cx: &mut Context<Self>) {
        self.screen = Screen::Main;
        cx.notify();
    }

    fn close_popup(&mut self, cx: &mut Context<Self>) {
        if matches!(self.screen, Screen::ImageStaged | Screen::ImageLatest) {
            self.screen = Screen::Main;
            cx.notify();
        }
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        if !self.settings_loaded {
            let settings = crate::settings::load_settings();
            self.settings_auto_updates = settings.auto_updates;
            self.settings_auto_check = settings.auto_check;
            self.settings_stable = settings.stable;
            self.settings_orig_auto_updates = settings.auto_updates;
            self.settings_orig_auto_check = settings.auto_check;
            self.settings_orig_stable = settings.stable;
            self.settings_loaded = true;
        }
        self.screen = Screen::Settings;
        cx.notify();
    }

    pub(crate) fn load_settings(&mut self, cx: &mut Context<Self>) {
        let settings = crate::settings::load_settings();
        self.settings_auto_updates = settings.auto_updates;
        self.settings_auto_check = settings.auto_check;
        self.settings_stable = settings.stable;
        self.settings_orig_auto_updates = settings.auto_updates;
        self.settings_orig_auto_check = settings.auto_check;
        self.settings_orig_stable = settings.stable;
        self.settings_loaded = true;
        cx.notify();
    }

    fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.screen = Screen::Main;
        cx.notify();
    }

    fn toggle_auto_updates(&mut self, cx: &mut Context<Self>) {
        self.settings_auto_updates = !self.settings_auto_updates;
        cx.notify();
    }

    fn toggle_auto_check(&mut self, cx: &mut Context<Self>) {
        self.settings_auto_check = !self.settings_auto_check;
        cx.notify();
    }

    fn settings_changed(&self) -> bool {
        self.settings_auto_updates != self.settings_orig_auto_updates
            || self.settings_auto_check != self.settings_orig_auto_check
            || self.settings_stable != self.settings_orig_stable
    }

    fn update_also(&mut self, cx: &mut Context<Self>) {
        self.open_select_locked("already downloaded · reboot to apply", cx);
    }

    fn update_others(&mut self, cx: &mut Context<Self>) {
        self.open_select_locked("already up to date", cx);
    }

    fn start_update(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, RunStatus::Idle) {
            return;
        }
        let chosen: Vec<SourceKey> = self
            .sources
            .iter()
            .zip(self.selected.iter())
            .filter(|(s, sel)| **sel && self.source_selectable(s))
            .map(|(s, _)| s.key)
            .collect();
        if chosen.is_empty() {
            return;
        }

        let job_sources: Vec<JobSource> = self
            .sources
            .iter()
            .filter(|source| chosen.contains(&source.key) && self.source_selectable(source))
            .map(|source| {
                JobSource::pending(source.key, source.name.clone(), source.desc.clone())
            })
            .collect();
        let sources = self.sources.clone();
        self.run_job(
            cx,
            "Updating your system".to_string(),
            job_sources,
            move |ctrl, tx| {
                run_update(chosen, sources, ctrl, tx);
            },
        );
    }

    fn apply_log(&mut self, text: String, replace: bool) {
        if replace {
            if let Some(last) = self.logs.last_mut() {
                *last = text;
            } else if !text.is_empty() {
                self.logs.push(text);
            }
        } else if !text.trim().is_empty() {
            self.logs.push(text);
            if self.logs.len() > 1500 {
                let extra = self.logs.len() - 1500;
                self.logs.drain(..extra);
            }
        }
    }

    /// Open the progress popup and run a job in it.
    fn run_job<F>(
        &mut self,
        cx: &mut Context<Self>,
        title: String,
        job_sources: Vec<JobSource>,
        worker: F,
    ) where
        F: FnOnce(Arc<RunControl>, mpsc::Sender<RunEvent>) + Send + 'static,
    {
        if !matches!(self.status, RunStatus::Idle) {
            return;
        }
        let ctrl = self.ctrl.clone();
        ctrl.cancel.store(false, Ordering::SeqCst);
        *ctrl.pgid.lock().unwrap() = None;

        self.status = RunStatus::Running;
        self.logs.clear();
        self.job_title = title;
        self.job_sources = job_sources;
        self.last_result = None;
        self.reboot_needed = false;
        self.reboot_prompt = false;
        self.switch_previous_stable = None;
        self.screen = Screen::Progress;
        self.scroll = ScrollHandle::new();
        self.job_scroll = ScrollHandle::new();
        self.job_started = Instant::now();
        cx.notify();

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || worker(ctrl, tx));

        cx.spawn(async move |this, cx| {
            let mut done = false;
            while !done {
                loop {
                    match rx.try_recv() {
                        Ok(RunEvent::Log { text, replace }) => {
                            let _ = this.update(cx, |view, cx| {
                                view.apply_log(text, replace);
                                view.scroll.scroll_to_bottom();
                                cx.notify();
                            });
                        }
                        Ok(RunEvent::SourceStarted { key, name, desc }) => {
                            let _ = this.update(cx, |view, cx| {
                                if let Some(source) =
                                    view.job_sources.iter_mut().find(|source| source.key == key)
                                {
                                    source.name = name;
                                    source.desc = desc;
                                    source.state = SourceRunState::Running;
                                    source.error = None;
                                    source.changed = false;
                                } else {
                                    view.job_sources.push(JobSource {
                                        key,
                                        name,
                                        desc,
                                        state: SourceRunState::Running,
                                        progress: TaskProgress::default(),
                                        changed: false,
                                        error: None,
                                    });
                                }
                                cx.notify();
                            });
                        }
                        Ok(RunEvent::SourceProgress { key, progress }) => {
                            let _ = this.update(cx, |view, cx| {
                                if let Some(source) =
                                    view.job_sources.iter_mut().find(|source| source.key == key)
                                {
                                    source.progress = progress;
                                }
                                cx.notify();
                            });
                        }
                        Ok(RunEvent::SourceFinished {
                            key,
                            changed,
                            error,
                        }) => {
                            let _ = this.update(cx, |view, cx| {
                                if let Some(source) =
                                    view.job_sources.iter_mut().find(|source| source.key == key)
                                {
                                    source.changed = changed;
                                    source.state = if error.is_some() {
                                        SourceRunState::Failed
                                    } else {
                                        SourceRunState::Done
                                    };
                                    source.error = error;
                                    source.progress.indeterminate = false;
                                    if source.state == SourceRunState::Done {
                                        source.progress.percent = Some(100.0);
                                        if source.progress.steps_total > 0 {
                                            source.progress.steps_done =
                                                source.progress.steps_total;
                                        }
                                    }
                                }
                                cx.notify();
                            });
                        }
                        Ok(RunEvent::Done {
                            cancelled,
                            failed,
                            image_updated,
                        }) => {
                            let _ = this.update(cx, |view, cx| {
                                view.handle_done(cancelled, failed, image_updated, cx);
                                view.scroll.scroll_to_bottom();
                                cx.notify();
                            });
                            done = true;
                            break;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            let _ = this.update(cx, |view, cx| {
                                view.handle_done(true, Vec::new(), false, cx);
                                cx.notify();
                            });
                            done = true;
                            break;
                        }
                    }
                }
                if !done {
                    cx.background_executor()
                        .timer(Duration::from_millis(40))
                        .await;
                }
            }
        })
        .detach();

        // Repaint timer so the progress animations move while the job runs.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                let still_running = this
                    .update(cx, |view, cx| {
                        let running = matches!(view.status, RunStatus::Running);
                        if running {
                            cx.notify();
                        }
                        running
                    })
                    .unwrap_or(false);
                if !still_running {
                    break;
                }
            }
        })
        .detach();
    }

    /// Apply the settings. Toggles are applied silently. A version change
    /// opens the terminal window with the switch logs.
    fn apply_settings(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, RunStatus::Idle) || !self.settings_changed() {
            return;
        }
        let auto_updates = if self.settings_auto_updates != self.settings_orig_auto_updates {
            Some(self.settings_auto_updates)
        } else {
            None
        };
        let auto_check = if self.settings_auto_check != self.settings_orig_auto_check {
            Some(self.settings_auto_check)
        } else {
            None
        };
        let version = if self.settings_stable != self.settings_orig_stable {
            Some(self.settings_stable)
        } else {
            None
        };
        let previous_stable = self.settings_orig_stable;
        let new_settings = crate::settings::Settings {
            auto_updates: self.settings_auto_updates,
            auto_check: self.settings_auto_check,
            stable: self.settings_stable,
        };
        let save_error = crate::settings::save_settings(&new_settings).err();
        self.settings_orig_auto_updates = self.settings_auto_updates;
        self.settings_orig_auto_check = self.settings_auto_check;
        self.settings_orig_stable = self.settings_stable;
        if version.is_some() {
            // Show the releases of the newly selected channel.
            self.load_releases(cx);
        }
        cx.notify();

        if auto_updates.is_none() && auto_check.is_none() && version.is_none() {
            return;
        }

        if let Some(stable) = version {
            let target = if stable { "Stable" } else { "Unstable" };
            self.run_job(
                cx,
                format!("Switching to Alyss {target}"),
                Vec::new(),
                move |ctrl, tx| {
                    if let Some(err) = save_error {
                        let _ = tx.send(RunEvent::Log {
                            text: format!("✗ Could not save settings: {err}"),
                            replace: false,
                        });
                    }
                    if let Some(enabled) = auto_updates {
                        if let Err(err) = crate::settings::apply_auto_updates(enabled) {
                            let _ = tx.send(RunEvent::Log {
                                text: format!("✗ {err}"),
                                replace: false,
                            });
                        }
                    }
                    if let Some(enabled) = auto_check {
                        if let Err(err) = crate::settings::apply_auto_check(enabled) {
                            let _ = tx.send(RunEvent::Log {
                                text: format!("✗ {err}"),
                                replace: false,
                            });
                        }
                    }
                    crate::runner::run_switch(stable, ctrl, tx);
                },
            );
            self.switch_previous_stable = Some(previous_stable);
        } else {
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let mut errors = Vec::new();
                if let Some(err) = save_error {
                    errors.push(format!("Could not save settings: {err}"));
                }
                if let Some(enabled) = auto_updates {
                    if let Err(err) = crate::settings::apply_auto_updates(enabled) {
                        errors.push(err);
                    }
                }
                if let Some(enabled) = auto_check {
                    if let Err(err) = crate::settings::apply_auto_check(enabled) {
                        errors.push(err);
                    }
                }
                let _ = tx.send(errors);
            });
            cx.spawn(async move |this, cx| {
                let mut result: Option<Vec<String>> = None;
                while result.is_none() {
                    match rx.try_recv() {
                        Ok(errors) => result = Some(errors),
                        Err(TryRecvError::Empty) => {
                            cx.background_executor()
                                .timer(Duration::from_millis(50))
                                .await;
                        }
                        Err(TryRecvError::Disconnected) => {
                            result = Some(vec!["Could not apply the settings.".to_string()]);
                        }
                    }
                }
                let errors = result.unwrap();
                let _ = this.update(cx, |view, cx| {
                    if errors.is_empty() {
                        view.last_result = Some("Settings applied.".into());
                    } else {
                        view.last_result =
                            Some(format!("Could not apply settings: {}", errors.join(", ")));
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn handle_done(
        &mut self,
        cancelled: bool,
        failed: Vec<String>,
        image_updated: bool,
        cx: &mut Context<Self>,
    ) {
        let is_switch = self.job_title.starts_with("Switching");
        if cancelled {
            self.status = RunStatus::Cancelled;
            self.last_result = Some(if is_switch {
                "Switch canceled.".into()
            } else {
                "Update canceled.".into()
            });
            self.reboot_needed = false;
            for source in self.job_sources.iter_mut() {
                if source.state == SourceRunState::Running {
                    source.state = SourceRunState::Cancelled;
                }
            }
            if is_switch {
                self.restore_previous_channel(cx);
            }
        } else if failed.is_empty() {
            self.status = RunStatus::Finished;
            self.switch_previous_stable = None;
            let any_changed = self.job_sources.iter().any(|source| source.changed);
            self.last_result = Some(if is_switch {
                "System switched. Reboot to use the new version.".into()
            } else if any_changed {
                "Update finished.".into()
            } else {
                "All selected sources are up to date.".into()
            });
            self.reboot_needed = image_updated;
        } else {
            self.status = RunStatus::Finished;
            self.last_result = Some(format!("Finished with errors: {}", failed.join(", ")));
            self.reboot_needed = image_updated;
            if is_switch {
                self.restore_previous_channel(cx);
            }
        }
    }

    /// Put the update channel back when a switch was cancelled or failed.
    fn restore_previous_channel(&mut self, cx: &mut Context<Self>) {
        let Some(previous) = self.switch_previous_stable.take() else {
            return;
        };
        if self.settings_stable != previous || self.settings_orig_stable != previous {
            self.settings_stable = previous;
            self.settings_orig_stable = previous;
            let settings = crate::settings::Settings {
                auto_updates: self.settings_auto_updates,
                auto_check: self.settings_auto_check,
                stable: previous,
            };
            let _ = crate::settings::save_settings(&settings);
            self.load_releases(cx);
        }
    }

    fn cancel_update(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, RunStatus::Running) {
            return;
        }
        // The worker thread sees this flag within ~30 ms, kills the running
        // command, prints "Update canceled." and reports Done.
        self.ctrl.cancel.store(true, Ordering::SeqCst);
        cx.notify();
    }

    fn finish_update(&mut self, cx: &mut Context<Self>) {
        if matches!(self.status, RunStatus::Running) {
            return;
        }
        self.screen = Screen::Main;
        self.status = RunStatus::Idle;
        self.reboot_prompt = self.reboot_needed;
        cx.notify();
    }

    pub(crate) fn load_releases(&mut self, cx: &mut Context<Self>) {
        self.releases = ReleasesState::Loading;
        self.expanded_release = None;
        cx.notify();
        let stable = self.settings_stable;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(fetch_releases(stable));
        });
        cx.spawn(async move |this, cx| {
            let mut result: Option<Result<Vec<crate::releases::Release>, String>> = None;
            while result.is_none() {
                match rx.try_recv() {
                    Ok(r) => result = Some(r),
                    Err(TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                    }
                    Err(TryRecvError::Disconnected) => {
                        result = Some(Err("Could not load releases from GitHub.".to_string()));
                    }
                }
            }
            let state = match result.unwrap() {
                Ok(list) => ReleasesState::Loaded(list),
                Err(err) => ReleasesState::Failed(err),
            };
            let _ = this.update(cx, |view, cx| {
                view.releases = state;
                cx.notify();
            });
        })
        .detach();
    }

    /// Follow Mandara's generated GTK colors and update the UI when they change.
    pub(crate) fn watch_theme(&mut self, cx: &mut Context<Self>) {
        refresh_theme();
        cx.spawn(async move |this, cx| {
            let mut current = t();
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(2))
                    .await;
                let next = read_mandara_theme().unwrap_or_else(Theme::default_palette);
                if next != current {
                    current = next;
                    crate::theme::set_theme(next);
                    let _ = this.update(cx, |_view, cx| cx.notify());
                }
            }
        })
        .detach();
    }

    fn dismiss_reboot_prompt(&mut self, cx: &mut Context<Self>) {
        self.reboot_prompt = false;
        cx.notify();
    }

    fn reboot_now(&mut self, cx: &mut Context<Self>) {
        let mut cmd = Command::new("systemctl");
        cmd.arg("reboot");
        if let Err(err) = cmd.spawn() {
            self.last_result = Some(format!("Could not reboot: {err}"));
        } else {
            self.last_result = Some("Reboot requested.".into());
        }
        self.reboot_prompt = false;
        self.screen = Screen::Main;
        cx.notify();
    }
}

impl Drop for AppView {
    fn drop(&mut self) {
        self.ctrl.cancel.store(true, Ordering::SeqCst);
        if let Some(pid) = *self.ctrl.pgid.lock().unwrap() {
            kill_group(pid, libc::SIGKILL);
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

impl AppView {
    fn render_main(&self, scale: f32, cx: &mut Context<Self>) -> Div {
        let busy = !matches!(self.status, RunStatus::Idle);
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .gap_4()
            .px_6()
            .pt_6()
            .pb_4()
            .bg(rgba(t().bg))
            .text_color(rgba(t().text))
            .child(
                div()
                    .w_full()
                    .max_w(px(680.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_5()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_5()
                            .child(img(rendered_image(AppImage::Icon, 92.0, scale)).size(px(92.0)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_3xl()
                                            .font_weight(FontWeight::BOLD)
                                            .child("Alyss Updater"),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(rgba(t().dim))
                                            .child("Update all of your system in a second."),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(button(
                                "update-button",
                                "Check Updates",
                                ButtonKind::Primary,
                                !busy && !self.checking,
                                cx.listener(|this, _ev, _window, cx| this.check_updates(cx)),
                            ))
                            .child(
                                div()
                                    .id("settings-button")
                                    .size(px(40.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_xl()
                                    .border_1()
                                    .border_color(rgba(t().border))
                                    .bg(rgba(t().panel))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgba(t().panel_hover)))
                                    .on_click(cx.listener(|this, _ev, _window, cx| this.open_settings(cx)))
                                    .child(img(rendered_image(AppImage::Settings, 20.0, scale)).size(px(20.0))),
                            ),
                    ),
            );

        if self.checking {
            root = root.child(
                div()
                    .mt_2()
                    .text_sm()
                    .text_color(rgba(t().dim))
                    .child("Checking for updates…"),
            );
        }

        if let Some(result) = self.last_result.clone() {
            let color = if result.starts_with("Finished with errors")
                || result.starts_with("Could not")
            {
                t().red
            } else {
                t().dim
            };
            root = root.child(div().mt_2().text_sm().text_color(rgb(color)).child(result));
        }

        if self.reboot_prompt {
            root = root.child(
                div()
                    .mt_3()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .p_3()
                    .rounded_xl()
                    .border_1()
                    .border_color(rgba(t().yellow_border))
                    .bg(rgba(t().yellow_bg))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgba(t().yellow))
                            .child("A reboot is recommended to use the new system image."),
                    )
                    .child(button(
                        "reboot-later",
                        "Later",
                        ButtonKind::Secondary,
                        true,
                        cx.listener(|this, _ev, _window, cx| this.dismiss_reboot_prompt(cx)),
                    ))
                    .child(button(
                        "reboot-now",
                        "Reboot now",
                        ButtonKind::Primary,
                        true,
                        cx.listener(|this, _ev, _window, cx| this.reboot_now(cx)),
                    )),
            );
        }

        let mut releases_list = div()
            .id("releases-list")
            .w_full()
            .max_w(px(680.0))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .overflow_y_scroll()
            .track_scroll(&self.releases_scroll.clone());

        match &self.releases {
            ReleasesState::Loading => {
                releases_list = releases_list.child(
                    div()
                        .text_sm()
                        .text_color(rgba(t().dim))
                        .child("Loading releases…"),
                );
            }
            ReleasesState::Failed(err) => {
                releases_list = releases_list.child(
                    div().text_sm().text_color(rgba(t().dim)).child(err.clone()),
                );
            }
            ReleasesState::Loaded(list) => {
                if list.is_empty() {
                    releases_list = releases_list.child(
                        div()
                            .text_sm()
                            .text_color(rgba(t().dim))
                            .child("No releases found."),
                    );
                }
                for (index, release) in list.iter().enumerate() {
                    let expanded = self.expanded_release == Some(index);
                    let title = if release.name.is_empty() {
                        release.tag.clone()
                    } else {
                        release.name.clone()
                    };
                    let mut card = div()
                        .id(("release-card", index))
                        .flex()
                        .flex_col()
                        .rounded_xl()
                        .border_1()
                        .border_color(rgba(if expanded { t().border_strong } else { t().border }))
                        .bg(rgba(if expanded { t().panel_hover } else { t().panel }))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgba(t().panel_hover)))
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.expanded_release = if this.expanded_release == Some(index) {
                                None
                            } else {
                                Some(index)
                            };
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .px(px(14.0))
                                .py(px(10.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .font_weight(FontWeight::BOLD)
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgba(t().dim))
                                        .child(release.date.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgba(t().dim))
                                        .child(if expanded { "▾" } else { "▸" }),
                                ),
                        );
                    if expanded {
                        let mut details = div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .px(px(14.0))
                            .pb(px(12.0))
                            .pt(px(2.0));
                        if !release.tag.is_empty() && release.tag != release.name {
                            details = details.child(
                                div()
                                    .text_xs()
                                    .text_color(rgba(t().accent_hover))
                                    .child(release.tag.clone()),
                            );
                        }
                        for line in release.body.lines() {
                            let text = if line.trim().is_empty() {
                                " ".to_string()
                            } else {
                                line.trim_end().to_string()
                            };
                            details = details
                                .child(div().text_sm().text_color(rgba(t().dim)).child(text));
                        }
                        card = card.child(details);
                    }
                    releases_list = releases_list.child(card);
                }
            }
        }

        let root = root
            .child(
                div()
                    .w_full()
                    .max_w(px(680.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::BOLD)
                            .child("Releases"),
                    ),
            )
            .child(releases_list);

        root
    }

    fn render_select(&mut self, scale: f32, cx: &mut Context<Self>) -> Div {
        let available_count = self.sources.iter().filter(|s| s.available).count();
        let selected_count = self
            .sources
            .iter()
            .zip(self.selected.iter())
            .filter(|(s, sel)| s.available && **sel)
            .count();

        let scroll = self.select_scroll.clone();
        let mut list = div().flex().flex_col().gap_2().w_full();

        for index in 0..self.sources.len() {
            let source = self.sources[index].clone();
            let selectable = source.available && !(source.key == SourceKey::Image && self.image_locked);
            let is_selected = self.selected[index] && selectable;

            let checkbox = if selectable && is_selected {
                div()
                    .size(px(22.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_xl()
                    .border_1()
                    .border_color(rgba(t().accent))
                    .bg(rgba(t().accent))
                    .text_color(rgba(t().accent_fg))
                    .text_sm()
                    .child("✓")
            } else {
                div()
                    .size(px(22.0))
                    .rounded_xl()
                    .border_1()
                    .border_color(rgba(if selectable { t().border_strong } else { t().border }))
                    .bg(rgba(t().check_off))
            };

            let name_color = if selectable { t().text } else { t().dim };
            let desc_color = if selectable { t().dim } else { t().dim_faint };

            let mut card = div()
                .id(("source-card", index))
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .p_3()
                .rounded_xl()
                .border_1()
                .border_color(rgba(t().border))
                .bg(rgba(t().panel))
                .child(checkbox)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgba(name_color))
                                .child(source.name.clone()),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgba(desc_color))
                                .child(source.desc.clone()),
                        ),
                );

            // Show the status when the source is not available or is locked.
            let status_text = if !source.available {
                Some(source.status.clone())
            } else if source.key == SourceKey::Image && self.image_locked {
                Some(self.image_lock_status.clone())
            } else {
                None
            };
            if let Some(text) = status_text {
                card = card.child(
                    div()
                        .text_xs()
                        .text_color(rgba(t().dim))
                        .child(text),
                );
            }

            let card = if selectable {
                card.cursor_pointer()
                    .hover(|s| s.bg(rgba(t().panel_hover)))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.selected[index] = !this.selected[index];
                        cx.notify();
                    }))
            } else {
                card
            };

            list = list.child(card);
        }

        div()
            .w(px(580.0))
            .max_w_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_6()
            .text_color(rgba(t().text))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(img(rendered_image(AppImage::Icon, 40.0, scale)).size(px(40.0)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(FontWeight::BOLD)
                                    .child("Choose what to update"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgba(t().dim))
                                    .child("Alyss Updater — select the sources to update."),
                            ),
                    ),
            )
            .child(
                div()
                    .id("select-list")
                    .w_full()
                    .max_h(px(400.0))
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .child(list),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgba(t().dim))
                            .child(format!(
                                "{selected_count} of {available_count} available sources selected"
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(button(
                                "selection-cancel",
                                "Cancel",
                                ButtonKind::Secondary,
                                true,
                                cx.listener(|this, _ev, _window, cx| this.close_select(cx)),
                            ))
                            .child(button(
                                "selection-start",
                                "Start the update",
                                ButtonKind::Primary,
                                selected_count > 0,
                                cx.listener(|this, _ev, _window, cx| this.start_update(cx)),
                            )),
                    ),
            )
    }

    fn render_image_staged(&self, scale: f32, cx: &mut Context<Self>) -> Div {
        div()
            .w(px(520.0))
            .max_w_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_6()
            .text_color(rgba(t().text))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(img(rendered_image(AppImage::Icon, 40.0, scale)).size(px(40.0)))
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .child("System image already downloaded"),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgba(t().dim))
                    .child("The new system image is already downloaded. Reboot to apply it."),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_3()
                    .child(button(
                        "staged-close",
                        "Close",
                        ButtonKind::Secondary,
                        true,
                        cx.listener(|this, _ev, _window, cx| this.close_popup(cx)),
                    ))
                    .child(button(
                        "staged-reboot",
                        "Reboot now",
                        ButtonKind::Secondary,
                        true,
                        cx.listener(|this, _ev, _window, cx| this.reboot_now(cx)),
                    ))
                    .child(button(
                        "staged-update-also",
                        "Update Also…",
                        ButtonKind::Primary,
                        true,
                        cx.listener(|this, _ev, _window, cx| this.update_also(cx)),
                    )),
            )
    }

    fn render_image_latest(&self, scale: f32, cx: &mut Context<Self>) -> Div {
        div()
            .w(px(500.0))
            .max_w_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_6()
            .text_color(rgba(t().text))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(img(rendered_image(AppImage::Icon, 40.0, scale)).size(px(40.0)))
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .child("System image is up to date"),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgba(t().dim))
                    .child("The system image is already the latest. You can update the other sources."),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_3()
                    .child(button(
                        "latest-close",
                        "Close",
                        ButtonKind::Secondary,
                        true,
                        cx.listener(|this, _ev, _window, cx| this.close_popup(cx)),
                    ))
                    .child(button(
                        "latest-update",
                        "Update…",
                        ButtonKind::Primary,
                        true,
                        cx.listener(|this, _ev, _window, cx| this.update_others(cx)),
                    )),
            )
    }

    fn render_progress(&mut self, scale: f32, cx: &mut Context<Self>) -> Div {
        let theme = t();
        let status = self.status;
        let running = matches!(status, RunStatus::Running);
        let elapsed = self.job_started.elapsed().as_secs_f32();

        let active_index = self
            .job_sources
            .iter()
            .position(|source| source.state == SourceRunState::Running);
        let failed_names: Vec<String> = self
            .job_sources
            .iter()
            .filter(|source| source.state == SourceRunState::Failed)
            .map(|source| source.name.clone())
            .collect();
        let has_failed = !failed_names.is_empty();
        let any_changed = self.job_sources.iter().any(|source| source.changed);
        let switch_job = self.job_title.starts_with("Switching");

        let (title, title_color, subtitle) = match status {
            RunStatus::Idle | RunStatus::Running => (
                self.job_title.clone(),
                theme.accent,
                active_index
                    .and_then(|index| self.job_sources.get(index))
                    .map(|source| source.desc.clone())
                    .unwrap_or_else(|| "Preparing the update…".to_string()),
            ),
            RunStatus::Cancelled => (
                if switch_job {
                    "Switch canceled".to_string()
                } else {
                    "Update canceled".to_string()
                },
                theme.yellow,
                if switch_job {
                    "No changes were made. The update channel is unchanged.".to_string()
                } else {
                    "The update stopped before it finished.".to_string()
                },
            ),
            RunStatus::Finished => {
                if has_failed {
                    (
                        if switch_job {
                            "Switch finished with errors".to_string()
                        } else {
                            "Update finished with errors".to_string()
                        },
                        theme.red,
                        failed_names.join(", "),
                    )
                } else if switch_job {
                    (
                        "Switch complete".to_string(),
                        theme.green,
                        "Reboot to boot into the new version.".to_string(),
                    )
                } else if any_changed {
                    (
                        "Update complete".to_string(),
                        theme.green,
                        "All selected sources are up to date.".to_string(),
                    )
                } else {
                    (
                        "Everything is up to date".to_string(),
                        theme.green,
                        "No updates were available for the selected sources.".to_string(),
                    )
                }
            }
        };

        let job_scroll = self.job_scroll.clone();
        let mut body = div()
            .id("progress-body")
            .flex()
            .flex_col()
            .gap_3()
            .px(px(24.0))
            .pb(px(6.0))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&job_scroll);

        if running {
            if let Some(index) = active_index {
                let source = self.job_sources[index].clone();
                let progress = source.progress.clone();
                let layers_label = match source.key {
                    SourceKey::Image => "Layers",
                    SourceKey::Flatpak => "Apps",
                    _ => "Steps",
                };
                let bar_fraction = match progress.fraction() {
                    Some(fraction) => fraction.clamp(0.0, 1.0),
                    None => 0.24 + 0.22 * (elapsed * 2.4).sin().abs(),
                };

                let mut hero = div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .rounded_2xl()
                    .border_1()
                    .border_color(rgba(theme.border_strong))
                    .bg(rgba(theme.panel))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgba(theme.dim))
                                            .child(source.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgba(theme.text))
                                            .child(if progress.title.is_empty() {
                                                source.desc.clone()
                                            } else {
                                                progress.title.clone()
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_2xl()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgba(theme.accent))
                                    .child(match progress.percent {
                                        Some(percent) => format!("{percent:.0}%"),
                                        None => "…".to_string(),
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(10.0))
                            .rounded_full()
                            .bg(rgba(theme.check_off))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .w(relative(bar_fraction.clamp(0.02, 1.0)))
                                    .bg(linear_gradient(
                                        90.0,
                                        linear_color_stop(rgba(theme.accent_top), 0.0),
                                        linear_color_stop(rgba(theme.accent_bottom), 1.0),
                                    )),
                            ),
                    );

                let mut stats: Vec<(String, String)> = Vec::new();
                if progress.steps_total > 0 {
                    stats.push((
                        format!(
                            "{} / {}",
                            progress.steps_done.min(progress.steps_total),
                            progress.steps_total
                        ),
                        layers_label.to_string(),
                    ));
                    stats.push((
                        format!("{}", progress.steps_remaining()),
                        if layers_label == "Layers" {
                            "Layers left".to_string()
                        } else {
                            "Remaining".to_string()
                        },
                    ));
                }
                if progress.bytes_total > 0 {
                    stats.push((
                        format!(
                            "{} / {}",
                            format_bytes(progress.bytes_done),
                            format_bytes(progress.bytes_total)
                        ),
                        "Downloaded".to_string(),
                    ));
                }
                if let Some(speed) = progress.speed_bps {
                    stats.push((format_speed(speed), "Speed".to_string()));
                }
                if let Some(eta) = progress.eta_secs {
                    stats.push((format_eta(eta), "Time left".to_string()));
                }
                if progress.bytes_cached > 0 {
                    stats.push((
                        format_bytes(progress.bytes_cached),
                        "From cache".to_string(),
                    ));
                }
                if !stats.is_empty() {
                    let mut stats_row = div().flex().flex_row().flex_wrap().gap_2();
                    for (value, label) in stats {
                        stats_row = stats_row.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded_xl()
                                .bg(rgba(theme.check_off))
                                .min_w(px(92.0))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgba(theme.text))
                                        .child(value),
                                )
                                .child(div().text_xs().text_color(rgba(theme.dim)).child(label)),
                        );
                    }
                    hero = hero.child(stats_row);
                }

                if !progress.layers.is_empty() {
                    let mut layers_box = div().flex().flex_col().gap_2();
                    let heading = if source.key == SourceKey::Image {
                        "Active layers"
                    } else {
                        "In progress"
                    };
                    layers_box = layers_box.child(
                        div()
                            .text_xs()
                            .text_color(rgba(theme.dim_faint))
                            .child(format!("{heading} · {}", progress.layers.len())),
                    );
                    for layer in progress.layers.iter().take(4) {
                        let layer_fraction = layer.fraction().clamp(0.0, 1.0);
                        let detail = if layer.total > 1 {
                            format!(
                                "{} / {}",
                                format_bytes(layer.done),
                                format_bytes(layer.total)
                            )
                        } else if layer.completed {
                            "Done".to_string()
                        } else {
                            "Working…".to_string()
                        };
                        layers_box = layers_box.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgba(theme.text))
                                                .child(layer.label.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgba(theme.dim))
                                                .child(detail),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(4.0))
                                        .rounded_full()
                                        .bg(rgba(theme.check_off))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .rounded_full()
                                                .w(relative(layer_fraction.clamp(0.02, 1.0)))
                                                .bg(rgba(theme.accent)),
                                        ),
                                ),
                        );
                    }
                    hero = hero.child(layers_box);
                }
                body = body.child(hero);
            }
        }

        if self.job_sources.len() > 1 || !running {
            let mut list = div().flex().flex_col().gap_2();
            for index in 0..self.job_sources.len() {
                let source = self.job_sources[index].clone();
                let (icon, icon_color, right_text, right_color) = match source.state {
                    SourceRunState::Pending => {
                        ("○", theme.dim_faint, "Waiting".to_string(), theme.dim)
                    }
                    SourceRunState::Running => (
                        "●",
                        theme.accent,
                        source
                            .progress
                            .percent
                            .map(|percent| format!("{percent:.0}%"))
                            .unwrap_or_else(|| "Working…".to_string()),
                        theme.accent,
                    ),
                    SourceRunState::Done => {
                        if source.changed {
                            ("✓", theme.green, "Updated".to_string(), theme.green)
                        } else {
                            ("✓", theme.green, "Up to date".to_string(), theme.dim)
                        }
                    }
                    SourceRunState::Failed => ("✗", theme.red, "Failed".to_string(), theme.red),
                    SourceRunState::Cancelled => {
                        ("■", theme.yellow, "Stopped".to_string(), theme.yellow)
                    }
                };
                let failed = source.state == SourceRunState::Failed;
                let detail = if failed {
                    source
                        .error
                        .clone()
                        .unwrap_or_else(|| "The update failed.".to_string())
                } else {
                    source.desc.clone()
                };
                list = list.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .p_3()
                        .rounded_xl()
                        .border_1()
                        .border_color(rgba(if source.state == SourceRunState::Running {
                            theme.border_strong
                        } else {
                            theme.border
                        }))
                        .bg(rgba(if source.state == SourceRunState::Running {
                            theme.panel_hover
                        } else {
                            theme.panel
                        }))
                        .child(div().text_sm().text_color(rgba(icon_color)).child(icon))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgba(if source.state == SourceRunState::Pending {
                                            theme.dim
                                        } else {
                                            theme.text
                                        }))
                                        .child(source.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgba(if failed { theme.red } else { theme.dim }))
                                        .child(detail),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgba(right_color))
                                .child(right_text),
                        ),
                );
            }
            body = body.child(list);
        }

        if self.show_details {
            let scroll = self.scroll.clone();
            let start = self.logs.len().saturating_sub(200);
            let lines: Vec<String> = self.logs[start..]
                .iter()
                .map(|line| {
                    if line.is_empty() {
                        " ".to_string()
                    } else {
                        line.clone()
                    }
                })
                .collect();
            body = body.child(
                div()
                    .id("progress-log")
                    .debug_selector(|| "progress-log".to_string())
                    .w_full()
                    .h(px(150.0))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .bg(rgba(theme.panel))
                    .border_1()
                    .border_color(rgba(theme.border))
                    .rounded_xl()
                    .p_3()
                    .text_xs()
                    .text_color(rgba(theme.dim))
                    .children(lines.into_iter().map(|line| div().child(line))),
            );
        }

        let mut footer = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .px(px(24.0))
            .pt(px(10.0))
            .pb(px(20.0));
        footer = footer.child(
            div()
                .id("progress-details-toggle")
                .debug_selector(|| "progress-details-toggle".to_string())
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px(px(8.0))
                .py(px(6.0))
                .rounded_lg()
                .cursor_pointer()
                .hover(|style| style.bg(rgba(theme.panel_hover)))
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.show_details = !this.show_details;
                    cx.notify();
                }))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgba(theme.dim))
                        .child(if self.show_details {
                            "▾ Hide details"
                        } else {
                            "▸ Show details"
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgba(theme.dim_faint))
                        .child(format!("{} log lines", self.logs.len())),
                ),
        );
        let mut actions = div().flex().flex_row().items_center().gap_3();
        if running {
            actions = actions.child(button(
                "progress-cancel",
                "Cancel update",
                ButtonKind::Danger,
                true,
                cx.listener(|this, _ev, _window, cx| this.cancel_update(cx)),
            ));
        } else if self.reboot_needed && matches!(status, RunStatus::Finished) {
            actions = actions
                .child(button(
                    "progress-later",
                    "Later",
                    ButtonKind::Secondary,
                    true,
                    cx.listener(|this, _ev, _window, cx| this.finish_update(cx)),
                ))
                .child(button(
                    "progress-reboot",
                    "Reboot now",
                    ButtonKind::Primary,
                    true,
                    cx.listener(|this, _ev, _window, cx| this.reboot_now(cx)),
                ));
        } else {
            actions = actions.child(button(
                "progress-close",
                "Close",
                ButtonKind::Primary,
                true,
                cx.listener(|this, _ev, _window, cx| this.finish_update(cx)),
            ));
        }
        footer = footer.child(actions);

        let status_label = match status {
            RunStatus::Idle | RunStatus::Running => "RUNNING",
            RunStatus::Cancelled => "CANCELED",
            RunStatus::Finished => {
                if has_failed {
                    "ERRORS"
                } else {
                    "COMPLETE"
                }
            }
        };

        div()
            .w(px(700.0))
            .h(px(560.0))
            .max_w_full()
            .max_h_full()
            .flex()
            .flex_col()
            .text_color(rgba(theme.text))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px(px(24.0))
                    .pt(px(20.0))
                    .pb(px(14.0))
                    .child(img(rendered_image(AppImage::Icon, 44.0, scale)).size(px(44.0)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgba(theme.text))
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgba(theme.dim))
                                    .child(subtitle),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded_full()
                            .border_1()
                            .border_color(rgba(theme.border))
                            .bg(rgba(theme.check_off))
                            .child(div().size(px(8.0)).rounded_full().bg(rgba(title_color)))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgba(title_color))
                                    .child(status_label),
                            ),
                    ),
            )
            .child(body)
            .child(footer)
    }
}

impl AppView {
    fn render_settings(&self, scale: f32, cx: &mut Context<Self>) -> Div {
        let auto_updates = self.settings_auto_updates;
        let auto_check = self.settings_auto_check;
        let stable_selected = self.settings_stable;
        let dirty = self.settings_changed();

        let toggle = |id: &'static str, enabled: bool, on_click: Box<dyn Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static>| -> Stateful<Div> {
            let track = div()
                .id(id)
                .w(px(44.0))
                .h(px(24.0))
                .rounded_full()
                .bg(rgba(if enabled { t().accent } else { t().border }))
                .cursor_pointer()
                .px(px(3.0))
                .flex()
                .items_center();
            let track = if enabled { track.justify_end() } else { track.justify_start() };
            track
                .on_click(on_click)
                .child(
                    div()
                        .size(px(18.0))
                        .rounded_full()
                        .bg(rgba(t().accent_fg)),
                )
        };

        div()
            .w(px(420.0))
            .max_w_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_6()
            .text_color(rgba(t().text))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .child(img(rendered_image(AppImage::Settings, 32.0, scale)).size(px(32.0)))
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .child("Settings"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().text_sm().child("Automatic Updates"))
                            .child(toggle(
                                "settings-auto-updates",
                                auto_updates,
                                Box::new(cx.listener(|this, _ev, _window, cx| this.toggle_auto_updates(cx))),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().text_sm().child("Automatic Check For Updates"))
                            .child(toggle(
                                "settings-auto-check",
                                auto_check,
                                Box::new(cx.listener(|this, _ev, _window, cx| this.toggle_auto_check(cx))),
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgba(t().text))
                            .child("Alyss Version"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .p_1()
                            .rounded_xl()
                            .border_1()
                            .border_color(rgba(t().border))
                            .bg(rgba(t().panel))
                            .child(
                                button(
                                    "settings-stable",
                                    "Stable",
                                    if stable_selected { ButtonKind::Primary } else { ButtonKind::Secondary },
                                    true,
                                                                            cx.listener(|this, _ev, _window, cx| {
                                        if !this.settings_stable {
                                            this.settings_stable = true;
                                            cx.notify();
                                        }
                                    }),
                                )
                                .px(px(10.0))
                                .py(px(6.0))
                                .text_xs(),
                            )
                            .child(
                                button(
                                    "settings-unstable",
                                    "Unstable",
                                    if stable_selected { ButtonKind::Secondary } else { ButtonKind::Primary },
                                    true,
                                                                            cx.listener(|this, _ev, _window, cx| {
                                        if this.settings_stable {
                                            this.settings_stable = false;
                                            cx.notify();
                                        }
                                    }),
                                )
                                .px(px(10.0))
                                .py(px(6.0))
                                .text_xs(),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        button(
                            "settings-apply",
                            "Apply",
                            ButtonKind::Primary,
                            dirty,
                            cx.listener(|this, _ev, _window, cx| this.apply_settings(cx)),
                        )
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px(px(12.0))
                        .py(px(6.0))
                        .child(img(rendered_image(AppImage::Apply, 16.0, scale)).size(px(16.0))),
                    )
                    .child(
                        div()
                            .id("settings-close")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded_xl()
                            .border_1()
                            .border_color(rgba(t().border))
                            .bg(rgba(t().panel))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgba(t().panel_hover)))
                            .on_click(cx.listener(|this, _ev, _window, cx| this.close_settings(cx)))
                            .child(img(rendered_image(AppImage::Close, 16.0, scale)).size(px(16.0)))
                            .child(div().text_sm().child("Close")),
                    ),
            )
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scale = window.scale_factor();
        let base = self.render_main(scale, cx);
        match self.screen {
            Screen::Main => base,
            Screen::Settings => base.child(overlay(self.render_settings(scale, cx))),
            Screen::ImageStaged => base.child(overlay(self.render_image_staged(scale, cx))),
            Screen::ImageLatest => base.child(overlay(self.render_image_latest(scale, cx))),
            Screen::Select => base.child(overlay(self.render_select(scale, cx))),
            Screen::Progress => base.child(overlay(self.render_progress(scale, cx))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Bounds, Modifiers, WindowBounds, WindowOptions, point, size};

    async fn open_progress_window(
        cx: &mut gpui::TestAppContext,
        status: RunStatus,
        title: &'static str,
    ) -> (gpui::VisualTestContext, gpui::Entity<AppView>, f32, f32) {
        let window = cx
            .update(|cx| {
                let bounds = Bounds::centered(None, size(px(760.0), px(736.0)), cx);
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    move |_w, cx| {
                        cx.new(move |_| {
                            let mut v = AppView::new();
                            v.screen = Screen::Progress;
                            v.status = status;
                            v.job_title = title.into();
                            v.job_sources = vec![JobSource {
                                key: SourceKey::Image,
                                name: "System image".into(),
                                desc: "Alyss OS, kernel, drivers".into(),
                                state: match status {
                                    RunStatus::Running => SourceRunState::Running,
                                    RunStatus::Cancelled => SourceRunState::Cancelled,
                                    _ => SourceRunState::Done,
                                },
                                progress: TaskProgress {
                                    title: "Pulling image".into(),
                                    percent: Some(42.0),
                                    steps_done: 12,
                                    steps_total: 34,
                                    bytes_done: 512 * 1024 * 1024,
                                    bytes_total: 1200 * 1024 * 1024,
                                    speed_bps: Some(12.5 * 1024.0 * 1024.0),
                                    eta_secs: Some(55),
                                    ..Default::default()
                                },
                                changed: true,
                                error: None,
                            }];
                            v.logs = vec!["▸ System image".into(), "$ bootc upgrade".into()];
                            v
                        })
                    },
                )
            })
            .await
            .unwrap();
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        let view = window.root(&mut vcx).unwrap();
        vcx.run_until_parked();
        let bounds = vcx
            .update_window(window.into(), |_, window, _| window.bounds())
            .unwrap();
        (vcx, view, bounds.size.width.as_f32(), bounds.size.height.as_f32())
    }

    fn click_selector(vcx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = vcx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing element {selector}"));
        let center = bounds.center();
        vcx.simulate_click(point(center.x, center.y), Modifiers::none());
        vcx.run_until_parked();
    }

    #[gpui::test]
    async fn cancel_button_click_works(cx: &mut gpui::TestAppContext) {
        let (mut vcx, view, _w, _h) =
            open_progress_window(cx, RunStatus::Running, "Updating your system").await;
        click_selector(&mut vcx, "progress-cancel");
        let canceled = view.read_with(&vcx, |v, _| v.ctrl.cancel.load(Ordering::SeqCst));
        assert!(canceled, "Cancel click did not set the cancel flag");
    }

    #[gpui::test]
    async fn close_button_click_works(cx: &mut gpui::TestAppContext) {
        let (mut vcx, view, _w, _h) =
            open_progress_window(cx, RunStatus::Finished, "Updating your system").await;
        click_selector(&mut vcx, "progress-close");
        let (screen, status) = view.read_with(&vcx, |v, _| (v.screen, v.status));
        assert!(
            matches!(screen, Screen::Main) && matches!(status, RunStatus::Idle),
            "Close click did not leave the progress popup (screen {screen:?}, status {status:?})"
        );
    }

    #[gpui::test]
    async fn details_toggle_shows_logs(cx: &mut gpui::TestAppContext) {
        let (mut vcx, view, _w, _h) =
            open_progress_window(cx, RunStatus::Finished, "Updating your system").await;
        click_selector(&mut vcx, "progress-details-toggle");
        let visible = view.read_with(&vcx, |v, _| v.show_details);
        assert!(visible, "Details toggle did not open the log panel");
        assert!(
            vcx.debug_bounds("progress-log").is_some(),
            "Log panel is not rendered"
        );
    }

    #[gpui::test]
    async fn same_channel_keeps_apply_disabled(cx: &mut gpui::TestAppContext) {
        let window = cx
            .update(|cx| {
                let bounds = Bounds::centered(None, size(px(760.0), px(736.0)), cx);
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    move |_w, cx| {
                        cx.new(move |_| {
                            let mut v = AppView::new();
                            v.screen = Screen::Settings;
                            v.settings_loaded = true;
                            v.settings_auto_updates = false;
                            v.settings_auto_check = true;
                            v.settings_stable = false;
                            v.settings_orig_auto_updates = false;
                            v.settings_orig_auto_check = true;
                            v.settings_orig_stable = false;
                            v
                        })
                    },
                )
            })
            .await
            .unwrap();
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        let view = window.root(&mut vcx).unwrap();
        vcx.run_until_parked();
        assert!(!view.read_with(&vcx, |v, _| v.settings_changed()));
        click_selector(&mut vcx, "settings-unstable");
        assert!(
            !view.read_with(&vcx, |v, _| v.settings_changed()),
            "Clicking the current channel must not enable Apply"
        );
        click_selector(&mut vcx, "settings-stable");
        assert!(view.read_with(&vcx, |v, _| v.settings_changed()));
        click_selector(&mut vcx, "settings-unstable");
        assert!(!view.read_with(&vcx, |v, _| v.settings_changed()));
    }

    #[gpui::test]
    async fn cancelled_switch_shows_no_reboot_button(cx: &mut gpui::TestAppContext) {
        let (mut vcx, view, _w, _h) =
            open_progress_window(cx, RunStatus::Cancelled, "Switching to Alyss Stable").await;
        vcx.update(|_window, app| {
            view.update(app, |v, cx| {
                v.reboot_needed = true;
                v.handle_done(true, Vec::new(), true, cx);
            });
        });
        vcx.run_until_parked();
        let (status, reboot_needed, result) = view.read_with(&vcx, |v, _| {
            (v.status, v.reboot_needed, v.last_result.clone())
        });
        assert_eq!(status, RunStatus::Cancelled);
        assert!(!reboot_needed);
        assert_eq!(result.as_deref(), Some("Switch canceled."));
        assert!(
            vcx.debug_bounds("progress-reboot").is_none(),
            "Reboot button must not show after cancel"
        );
        assert!(vcx.debug_bounds("progress-later").is_none());
        assert!(vcx.debug_bounds("progress-close").is_some());
    }
}
