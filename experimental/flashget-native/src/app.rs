use crate::{
    format::{
        can_pause, can_resume, format_bytes, format_eta, format_speed, source_link, split_links,
        status_label, LinkKind,
    },
    prefs::{load_preferences, save_preferences, Preferences},
};
use egui::{Color32, Context, ProgressBar, RichText, ScrollArea, Vec2};
use flashget_core::{
    engines::{bt, http},
    system::{self, shutdown},
    tasks::{lifecycle, scheduler},
    AppEvent, AppState, DownloadTask, EventSink, Manager, SharedEventSink, TargetProbe, TaskStatus,
    TorrentMetadata,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskFilter {
    All,
    Active,
    Completed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Info,
    Error,
}

struct Toast {
    id: u64,
    kind: ToastKind,
    message: String,
    created: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IntakeKind {
    Http,
    Magnet,
    Torrent,
}

struct IntakeJob {
    id: u64,
    label: String,
    kind: IntakeKind,
    source: String,
    destination: String,
    connections: usize,
    waiting_user: bool,
    error: Option<String>,
    abort: Option<tokio::task::AbortHandle>,
}

struct PendingConflict {
    job_id: u64,
    probe: TargetProbe,
    connections: usize,
}

struct PendingTorrentChoice {
    job_id: u64,
    meta: TorrentMetadata,
    destination: String,
    selected: Vec<bool>,
}

enum UiMsg {
    CoreEvent(AppEvent),
    InitialLoaded {
        tasks: Result<Vec<DownloadTask>, String>,
        upload_limit: Result<u32, String>,
        shutdown_when_done: bool,
    },
    TaskUpserted {
        task: DownloadTask,
        job_id: Option<u64>,
    },
    TaskDeleted(String),
    ProbeReady {
        job_id: u64,
        probe: TargetProbe,
        connections: usize,
    },
    TorrentParsed {
        job_id: u64,
        meta: TorrentMetadata,
        destination: String,
    },
    IntakeFailed {
        job_id: u64,
        error: String,
    },
    UploadLimitSaved(Result<u32, String>),
    SettingsSaved(Result<Preferences, String>),
    FirewallAllowFinished(Result<(), String>),
    Info(String),
    Error(String),
}

struct EguiEventSink {
    tx: mpsc::UnboundedSender<UiMsg>,
    ctx: Context,
}

impl EventSink for EguiEventSink {
    fn emit(&self, event: AppEvent) {
        let _ = self.tx.send(UiMsg::CoreEvent(event));
        self.ctx.request_repaint();
    }
}

pub struct FlashGetApp {
    ctx: Context,
    rt: Arc<tokio::runtime::Runtime>,
    manager: Manager,
    sink: SharedEventSink,
    tx: mpsc::UnboundedSender<UiMsg>,
    rx: mpsc::UnboundedReceiver<UiMsg>,

    ready: bool,
    restore_error: Option<String>,
    tasks: HashMap<String, DownloadTask>,
    task_order: Vec<String>,
    filter: TaskFilter,
    query: String,

    prefs: Preferences,
    upload_limit_kib: u32,
    upload_limit_draft: String,
    saving_upload_limit: bool,
    shutdown_when_done: bool,

    firewall_warning: Option<String>,
    allowing_firewall: bool,
    shutdown_notice: Option<String>,

    // Add task dialog
    show_add_dialog: bool,
    add_urls: String,
    add_destination: String,
    add_connections: usize,

    // Settings dialog
    show_settings_dialog: bool,
    settings_draft: Preferences,

    // Intake queue (resolving magnets / probing HTTP / parsing torrents)
    intake: Vec<IntakeJob>,
    next_intake_id: u64,

    // Conflict queue & torrent file picker queue
    conflicts: VecDeque<PendingConflict>,
    torrent_choices: VecDeque<PendingTorrentChoice>,

    // Delete confirmation
    confirm_delete: Option<(String, String)>,

    // Toasts
    toasts: Vec<Toast>,
    next_toast_id: u64,
}

impl FlashGetApp {
    pub fn new(ctx: Context, rt: Arc<tokio::runtime::Runtime>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let manager = Arc::new(AppState::default());
        let sink: SharedEventSink = Arc::new(EguiEventSink {
            tx: tx.clone(),
            ctx: ctx.clone(),
        });
        let prefs = load_preferences();

        system::warn_if_firewall_blocks_inbound(&sink);

        // Kick off initial restore & config sync on Tokio runtime.
        {
            let manager = manager.clone();
            let sink = sink.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            let max_concurrent = prefs.max_concurrent;
            let download_limit_kib = prefs.download_limit_kib;
            rt.spawn(async move {
                let _ =
                    scheduler::configure(&sink, &manager, max_concurrent, download_limit_kib).await;
                let tasks = lifecycle::list_tasks(&sink, &manager)
                    .await
                    .map_err(|e| e.into_user_string("list_tasks"));
                let upload_limit = bt::get_bt_upload_limit(&manager)
                    .await
                    .map_err(|e| e.into_user_string("get_bt_upload_limit"));
                let shutdown_when_done = shutdown::get_shutdown_when_done(&manager);
                let _ = tx.send(UiMsg::InitialLoaded {
                    tasks,
                    upload_limit,
                    shutdown_when_done,
                });
                ctx.request_repaint();
            });
        }

        let add_destination = prefs.destination.clone();
        let add_connections = prefs.connections;
        let settings_draft = prefs.clone();

        Self {
            ctx,
            rt,
            manager,
            sink,
            tx,
            rx,
            ready: false,
            restore_error: None,
            tasks: HashMap::new(),
            task_order: Vec::new(),
            filter: TaskFilter::All,
            query: String::new(),
            prefs,
            upload_limit_kib: 0,
            upload_limit_draft: "0".to_owned(),
            saving_upload_limit: false,
            shutdown_when_done: false,
            firewall_warning: None,
            allowing_firewall: false,
            shutdown_notice: None,
            show_add_dialog: false,
            add_urls: String::new(),
            add_destination,
            add_connections,
            show_settings_dialog: false,
            settings_draft,
            intake: Vec::new(),
            next_intake_id: 1,
            conflicts: VecDeque::new(),
            torrent_choices: VecDeque::new(),
            confirm_delete: None,
            toasts: Vec::new(),
            next_toast_id: 1,
        }
    }

    fn push_toast(&mut self, kind: ToastKind, message: impl Into<String>) {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        self.toasts.push(Toast {
            id,
            kind,
            message: message.into(),
            created: Instant::now(),
        });
        if self.toasts.len() > 5 {
            self.toasts.remove(0);
        }
    }

    fn upsert_task(&mut self, task: DownloadTask) {
        if !self.tasks.contains_key(&task.id) {
            self.task_order.insert(0, task.id.clone());
        }
        self.tasks.insert(task.id.clone(), task);
    }

    fn drain_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                UiMsg::CoreEvent(event) => match event {
                    AppEvent::DownloadProgress(task) => self.upsert_task(*task),
                    AppEvent::ShutdownScheduled(seconds) => {
                        self.shutdown_notice = Some(format!(
                            "所有任务已完成，计算机将在 {seconds} 秒后关机。关闭左侧开关可取消。"
                        ));
                    }
                    AppEvent::ShutdownError(message) => {
                        self.shutdown_notice = None;
                        self.push_toast(ToastKind::Error, message);
                    }
                    AppEvent::FirewallWarning(message) => {
                        self.firewall_warning = Some(message);
                    }
                },
                UiMsg::InitialLoaded {
                    tasks,
                    upload_limit,
                    shutdown_when_done,
                } => {
                    self.ready = true;
                    self.shutdown_when_done = shutdown_when_done;
                    match tasks {
                        Ok(list) => {
                            self.tasks.clear();
                            self.task_order.clear();
                            for task in list {
                                self.task_order.push(task.id.clone());
                                self.tasks.insert(task.id.clone(), task);
                            }
                        }
                        Err(err) => {
                            self.restore_error = Some(err);
                        }
                    }
                    if let Ok(kib) = upload_limit {
                        self.upload_limit_kib = kib;
                        self.upload_limit_draft = kib.to_string();
                    }
                }
                UiMsg::TaskUpserted { task, job_id } => {
                    if let Some(id) = job_id {
                        self.intake.retain(|job| job.id != id);
                    }
                    self.upsert_task(task);
                }
                UiMsg::TaskDeleted(id) => {
                    self.tasks.remove(&id);
                    self.task_order.retain(|item| item != &id);
                }
                UiMsg::ProbeReady {
                    job_id,
                    probe,
                    connections,
                } => {
                    if probe.exists {
                        if let Some(job) = self.intake.iter_mut().find(|j| j.id == job_id) {
                            job.waiting_user = true;
                            job.abort = None;
                        }
                        self.conflicts.push_back(PendingConflict {
                            job_id,
                            probe,
                            connections,
                        });
                    } else {
                        self.spawn_create_http(job_id, probe.probe_id, connections, None);
                    }
                }
                UiMsg::TorrentParsed {
                    job_id,
                    meta,
                    destination,
                } => {
                    if meta.files.len() <= 1 {
                        self.spawn_create_torrent(job_id, meta.source_path, destination, None);
                    } else {
                        if let Some(job) = self.intake.iter_mut().find(|j| j.id == job_id) {
                            job.waiting_user = true;
                            job.abort = None;
                        }
                        let count = meta.files.len();
                        self.torrent_choices.push_back(PendingTorrentChoice {
                            job_id,
                            meta,
                            destination,
                            selected: vec![true; count],
                        });
                    }
                }
                UiMsg::IntakeFailed { job_id, error } => {
                    if let Some(job) = self.intake.iter_mut().find(|j| j.id == job_id) {
                        job.error = Some(error.clone());
                        job.waiting_user = false;
                        job.abort = None;
                    }
                    self.push_toast(ToastKind::Error, error);
                }
                UiMsg::UploadLimitSaved(result) => {
                    self.saving_upload_limit = false;
                    match result {
                        Ok(kib) => {
                            self.upload_limit_kib = kib;
                            self.upload_limit_draft = kib.to_string();
                            let label = if kib == 0 {
                                "BT 上传限速已取消".to_owned()
                            } else {
                                format!("BT 上传限速已设为 {kib} KiB/s")
                            };
                            self.push_toast(ToastKind::Info, label);
                        }
                        Err(err) => self.push_toast(ToastKind::Error, err),
                    }
                }
                UiMsg::SettingsSaved(result) => match result {
                    Ok(next) => {
                        self.prefs = next.clone();
                        self.add_destination = next.destination.clone();
                        self.add_connections = next.connections;
                        if let Err(err) = save_preferences(&next) {
                            self.push_toast(ToastKind::Error, err);
                        } else {
                            self.push_toast(ToastKind::Info, "下载设置已保存");
                        }
                        self.show_settings_dialog = false;
                    }
                    Err(err) => self.push_toast(ToastKind::Error, err),
                },
                UiMsg::FirewallAllowFinished(result) => {
                    self.allowing_firewall = false;
                    match result {
                        Ok(()) => {
                            self.firewall_warning = None;
                            self.push_toast(ToastKind::Info, "已添加 Windows 防火墙入站放行规则");
                        }
                        Err(err) => self.push_toast(ToastKind::Error, err),
                    }
                }
                UiMsg::Info(msg) => self.push_toast(ToastKind::Info, msg),
                UiMsg::Error(msg) => self.push_toast(ToastKind::Error, msg),
            }
        }

        // Expire old toasts after 5 seconds.
        let now = Instant::now();
        self.toasts
            .retain(|t| now.duration_since(t.created) < Duration::from_secs(5));
        if !self.toasts.is_empty() {
            self.ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn spawn_create_http(
        &mut self,
        job_id: u64,
        probe_id: String,
        connections: usize,
        file_name_override: Option<String>,
    ) {
        let manager = self.manager.clone();
        let sink = self.sink.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let handle = self.rt.spawn(async move {
            match http::create_download(&sink, &manager, probe_id, connections, file_name_override)
                .await
            {
                Ok(task) => {
                    let _ = tx.send(UiMsg::TaskUpserted {
                        task,
                        job_id: Some(job_id),
                    });
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::IntakeFailed {
                        job_id,
                        error: e.into_user_string("create_download"),
                    });
                }
            }
            ctx.request_repaint();
        });
        if let Some(job) = self.intake.iter_mut().find(|j| j.id == job_id) {
            job.waiting_user = false;
            job.abort = Some(handle.abort_handle());
        }
    }

    fn spawn_create_torrent(
        &mut self,
        job_id: u64,
        path: String,
        destination: String,
        only_files: Option<Vec<usize>>,
    ) {
        let manager = self.manager.clone();
        let sink = self.sink.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let dest = if destination.trim().is_empty() {
            None
        } else {
            Some(destination)
        };
        let handle = self.rt.spawn(async move {
            match bt::create_torrent_download(&sink, &manager, path, dest, only_files).await {
                Ok(task) => {
                    let _ = tx.send(UiMsg::TaskUpserted {
                        task,
                        job_id: Some(job_id),
                    });
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::IntakeFailed {
                        job_id,
                        error: e.into_user_string("create_torrent_download"),
                    });
                }
            }
            ctx.request_repaint();
        });
        if let Some(job) = self.intake.iter_mut().find(|j| j.id == job_id) {
            job.waiting_user = false;
            job.abort = Some(handle.abort_handle());
        }
    }

    fn start_intake_job(&mut self, job_id: u64) {
        let Some(job) = self.intake.iter().find(|j| j.id == job_id) else {
            return;
        };
        let kind = job.kind;
        let source = job.source.clone();
        let destination = job.destination.clone();
        let connections = job.connections;
        let label = job.label.clone();

        let manager = self.manager.clone();
        let sink = self.sink.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let dest_opt = if destination.trim().is_empty() {
            None
        } else {
            Some(destination.clone())
        };

        let handle = match kind {
            IntakeKind::Http => self.rt.spawn(async move {
                match http::probe_target(&manager, source, dest_opt).await {
                    Ok(probe) => {
                        let _ = tx.send(UiMsg::ProbeReady {
                            job_id,
                            probe,
                            connections,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(UiMsg::IntakeFailed {
                            job_id,
                            error: format!("{label}失败：{}", e.into_user_string("probe_target")),
                        });
                    }
                }
                ctx.request_repaint();
            }),
            IntakeKind::Magnet => self.rt.spawn(async move {
                match bt::create_magnet_download(&sink, &manager, source, dest_opt).await {
                    Ok(task) => {
                        let _ = tx.send(UiMsg::TaskUpserted {
                            task,
                            job_id: Some(job_id),
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(UiMsg::IntakeFailed {
                            job_id,
                            error: format!(
                                "{label}失败：{}",
                                e.into_user_string("create_magnet_download")
                            ),
                        });
                    }
                }
                ctx.request_repaint();
            }),
            IntakeKind::Torrent => self.rt.spawn(async move {
                match bt::parse_torrent(source).await {
                    Ok(meta) => {
                        let _ = tx.send(UiMsg::TorrentParsed {
                            job_id,
                            meta,
                            destination,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(UiMsg::IntakeFailed {
                            job_id,
                            error: format!("种子解析失败：{}", e.into_user_string("parse_torrent")),
                        });
                    }
                }
                ctx.request_repaint();
            }),
        };

        if let Some(job) = self.intake.iter_mut().find(|j| j.id == job_id) {
            job.error = None;
            job.waiting_user = false;
            job.abort = Some(handle.abort_handle());
        }
    }

    fn cancel_intake_job(&mut self, job_id: u64) {
        if let Some(pos) = self.intake.iter().position(|j| j.id == job_id) {
            let job = self.intake.remove(pos);
            if let Some(abort) = job.abort {
                abort.abort();
            }
        }
        self.conflicts.retain(|c| c.job_id != job_id);
        self.torrent_choices.retain(|c| c.job_id != job_id);
    }

    fn submit_links(&mut self) {
        let items = split_links(&self.add_urls);
        if items.is_empty() {
            self.push_toast(ToastKind::Error, "请输入至少一个有效的下载链接");
            return;
        }
        let mut target = self.add_destination.trim().to_owned();
        if target.is_empty() && items.iter().any(|i| i.kind == LinkKind::Magnet) {
            if let Some(dir) = rfd::FileDialog::new()
                .set_title("选择磁力链接保存目录")
                .pick_folder()
            {
                target = dir.to_string_lossy().into_owned();
                self.add_destination = target.clone();
            } else {
                return;
            }
        }

        self.prefs.destination = target.clone();
        self.prefs.connections = self.add_connections;
        let _ = save_preferences(&self.prefs);

        let connections = self.add_connections;
        let mut new_ids = Vec::with_capacity(items.len());
        for item in items {
            let id = self.next_intake_id;
            self.next_intake_id += 1;
            let (kind, kind_name) = match item.kind {
                LinkKind::Http => (IntakeKind::Http, "普通链接"),
                LinkKind::Magnet => (IntakeKind::Magnet, "磁力链接"),
            };
            self.intake.push(IntakeJob {
                id,
                label: format!("第 {} 行 · {kind_name}", item.line),
                kind,
                source: item.source,
                destination: target.clone(),
                connections,
                waiting_user: false,
                error: None,
                abort: None,
            });
            new_ids.push(id);
        }
        for id in new_ids {
            self.start_intake_job(id);
        }

        self.add_urls.clear();
        self.show_add_dialog = false;
    }

    fn choose_torrents(&mut self) {
        let Some(paths) = rfd::FileDialog::new()
            .set_title("选择种子文件（可多选）")
            .add_filter("BitTorrent 种子", &["torrent"])
            .pick_files()
        else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        let mut dialog =
            rfd::FileDialog::new().set_title(format!("选择 {} 个种子的保存目录", paths.len()));
        if !self.prefs.destination.trim().is_empty() {
            dialog = dialog.set_directory(&self.prefs.destination);
        }
        let Some(dir) = dialog.pick_folder() else {
            return;
        };
        let destination = dir.to_string_lossy().into_owned();
        self.prefs.destination = destination.clone();
        self.add_destination = destination.clone();
        let _ = save_preferences(&self.prefs);

        let mut new_ids = Vec::with_capacity(paths.len());
        for path in paths {
            let id = self.next_intake_id;
            self.next_intake_id += 1;
            let file_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "种子文件".to_owned());
            self.intake.push(IntakeJob {
                id,
                label: file_name,
                kind: IntakeKind::Torrent,
                source: path.to_string_lossy().into_owned(),
                destination: destination.clone(),
                connections: self.prefs.connections,
                waiting_user: false,
                error: None,
                abort: None,
            });
            new_ids.push(id);
        }
        for id in new_ids {
            self.start_intake_job(id);
        }
    }

    fn pause_task(&self, id: String) {
        let manager = self.manager.clone();
        let sink = self.sink.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            match lifecycle::pause_download(&manager, &id).await {
                Ok(()) => {
                    if let Some(task) = manager.tasks.tasks.read().await.get(&id) {
                        sink.emit(AppEvent::download_progress(task.info.clone()));
                    }
                    scheduler::dispatch(&sink, &manager).await;
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(e.into_user_string("pause_download")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn resume_task(&self, id: String) {
        let manager = self.manager.clone();
        let sink = self.sink.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            if let Err(e) = lifecycle::resume_download(&sink, &manager, &id).await {
                let _ = tx.send(UiMsg::Error(e.into_user_string("resume_download")));
            }
            ctx.request_repaint();
        });
    }

    fn prioritize_task(&self, id: String) {
        let manager = self.manager.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            match scheduler::promote(&manager, &id).await {
                Ok(()) => {
                    let _ = tx.send(UiMsg::Info("已安排在下一个空闲名额下载".to_owned()));
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(e.into_user_string("prioritize_download")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn delete_task(&self, id: String) {
        let manager = self.manager.clone();
        let sink = self.sink.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            match lifecycle::delete_download(&manager, &id).await {
                Ok(()) => {
                    let _ = tx.send(UiMsg::TaskDeleted(id));
                    scheduler::dispatch(&sink, &manager).await;
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(e.into_user_string("delete_download")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn open_target(&self, task: DownloadTask, folder: bool) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            match lifecycle::task_target(&task, folder).await {
                Ok(path) => {
                    if let Err(e) = open::that(&path) {
                        let _ = tx.send(UiMsg::Error(format!("无法打开：{e}")));
                    }
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(e.into_user_string("open_task_target")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn visible_tasks(&self) -> Vec<DownloadTask> {
        let q = self.query.trim().to_ascii_lowercase();
        self.task_order
            .iter()
            .filter_map(|id| self.tasks.get(id))
            .filter(|task| match self.filter {
                TaskFilter::All => true,
                TaskFilter::Active => task.status.is_active(),
                TaskFilter::Completed => task.status == TaskStatus::Completed,
            })
            .filter(|task| {
                if q.is_empty() {
                    true
                } else {
                    task.file_name.to_ascii_lowercase().contains(&q)
                        || task.url.to_ascii_lowercase().contains(&q)
                        || task.destination.to_ascii_lowercase().contains(&q)
                }
            })
            .cloned()
            .collect()
    }

    fn render_sidebar(&mut self, ctx: &Context) {
        let total_count = self.tasks.len();
        let active_count = self.tasks.values().filter(|t| t.status.is_active()).count();
        let completed_count = self
            .tasks
            .values()
            .filter(|t| t.status == TaskStatus::Completed)
            .count();
        let total_speed: u64 = self
            .tasks
            .values()
            .filter(|t| t.status == TaskStatus::Downloading)
            .map(|t| t.speed)
            .sum();

        egui::SidePanel::left("sidebar")
            .exact_width(230.0)
            .resizable(false)
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("闪载")
                            .size(22.0)
                            .strong()
                            .color(Color32::from_rgb(15, 23, 42)),
                    );
                    ui.label(
                        RichText::new("原生版")
                            .size(11.0)
                            .color(Color32::from_rgb(37, 99, 235)),
                    );
                });
                ui.label(
                    RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                        .small()
                        .color(Color32::from_rgb(100, 116, 139)),
                );
                ui.add_space(16.0);

                for (filter, label, count) in [
                    (TaskFilter::All, "全部任务", total_count),
                    (TaskFilter::Active, "正在下载", active_count),
                    (TaskFilter::Completed, "已完成", completed_count),
                ] {
                    let selected = self.filter == filter;
                    let text = format!("{label}  ({count})");
                    let btn =
                        egui::Button::new(RichText::new(text).size(14.0).color(if selected {
                            Color32::WHITE
                        } else {
                            Color32::from_rgb(30, 41, 59)
                        }))
                        .fill(if selected {
                            Color32::from_rgb(37, 99, 235)
                        } else {
                            Color32::TRANSPARENT
                        })
                        .min_size(Vec2::new(ui.available_width(), 34.0));
                    if ui.add(btn).clicked() {
                        self.filter = filter;
                    }
                }

                ui.add_space(16.0);
                ui.separator();
                ui.add_space(10.0);

                ui.label(
                    RichText::new("实时总速度")
                        .small()
                        .color(Color32::from_rgb(100, 116, 139)),
                );
                ui.label(
                    RichText::new(format_speed(total_speed))
                        .size(18.0)
                        .strong()
                        .color(Color32::from_rgb(37, 99, 235)),
                );

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);

                ui.label(RichText::new("BT 上传限速 (KiB/s)").strong().size(13.0));
                ui.label(
                    RichText::new("0 表示不限速")
                        .small()
                        .color(Color32::from_rgb(100, 116, 139)),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.upload_limit_draft)
                            .desired_width(96.0),
                    );
                    if ui
                        .add_enabled(
                            self.ready && !self.saving_upload_limit,
                            egui::Button::new("保存"),
                        )
                        .clicked()
                    {
                        match self.upload_limit_draft.trim().parse::<u32>() {
                            Ok(kib) => {
                                self.saving_upload_limit = true;
                                let manager = self.manager.clone();
                                let tx = self.tx.clone();
                                let ctx = self.ctx.clone();
                                self.rt.spawn(async move {
                                    let res = bt::set_bt_upload_limit(&manager, kib)
                                        .await
                                        .map(|()| kib)
                                        .map_err(|e| e.into_user_string("set_bt_upload_limit"));
                                    let _ = tx.send(UiMsg::UploadLimitSaved(res));
                                    ctx.request_repaint();
                                });
                            }
                            Err(_) => {
                                self.push_toast(ToastKind::Error, "请输入有效的非负整数 (KiB/s)");
                            }
                        }
                    }
                });

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);

                let mut shutdown_flag = self.shutdown_when_done;
                if ui.checkbox(&mut shutdown_flag, "全部完成后关机").changed() {
                    self.shutdown_when_done = shutdown_flag;
                    shutdown::set_shutdown_when_done(&self.manager, shutdown_flag);
                    if !shutdown_flag {
                        self.shutdown_notice = None;
                    }
                }
            });
    }

    fn render_main(&mut self, ctx: &Context) {
        let visible = self.visible_tasks();
        let any_pausable = visible.iter().any(|t| can_pause(t.status));
        let any_resumable = visible.iter().any(|t| can_resume(t.status));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(&ctx.style())
                    .fill(Color32::from_rgb(248, 250, 252))
                    .inner_margin(egui::Margin::same(20)),
            )
            .show(ctx, |ui| {
                // Header
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("下载任务")
                                .size(22.0)
                                .strong()
                                .color(Color32::from_rgb(15, 23, 42)),
                        );
                        let max_str = if self.prefs.max_concurrent == 0 {
                            "并发任务不限".to_owned()
                        } else {
                            format!("最多同时下载 {} 项", self.prefs.max_concurrent)
                        };
                        let limit_str = if self.prefs.download_limit_kib == 0 {
                            "下载不限速".to_owned()
                        } else {
                            format!("总限速 {} KiB/s", self.prefs.download_limit_kib)
                        };
                        ui.label(
                            RichText::new(format!("{max_str} · {limit_str}"))
                                .small()
                                .color(Color32::from_rgb(100, 116, 139)),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let primary = egui::Button::new(
                            RichText::new("+ 新建任务").color(Color32::WHITE).strong(),
                        )
                        .fill(Color32::from_rgb(37, 99, 235));
                        if ui.add_enabled(self.ready, primary).clicked() {
                            self.add_destination = self.prefs.destination.clone();
                            self.add_connections = self.prefs.connections;
                            self.show_add_dialog = true;
                        }
                        if ui
                            .add_enabled(self.ready, egui::Button::new("添加种子"))
                            .clicked()
                        {
                            self.choose_torrents();
                        }
                        if ui
                            .add_enabled(self.ready, egui::Button::new("下载设置"))
                            .clicked()
                        {
                            self.settings_draft = self.prefs.clone();
                            self.show_settings_dialog = true;
                        }
                    });
                });

                ui.add_space(10.0);

                // Intake panel: shows active magnet/HTTP/torrent resolution, errors, retry & cancel
                if !self.intake.is_empty() {
                    let mut retry_id = None;
                    let mut cancel_id = None;
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(239, 246, 255))
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            for job in &self.intake {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if job.error.is_some() {
                                            if ui.small_button("移除").clicked() {
                                                cancel_id = Some(job.id);
                                            }
                                            if ui.small_button("重试").clicked() {
                                                retry_id = Some(job.id);
                                            }
                                        } else if !job.waiting_user
                                            && ui.small_button("取消解析").clicked()
                                        {
                                            cancel_id = Some(job.id);
                                        }

                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                if job.error.is_none() && !job.waiting_user {
                                                    ui.spinner();
                                                }
                                                let status_text = if let Some(err) = &job.error {
                                                    RichText::new(format!(
                                                        "#{} {} — {}",
                                                        job.id, job.label, err
                                                    ))
                                                    .small()
                                                    .color(Color32::from_rgb(185, 28, 28))
                                                } else if job.waiting_user {
                                                    RichText::new(format!(
                                                        "#{} {} — 等待确认",
                                                        job.id, job.label
                                                    ))
                                                    .small()
                                                    .color(Color32::from_rgb(30, 64, 175))
                                                } else if job.kind == IntakeKind::Magnet {
                                                    RichText::new(format!(
                                                        "#{} {} — 正在从 DHT / Tracker 获取元数据（首次可能较慢）…",
                                                        job.id, job.label
                                                    ))
                                                    .small()
                                                    .color(Color32::from_rgb(30, 64, 175))
                                                } else {
                                                    RichText::new(format!(
                                                        "#{} {} — 正在解析…",
                                                        job.id, job.label
                                                    ))
                                                    .small()
                                                    .color(Color32::from_rgb(30, 64, 175))
                                                };
                                                ui.add(egui::Label::new(status_text).wrap());
                                            },
                                        );
                                    },
                                );
                            }
                        });
                    ui.add_space(6.0);
                    if let Some(id) = retry_id {
                        self.start_intake_job(id);
                    }
                    if let Some(id) = cancel_id {
                        self.cancel_intake_job(id);
                    }
                }

                // Notices
                if let Some(err) = &self.restore_error {
                    render_notice(
                        ui,
                        Color32::from_rgb(254, 242, 242),
                        Color32::from_rgb(185, 28, 28),
                        &format!("恢复任务失败：{err}"),
                        false,
                    );
                }
                if let Some(msg) = self.firewall_warning.clone() {
                    let mut dismissed = false;
                    let mut allow_clicked = false;
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(255, 251, 235))
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("×").clicked() {
                                        dismissed = true;
                                    }
                                    let label = if self.allowing_firewall {
                                        "放行中…"
                                    } else {
                                        "一键放行"
                                    };
                                    let btn = egui::Button::new(
                                        RichText::new(label).small().strong().color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(217, 119, 6));
                                    if ui.add_enabled(!self.allowing_firewall, btn).clicked() {
                                        allow_clicked = true;
                                    }
                                    ui.with_layout(
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&msg)
                                                        .small()
                                                        .color(Color32::from_rgb(146, 64, 14)),
                                                )
                                                .wrap(),
                                            );
                                        },
                                    );
                                },
                            );
                        });
                    ui.add_space(4.0);
                    if dismissed {
                        self.firewall_warning = None;
                    }
                    if allow_clicked {
                        self.allowing_firewall = true;
                        let tx = self.tx.clone();
                        let ctx = self.ctx.clone();
                        self.rt.spawn(async move {
                            let res = tokio::task::spawn_blocking(
                                system::firewall::allow_inbound_in_firewall,
                            )
                            .await
                            .unwrap_or_else(|e| Err(format!("防火墙放行任务异常：{e}")));
                            let _ = tx.send(UiMsg::FirewallAllowFinished(res));
                            ctx.request_repaint();
                        });
                    }
                }
                if let Some(msg) = self.shutdown_notice.clone() {
                    if render_notice(
                        ui,
                        Color32::from_rgb(239, 246, 255),
                        Color32::from_rgb(30, 64, 175),
                        &msg,
                        true,
                    ) {
                        self.shutdown_notice = None;
                    }
                }

                if !self.prefs.destination.is_empty() {
                    ui.label(
                        RichText::new(format!("当前保存目录：{}", self.prefs.destination))
                            .small()
                            .color(Color32::from_rgb(71, 85, 105)),
                    );
                }

                ui.add_space(8.0);

                // Search & batch controls
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text("搜索名称、链接或目录")
                            .desired_width(280.0),
                    );
                    ui.label(
                        RichText::new(format!("{} 项", visible.len()))
                            .small()
                            .color(Color32::from_rgb(100, 116, 139)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(any_resumable, egui::Button::new("继续 / 重试列表"))
                            .clicked()
                        {
                            for task in &visible {
                                if can_resume(task.status) {
                                    self.resume_task(task.id.clone());
                                }
                            }
                        }
                        if ui
                            .add_enabled(any_pausable, egui::Button::new("暂停当前列表"))
                            .clicked()
                        {
                            for task in &visible {
                                if can_pause(task.status) {
                                    self.pause_task(task.id.clone());
                                }
                            }
                        }
                    });
                });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);

                if !self.ready {
                    ui.label("正在恢复下载任务…");
                    return;
                }

                if visible.is_empty() {
                    let has_resolving = self.intake.iter().any(|j| j.error.is_none());
                    ui.vertical_centered(|ui| {
                        ui.add_space(48.0);
                        ui.label(
                            RichText::new(if has_resolving {
                                "正在解析新任务，解析完成后会自动出现在此处…"
                            } else {
                                "暂无下载任务"
                            })
                            .size(16.0)
                            .color(Color32::from_rgb(100, 116, 139)),
                        );
                        ui.add_space(8.0);
                        if !has_resolving && ui.button("新建第一个任务").clicked() {
                            self.show_add_dialog = true;
                        }
                    });
                    return;
                }

                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for task in &visible {
                            self.render_task_row(ui, task);
                            ui.add_space(8.0);
                        }
                    });
            });
    }

    fn render_task_row(&mut self, ui: &mut egui::Ui, task: &DownloadTask) {
        let status_color = match task.status {
            TaskStatus::Downloading => Color32::from_rgb(37, 99, 235),
            TaskStatus::Completed => Color32::from_rgb(22, 163, 74),
            TaskStatus::Failed => Color32::from_rgb(220, 38, 38),
            TaskStatus::Checking | TaskStatus::Queued => Color32::from_rgb(217, 119, 6),
            TaskStatus::Paused => Color32::from_rgb(100, 116, 139),
        };

        egui::Frame::group(ui.style())
            .fill(Color32::WHITE)
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&task.file_name)
                            .strong()
                            .size(14.5)
                            .color(Color32::from_rgb(15, 23, 42)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(status_label(task.status))
                                .strong()
                                .small()
                                .color(status_color),
                        );
                        if task.bt.is_some() {
                            ui.label(
                                RichText::new("BT")
                                    .small()
                                    .color(Color32::from_rgb(124, 58, 237)),
                            );
                        }
                    });
                });

                ui.add_space(4.0);

                let fraction = if task.total > 0 {
                    (task.downloaded as f32 / task.total as f32).clamp(0.0, 1.0)
                } else if task.status == TaskStatus::Completed {
                    1.0
                } else {
                    0.0
                };
                ui.add(
                    ProgressBar::new(fraction)
                        .desired_height(8.0)
                        .fill(status_color),
                );

                ui.add_space(4.0);

                ui.horizontal_wrapped(|ui| {
                    let size_text = if task.total > 0 {
                        format!(
                            "{} / {} ({:.1}%)",
                            format_bytes(task.downloaded),
                            format_bytes(task.total),
                            fraction * 100.0
                        )
                    } else {
                        format_bytes(task.downloaded)
                    };
                    ui.label(
                        RichText::new(size_text)
                            .small()
                            .color(Color32::from_rgb(71, 85, 105)),
                    );
                    ui.label(
                        RichText::new(format!("速度：{}", format_speed(task.speed)))
                            .small()
                            .color(Color32::from_rgb(71, 85, 105)),
                    );
                    ui.label(
                        RichText::new(format!("剩余：{}", format_eta(task.eta_seconds)))
                            .small()
                            .color(Color32::from_rgb(71, 85, 105)),
                    );
                    if let Some(bt) = &task.bt {
                        ui.label(
                            RichText::new(format!(
                                "节点：{}/{} · 上传：{}",
                                task.peers_connected,
                                task.peers_seen,
                                format_speed(bt.upload_speed)
                            ))
                            .small()
                            .color(Color32::from_rgb(100, 116, 139)),
                        );
                    }
                });

                if let Some(err) = &task.error {
                    ui.label(
                        RichText::new(format!("错误：{err}"))
                            .small()
                            .color(Color32::from_rgb(220, 38, 38)),
                    );
                }

                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    if can_pause(task.status) && ui.small_button("暂停").clicked() {
                        self.pause_task(task.id.clone());
                    }
                    if can_resume(task.status) {
                        let label = if task.status == TaskStatus::Failed {
                            "重试"
                        } else {
                            "继续"
                        };
                        if ui.small_button(label).clicked() {
                            self.resume_task(task.id.clone());
                        }
                    }
                    if task.status == TaskStatus::Queued && ui.small_button("优先").clicked() {
                        self.prioritize_task(task.id.clone());
                    }
                    if task.status == TaskStatus::Completed
                        && task.bt.is_none()
                        && ui.small_button("打开文件").clicked()
                    {
                        self.open_target(task.clone(), false);
                    }
                    if ui.small_button("打开目录").clicked() {
                        self.open_target(task.clone(), true);
                    }
                    if ui.small_button("复制链接").clicked() {
                        ui.ctx().copy_text(source_link(task));
                        self.push_toast(
                            ToastKind::Info,
                            if task.bt.is_some() {
                                "已复制磁力链接"
                            } else {
                                "已复制下载链接"
                            },
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button(
                                RichText::new("删除").color(Color32::from_rgb(220, 38, 38)),
                            )
                            .clicked()
                        {
                            self.confirm_delete = Some((task.id.clone(), task.file_name.clone()));
                        }
                    });
                });
            });
    }

    fn render_modals(&mut self, ctx: &Context) {
        // 1. Add Task Modal
        if self.show_add_dialog {
            let mut open = true;
            egui::Window::new("新建下载任务")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .fixed_size([520.0, 300.0])
                .show(ctx, |ui| {
                    ui.label("下载链接（支持多行粘贴 HTTP/HTTPS 与 magnet: 磁力链接）");
                    ui.add(
                        egui::TextEdit::multiline(&mut self.add_urls)
                            .desired_rows(5)
                            .desired_width(f32::INFINITY)
                            .hint_text("https://example.com/file.zip\nmagnet:?xt=urn:btih:..."),
                    );
                    ui.add_space(6.0);

                    ui.label("保存目录");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.add_destination)
                                .desired_width(390.0),
                        );
                        if ui.button("选择目录").clicked() {
                            if let Some(dir) = rfd::FileDialog::new()
                                .set_title("选择下载目录")
                                .pick_folder()
                            {
                                self.add_destination = dir.to_string_lossy().into_owned();
                            }
                        }
                    });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("HTTP 并发连接数：");
                        ui.add(egui::Slider::new(&mut self.add_connections, 1..=32));
                    });

                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("立即下载").color(Color32::WHITE).strong(),
                                )
                                .fill(Color32::from_rgb(37, 99, 235)),
                            )
                            .clicked()
                        {
                            self.submit_links();
                        }
                        if ui.button("取消").clicked() {
                            self.show_add_dialog = false;
                        }
                    });
                });
            if !open {
                self.show_add_dialog = false;
            }
        }

        // 2. Settings Modal
        if self.show_settings_dialog {
            let mut open = true;
            egui::Window::new("下载设置")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .fixed_size([480.0, 260.0])
                .show(ctx, |ui| {
                    ui.label("默认保存目录");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings_draft.destination)
                                .desired_width(350.0),
                        );
                        if ui.button("选择目录").clicked() {
                            if let Some(dir) = rfd::FileDialog::new()
                                .set_title("选择默认下载目录")
                                .pick_folder()
                            {
                                self.settings_draft.destination =
                                    dir.to_string_lossy().into_owned();
                            }
                        }
                    });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("默认 HTTP 连接数：");
                        ui.add(egui::Slider::new(
                            &mut self.settings_draft.connections,
                            1..=32,
                        ));
                    });

                    ui.horizontal(|ui| {
                        ui.label("最多同时下载任务数（0 = 不限）：");
                        ui.add(
                            egui::DragValue::new(&mut self.settings_draft.max_concurrent)
                                .range(0..=64),
                        );
                    });

                    ui.horizontal(|ui| {
                        ui.label("全局下载总限速 KiB/s（0 = 不限）：");
                        ui.add(
                            egui::DragValue::new(&mut self.settings_draft.download_limit_kib)
                                .range(0..=1_000_000),
                        );
                    });

                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("保存设置").color(Color32::WHITE).strong(),
                                )
                                .fill(Color32::from_rgb(37, 99, 235)),
                            )
                            .clicked()
                        {
                            let next = self.settings_draft.clone();
                            let manager = self.manager.clone();
                            let sink = self.sink.clone();
                            let tx = self.tx.clone();
                            let ctx = self.ctx.clone();
                            self.rt.spawn(async move {
                                let res = scheduler::configure(
                                    &sink,
                                    &manager,
                                    next.max_concurrent,
                                    next.download_limit_kib,
                                )
                                .await
                                .map(|()| next)
                                .map_err(|e| e.into_user_string("configure_downloads"));
                                let _ = tx.send(UiMsg::SettingsSaved(res));
                                ctx.request_repaint();
                            });
                        }
                        if ui.button("取消").clicked() {
                            self.show_settings_dialog = false;
                        }
                    });
                });
            if !open {
                self.show_settings_dialog = false;
            }
        }

        // 3. Conflict Modal
        if let Some(front) = self.conflicts.front() {
            let file_name = front.probe.file_name.clone();
            let suggested = front.probe.suggested_name.clone();
            let mut decision: Option<Option<Option<String>>> = None; // Some(Some(override)) = proceed, Some(None) = cancel
            egui::Window::new("同名文件冲突")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .fixed_size([440.0, 150.0])
                .show(ctx, |ui| {
                    ui.label(format!("目标目录已存在同名文件：“{file_name}”。"));
                    ui.label("请选择处理方式：");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button(format!("重命名为 {suggested}")).clicked() {
                            decision = Some(Some(Some(suggested.clone())));
                        }
                        if ui.button("覆盖原文件").clicked() {
                            decision = Some(Some(None));
                        }
                        if ui.button("取消").clicked() {
                            decision = Some(None);
                        }
                    });
                });
            if let Some(action) = decision {
                if let Some(item) = self.conflicts.pop_front() {
                    if let Some(override_name) = action {
                        self.spawn_create_http(
                            item.job_id,
                            item.probe.probe_id,
                            item.connections,
                            override_name,
                        );
                    } else {
                        self.cancel_intake_job(item.job_id);
                    }
                }
            }
        }

        // 4. Multi-file Torrent Selection Modal
        if let Some(front) = self.torrent_choices.front_mut() {
            let mut action: Option<bool> = None; // Some(true) = confirm, Some(false) = cancel
            egui::Window::new(format!("选择种子文件：{}", front.meta.name))
                .collapsible(false)
                .resizable(true)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .default_size([540.0, 380.0])
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui.small_button("全选").clicked() {
                            front.selected.fill(true);
                        }
                        if ui.small_button("全不选").clicked() {
                            front.selected.fill(false);
                        }
                        let selected_bytes: u64 = front
                            .meta
                            .files
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| front.selected.get(*i).copied().unwrap_or(false))
                            .map(|(_, f)| f.length)
                            .sum();
                        ui.label(
                            RichText::new(format!("已选大小：{}", format_bytes(selected_bytes)))
                                .small(),
                        );
                    });
                    ui.separator();
                    ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                        for (idx, file) in front.meta.files.iter().enumerate() {
                            if let Some(flag) = front.selected.get_mut(idx) {
                                ui.checkbox(
                                    flag,
                                    format!("{}  ({})", file.path, format_bytes(file.length)),
                                );
                            }
                        }
                    });
                    ui.separator();
                    ui.horizontal(|ui| {
                        let any = front.selected.iter().any(|&v| v);
                        if ui
                            .add_enabled(
                                any,
                                egui::Button::new(
                                    RichText::new("开始下载").color(Color32::WHITE).strong(),
                                )
                                .fill(Color32::from_rgb(37, 99, 235)),
                            )
                            .clicked()
                        {
                            action = Some(true);
                        }
                        if ui.button("取消").clicked() {
                            action = Some(false);
                        }
                    });
                });
            if let Some(confirmed) = action {
                if let Some(choice) = self.torrent_choices.pop_front() {
                    if confirmed {
                        let all_selected = choice.selected.iter().all(|&v| v);
                        let only_files = if all_selected {
                            None
                        } else {
                            Some(
                                choice
                                    .selected
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(i, &v)| v.then_some(i))
                                    .collect(),
                            )
                        };
                        self.spawn_create_torrent(
                            choice.job_id,
                            choice.meta.source_path,
                            choice.destination,
                            only_files,
                        );
                    } else {
                        self.cancel_intake_job(choice.job_id);
                    }
                }
            }
        }

        // 5. Delete Confirmation Modal
        if let Some((id, name)) = self.confirm_delete.clone() {
            let mut close = false;
            let mut confirmed = false;
            egui::Window::new("确认删除任务")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .fixed_size([380.0, 130.0])
                .show(ctx, |ui| {
                    ui.label(format!("确定删除任务“{name}”吗？"));
                    ui.label(
                        RichText::new("已下载的文件不会被删除。")
                            .small()
                            .color(Color32::from_rgb(100, 116, 139)),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("删除").color(Color32::WHITE))
                                    .fill(Color32::from_rgb(220, 38, 38)),
                            )
                            .clicked()
                        {
                            confirmed = true;
                            close = true;
                        }
                        if ui.button("取消").clicked() {
                            close = true;
                        }
                    });
                });
            if confirmed {
                self.delete_task(id);
            }
            if close {
                self.confirm_delete = None;
            }
        }
    }

    fn render_toasts(&mut self, ctx: &Context) {
        if self.toasts.is_empty() {
            return;
        }
        let mut dismiss_id = None;
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, [-16.0, -16.0])
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    for toast in &self.toasts {
                        let (bg, fg) = match toast.kind {
                            ToastKind::Info => (Color32::from_rgb(30, 41, 59), Color32::WHITE),
                            ToastKind::Error => (Color32::from_rgb(185, 28, 28), Color32::WHITE),
                        };
                        egui::Frame::popup(ui.style())
                            .fill(bg)
                            .corner_radius(egui::CornerRadius::same(6))
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(&toast.message).color(fg).small());
                                    if ui.small_button(RichText::new("×").color(fg)).clicked() {
                                        dismiss_id = Some(toast.id);
                                    }
                                });
                            });
                    }
                });
            });
        if let Some(id) = dismiss_id {
            self.toasts.retain(|t| t.id != id);
        }
    }
}

fn render_notice(
    ui: &mut egui::Ui,
    bg: Color32,
    fg: Color32,
    text: &str,
    dismissible: bool,
) -> bool {
    let mut dismissed = false;
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(text).small().color(fg));
                if dismissible {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").clicked() {
                            dismissed = true;
                        }
                    });
                }
            });
        });
    ui.add_space(4.0);
    dismissed
}

impl eframe::App for FlashGetApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.drain_messages();
        self.render_sidebar(ctx);
        self.render_main(ctx);
        self.render_modals(ctx);
        self.render_toasts(ctx);
    }
}
