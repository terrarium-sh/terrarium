//! Edge-triggered device interrupts: the host keeps each device's pending bit and pulses its line.

use super::mmio::RegisterAccess;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

const INTERRUPT_STATUS: u64 = 0x060;
const INTERRUPT_ACK: u64 = 0x064;
/// The only reason a Terra device interrupts for: it returned used buffers.
const USED_BUFFER: u64 = 1;
/// How long an interrupt waits for the guest before its line is pulsed again.
const REPEAT_AFTER: Duration = Duration::from_millis(100);

/// The interrupt a device waits for the guest to acknowledge. A vCPU must not wait for a lock
/// here: a pulse wakes the guest, which reads this before the pulse ends.
#[derive(Default)]
struct PendingInterrupt(AtomicBool);

impl PendingInterrupt {
    /// Returns whether the interrupt is new. One already waiting covers this work too, because the
    /// guest looks for finished work after it acknowledges.
    #[must_use]
    fn raise(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }

    fn is_raised(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn status(&self) -> u64 {
        if self.is_raised() { USED_BUFFER } else { 0 }
    }

    /// Linux acknowledges the status it read, which is zero when another device on the line
    /// interrupted; clearing then would lose an interrupt raised since.
    fn acknowledge(&self, status: u64) {
        if status & USED_BUFFER != 0 {
            self.clear();
        }
    }

    /// A swap, not a store: the guest must see the work of every raise that found this one waiting.
    fn clear(&self) {
        self.0.swap(false, Ordering::AcqRel);
    }
}

type Pulse = Arc<dyn Fn(u32) -> wasmtime::Result<()> + Send + Sync>;

struct Line {
    irq: u32,
    /// Held across each pulse, so that devices sharing the line cannot merge theirs into one edge.
    pulsing: Mutex<()>,
    pulse: Pulse,
}

pub(crate) struct InterruptLines {
    pulse: Pulse,
    lines: Vec<Arc<Line>>,
}

impl InterruptLines {
    pub(crate) fn new(pulse: impl Fn(u32) -> wasmtime::Result<()> + Send + Sync + 'static) -> Self {
        Self {
            pulse: Arc::new(pulse),
            lines: Vec::new(),
        }
    }

    pub(crate) fn connect(&mut self, irq: u32) -> DeviceInterrupt {
        let line = if let Some(line) = self.lines.iter().find(|line| line.irq == irq) {
            Arc::clone(line)
        } else {
            let line = Arc::new(Line {
                irq,
                pulsing: Mutex::default(),
                pulse: Arc::clone(&self.pulse),
            });
            self.lines.push(Arc::clone(&line));
            line
        };
        DeviceInterrupt {
            line,
            pending: Arc::default(),
            raised: Arc::new(Notify::new()),
        }
    }
}

/// One device's interrupt: its worker raises it and the guest's vCPUs answer it.
#[derive(Clone)]
pub(crate) struct DeviceInterrupt {
    line: Arc<Line>,
    pending: Arc<PendingInterrupt>,
    raised: Arc<Notify>,
}

impl DeviceInterrupt {
    /// Records finished work that the caller has already published, for [`Self::deliver`] to pulse
    /// once the device pauses: the guest then finds all of it with one interrupt.
    pub(crate) fn raise(&self) {
        if self.pending.raise() {
            self.raised.notify_one();
        }
    }

    pub(crate) fn clear(&self) {
        self.pending.clear();
    }

    /// `None` means that the device itself answers the register.
    pub(crate) fn access_register(
        &self,
        offset: u64,
        width: u8,
        access: RegisterAccess,
    ) -> Option<u64> {
        match (offset, width, access) {
            (INTERRUPT_STATUS, 4, RegisterAccess::Read) => Some(self.pending.status()),
            (INTERRUPT_ACK, 4, RegisterAccess::Write(value)) => {
                self.pending.acknowledge(value);
                Some(0)
            }
            _ => None,
        }
    }

