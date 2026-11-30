//! Time driver using the RISC-V machine timer (MTIME) in SIO.
//!
//! This code is moved from the MTIME driver in #6733 by Michael Schnell, without changes to how it works.
//!
//! TODO, from the review of #6733:
//! - MTIMECMP is per core, but the interrupt is only enabled on the core that calls
//!   `embassy_rp::init()` (core 0). Polling from core 1 does nothing.

#[cfg(any(feature = "time-driver-timer0", feature = "time-driver-timer1"))]
compile_error!("Enable only one `time-driver-*` feature.");
#[cfg(feature = "rp2040")]
compile_error!("The RP2040 has no MTIME timer. Use the `time-driver-timer0` feature.");

use core::cell::{Cell, RefCell};

use critical_section::{CriticalSection, Mutex};
use embassy_time_driver::Driver;
use embassy_time_queue_utils::Queue;
use pac::SIO as TIMER;

use crate::interrupt::InterruptExt;
use crate::{clocks, interrupt, pac};

struct AlarmState {
    timestamp: Cell<u64>,
}
unsafe impl Send for AlarmState {}

struct TimerDriver {
    alarms: Mutex<AlarmState>,
    queue: Mutex<RefCell<Queue>>,
}

embassy_time_driver::time_driver_impl!(static DRIVER: TimerDriver = TimerDriver{
    alarms:  Mutex::new(AlarmState {
        timestamp: Cell::new(0),
    }),
    queue: Mutex::new(RefCell::new(Queue::new()))
});

impl Driver for TimerDriver {
    fn now(&self) -> u64 {
        loop {
            let timehi = TIMER.mtimeh();
            let timelo = TIMER.mtime();
            let hi2 = timehi.read();
            let lo = timelo.read();
            let hi = timehi.read();
            if hi == hi2 {
                return (hi as u64) << 32 | (lo as u64);
            }
        }
    }

    fn schedule_wake(&self, at: u64, waker: &core::task::Waker) {
        critical_section::with(|cs| {
            let mut queue = self.queue.borrow(cs).borrow_mut();

            if queue.schedule_wake(at, waker) {
                let mut next = queue.next_expiration(self.now());
                while !self.set_alarm(cs, next) {
                    next = queue.next_expiration(self.now());
                }
            }
        })
    }
}

impl TimerDriver {
    fn set_alarm(&self, cs: CriticalSection, timestamp: u64) -> bool {
        let alarm = &self.alarms.borrow(cs);
        alarm.timestamp.set(timestamp);

        // Arm it.
        let mtime_cmp = TIMER.mtimecmp();
        let mtime_cmp_h = TIMER.mtimecmph();
        mtime_cmp.write_value(u32::MAX);
        mtime_cmp_h.write_value((timestamp >> 32) as u32);
        mtime_cmp.write_value(timestamp as u32);

        let now = self.now();
        if timestamp <= now {
            // If alarm timestamp has passed the alarm will not fire.
            // Disarm the alarm and return `false` to indicate that.
            alarm.timestamp.set(u64::MAX);

            false
        } else {
            // stays armed
            true
        }
    }

    fn check_alarm(&self) {
        critical_section::with(|cs| {
            let alarm = &self.alarms.borrow(cs);
            let timestamp = alarm.timestamp.get();
            if timestamp <= self.now() {
                self.trigger_alarm(cs)
            } else {
                // stays armed
            }
        });
    }

    fn trigger_alarm(&self, cs: CriticalSection) {
        let mut next = self.queue.borrow(cs).borrow_mut().next_expiration(self.now());
        while !self.set_alarm(cs, next) {
            next = self.queue.borrow(cs).borrow_mut().next_expiration(self.now());
        }
    }
}

/// safety: must be called exactly once at bootup
pub unsafe fn init() {
    let timer_cycles = clocks::clk_ref_freq() / embassy_time_driver::TICK_HZ as u32;
    assert!(timer_cycles < 512);
    assert!(timer_cycles > 0);
    assert!(timer_cycles * embassy_time_driver::TICK_HZ as u32 == clocks::clk_ref_freq());
    pac::TICKS.riscv_cycles().write(|w| w.0 = timer_cycles);
    pac::TICKS.riscv_ctrl().write(|w| w.0 = 1);
    TIMER.mtime().write_value(0);
    TIMER.mtimeh().write_value(0);

    critical_section::with(|cs| {
        let alarm = DRIVER.alarms.borrow(cs);
        alarm.timestamp.set(u64::MAX);
    });

    // enable irq
    interrupt::SIO_IRQ_MTIMECMP.enable();
}

#[cfg(feature = "rt")]
#[interrupt]
fn SIO_IRQ_MTIMECMP() {
    DRIVER.check_alarm()
}
