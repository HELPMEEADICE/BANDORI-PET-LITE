//! Download page state; all HTTP, validation and index scans run on a worker.
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use pet_assets::catalog::{model_packages, Catalog, ModelPackage};
use pet_assets::collection::{archive_key, is_revue, revue_name};
use pet_assets::download::{DownloadError, DownloadProgress, PackageDownloader};
use pet_assets::{index, ModelIndex};
use pet_config::Paths;
use pet_i18n::{Key, Lang};
use pet_ipc::Message;
use slint::{ComponentHandle, ModelRc, VecModel};

use super::texts;
use super::{picker::Picker, DownloadRow, Sender, SettingsWindow};

enum Request {
    Scan,
    Download(Vec<String>),
}

// Keep both facts from the same scan. The picker can replace its catalog on
// import while a download scan is running. Neither page needs a second copy
// of the costume lists.
#[derive(Default)]
struct PackageIndex {
    sizes: HashMap<String, u64>,
    costume_counts: BTreeMap<String, usize>,
}

impl From<ModelIndex> for PackageIndex {
    fn from(index: ModelIndex) -> Self {
        let mut packages = Self::default();
        for (path, archive) in index.archives {
            if let Some(key) = archive_key(std::path::Path::new(&path)) {
                packages.sizes.insert(key.to_owned(), archive.size);
            }
            if let Some(scan) = archive.result {
                if !scan.costumes.is_empty() {
                    *packages.costume_counts.entry(scan.character).or_default() +=
                        scan.costumes.len();
                }
            }
        }
        packages
    }
}

enum Event {
    Catalog(PackageIndex, Catalog),
    Progress(String, Option<DownloadProgress>),
    Installed(String, PackageIndex, Catalog),
    Failed(String, DownloadError),
    Finished {
        done: usize,
        failed: usize,
        cancelled: bool,
    },
}

/// Per-package transfer state. Keeping it structured means a language switch
/// can re-render every row without replaying the download.
enum Detail {
    Connecting,
    Downloading {
        downloaded: u64,
        total: Option<u64>,
        speed: f64,
    },
    Verifying,
    Installed,
    Failed(DownloadError),
}

/// One row's live progress plus its detail text source.
struct Status {
    detail: Detail,
    percent: f32,
}

impl Detail {
    /// Localized detail text of a download row.
    fn text(&self, lang: Lang) -> String {
        match self {
            Detail::Connecting => lang.text(Key::DownloadConnecting).to_owned(),
            Detail::Verifying => lang.text(Key::DownloadVerifying).to_owned(),
            Detail::Downloading {
                downloaded,
                total,
                speed,
            } => format!(
                "{} / {} · {}/s",
                size(*downloaded),
                total
                    .map(size)
                    .unwrap_or_else(|| lang.text(Key::DownloadUnknownSize).to_owned()),
                size(*speed as u64)
            ),
            Detail::Installed => lang.text(Key::DownloadInstalledDetail).to_owned(),
            Detail::Failed(error) => failure_text(lang, error),
        }
    }
}

/// Failure text with the retry hint; cancellation keeps the old model instead.
fn failure_text(lang: Lang, error: &DownloadError) -> String {
    match error {
        DownloadError::Cancelled => lang.text(Key::DownloadCancelledDetail).to_owned(),
        DownloadError::InvalidKey(key) => lang.format(Key::DownloadErrorInvalidKey, &[key]),
        DownloadError::Http(error) => lang.format(Key::DownloadErrorNetwork, &[&error.to_string()]),
        DownloadError::Io(error) => lang.format(Key::DownloadErrorFile, &[&error.to_string()]),
        DownloadError::InvalidArchive(issue) => {
            lang.format(Key::DownloadErrorArchive, &[issue.text(lang)])
        }
        DownloadError::Setup(detail) => lang.format(Key::DownloadErrorNetwork, &[detail]),
    }
}

pub(super) struct Downloads {
    packages: Vec<ModelPackage>,
    index: RefCell<PackageIndex>,
    catalog: Rc<RefCell<Catalog>>,
    picker: Rc<Picker>,
    status: RefCell<HashMap<String, Status>>,
    active: RefCell<String>,
    busy: Cell<bool>,
    cancel: Arc<AtomicBool>,
    requests: mpsc::Sender<Request>,
    events: mpsc::Receiver<Event>,
    send: Sender,
}

