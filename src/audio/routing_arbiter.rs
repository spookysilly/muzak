use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArbitrationResult {
    Completed { default_device_changed: bool },
    Failed,
    TimedOut,
    Unsupported,
}

pub const DEFAULT_ARBITRATION_TIMEOUT: Duration = Duration::from_millis(1200);
pub const DEFAULT_PAUSE_LEAVE_DELAY: Duration = Duration::from_secs(4);

#[cfg(target_os = "macos")]
const MUZAK_ARB_COMPLETED_UNCHANGED: i32 = 0;
#[cfg(target_os = "macos")]
const MUZAK_ARB_COMPLETED_CHANGED: i32 = 1;
#[cfg(target_os = "macos")]
const MUZAK_ARB_FAILED: i32 = 2;
#[cfg(target_os = "macos")]
const MUZAK_ARB_TIMED_OUT: i32 = 3;
#[cfg(target_os = "macos")]
const MUZAK_ARB_UNSUPPORTED: i32 = 4;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
unsafe extern "C" {
    fn muzak_routing_arbiter_begin_playback(timeout_ms: u64) -> i32;
    fn muzak_routing_arbiter_leave();
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn begin_playback_arbitration(timeout: Duration) -> ArbitrationResult {
    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
    let code = unsafe { muzak_routing_arbiter_begin_playback(timeout_ms) };
    match code {
        MUZAK_ARB_COMPLETED_UNCHANGED => ArbitrationResult::Completed {
            default_device_changed: false,
        },
        MUZAK_ARB_COMPLETED_CHANGED => ArbitrationResult::Completed {
            default_device_changed: true,
        },
        MUZAK_ARB_FAILED => ArbitrationResult::Failed,
        MUZAK_ARB_TIMED_OUT => ArbitrationResult::TimedOut,
        MUZAK_ARB_UNSUPPORTED => ArbitrationResult::Unsupported,
        _ => ArbitrationResult::Failed,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn begin_playback_arbitration(_timeout: Duration) -> ArbitrationResult {
    ArbitrationResult::Unsupported
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn leave_arbitration() {
    unsafe { muzak_routing_arbiter_leave() };
}

#[cfg(not(target_os = "macos"))]
pub fn leave_arbitration() {}

pub(crate) trait ArbitrationBackend: Send + Sync {
    fn begin_playback(&self, timeout: Duration) -> ArbitrationResult;
    fn leave(&self);
}

struct SystemArbitrationBackend;

impl ArbitrationBackend for SystemArbitrationBackend {
    fn begin_playback(&self, timeout: Duration) -> ArbitrationResult {
        begin_playback_arbitration(timeout)
    }

    fn leave(&self) {
        leave_arbitration();
    }
}

struct ArbiterInner {
    is_participating: bool,
    needs_arbitration: bool,
    desired_participating: bool,
    pending_leave_deadline: Option<Instant>,
    timer_running: bool,
    is_shutdown: bool,
    immediate_leave_seq: u64,
    leaves_in_flight: usize,
    next_arbitration_id: u64,
    arbitration_in_flight: Option<u64>,
    last_completed_arbitration: Option<(u64, ArbitrationResult)>,
}

struct ArbiterState {
    inner: Mutex<ArbiterInner>,
    cv: Condvar,
    backend: Arc<dyn ArbitrationBackend>,
    leave_delay: Duration,
}

struct LeaveInFlightGuard<'a> {
    state: &'a ArbiterState,
}

impl Drop for LeaveInFlightGuard<'_> {
    fn drop(&mut self) {
        let mut inner = lock_unpoison(&self.state.inner);
        inner.leaves_in_flight = inner.leaves_in_flight.saturating_sub(1);
        self.state.cv.notify_all();
    }
}

struct ArbitrationInFlightGuard<'a> {
    state: &'a ArbiterState,
    id: u64,
    active: bool,
}

impl Drop for ArbitrationInFlightGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut inner = lock_unpoison(&self.state.inner);
            if inner.arbitration_in_flight == Some(self.id) {
                inner.arbitration_in_flight = None;
                self.state.cv.notify_all();
            }
        }
    }
}

