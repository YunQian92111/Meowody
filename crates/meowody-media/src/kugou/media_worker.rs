// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit 4551aff 的 apps/af-runtime/src/media_worker.rs
// （将 tokio::task::spawn_blocking 改为 std::thread::spawn，避免引入新运行时依赖）。
//! 独立媒体适配器的单任务轮询：交换区只保留最新输入和最新完成读数。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

fn lock_exchange<T>(exchange: &Mutex<T>) -> MutexGuard<'_, T> {
    exchange.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) struct Worker<I, O> {
    exchange: Arc<Mutex<(I, Option<O>)>>,
    stopping: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl<I: Clone + Send + 'static, O: Send + 'static> Worker<I, O> {
    pub fn start(initial: I, interval: Duration, mut poll: impl FnMut(&I) -> O + Send + 'static) -> Self {
        let exchange = Arc::new(Mutex::new((initial, None)));
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_exchange = Arc::clone(&exchange);
        let worker_stop = Arc::clone(&stopping);
        let thread = std::thread::Builder::new()
            .name("meowody-kugou-adapter".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    let input = lock_exchange(&worker_exchange).0.clone();
                    let update = poll(&input);
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    lock_exchange(&worker_exchange).1 = Some(update);
                    std::thread::sleep(interval);
                }
            })
            .ok();
        Self {
            exchange,
            stopping,
            thread,
        }
    }

    pub fn take_latest(&self, input: I) -> Option<O> {
        let mut exchange = lock_exchange(&self.exchange);
        exchange.0 = input;
        exchange.1.take()
    }

    pub fn stop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