impl Downloads {
    pub fn new(
        paths: &Paths,
        index: ModelIndex,
        catalog: Rc<RefCell<Catalog>>,
        picker: Rc<Picker>,
        send: Sender,
    ) -> std::io::Result<Rc<Self>> {
        let (requests, receiver) = mpsc::channel();
        let (events, event_rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let paths = paths.clone();
        let packages = model_packages(&paths.assets());
        std::thread::Builder::new()
            .name("bandori-model-downloads".into())
            .spawn(move || {
                while let Ok(request) = receiver.recv() {
                    match request {
                        Request::Scan => {
                            let index = index::load_collections(&paths.models());
                            let catalog = Catalog::build(&paths.assets(), &index);
                            if events.send(Event::Catalog(index.into(), catalog)).is_err() {
                                break;
                            }
                        }
                        Request::Download(keys) => {
                            let downloader = PackageDownloader::new();
                            let mut done = 0;
                            let mut failed = 0;
                            for key in keys {
                                if worker_cancel.load(Ordering::Relaxed) {
                                    break;
                                }
                                if events.send(Event::Progress(key.clone(), None)).is_err() {
                                    return;
                                }
                                let result = match &downloader {
                                    Ok(downloader) => downloader.download(
                                        &key,
                                        &paths.models(),
                                        &worker_cancel,
                                        |progress| {
                                            let _ = events
                                                .send(Event::Progress(key.clone(), Some(progress)));
                                        },
                                    ),
                                    Err(error) => {
                                        failed += 1;
                                        let _ = events.send(Event::Failed(
                                            key,
                                            DownloadError::Setup(error.to_string()),
                                        ));
                                        continue;
                                    }
                                };
                                match result {
                                    Ok(_) => {
                                        done += 1;
                                        let index = index::load_collections(&paths.models());
                                        let catalog = Catalog::build(&paths.assets(), &index);
                                        if events
                                            .send(Event::Installed(key, index.into(), catalog))
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    Err(DownloadError::Cancelled) => {
                                        let _ = events
                                            .send(Event::Failed(key, DownloadError::Cancelled));
                                        break;
                                    }
                                    Err(error) => {
                                        failed += 1;
                                        let _ = events.send(Event::Failed(key, error));
                                    }
                                }
                            }
                            if events
                                .send(Event::Finished {
                                    done,
                                    failed,
                                    cancelled: worker_cancel.load(Ordering::Relaxed),
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            })?;
        Ok(Rc::new(Self {
            packages,
            index: RefCell::new(index.into()),
            catalog,
            picker,
            status: RefCell::new(HashMap::new()),
            active: RefCell::new(String::new()),
            busy: Cell::new(false),
            cancel,
            requests,
            events: event_rx,
            send,
        }))
    }

    pub fn wire(self: &Rc<Self>, window: &SettingsWindow) {
        let weak = window.as_weak();
        let this = self.clone();
        window.on_refresh_downloads(move || {
            if let Some(window) = weak.upgrade() {
                if !this.busy.replace(true) {
                    window.set_download_busy(true);
                    window.set_download_scanning(true);
                    window.set_download_notice(
                        texts::lang_of(&window).text(Key::DownloadScanning).into(),
                    );
                    let _ = this.requests.send(Request::Scan);
                }
            }
        });
        let weak = window.as_weak();
        let this = self.clone();
        window.on_filter_downloads(move || {
            if let Some(window) = weak.upgrade() {
                this.refresh(&window);
            }
        });
        let weak = window.as_weak();
        let this = self.clone();
        window.on_download_package(move |key| {
            if let Some(window) = weak.upgrade() {
                if this.packages.iter().any(|package| {
                    package.key == key.as_str() && is_revue(&key) == window.get_revue()
                }) {
                    this.start(&window, vec![key.to_string()]);
                }
            }
        });
        let weak = window.as_weak();
        let this = self.clone();
        window.on_download_batch(move |installed| {
            if let Some(window) = weak.upgrade() {
                let index = this.index.borrow();
                let keys = this
                    .packages
                    .iter()
                    .filter(|package| {
                        let is_installed = index.costume_counts.contains_key(&package.key);
                        is_revue(&package.key) == window.get_revue() && is_installed == installed
                    })
                    .map(|package| package.key.clone())
                    .collect();
                drop(index);
                this.start(&window, keys);
            }
        });
        let weak = window.as_weak();
        let this = self.clone();
        window.on_cancel_downloads(move || {
            this.cancel.store(true, Ordering::Relaxed);
            if let Some(window) = weak.upgrade() {
                window.set_download_notice(
                    texts::lang_of(&window).text(Key::DownloadCancelling).into(),
                );
            }
        });
        let weak = window.as_weak();
        let this = self.clone();
        window.on_use_package(move |key| {
            if let Some(window) = weak.upgrade() {
                if this
                    .index
                    .borrow()
                    .costume_counts
                    .contains_key(key.as_str())
                {
                    this.picker.choose_downloaded(&window, &key);
                }
            }
        });
    }

    fn start(&self, window: &SettingsWindow, keys: Vec<String>) {
        if self.busy.get() {
            return;
        }
        let lang = texts::lang_of(window);
        if keys.is_empty() {
            window.set_download_notice(lang.text(Key::DownloadNothingToDo).into());
            return;
        }
        self.busy.set(true);
        self.cancel.store(false, Ordering::Relaxed);
        window.set_download_busy(true);
        window.set_download_notice(
            lang.format(Key::DownloadPreparing, &[&lang.package_count(keys.len())])
                .into(),
        );
        let _ = self.requests.send(Request::Download(keys));
    }

    pub fn poll(&self, window: &SettingsWindow) {
        let mut refresh = false;
        let lang = texts::lang_of(window);
        while let Ok(event) = self.events.try_recv() {
            refresh = true;
            match event {
                Event::Catalog(index, catalog) => {
                    *self.index.borrow_mut() = index;
                    *self.catalog.borrow_mut() = catalog;
                    self.picker.catalog_changed(window);
                    self.busy.set(false);
                    window.set_download_busy(false);
                    window.set_download_scanning(false);
                    window.set_download_notice(lang.text(Key::DownloadRefreshed).into());
                    (self.send)(&Message::ModelsChanged {
                        characters: Vec::new(),
                    });
                }
                Event::Progress(key, progress) => {
                    *self.active.borrow_mut() = key.clone();
                    let (detail, percent) = match progress {
                        Some(p) if p.bytes_per_second > 0.0 => (
                            Detail::Downloading {
                                downloaded: p.downloaded,
                                total: p.total,
                                speed: p.bytes_per_second,
                            },
                            p.total
                                .map(|total| {
                                    (p.downloaded as f64 * 100. / total as f64).min(99.) as f32
                                })
                                .unwrap_or(-1.),
                        ),
                        Some(_) => (Detail::Verifying, 99.),
                        None => (Detail::Connecting, -1.),
                    };
                    window.set_download_notice(
                        lang.format(Key::DownloadStatusLine, &[&key, &detail.text(lang)])
                            .into(),
                    );
                    self.status
                        .borrow_mut()
                        .insert(key, Status { detail, percent });
                }
                Event::Installed(key, index, catalog) => {
                    *self.index.borrow_mut() = index;
                    *self.catalog.borrow_mut() = catalog;
                    self.status.borrow_mut().insert(
                        key.clone(),
                        Status {
                            detail: Detail::Installed,
                            percent: 100.,
                        },
                    );
                    self.active.borrow_mut().clear();
                    self.picker.catalog_changed(window);
                    (self.send)(&Message::ModelsChanged {
                        characters: vec![key],
                    });
                }
                Event::Failed(key, error) => {
                    self.status.borrow_mut().insert(
                        key,
                        Status {
                            detail: Detail::Failed(error),
                            percent: 0.,
                        },
                    );
                    self.active.borrow_mut().clear();
                }
                Event::Finished {
                    done,
                    failed,
                    cancelled,
                } => {
                    self.busy.set(false);
                    window.set_download_busy(false);
                    window.set_download_notice(
                        lang.format(
                            Key::DownloadSummary,
                            &[
                                if cancelled {
                                    lang.text(Key::DownloadCancelled)
                                } else {
                                    lang.text(Key::DownloadFinished)
                                },
                                &done.to_string(),
                                &failed.to_string(),
                            ],
                        )
                        .into(),
                    );
                }
            }
        }
        if refresh {
            self.refresh(window);
        }
    }

    /// Detail text for one row, in the language of `lang`.
    fn detail_text(&self, lang: Lang, key: &str) -> Option<(String, f32)> {
        let status = self.status.borrow();
        let status = status.get(key)?;
        Some((status.detail.text(lang), status.percent))
    }

    pub fn refresh(&self, window: &SettingsWindow) {
        let lang = texts::lang_of(window);
        let index = self.index.borrow();
        let installed = &index.costume_counts;
        let matches = |key: &str| is_revue(key) == window.get_revue();
        let count = installed.keys().filter(|key| matches(key)).count();
        let available = self.packages.iter().filter(|p| matches(&p.key));
        window.set_no_installed_models(count == 0);
        window.set_download_summary(
            lang.format(
                Key::DownloadInstalledSummary,
                &[&count.to_string(), &available.clone().count().to_string()],
            )
            .into(),
        );
        if window.get_download_notice().is_empty() {
            window.set_download_notice(lang.text(Key::DownloadNotice).into());
        }
        let custom = installed
            .keys()
            .map(String::as_str)
            .filter(|key| matches(key) && !self.packages.iter().any(|package| package.key == *key));
        let packages = available
            .map(|package| {
                (
                    package.key.as_str(),
                    package.display.as_str(),
                    package.band_display.as_str(),
                    true,
                )
            })
            .chain(custom.map(|key| (key, key, lang.text(Key::DownloadCustomCharacter), false)));
        let query = window.get_download_search().trim().to_lowercase();
        let mut previous_band = "";
        let mut rows = Vec::new();
        for (key, display, band, available) in packages {
            if !query.is_empty()
                && !format!("{key} {display} {band} {}", revue_name(key).unwrap_or(""))
                    .to_lowercase()
                    .contains(&query)
            {
                continue;
            }
            let archive_size = index.sizes.get(key);
            let costumes = installed.get(key).copied().unwrap_or(0);
            let detail = self.detail_text(lang, key).unwrap_or_else(|| {
                (
                    if costumes > 0 {
                        lang.installed_row(costumes, &size(archive_size.copied().unwrap_or(0)))
                    } else if archive_size.is_some() {
                        lang.text(Key::DownloadBrokenRow).to_owned()
                    } else {
                        lang.text(Key::DownloadNotDownloadedRow).to_owned()
                    },
                    0.,
                )
            });
            let group_start = previous_band != band;
            previous_band = band;
            rows.push(DownloadRow {
                key: key.into(),
                display: display.into(),
                band: band.into(),
                group_start,
                installed: costumes > 0,
                available,
                action: if archive_size.is_some() {
                    lang.text(Key::DownloadActionUpdate)
                } else {
                    lang.text(Key::DownloadActionDownload)
                }
                .into(),
                detail: detail.0.into(),
                progress: detail.1,
                active: *self.active.borrow() == key,
            });
        }
        window.set_download_rows(ModelRc::new(VecModel::from(rows)));
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn size(bytes: u64) -> String {
    let mut amount = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if amount < 1024. || unit == "TB" {
            return format!("{amount:.1} {unit}");
        }
        amount /= 1024.;
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use i_slint_backend_testing::{ElementHandle, TestingBackend, TestingBackendOptions};
    use slint::Model;

    #[test]
    fn download_index_keeps_installed_counts_and_broken_archive_sizes() {
        let mut index = ModelIndex::default();
        for (name, size, character) in [
            ("kasumi", 410, Some("kasumi")),
            ("custom", 270, Some("custom")),
            ("extra", 380, Some("custom")),
            ("broken", 42, None),
        ] {
            index.archives.insert(
                format!("models/{name}.zst"),
                index::ArchiveEntry {
                    size,
                    mtime_ns: 0,
                    result: character.map(|key| index::ArchiveScan {
                        character: key.into(),
                        costumes: vec![index::CostumeEntry {
                            id: "casual".into(),
                            path: format!("models/{name}.zst::casual/model.json"),
                            format: pet_config::ModelFormat::Moc,
                        }],
                    }),
                },
            );
        }
        let packages = PackageIndex::from(index);
        assert_eq!(packages.costume_counts.get("kasumi"), Some(&1));
        assert_eq!(packages.costume_counts.get("custom"), Some(&2));
        assert!(!packages.costume_counts.contains_key("broken"));
        assert_eq!(packages.sizes.get("broken"), Some(&42));
        assert_eq!(packages.sizes.get("kasumi"), Some(&410));
    }

    #[test]
    fn fresh_install_download_page_lists_remote_models_filters_and_exposes_download_actions() {
        slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
            renderer_name: Some("software".into()),
            mock_time: true,
            ..Default::default()
        })))
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(root.path());
        let window = super::super::tests::test_window();
        window.set_page(4);
        window.set_first_run(true);
        let catalog = Rc::new(RefCell::new(Catalog::default()));
        let send: Sender = Rc::new(|_| true);
        let picker = Picker::new(Rc::clone(&catalog), &paths, send.clone()).unwrap();
        let downloads =
            Downloads::new(&paths, ModelIndex::default(), catalog, picker, send).unwrap();
        downloads.wire(&window);
        downloads.refresh(&window);
        assert!(window.get_no_installed_models());
        assert!(window.get_download_rows().row_count() >= 40);
        let selected = Rc::new(RefCell::new(String::new()));
        let result = Rc::clone(&selected);
        window.on_download_package(move |key| *result.borrow_mut() = key.to_string());
        window.show().unwrap();
        // Slint delivers the page-changed callback on the next event-loop tick.
        // Let its real background scan complete before exercising row actions.
        for _ in 0..100 {
            super::super::tests::settle_animations(&window);
            downloads.poll(&window);
            if !downloads.busy.get() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!downloads.busy.get());
        for (width, height, scale, theme) in [
            (1080., 620., 1., 1),
            (1180., 680., 1., 0),
            (1180., 680., 1.5, 1),
        ] {
            window.set_theme(theme);
            window
                .window()
                .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
                    scale_factor: scale,
                });
            window.window().set_size(slint::PhysicalSize::new(
                (width * scale) as u32,
                (height * scale) as u32,
            ));
            window
                .window()
                .dispatch_event(slint::platform::WindowEvent::Resized {
                    size: slint::LogicalSize::new(width, height),
                });
            super::super::tests::settle_animations(&window);
            let snapshot = window.window().take_snapshot().unwrap();
            for label in ["下载缺失", "更新已安装", "刷新", "打开目录", "下载"] {
                let button = ElementHandle::find_by_accessible_label(&window, label)
                    .next()
                    .unwrap_or_else(|| panic!("missing {label}"));
                let position = button.absolute_position();
                assert!(
                    position.x >= 210. && position.x + button.size().width <= width,
                    "{label} outside page"
                );
                assert!(
                    position.y >= 0. && position.y + button.size().height <= height,
                    "{label} outside page vertically"
                );
            }
            if let Ok(output) = std::env::var("BANDORI_UI_QA_DIR") {
                std::fs::create_dir_all(&output).unwrap();
                image::save_buffer(
                    std::path::Path::new(&output)
                        .join(format!("downloads-{width}-{scale}-{theme}.png")),
                    snapshot.as_bytes(),
                    snapshot.width(),
                    snapshot.height(),
                    image::ColorType::Rgba8,
                )
                .unwrap();
            }
        }
        ElementHandle::find_by_accessible_label(&window, "下载")
            .next()
            .unwrap()
            .invoke_accessible_default_action();
        assert_eq!(*selected.borrow(), "kasumi");
        window.set_download_search("MyGO".into());
        super::super::tests::settle_animations(&window);
        assert_eq!(window.get_download_rows().row_count(), 5);
        window.set_download_search("千早爱音".into());
        super::super::tests::settle_animations(&window);
        assert_eq!(window.get_download_rows().row_count(), 1);
        assert_eq!(window.get_download_rows().row_data(0).unwrap().key, "anon");
        window.set_download_search("不存在的角色".into());
        super::super::tests::settle_animations(&window);
        assert_eq!(window.get_download_rows().row_count(), 0);
    }
}