fn did_enter_arbitration(result: ArbitrationResult) -> bool {
    matches!(
        result,
        ArbitrationResult::Completed { .. } | ArbitrationResult::TimedOut
    )
}

fn begin_leave_locked<'a>(
    state: &'a ArbiterState,
    inner: &mut ArbiterInner,
) -> LeaveInFlightGuard<'a> {
    inner.is_participating = false;
    inner.leaves_in_flight += 1;
    LeaveInFlightGuard { state }
}

fn spawn_delayed_leave_timer(state: Arc<ArbiterState>) -> bool {
    thread::Builder::new()
        .name("audio-routing-arbiter-leave".to_string())
        .spawn(move || run_delayed_leave_timer(state))
        .is_ok()
}

pub struct RoutingArbiterController {
    state: Arc<ArbiterState>,
}

impl Default for RoutingArbiterController {
    fn default() -> Self {
        Self::new()
    }
}

impl RoutingArbiterController {
    pub fn new() -> Self {
        Self::with_backend(Arc::new(SystemArbitrationBackend), DEFAULT_PAUSE_LEAVE_DELAY)
    }

    pub(crate) fn with_backend(
        backend: Arc<dyn ArbitrationBackend>,
        leave_delay: Duration,
    ) -> Self {
        Self {
            state: Arc::new(ArbiterState {
                inner: Mutex::new(ArbiterInner {
                    is_participating: false,
                    needs_arbitration: true,
                    desired_participating: false,
                    pending_leave_deadline: None,
                    timer_running: false,
                    is_shutdown: false,
                    immediate_leave_seq: 0,
                    leaves_in_flight: 0,
                    next_arbitration_id: 0,
                    arbitration_in_flight: None,
                    last_completed_arbitration: None,
                }),
                cv: Condvar::new(),
                backend,
                leave_delay,
            }),
        }
    }

    pub fn cancel_pending_leave(&self) {
        let mut inner = lock_unpoison(&self.state.inner);
        inner.desired_participating = true;
        inner.pending_leave_deadline = None;
        self.state.cv.notify_all();
    }

    pub fn mark_needs_arbitration(&self) {
        let mut inner = lock_unpoison(&self.state.inner);
        inner.needs_arbitration = true;
    }