    /// Pulses the line for each raise, and again while the guest leaves one unanswered: a platform
    /// that dropped the pulse would otherwise leave the device waiting forever.
    pub(crate) async fn deliver(&self) -> wasmtime::Result<Infallible> {
        let mut repeat = std::pin::pin!(tokio::time::sleep(REPEAT_AFTER));
        let mut is_waiting = false;
        let mut has_warned = false;
        loop {
            is_waiting = tokio::select! {
                biased;
                () = self.raised.notified() => self.pulse_if_raised()?,
                () = &mut repeat, if is_waiting => {
                    let outcome = self.pulse_if_raised();
                    if !matches!(outcome, Ok(false)) && !std::mem::replace(&mut has_warned, true) {
                        log::warn!(
                            "interrupt line {}: the guest left an interrupt unanswered, pulsed \
                             again: {outcome:?}",
                            self.line.irq
                        );
                    }
                    outcome.unwrap_or(true)
                }
            };
            if is_waiting {
                repeat.as_mut().reset(Instant::now() + REPEAT_AFTER);
            }
        }
    }

    /// Returns whether the interrupt waited for the guest; another device's pulse on the line may
    /// already have had it answered.
    fn pulse_if_raised(&self) -> wasmtime::Result<bool> {
        let _pulsing = self
            .line
            .pulsing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let is_raised = self.pending.is_raised();
        if is_raised {
            (self.line.pulse)(self.line.irq)?;
        }
        Ok(is_raised)
    }
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn count_pulses() -> (InterruptLines, Arc<AtomicU32>) {
        let pulses = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&pulses);
        let lines = InterruptLines::new(move |irq| {
            assert_eq!(irq, 5);
            counted.fetch_add(1, Ordering::Relaxed);
            Ok(())
        });
        (lines, pulses)
    }

    fn acknowledge(interrupt: &DeviceInterrupt) {
        let status = interrupt.access_register(INTERRUPT_STATUS, 4, RegisterAccess::Read);
        interrupt
            .access_register(INTERRUPT_ACK, 4, RegisterAccess::Write(status.unwrap()))
            .unwrap();
    }

    /// The device answers every other register, and the odd-width accesses Linux never makes.
    #[test]
    fn only_the_interrupt_handlers_registers_are_answered() {
        let interrupt = count_pulses().0.connect(5);
        for (offset, width, access) in [
            (INTERRUPT_STATUS, 4, RegisterAccess::Write(1)),
            (INTERRUPT_STATUS, 1, RegisterAccess::Read),
            (INTERRUPT_ACK, 4, RegisterAccess::Read),
            (INTERRUPT_ACK, 8, RegisterAccess::Write(1)),
            (0x070, 4, RegisterAccess::Read),
        ] {
            assert_eq!(interrupt.access_register(offset, width, access), None);
        }
    }

