use super::{TaskEngine, TaskStatus};
use crate::{
    app_state::Manager,
    bt_metrics::upload_bps,
    engines::http,
    error::{AppError, AppResult},
    events::{AppEvent, SharedEventSink},
};
use librqbit::{limits::Limits, Session};
use std::{
    num::NonZeroU32,
    sync::{
        atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed},
        OnceLock, Weak,
    },
};
use tokio_util::sync::CancellationToken;

pub(crate) struct Scheduler {
    capacity: AtomicUsize,
    next: AtomicU64,
    kib: AtomicU32,
    http_only: Limits,
    bt: OnceLock<Weak<Session>>,
    changed: tokio::sync::Notify,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self {
            capacity: 0.into(),
            next: 1.into(),
            kib: 0.into(),
            http_only: Limits::new(Default::default()),
            bt: OnceLock::new(),
            changed: Default::default(),
        }
    }
}

impl Scheduler {
    pub(crate) fn next_order(&self) -> u64 {
        self.next.fetch_add(1, Relaxed)
    }

    pub(crate) fn download_bps(&self) -> Option<NonZeroU32> {
        NonZeroU32::new(self.kib.load(Relaxed) * 1024)
    }

    // A single session lives for the application's lifetime. Once available,
    // HTTP workers spend from the very same bucket as BT block requests.
    pub(crate) fn attach(&self, session: &std::sync::Arc<Session>) {
        if self.bt.set(std::sync::Arc::downgrade(session)).is_ok() {
            self.changed.notify_waiters();
        }
    }
}

pub(crate) async fn consume(
    manager: &Manager,
    len: usize,
    token: &CancellationToken,
) -> AppResult<bool> {
    let scheduler = &manager.scheduler;
    if scheduler.kib.load(Relaxed) == 0 {
        return Ok(!token.is_cancelled());
    }
    let mut left = len;
    while left > 0 {
        let changed = scheduler.changed.notified();
        let size = left.min(16 * 1024);
        let session = scheduler.bt.get().and_then(Weak::upgrade);
        let limits = session
            .as_ref()
            .map_or(&scheduler.http_only, |s| &s.ratelimits);
        tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(false),
            _ = changed => continue,
            r = limits.prepare_for_download(NonZeroU32::new(size as u32).unwrap()) => r.map_err(|e| AppError::Other(format!("下载限速失败：{e}")))?,
        }
        left -= size;
    }
    Ok(true)
}

pub async fn configure(
    app: &SharedEventSink,
    manager: &Manager,
    max: usize,
    kib: u32,
) -> AppResult<()> {
    if max > 64 {
        return Err(AppError::InvalidInput("同时下载任务数应为 0–64".into()));
    }
    let bps = upload_bps(kib)?;
    {
        // Only in-memory state and non-blocking limiter updates under `changes`.
        let _change = manager.bt.changes.lock().await;
        let scheduler = &manager.scheduler;
        scheduler.capacity.store(max, Relaxed);
        if scheduler.kib.load(Relaxed) != kib {
            scheduler.http_only.set_download_bps(bps);
            if let Some(session) = manager.bt.session.lock().await.as_ref() {
                session.ratelimits.set_download_bps(bps);
                scheduler.attach(session);
            }
            scheduler.kib.store(kib, Relaxed);
            scheduler.changed.notify_waiters();
        }
    }
    dispatch(app, manager).await;
    Ok(())
}

pub async fn promote(manager: &Manager, id: &str) -> AppResult<()> {
    let _change = manager.bt.changes.lock().await;
    let mut tasks = manager.tasks.tasks.write().await;
    if !tasks
        .get(id)
        .is_some_and(|t| t.info.status == TaskStatus::Queued)
    {
        return Err(AppError::InvalidInput("只能优先安排排队中的任务".into()));
    }
    for task in tasks
        .values_mut()
        .filter(|t| t.info.status == TaskStatus::Queued)
    {
        task.order = if task.info.id == id {
            0
        } else {
            task.order + 1
        };
    }
    manager.scheduler.next_order();
    Ok(())
}

// A failed BT task may re-check before automatically returning to live mode.
// Initial, paused checks do not reserve a slot, but a live retry must keep it.
pub(crate) fn occupies_slot(status: TaskStatus, will_start: bool) -> bool {
    status == TaskStatus::Downloading || (status == TaskStatus::Checking && will_start)
}

// Serialize admission with pause/delete. `changes` only guards the short state
// read/commit; per-task `transfer` guards session.unpause and its checkpoint.
pub async fn dispatch(app: &SharedEventSink, manager: &Manager) {
    let max = manager.scheduler.capacity.load(Relaxed);
    let (mut available, pending) = {
        let _change = manager.bt.changes.lock().await;
        let tasks = manager.tasks.tasks.read().await;
        let running = tasks
            .values()
            .filter(|t| {
                occupies_slot(
                    t.info.status,
                    matches!(&t.engine, TaskEngine::Bt {handle, ..} if !handle.is_paused()),
                )
            })
            .count();
        let slots = if max == 0 {
            usize::MAX
        } else {
            max.saturating_sub(running)
        };
        if slots == 0 {
            return;
        }
        let mut queue: Vec<_> = tasks
            .values()
            .filter(|t| t.info.status == TaskStatus::Queued)
            .map(|t| (t.order, t.info.id.clone(), t.transfer.clone()))
            .collect();
        queue.sort_unstable_by_key(|a| a.0);
        (
            slots,
            queue
                .into_iter()
                .map(|(_, id, transfer)| (id, transfer))
                .collect::<Vec<_>>(),
        )
    };
    for (id, transfer) in pending {
        if available == 0 {
            break;
        }
        let _guard = transfer.lock().await;
        let engine = {
            let _change = manager.bt.changes.lock().await;
            let mut tasks = manager.tasks.tasks.write().await;
            let Some(task) = tasks.get_mut(&id) else {
                continue;
            };
            if task.info.status != TaskStatus::Queued {
                continue;
            }
            task.info.status = TaskStatus::Downloading;
            task.info.error = None;
            task.engine.clone()
        };
        let result = match &engine {
            TaskEngine::Http { .. } => Ok(()),
            TaskEngine::Bt { handle, .. } => match manager.bt.session.lock().await.clone() {
                Some(session) => session.unpause(handle).await.map_err(|e| {
                    let message = e.to_string();
                    if message.contains("already live") {
                        String::new()
                    } else {
                        message
                    }
                }),
                None => Err("BT 会话未启动".to_owned()),
            },
        };
        let payload = {
            let _change = manager.bt.changes.lock().await;
            let mut tasks = manager.tasks.tasks.write().await;
            let Some(task) = tasks.get_mut(&id) else {
                continue;
            };
            match result {
                Ok(_) => {
                    available -= 1;
                    Some(task.info.clone())
                }
                Err(error) if !error.is_empty() => {
                    if task.info.status == TaskStatus::Downloading {
                        task.info.status = TaskStatus::Failed;
                        task.info.error = Some(error);
                    }
                    Some(task.info.clone())
                }
                Err(_) => Some(task.info.clone()),
            }
        };
        if let Some(payload) = payload {
            app.emit(AppEvent::download_progress(payload));
        }
        if let TaskEngine::Http { cancellation, .. } = engine {
            http::spawn_download(app, manager, &id, cancellation);
        }
    }
}
