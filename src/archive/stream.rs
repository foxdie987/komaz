use super::{RAW_CACHE_BUDGET, RawByteCache};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

const STREAM_READAHEAD_PAGES: usize = 12;
const STREAM_KEEP_BEHIND: usize = 4;

struct StreamWaiter {
    id: u64,
    page: usize,
    start_error_seq: u64,
}

struct StreamState {
    closed: bool,
    started: bool,
    focus: usize,
    cache: RawByteCache,
    waiters: Vec<StreamWaiter>,
    next_waiter_id: u64,
    full_passes: u64,
    error_seq: u64,
    last_stream_error: Option<(u64, String)>,
    page_errors: HashMap<usize, (u64, String)>,
}

impl StreamState {
    fn is_waiter_pending(&self, w: &StreamWaiter) -> bool {
        if self.cache.contains(w.page) {
            return false;
        }
        if self
            .last_stream_error
            .as_ref()
            .is_some_and(|(seq, _)| *seq > w.start_error_seq)
        {
            return false;
        }
        if self
            .page_errors
            .get(&w.page)
            .is_some_and(|(seq, _)| *seq > w.start_error_seq)
        {
            return false;
        }
        true
    }

    fn has_pending_waiter(&self, page: usize) -> bool {
        self.waiters
            .iter()
            .any(|w| w.page == page && self.is_waiter_pending(w))
    }

    fn any_pending_waiter(&self) -> bool {
        self.waiters.iter().any(|w| self.is_waiter_pending(w))
    }
}

pub(super) struct StreamShared {
    pub(super) page_count: usize,
    state: Mutex<StreamState>,
    cv: Condvar,
}

pub(super) enum StreamAction {
    Stop,
    Skip,
    Read(usize),
}