    pub fn begin_playback_if_needed(&self, timeout: Duration) -> Option<ArbitrationResult> {
        let (my_id, immediate_leave_seq_before) = {
            let mut inner = lock_unpoison(&self.state.inner);
            inner.pending_leave_deadline = None;
            inner.desired_participating = true;
            self.state.cv.notify_all();

            loop {
                if inner.is_shutdown {
                    return None;
                }
                if let Some(in_flight_id) = inner.arbitration_in_flight {
                    while inner.arbitration_in_flight == Some(in_flight_id) && !inner.is_shutdown {
                        inner = self
                            .state
                            .cv
                            .wait(inner)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    if inner.is_shutdown {
                        return None;
                    }
                    if let Some((completed_id, shared_result)) = inner.last_completed_arbitration
                        && completed_id == in_flight_id
                    {
                        return Some(shared_result);
                    }
                    continue;
                }
                if inner.leaves_in_flight > 0 {
                    inner = self
                        .state
                        .cv
                        .wait(inner)
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                }
                if !inner.desired_participating {
                    return None;
                }
                if inner.is_participating && !inner.needs_arbitration {
                    return None;
                }
                inner.next_arbitration_id = inner.next_arbitration_id.wrapping_add(1);
                let my_id = inner.next_arbitration_id;
                inner.arbitration_in_flight = Some(my_id);
                break (my_id, inner.immediate_leave_seq);
            }
        };

        let mut in_flight_guard = ArbitrationInFlightGuard {
            state: &self.state,
            id: my_id,
            active: true,
        };
        let result = self.state.backend.begin_playback(timeout);

        let (leave_guard, should_spawn_timer) = {
            let mut inner = lock_unpoison(&self.state.inner);
            in_flight_guard.active = false;
            inner.arbitration_in_flight = None;
            inner.last_completed_arbitration = Some((my_id, result));

            let did_enter = did_enter_arbitration(result);
            let mut leave_guard = None;
            let mut should_spawn_timer = false;

            if inner.is_shutdown
                || (inner.immediate_leave_seq != immediate_leave_seq_before
                    && !inner.desired_participating)
            {
                let should_leave = did_enter || inner.is_participating;
                inner.is_participating = false;
                inner.needs_arbitration = true;
                inner.pending_leave_deadline = None;
                if should_leave {
                    leave_guard = Some(begin_leave_locked(&self.state, &mut inner));
                }
            } else if !inner.desired_participating {
                if did_enter {
                    inner.is_participating = true;
                }
                if inner.is_participating {
                    if inner.pending_leave_deadline.is_none() {
                        inner.pending_leave_deadline = Some(Instant::now() + self.state.leave_delay);
                    }
                    if !inner.timer_running {
                        inner.timer_running = true;
                        should_spawn_timer = true;
                    }
                } else {
                    inner.pending_leave_deadline = None;
                }
            } else {
                match result {
                    ArbitrationResult::Completed { .. } | ArbitrationResult::TimedOut => {
                        inner.is_participating = true;
                        inner.needs_arbitration = false;
                    }
                    ArbitrationResult::Failed => {
                        inner.needs_arbitration = true;
                    }
                    ArbitrationResult::Unsupported => {
                        inner.is_participating = false;
                        inner.needs_arbitration = false;
                    }
                }
            }

            self.state.cv.notify_all();
            (leave_guard, should_spawn_timer)
        };

        if let Some(_guard) = leave_guard {
            self.state.backend.leave();
        } else if should_spawn_timer && !spawn_delayed_leave_timer(Arc::clone(&self.state)) {
            let fallback_leave_guard = {
                let mut inner = lock_unpoison(&self.state.inner);
                inner.timer_running = false;
                inner.pending_leave_deadline = None;
                inner.needs_arbitration = true;
                if inner.is_participating
                    && !inner.desired_participating
                    && inner.arbitration_in_flight.is_none()
                {
                    Some(begin_leave_locked(&self.state, &mut inner))
                } else {
                    None
                }
            };
            if let Some(_guard) = fallback_leave_guard {
                self.state.backend.leave();
            }
        }

        Some(result)
    }

    pub fn arm_delayed_leave_without_blocking(&self, set_needs_arbitration: bool) -> bool {
        let should_spawn = {
            let mut inner = lock_unpoison(&self.state.inner);
            if set_needs_arbitration {
                inner.needs_arbitration = true;
            }
            inner.desired_participating = false;
            if inner.is_shutdown {
                inner.pending_leave_deadline = None;
                self.state.cv.notify_all();
                false
            } else if inner.is_participating {
                inner.pending_leave_deadline = Some(Instant::now() + self.state.leave_delay);
                self.state.cv.notify_all();
                if inner.timer_running {
                    false
                } else {
                    inner.timer_running = true;
                    true
                }
            } else if inner.arbitration_in_flight.is_some() {
                inner.pending_leave_deadline = Some(Instant::now() + self.state.leave_delay);
                self.state.cv.notify_all();
                false
            } else {
                inner.pending_leave_deadline = None;
                self.state.cv.notify_all();
                false
            }
        };

        if should_spawn && !spawn_delayed_leave_timer(Arc::clone(&self.state)) {
            let mut inner = lock_unpoison(&self.state.inner);
            inner.timer_running = false;
            inner.pending_leave_deadline = None;
            inner.needs_arbitration = true;
            return inner.is_participating
                && !inner.desired_participating
                && inner.arbitration_in_flight.is_none();
        }
        false
    }

    pub fn schedule_delayed_leave(&self, set_needs_arbitration: bool) {
        if self.arm_delayed_leave_without_blocking(set_needs_arbitration) {
            self.leave_now();
        }
    }

    pub fn leave_now(&self) {
        let leave_guard = {
            let mut inner = lock_unpoison(&self.state.inner);
            inner.immediate_leave_seq = inner.immediate_leave_seq.wrapping_add(1);
            inner.desired_participating = false;
            inner.pending_leave_deadline = None;
            inner.needs_arbitration = true;
            self.state.cv.notify_all();
            if inner.is_participating && inner.arbitration_in_flight.is_none() {
                Some(begin_leave_locked(&self.state, &mut inner))
            } else {
                None
            }
        };
        if let Some(_guard) = leave_guard {
            self.state.backend.leave();
        }
    }

    pub fn shutdown(&self) {
        let leave_guard = {
            let mut inner = lock_unpoison(&self.state.inner);
            inner.is_shutdown = true;
            inner.immediate_leave_seq = inner.immediate_leave_seq.wrapping_add(1);
            inner.desired_participating = false;
            inner.pending_leave_deadline = None;
            inner.needs_arbitration = true;
            self.state.cv.notify_all();
            if inner.is_participating && inner.arbitration_in_flight.is_none() {
                Some(begin_leave_locked(&self.state, &mut inner))
            } else {
                None
            }
        };
        if let Some(_guard) = leave_guard {
            self.state.backend.leave();
        }
    }

    #[cfg(test)]
    pub(crate) fn is_participating(&self) -> bool {
        lock_unpoison(&self.state.inner).is_participating
    }

    #[cfg(test)]
    pub(crate) fn needs_arbitration(&self) -> bool {
        lock_unpoison(&self.state.inner).needs_arbitration
    }
}

fn run_delayed_leave_timer(state: Arc<ArbiterState>) {
    loop {
        let leave_guard = {
            let mut inner = lock_unpoison(&state.inner);
            loop {
                if inner.is_shutdown {
                    inner.pending_leave_deadline = None;
                    inner.timer_running = false;
                    return;
                }
                let Some(deadline) = inner.pending_leave_deadline else {
                    inner.timer_running = false;
                    return;
                };
                if inner.arbitration_in_flight.is_some() {
                    inner = state
                        .cv
                        .wait(inner)
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                }
                if !inner.is_participating || inner.desired_participating {
                    inner.pending_leave_deadline = None;
                    inner.timer_running = false;
                    return;
                }
                let now = Instant::now();
                if now >= deadline {
                    inner.pending_leave_deadline = None;
                    inner.needs_arbitration = true;
                    break Some(begin_leave_locked(&state, &mut inner));
                }
                let remaining = deadline.saturating_duration_since(now);
                let (next_inner, _) = state
                    .cv
                    .wait_timeout(inner, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                inner = next_inner;
            }
        };

        if let Some(_guard) = leave_guard {
            state.backend.leave();
        }
    }
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BlockingGate {
        state: Mutex<(bool, bool)>,
        cv: Condvar,
    }

    impl BlockingGate {
        fn new() -> Self {
            Self {
                state: Mutex::new((false, false)),
                cv: Condvar::new(),
            }
        }

        fn enter_and_wait(&self) {
            let mut guard = lock_unpoison(&self.state);
            guard.0 = true;
            self.cv.notify_all();
            while !guard.1 {
                guard = self.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
            }
        }

        fn wait_until_entered(&self) {
            let mut guard = lock_unpoison(&self.state);
            while !guard.0 {
                guard = self.cv.wait(guard).unwrap_or_else(PoisonError::into_inner);
            }
        }

        fn release(&self) {
            let mut guard = lock_unpoison(&self.state);
            guard.1 = true;
            self.cv.notify_all();
        }
    }

    struct MockArbitrationBackend {
        result: Mutex<ArbitrationResult>,
        begin_calls: AtomicUsize,
        leave_calls: AtomicUsize,
        gate: Mutex<Option<Arc<BlockingGate>>>,
        leave_gate: Mutex<Option<Arc<BlockingGate>>>,
    }

    impl MockArbitrationBackend {
        fn new(result: ArbitrationResult) -> Self {
            Self {
                result: Mutex::new(result),
                begin_calls: AtomicUsize::new(0),
                leave_calls: AtomicUsize::new(0),
                gate: Mutex::new(None),
                leave_gate: Mutex::new(None),
            }
        }

        fn set_result(&self, result: ArbitrationResult) {
            *lock_unpoison(&self.result) = result;
        }

        fn set_gate(&self, gate: Option<Arc<BlockingGate>>) {
            *lock_unpoison(&self.gate) = gate;
        }

        fn set_leave_gate(&self, gate: Option<Arc<BlockingGate>>) {
            *lock_unpoison(&self.leave_gate) = gate;
        }

        fn begin_calls(&self) -> usize {
            self.begin_calls.load(Ordering::Acquire)
        }

        fn leave_calls(&self) -> usize {
            self.leave_calls.load(Ordering::Acquire)
        }
    }

    impl ArbitrationBackend for MockArbitrationBackend {
        fn begin_playback(&self, _timeout: Duration) -> ArbitrationResult {
            self.begin_calls.fetch_add(1, Ordering::AcqRel);
            let gate = lock_unpoison(&self.gate).clone();
            if let Some(g) = gate {
                g.enter_and_wait();
            }
            *lock_unpoison(&self.result)
        }

        fn leave(&self) {
            self.leave_calls.fetch_add(1, Ordering::AcqRel);
            let gate = lock_unpoison(&self.leave_gate).clone();
            if let Some(g) = gate {
                g.enter_and_wait();
            }
        }
    }

    fn wait_for_condition(timeout: Duration, check: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if check() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        check()
    }

    #[test]
    fn initial_play_arbitrates_and_continuous_track_change_skips() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: true,
        }));
        let controller = RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(40),
        );

        let first = controller.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT);
        assert_eq!(
            first,
            Some(ArbitrationResult::Completed {
                default_device_changed: true
            })
        );
        assert_eq!(backend.begin_calls(), 1);
        assert_eq!(backend.leave_calls(), 0);
        assert!(controller.is_participating());
        assert!(!controller.needs_arbitration());

        // Continuous track transition while already participating skips arbitration.
        let second = controller.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT);
        assert_eq!(second, None);
        assert_eq!(backend.begin_calls(), 1);
        assert_eq!(backend.leave_calls(), 0);
    }

    #[test]
    fn pause_schedules_delayed_leave_and_leaves_after_grace_expires() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: false,
        }));
        let controller = RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(40),
        );

        assert!(
            controller
                .begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
                .is_some()
        );
        assert!(controller.is_participating());

        controller.schedule_delayed_leave(true);
        assert!(controller.needs_arbitration());

        assert!(
            wait_for_condition(Duration::from_millis(500), || {
                backend.leave_calls() == 1 && !controller.is_participating()
            }),
            "expected delayed leave to execute once after grace period"
        );
        assert_eq!(backend.leave_calls(), 1);
        assert!(!controller.is_participating());
        assert!(controller.needs_arbitration());
    }

    #[test]
    fn resume_within_grace_cancels_leave_and_rearbitrates() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: false,
        }));
        let controller = RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(120),
        );

        assert!(
            controller
                .begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
                .is_some()
        );
        assert_eq!(backend.begin_calls(), 1);

        controller.schedule_delayed_leave(true);
        thread::sleep(Duration::from_millis(15));
        controller.cancel_pending_leave();

        let resumed = controller.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT);
        assert_eq!(
            resumed,
            Some(ArbitrationResult::Completed {
                default_device_changed: false
            })
        );
        assert_eq!(backend.begin_calls(), 2);

        thread::sleep(Duration::from_millis(160));
        assert_eq!(backend.leave_calls(), 0);
        assert!(controller.is_participating());
        assert!(!controller.needs_arbitration());
    }

    #[test]
    fn leave_now_cancels_delayed_leave_and_leaves_immediately_once() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: false,
        }));
        let controller = RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(80),
        );

        assert!(
            controller
                .begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
                .is_some()
        );
        controller.schedule_delayed_leave(true);
        controller.leave_now();

        assert_eq!(backend.leave_calls(), 1);
        assert!(!controller.is_participating());
        assert!(controller.needs_arbitration());

        // Calling leave_now again is a no-op and the cancelled timer must not fire later.
        controller.leave_now();
        thread::sleep(Duration::from_millis(120));
        assert_eq!(backend.leave_calls(), 1);
    }

    #[test]
    fn track_ended_delayed_leave_skips_rearbitration_on_quick_next_and_leaves_when_idle() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: false,
        }));
        let controller = RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(60),
        );

        assert!(
            controller
                .begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
                .is_some()
        );
        assert_eq!(backend.begin_calls(), 1);

        // Track ends, next track starts within grace -> no leave and no redundant arbitration.
        controller.schedule_delayed_leave(false);
        assert!(!controller.needs_arbitration());
        thread::sleep(Duration::from_millis(10));
        controller.cancel_pending_leave();
        assert_eq!(
            controller.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT),
            None
        );
        assert_eq!(backend.begin_calls(), 1);
        assert_eq!(backend.leave_calls(), 0);

        // Track ends and queue stops -> grace expires, leave is called, next play re-arbitrates.
        controller.schedule_delayed_leave(false);
        assert!(
            wait_for_condition(Duration::from_millis(500), || {
                backend.leave_calls() == 1 && !controller.is_participating()
            }),
            "expected idle end-of-queue leave after grace period"
        );
        assert!(controller.needs_arbitration());

        assert!(
            controller
                .begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
                .is_some()
        );
        assert_eq!(backend.begin_calls(), 2);
        assert!(controller.is_participating());
        assert!(!controller.needs_arbitration());
    }

    #[test]
    fn concurrent_leave_now_during_in_flight_arbitration_still_leaves() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: true,
        }));
        let gate = Arc::new(BlockingGate::new());
        backend.set_gate(Some(Arc::clone(&gate)));

        let controller = Arc::new(RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(40),
        ));

        let worker_controller = Arc::clone(&controller);
        let worker = thread::spawn(move || {
            worker_controller.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
        });

        gate.wait_until_entered();
        controller.leave_now();
        gate.release();

        let res = worker.join().expect("arbitration worker panicked");
        assert_eq!(
            res,
            Some(ArbitrationResult::Completed {
                default_device_changed: true
            })
        );
        assert_eq!(backend.begin_calls(), 1);
        assert_eq!(backend.leave_calls(), 1);
        assert!(!controller.is_participating());
        assert!(controller.needs_arbitration());
    }

    #[test]
    fn pause_then_play_during_in_flight_arbitration_stays_participating_without_leaving() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: true,
        }));
        let gate = Arc::new(BlockingGate::new());
        backend.set_gate(Some(Arc::clone(&gate)));

        let controller = Arc::new(RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(40),
        ));

        let worker_controller = Arc::clone(&controller);
        let worker = thread::spawn(move || {
            worker_controller.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
        });

        gate.wait_until_entered();
        controller.schedule_delayed_leave(true);
        controller.cancel_pending_leave();
        gate.release();

        let res = worker.join().expect("arbitration worker panicked");
        assert_eq!(
            res,
            Some(ArbitrationResult::Completed {
                default_device_changed: true
            })
        );
        thread::sleep(Duration::from_millis(80));
        assert_eq!(backend.begin_calls(), 1);
        assert_eq!(backend.leave_calls(), 0);
        assert!(controller.is_participating());
        assert!(!controller.needs_arbitration());
    }

    #[test]
    fn pause_without_resume_during_in_flight_arbitration_arms_delayed_leave() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: false,
        }));
        let gate = Arc::new(BlockingGate::new());
        backend.set_gate(Some(Arc::clone(&gate)));

        let controller = Arc::new(RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(40),
        ));

        let worker_controller = Arc::clone(&controller);
        let worker = thread::spawn(move || {
            worker_controller.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
        });

        gate.wait_until_entered();
        controller.schedule_delayed_leave(true);
        gate.release();

        let res = worker.join().expect("arbitration worker panicked");
        assert_eq!(
            res,
            Some(ArbitrationResult::Completed {
                default_device_changed: false
            })
        );
        assert_eq!(backend.begin_calls(), 1);
        assert!(controller.needs_arbitration());

        assert!(
            wait_for_condition(Duration::from_millis(500), || {
                backend.leave_calls() == 1 && !controller.is_participating()
            }),
            "expected delayed leave timer to fire after in-flight arbitration completed"
        );
        assert_eq!(backend.leave_calls(), 1);
        assert!(!controller.is_participating());
        assert!(controller.needs_arbitration());
    }

    #[test]
    fn concurrent_begin_playback_coalesces_and_shares_result() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: true,
        }));
        let gate = Arc::new(BlockingGate::new());
        backend.set_gate(Some(Arc::clone(&gate)));

        let controller = Arc::new(RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(40),
        ));

        let c1 = Arc::clone(&controller);
        let w1 = thread::spawn(move || c1.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT));

        gate.wait_until_entered();

        let c2 = Arc::clone(&controller);
        let w2 = thread::spawn(move || c2.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT));

        // Let the second caller block on the in-flight arbitration before releasing the gate.
        thread::sleep(Duration::from_millis(25));
        assert_eq!(backend.begin_calls(), 1);

        gate.release();

        let r1 = w1.join().expect("first arbitration worker panicked");
        let r2 = w2.join().expect("second arbitration worker panicked");
        let expected = Some(ArbitrationResult::Completed {
            default_device_changed: true,
        });
        assert_eq!(r1, expected);
        assert_eq!(r2, expected);
        assert_eq!(backend.begin_calls(), 1);
        assert_eq!(backend.leave_calls(), 0);
        assert!(controller.is_participating());
        assert!(!controller.needs_arbitration());
    }

    #[test]
    fn failed_arbitration_keeps_not_participating_and_retries_on_next_play() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Failed));
        let controller = RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(40),
        );

        let first = controller.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT);
        assert_eq!(first, Some(ArbitrationResult::Failed));
        assert_eq!(backend.begin_calls(), 1);
        assert_eq!(backend.leave_calls(), 0);
        assert!(!controller.is_participating());
        assert!(controller.needs_arbitration());

        backend.set_result(ArbitrationResult::Completed {
            default_device_changed: true,
        });
        let second = controller.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT);
        assert_eq!(
            second,
            Some(ArbitrationResult::Completed {
                default_device_changed: true
            })
        );
        assert_eq!(backend.begin_calls(), 2);
        assert_eq!(backend.leave_calls(), 0);
        assert!(controller.is_participating());
        assert!(!controller.needs_arbitration());
    }

    #[test]
    fn begin_playback_waits_for_in_flight_leave_to_finish() {
        let backend = Arc::new(MockArbitrationBackend::new(ArbitrationResult::Completed {
            default_device_changed: false,
        }));
        let controller = Arc::new(RoutingArbiterController::with_backend(
            Arc::clone(&backend) as Arc<dyn ArbitrationBackend>,
            Duration::from_millis(40),
        ));

        assert!(
            controller
                .begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
                .is_some()
        );
        assert_eq!(backend.begin_calls(), 1);

        let leave_gate = Arc::new(BlockingGate::new());
        backend.set_leave_gate(Some(Arc::clone(&leave_gate)));

        let c_leave = Arc::clone(&controller);
        let leave_worker = thread::spawn(move || c_leave.leave_now());
        leave_gate.wait_until_entered();

        let c_begin = Arc::clone(&controller);
        let begin_worker = thread::spawn(move || {
            c_begin.begin_playback_if_needed(DEFAULT_ARBITRATION_TIMEOUT)
        });

        thread::sleep(Duration::from_millis(25));
        assert_eq!(
            backend.begin_calls(),
            1,
            "begin_playback must not run while leave is still in flight"
        );

        leave_gate.release();
        leave_worker.join().expect("leave worker panicked");
        let res = begin_worker.join().expect("begin worker panicked");
        assert_eq!(
            res,
            Some(ArbitrationResult::Completed {
                default_device_changed: false
            })
        );
        assert_eq!(backend.leave_calls(), 1);
        assert_eq!(backend.begin_calls(), 2);
        assert!(controller.is_participating());
        assert!(!controller.needs_arbitration());
    }
}