    /// A pulse wakes the guest before the pulse ends. A vCPU that waited for its end would slow
    /// every interrupt down.
    #[test]
    fn the_guest_answers_while_the_pulse_is_still_being_sent() {
        let connected = Arc::new(std::sync::OnceLock::<DeviceInterrupt>::new());
        let guest = Arc::clone(&connected);
        let mut lines = InterruptLines::new(move |_| {
            let interrupt = guest.get().unwrap().clone();
            let (answer, answered) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                acknowledge(&interrupt);
                answer.send(()).unwrap();
            });
            answered.recv_timeout(Duration::from_secs(5))?;
            Ok(())
        });
        let interrupt = connected.get_or_init(|| lines.connect(5));
        interrupt.raise();
        assert!(interrupt.pulse_if_raised().unwrap());
        assert!(!interrupt.pulse_if_raised().unwrap(), "answered");
    }

    /// Devices on one line never pulse it at the same time: two overlapping pulses would reach the
    /// guest as one edge.
    #[test]
    fn devices_sharing_a_line_take_turns_pulsing_it() {
        const RAISES: u32 = 1000;
        let is_pulsing = Mutex::new(());
        let mut lines = InterruptLines::new(move |_| {
            let _alone = is_pulsing.try_lock().expect("overlapping pulses");
            std::thread::yield_now();
            Ok(())
        });
        std::thread::scope(|threads| {
            for _ in 0..4 {
                let interrupt = lines.connect(5);
                threads.spawn(move || {
                    for _ in 0..RAISES {
                        interrupt.raise();
                        assert!(interrupt.pulse_if_raised().unwrap());
                        acknowledge(&interrupt);
                    }
                });
            }
        });
    }

    #[tokio::test(start_paused = true)]
    async fn work_finished_before_the_device_pauses_shares_one_pulse() {
        let (mut lines, pulses) = count_pulses();
        let interrupt = lines.connect(5);
        let delivering = interrupt.clone();
        let delivery = tokio::spawn(async move { delivering.deliver().await });
        for finished in 1..=3 {
            for _ in 0..10 {
                interrupt.raise();
            }
            tokio::time::sleep(REPEAT_AFTER / 2).await;
            assert_eq!(pulses.load(Ordering::Relaxed), finished);
            acknowledge(&interrupt);
        }
        interrupt.raise();
        acknowledge(&interrupt);
        tokio::time::sleep(REPEAT_AFTER * 2).await;
        assert_eq!(pulses.load(Ordering::Relaxed), 3, "already answered");
        delivery.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_interrupt_is_pulsed_until_the_guest_acknowledges_it() {
        let (mut lines, pulses) = count_pulses();
        let interrupt = lines.connect(5);
        let delivering = interrupt.clone();
        let delivery = tokio::spawn(async move { delivering.deliver().await });
        for already_pulsed in [0, 4] {
            interrupt.raise();
            tokio::time::sleep(REPEAT_AFTER * 7 / 2).await;
            assert_eq!(pulses.load(Ordering::Relaxed), already_pulsed + 4);
            acknowledge(&interrupt);
            tokio::time::sleep(REPEAT_AFTER * 10).await;
            assert_eq!(pulses.load(Ordering::Relaxed), already_pulsed + 4);
        }
        delivery.abort();
    }

    /// The first pulse of a raise reports a broken line; a failed repeat, such as one into a
    /// stopped machine, is one more lost pulse.
    #[tokio::test(start_paused = true)]
    async fn only_the_first_pulse_of_a_raise_can_fail_the_device() {
        for (failing_from, expected_pulses) in [(0, 1), (1, 4)] {
            let pulses = Arc::new(AtomicU32::new(0));
            let counted = Arc::clone(&pulses);
            let mut lines = InterruptLines::new(move |_| {
                let earlier = counted.fetch_add(1, Ordering::Relaxed);
                wasmtime::ensure!(earlier < failing_from, "the machine stopped");
                Ok(())
            });
            let interrupt = lines.connect(5);
            interrupt.raise();
            let delivery = tokio::time::timeout(REPEAT_AFTER * 7 / 2, interrupt.deliver()).await;
            assert_eq!(matches!(delivery, Ok(Err(_))), failing_from == 0);
            assert_eq!(pulses.load(Ordering::Relaxed), expected_pulses);
        }
    }

    #[derive(Default)]
    struct CountWakes(AtomicU32);

    impl std::task::Wake for CountWakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_device_runs_no_timer() {
        let (mut lines, pulses) = count_pulses();
        let interrupt = lines.connect(5);
        let wakes = Arc::new(CountWakes::default());
        let task_waker = Arc::clone(&wakes).into();
        let mut delivery = std::pin::pin!(interrupt.deliver());
        let mut poll = || {
            delivery
                .as_mut()
                .poll(&mut std::task::Context::from_waker(&task_waker))
                .is_pending()
        };
        interrupt.raise();
        assert!(poll());
        acknowledge(&interrupt);
        tokio::time::sleep(REPEAT_AFTER * 10).await;
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1, "one check of the pulse");
        assert!(poll());
        tokio::time::sleep(REPEAT_AFTER * 10).await;
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        assert_eq!(pulses.load(Ordering::Relaxed), 1);
    }
}
