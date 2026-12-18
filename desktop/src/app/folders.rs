use std::path::{Path, PathBuf};

use framecorder_app_lib::core::engine::{prepare_dir, prepare_subdir};
use gpui::{Context, PathPromptOptions};

use super::{sidebar, sync, Core, FrameApp};
use sync::{folder_errors, FolderErrors};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FolderKind {
    Videos,
    Screenshots,
}

impl FolderKind {
    pub const ALL: [Self; 2] = [Self::Videos, Self::Screenshots];

    pub fn name(self) -> &'static str {
        match self {
            Self::Videos => "videos",
            Self::Screenshots => "screenshots",
        }
    }

    pub fn path(self, core: &Core) -> &Path {
        match self {
            Self::Videos => &core.download_dir,
            Self::Screenshots => &core.screenshots_dir,
        }
    }

    pub fn custom(self, core: &Core) -> bool {
        match self {
            Self::Videos => core.custom_folder.is_some(),
            Self::Screenshots => core.custom_screenshots_folder.is_some(),
        }
    }

    pub fn error(self, core: &Core) -> Option<&str> {
        match self {
            Self::Videos => core.folder_error.as_deref(),
            Self::Screenshots => core.screenshots_folder_error.as_deref(),
        }
    }
}

impl FrameApp {
    pub fn open_folder(&mut self, kind: FolderKind, cx: &mut Context<Self>) {
        if self.demo {
            return;
        }
        let path = kind.path(&self.core);
        if !path.is_dir() {
            let ready = !kind.custom(&self.core)
                && match kind {
                    FolderKind::Videos => prepare_dir(path, true).is_ok(),
                    FolderKind::Screenshots => {
                        prepare_subdir(&self.core.download_dir, "screenshots", self.core.custom_folder.is_some()).is_ok()
                    }
                };
            if !ready {
                self.toast(format!("the {} folder isn't available", kind.name()), cx);
                return;
            }
        }
        cx.open_with_system(path);
    }

    pub fn choose_folder(&mut self, kind: FolderKind, cx: &mut Context<Self>) {
        if self.demo || self.picking_folder.is_some() {
            return;
        }
        self.picking_folder = Some(kind);
        self.folder_pick_error[kind as usize] = None;
        cx.notify();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("choose".into()),
        });
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            let _ = this.update(cx, |app, cx| {
                app.picking_folder = None;
                match choice {
                    Ok(Ok(Some(paths))) => {
                        if let Some(picked) = paths.into_iter().next() {
                            app.apply_folder(kind, picked, cx);
                        }
                    }
                    Ok(Err(e)) => {
                        app.folder_pick_error[kind as usize] = Some(format!("couldn't open the folder picker: {e}"));
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn reset_folder(&mut self, kind: FolderKind, cx: &mut Context<Self>) {
        if self.picking_folder.is_some() {
            return;
        }
        let default = match kind {
            FolderKind::Videos => self.core.default_dir.clone(),
            FolderKind::Screenshots => self.core.download_dir.join("screenshots"),
        };
        self.apply_folder(kind, default, cx);
    }

    fn apply_folder(&mut self, kind: FolderKind, picked: PathBuf, cx: &mut Context<Self>) {
        self.picking_folder = Some(kind);
        self.folder_pick_error[kind as usize] = None;
        cx.notify();
        let mut videos = self.core.custom_folder.clone();
        let mut screenshots = self.core.custom_screenshots_folder.clone();
        let default = self.core.default_dir.clone();
        let demo = self.demo;
        let path = sidebar::short_path(&picked);
        cx.spawn(async move |this, cx| {
            let change = cx
                .background_executor()
                .spawn(async move {
                    match kind {
                        FolderKind::Videos => videos = sync::custom_path(Some(picked), &default),
                        FolderKind::Screenshots => screenshots = Some(picked),
                    }
                    let root = videos.clone().unwrap_or(default);
                    screenshots = sync::custom_path(screenshots, &root.join("screenshots"));
                    if demo {
                        return Ok((videos, screenshots, (None, None)));
                    }
                    if kind == FolderKind::Screenshots {
                        match &screenshots {
                            Some(dir) => prepare_dir(dir, true)?,
                            None => {
                                prepare_subdir(&root, "screenshots", videos.is_some())?;
                            }
                        }
                    }
                    let required = videos.is_some() && kind != FolderKind::Videos;
                    let errors = folder_errors(&(root, required, screenshots.clone()), true);
                    let invalid = match kind {
                        FolderKind::Videos => &errors.0,
                        FolderKind::Screenshots => &errors.1,
                    };
                    match invalid {
                        Some(reason) => Err(reason.clone()),
                        None => Ok((videos, screenshots, errors)),
                    }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.picking_folder = None;
                match change {
                    Err(reason) => {
                        app.folder_pick_error[kind as usize] =
                            Some(format!("can't save to {path}: {reason}, pick another folder"));
                    }
                    Ok((videos, screenshots, errors)) => {
                        app.folder_gen = app.folder_gen.wrapping_add(1);
                        app.core.set_folders(videos, screenshots);
                        app.update_folders(errors, false, cx);
                        if app.save_prefs(cx) {
                            app.toast(format!("new {} will save to {path}", kind.name()), cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn update_folders(&mut self, errors: FolderErrors, announce: bool, cx: &mut Context<Self>) {
        let paused = self.core.engine.downloads_paused();
        let reason = errors.0.as_ref().or(errors.1.as_ref()).cloned();
        if self.core.folder_error.is_some() && errors.0.is_none() {
            self.folder_pick_error[FolderKind::Videos as usize] = None;
        }
        if self.core.screenshots_folder_error.is_some() && errors.1.is_none() {
            self.folder_pick_error[FolderKind::Screenshots as usize] = None;
        }
        if announce
            && self.core.folder_error == errors.0
            && self.core.screenshots_folder_error == errors.1
            && paused == reason.is_some()
        {
            return;
        }
        let restored = match (self.core.folder_error.is_some(), self.core.screenshots_folder_error.is_some()) {
            (false, true) => "screenshots folder is back, resuming downloads",
            (true, true) => "both folders are back, resuming downloads",
            _ => "save folder is back, resuming downloads",
        };
        (self.core.folder_error, self.core.screenshots_folder_error) = errors;
        if reason.is_some() {
            self.core.engine.pause_downloads(reason);
        } else {
            if paused {
                self.core.engine.resume_downloads();
            }
            self.core.engine.retry_now();
            if paused && announce {
                self.toast(restored, cx);
            }
        }
        self.sync_tray();
        cx.notify();
    }

    pub fn retry_folder(&mut self, kind: FolderKind, cx: &mut Context<Self>) {
        self.folder_pick_error[kind as usize] = None;
        self.folder_gen = self.folder_gen.wrapping_add(1);
        let gen = self.folder_gen;
        let targets = self.core.sink.snapshot_all();
        if self.demo {
            match kind {
                FolderKind::Videos => self.core.folder_error = None,
                FolderKind::Screenshots => self.core.screenshots_folder_error = None,
            }
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let errors = cx.background_executor().spawn(async move { folder_errors(&targets, true) }).await;
            let _ = this.update(cx, |app, cx| {
                if app.folder_gen != gen {
                    return;
                }
                app.update_folders(errors, true, cx);
                if kind.error(&app.core).is_some() {
                    app.toast("still can't reach that folder", cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn dismiss_folder_pick_error(&mut self, kind: FolderKind, cx: &mut Context<Self>) {
        self.folder_pick_error[kind as usize] = None;
        cx.notify();
    }
}
