use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use gpui_kit::{
    App, AppContext, Context, Entity, Global, Subscription, Task,
    component::{Theme, ThemeMode},
};

pub(crate) struct Preferences {
    /// Shared so per-frame readers clone a pointer rather than nine font strings.
    pub(crate) data: Arc<PreferencesData>,
    pub(crate) error: Option<String>,
    path: Option<PathBuf>,
    generation: Arc<AtomicU64>,
    write_lock: Arc<Mutex<()>>,
    save_job: Option<Task<()>>,
    _quit_subscription: Subscription,
}

struct SharedPreferences(Entity<Preferences>);
impl Global for SharedPreferences {}

impl Preferences {
    pub(crate) fn install(path: Option<PathBuf>, cx: &mut App) -> Entity<Self> {
        let mut error = None;
        let mut imported = false;
        // The next settings change writes defaults over an unreadable file; keep a copy
        // first so hand edits with a typo are not lost.
        let preserve = |path: &std::path::Path, message: String| {
            match pecan_config::back_up_unreadable(path) {
                Ok(backup) => format!(
                    "{message}；原文件已备份为 {}",
                    backup.file_name().unwrap_or_default().to_string_lossy()
                ),
                Err(backup_error) => {
                    tracing::warn!(%backup_error, "unable to back up unreadable settings");
                    message
                }
            }
        };
        // Set when the settings file exists but could not be read at all (for example
        // EACCES): it can be neither parsed nor backed up, so this session never writes it.
        let mut read_only = false;
        let mut data = path
            .as_ref()
            .and_then(|path| match read_config_with_legacy(path) {
                Ok((bytes, legacy)) if bytes.len() <= 64 * 1024 => {
                    imported = legacy;
                    match serde_json::from_slice::<PreferencesData>(&bytes) {
                        Ok(data) => Some(data),
                        Err(e) => {
                            let message = format!("设置读取失败：{e}");
                            // Legacy files are only read, never replaced.
                            error = Some(if legacy {
                                message
                            } else {
                                preserve(path, message)
                            });
                            None
                        }
                    }
                }
                Ok((_, legacy)) => {
                    let message = "设置文件超过 64 KiB".to_owned();
                    error = Some(if legacy {
                        message
                    } else {
                        preserve(path, message)
                    });
                    None
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    // A failed legacy read leaves no current file to protect; anything
                    // else may be the user's own file, so keep it untouched.
                    read_only = !matches!(path.try_exists(), Ok(false));
                    tracing::warn!(error = %e, read_only, "unable to read settings");
                    error = Some(if read_only {
                        format!("设置读取失败：{e}；本次运行不会保存设置更改")
                    } else {
                        format!("设置读取失败：{e}")
                    });
                    None
                }
            })
            .unwrap_or_default();
        let path = path.filter(|_| !read_only);
        let migrated = data.migrate_defaults();
        data.validate();
        let entity = cx.new(|cx: &mut Context<Self>| {
            let quit_subscription = cx.on_app_quit(|prefs, cx| {
                let path = prefs
                    .path
                    .clone()
                    .filter(|_| prefs.generation.load(Ordering::SeqCst) > 0);
                let data = prefs.data.clone();
                let lock = prefs.write_lock.clone();
                prefs.generation.fetch_add(1, Ordering::SeqCst);
                prefs.save_job = None;
                cx.background_spawn(async move {
                    if let Some(path) = path {
                        let _guard = lock.lock().expect("settings write lock poisoned");
                        if let Err(error) = save(&path, &data) {
                            tracing::error!(%error,"unable to flush settings before quit");
                        }
                    }
                })
            });
            Self {
                data: Arc::new(data),
                error,
                path,
                generation: Arc::new(AtomicU64::new(0)),
                write_lock: Arc::new(Mutex::new(())),
                save_job: None,
                _quit_subscription: quit_subscription,
            }
        });
        cx.set_global(SharedPreferences(entity.clone()));
        if migrated || imported {
            entity.update(cx, |prefs, cx| prefs.change(|_| {}, cx));
        }
        entity
    }
    pub(crate) fn shared(cx: &mut App) -> Entity<Self> {
        if !cx.has_global::<SharedPreferences>() {
            Self::install(None, cx);
        }
        cx.global::<SharedPreferences>().0.clone()
    }
    pub(crate) fn change(
        &mut self,
        update: impl FnOnce(&mut PreferencesData),
        cx: &mut Context<Self>,
    ) {
        let data = Arc::make_mut(&mut self.data);
        update(data);
        data.validate();
        apply_theme(&self.data, cx);
        // Without a path the settings file could not be read, and its error explains
        // why changes are not saved; keep it visible.
        if self.path.is_some() {
            self.error = None;
        }
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(path) = self.path.clone() {
            let data = self.data.clone();
            let current = self.generation.clone();
            let lock = self.write_lock.clone();
            self.save_job = Some(cx.spawn(async move |weak, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(300))
                    .await;
                let result = cx
                    .background_spawn(async move {
                        let _guard = lock.lock().expect("settings write lock poisoned");
                        if current.load(Ordering::SeqCst) != generation {
                            return Ok(());
                        }
                        save(&path, &data)
                    })
                    .await;
                let _ = weak.update(cx, |prefs, cx| {
                    if prefs.generation.load(Ordering::SeqCst) == generation {
                        prefs.error = result.err().map(|e| format!("设置保存失败：{e}"));
                        cx.notify();
                    }
                });
            }));
        }
        cx.notify();
    }
}

pub(crate) fn apply_theme(data: &PreferencesData, cx: &mut App) {
    Theme::change(theme_mode(data, cx), None, cx);
    Theme::update(cx, |theme| {
        crate::brand::apply(theme);
        theme.font_family = crate::fonts::family(&data.ui_font).to_owned().into();
        theme.font_size = gpui_kit::px(data.ui_size as f32);
        theme.mono_font_family = crate::fonts::family(&data.code_font).to_owned().into();
        theme.mono_font_size = gpui_kit::px(data.code_size as f32);
    });
}

fn theme_mode(data: &PreferencesData, cx: &App) -> ThemeMode {
    match data.theme.as_str() {
        "dark" => ThemeMode::Dark,
        "light" => ThemeMode::Light,
        _ => match cx.window_appearance() {
            gpui_kit::WindowAppearance::Dark | gpui_kit::WindowAppearance::VibrantDark => {
                ThemeMode::Dark
            }
            _ => ThemeMode::Light,
        },
    }
}

pub(crate) use pecan_config::{
    PreferencesData, config_directory, read_config_with_legacy, save_preferences as save,
};

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn a_settings_file_that_cannot_be_read_is_never_replaced(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("preferences.json");
        std::fs::write(&path, "{\"font_size\": 22}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            // Running as root: permissions do not stop the read.
            return;
        }
        let prefs = cx.update(|cx| {
            gpui_kit::init(cx);
            super::Preferences::install(Some(path.clone()), cx)
        });
        cx.update(|cx| {
            prefs.update(cx, |prefs, cx| {
                prefs.change(|data| data.font_size = 30., cx)
            })
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        let error = cx.update(|cx| prefs.read(cx).error.clone());
        assert!(error.is_some_and(|error| error.contains("不会保存")));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"font_size\": 22}"
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