impl StreamShared {
    pub(super) fn new(page_count: usize) -> Arc<Self> {
        Arc::new(Self {
            page_count,
            state: Mutex::new(StreamState {
                closed: false,
                started: false,
                focus: 0,
                cache: RawByteCache::new(RAW_CACHE_BUDGET),
                waiters: Vec::new(),
                next_waiter_id: 0,
                full_passes: 0,
                error_seq: 0,
                last_stream_error: None,
                page_errors: HashMap::new(),
            }),
            cv: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, StreamState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn set_focus(&self, page: usize) {
        let mut st = self.lock();
        let clamped = page.min(self.page_count.saturating_sub(1));
        let changed = !st.started || st.focus != clamped;
        st.started = true;
        st.focus = clamped;
        drop(st);
        if changed {
            self.cv.notify_all();
        }
    }

    pub(super) fn wake_waiters(&self) {
        self.cv.notify_all();
    }

    pub(super) fn close(&self) {
        let mut st = self.lock();
        st.closed = true;
        drop(st);
        self.cv.notify_all();
    }

    pub(super) fn record_page_error(&self, index: usize, message: String) {
        let mut st = self.lock();
        st.error_seq = st.error_seq.wrapping_add(1);
        let seq = st.error_seq;
        st.page_errors.insert(index, (seq, message));
        drop(st);
        self.cv.notify_all();
    }

    pub(super) fn record_stream_error(&self, message: String) {
        let mut st = self.lock();
        st.error_seq = st.error_seq.wrapping_add(1);
        let seq = st.error_seq;
        st.last_stream_error = Some((seq, message));
        drop(st);
        self.cv.notify_all();
    }

    pub(super) fn store_page(&self, index: usize, bytes: Arc<Vec<u8>>) {
        let mut st = self.lock();
        st.page_errors.remove(&index);
        let StreamState {
            focus,
            cache,
            waiters,
            ..
        } = &mut *st;
        cache.insert(index, bytes, *focus, |k| {
            waiters.iter().any(|w| w.page == k)
        });
        drop(st);
        self.cv.notify_all();
    }

    pub(super) fn wait_for_start(&self) -> bool {
        let mut st = self.lock();
        while !st.closed && !st.started && !st.any_pending_waiter() {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        !st.closed
    }

    pub(super) fn before_entry(
        &self,
        page_idx: Option<usize>,
        seen_this_pass: &[bool],
    ) -> StreamAction {
        let mut st = self.lock();
        loop {
            if st.closed {
                return StreamAction::Stop;
            }

            // Rewind immediately if the active focus page is waited on, uncached, and already passed.
            if st.has_pending_waiter(st.focus)
                && seen_this_pass.get(st.focus).copied().unwrap_or(false)
            {
                return StreamAction::Stop;
            }

            let mut any_waiter_ahead = false;
            let mut any_waiter_passed = false;
            for w in &st.waiters {
                if st.is_waiter_pending(w) {
                    if seen_this_pass.get(w.page).copied().unwrap_or(false) {
                        any_waiter_passed = true;
                    } else {
                        any_waiter_ahead = true;
                    }
                }
            }
            if !any_waiter_ahead && any_waiter_passed {
                return StreamAction::Stop;
            }

            let lookahead_hi =
                (st.focus + STREAM_READAHEAD_PAGES).min(self.page_count.saturating_sub(1));
            let any_lookahead_ahead = st.started
                && (st.focus..=lookahead_hi).any(|i| {
                    !st.cache.contains(i) && !st.page_errors.contains_key(&i) && !seen_this_pass[i]
                });

            if any_waiter_ahead || any_lookahead_ahead {
                if let Some(p) = page_idx
                    && !st.cache.contains(p)
                    && (st.has_pending_waiter(p)
                        || (!st.page_errors.contains_key(&p)
                            && p >= st.focus.saturating_sub(STREAM_KEEP_BEHIND)
                            && p <= lookahead_hi))
                {
                    return StreamAction::Read(p);
                }
                return StreamAction::Skip;
            }

            // All waiters and forward lookahead pages are satisfied; pause with decoder state intact.
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn wait_for_next_pass(&self, stopped_early: bool) -> bool {
        let mut st = self.lock();
        if !stopped_early {
            st.full_passes = st.full_passes.wrapping_add(1);
            self.cv.notify_all();
        }
        loop {
            if st.closed {
                return false;
            }
            if st.any_pending_waiter() {
                return true;
            }
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn read_page(
        &self,
        index: usize,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Arc<Vec<u8>>>, String> {
        if index >= self.page_count {
            return Err(format!("Page index {index} out of bounds"));
        }

        let (waiter_id, start_full_passes, start_error_seq) = {
            let mut st = self.lock();
            if let Some(bytes) = st.cache.get(index) {
                return Ok(Some(bytes));
            }
            if st.closed || is_cancelled() {
                return Ok(None);
            }
            st.next_waiter_id = st.next_waiter_id.wrapping_add(1);
            let id = st.next_waiter_id;
            let passes = st.full_passes;
            let err_seq = st.error_seq;
            st.waiters.push(StreamWaiter {
                id,
                page: index,
                start_error_seq: err_seq,
            });
            drop(st);
            self.cv.notify_all();
            (id, passes, err_seq)
        };

        struct WaiterGuard<'a> {
            shared: &'a StreamShared,
            id: u64,
        }
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                let mut st = self.shared.lock();
                st.waiters.retain(|w| w.id != self.id);
            }
        }
        let _guard = WaiterGuard {
            shared: self,
            id: waiter_id,
        };

        let mut st = self.lock();
        loop {
            if let Some(bytes) = st.cache.get(index) {
                return Ok(Some(bytes));
            }
            if st.closed || is_cancelled() {
                return Ok(None);
            }
            if let Some((seq, err)) = st.page_errors.get(&index)
                && *seq > start_error_seq
            {
                return Err(err.clone());
            }
            if let Some((seq, err)) = st.last_stream_error.as_ref()
                && *seq > start_error_seq
            {
                return Err(err.clone());
            }
            if st.full_passes.wrapping_sub(start_full_passes) >= 2 {
                return Err(format!(
                    "Page {} was not found in archive stream",
                    index + 1
                ));
            }
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub(super) struct StreamHandle {
    pub(super) shared: Arc<StreamShared>,
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.shared.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    #[test]
    fn stream_recovers_after_page_and_stream_errors_on_retry() {
        let shared = StreamShared::new(2);
        let streamer_shared = Arc::clone(&shared);
        let page0_attempts = Arc::new(AtomicUsize::new(0));
        let page0_attempts_bg = Arc::clone(&page0_attempts);

        let handle = thread::spawn(move || {
            if !streamer_shared.wait_for_start() {
                return;
            }
            let mut seen = vec![false; 2];
            let mut stream_failed_once = false;
            loop {
                seen.fill(false);
                if !stream_failed_once {
                    stream_failed_once = true;
                    streamer_shared.record_stream_error("transient I/O error".into());
                    if !streamer_shared.wait_for_next_pass(true) {
                        return;
                    }
                    continue;
                }

                let mut stopped_early = false;
                for ord in 0..2 {
                    let action = streamer_shared.before_entry(Some(ord), &seen);
                    seen[ord] = true;
                    match action {
                        StreamAction::Stop => {
                            stopped_early = true;
                            break;
                        }
                        StreamAction::Skip => {}
                        StreamAction::Read(0) => {
                            if page0_attempts_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                                streamer_shared.record_page_error(0, "corrupt frame".into());
                                stopped_early = true;
                                break;
                            }
                            streamer_shared.store_page(0, Arc::new(vec![10, 20]));
                        }
                        StreamAction::Read(1) => {
                            streamer_shared.store_page(1, Arc::new(vec![30, 40]));
                        }
                        StreamAction::Read(_) => {}
                    }
                }

                if !streamer_shared.wait_for_next_pass(stopped_early) {
                    return;
                }
            }
        });

        let never_cancel = || false;

        // First attempt hits transient stream error.
        let err1 = shared.read_page(0, &never_cancel).unwrap_err();
        assert!(err1.contains("transient"));

        // Retry hits per-page error on page 0.
        let err2 = shared.read_page(0, &never_cancel).unwrap_err();
        assert!(err2.contains("corrupt"));

        // Page 1 still succeeds without being poisoned by page 0's error.
        let p1 = shared.read_page(1, &never_cancel).unwrap().unwrap();
        assert_eq!(&*p1, &[30, 40]);

        // Second retry on page 0 succeeds cleanly.
        let p0 = shared.read_page(0, &never_cancel).unwrap().unwrap();
        assert_eq!(&*p0, &[10, 20]);

        shared.close();
        handle.join().unwrap();
    }
}
