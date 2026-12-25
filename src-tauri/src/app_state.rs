use crate::{
    system::{BtSession, Shutdown},
    tasks::TaskStore,
};
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct AppState {
    pub(crate) tasks: TaskStore,
    pub(crate) http: crate::engines::http::HttpSession,
    pub(crate) bt: BtSession,
    pub(crate) shutdown: Shutdown,
    pub(crate) scheduler: crate::tasks::scheduler::Scheduler,
}

pub(crate) type Manager = Arc<AppState>;
