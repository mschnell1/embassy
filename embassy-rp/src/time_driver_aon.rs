//! Time driver using the always-on (AON) timer in POWMAN.
//!
//! This code is moved from the AON driver in #6733 by Michael Schnell, without changes to how it works.
//!
//! TODO, from the review of #6733:
//! - Remove the `POWMAN` peripheral from the `embassy_rp::init()` return value, so that the
//!   `aon_timer` driver cannot be used at the same time.
//! - Power saving is not done yet.

#[cfg(any(feature = "time-driver-timer0", feature = "time-driver-timer1"))]
compile_error!("Enable only one `time-driver-*` feature.");
#[cfg(feature = "rp2040")]
compile_error!("The RP2040 has no AON timer. Use the `time-driver-timer0` feature.");

use core::cell::{Cell, RefCell};

use critical_section::{CriticalSection, Mutex};
use embassy_time_driver::Driver;
use embassy_time_queue_utils::Queue;
use pac::POWMAN as TIMER;

use crate::interrupt::InterruptExt;
use crate::{interrupt, pac};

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
        use timer_aon::TICKS_PER_LPOSC_TICK;
        let now_lpo = loop {
            let hi = TIMER.read_time_upper().read();
            let lo = TIMER.read_time_lower().read();
            let hi2 = TIMER.read_time_upper().read();
            if hi == hi2 {
                break (hi as u64) << 32 | (lo as u64);
            }
        };
        now_lpo * TICKS_PER_LPOSC_TICK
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
    fn trigger_alarm(&self, cs: CriticalSection) {
        let mut next = self.queue.borrow(cs).borrow_mut().next_expiration(self.now());
        while !self.set_alarm(cs, next) {
            next = self.queue.borrow(cs).borrow_mut().next_expiration(self.now());
        }
    }
}

/// safety: must be called exactly once at bootup
pub unsafe fn init() {
    timer_aon::initialize_aon_timer();

    critical_section::with(|cs| {
        let alarm = DRIVER.alarms.borrow(cs);
        alarm.timestamp.set(u64::MAX);
    });

    // enable irq
    use timer_aon::PowmanIntValue;
    let inte = TIMER.inte();
    let mut inte_value = inte.read();
    inte_value.set_timer(true);
    inte.write_value_key(inte_value);
    interrupt::POWMAN_IRQ_TIMER.enable();
}

#[cfg(feature = "rt")]
#[interrupt]
fn POWMAN_IRQ_TIMER() {
    DRIVER.check_alarm()
}

mod timer_aon {
    use powman::regs;
    use regs::{AlarmTime15to0, AlarmTime31to16, AlarmTime47to32, AlarmTime63to48, Int, Timer};

    use super::TIMER;
    use crate::pac::powman;

    const POWMAN_KEY: u32 = 0x5afeu32 << 16;
    pub const LPOSC_TICK: u64 = 1000;
    pub const TICKS_PER_LPOSC_TICK: u64 = embassy_time_driver::TICK_HZ / LPOSC_TICK;

    // The Embassy system tick needs to be an integer multiple of the Low Power oscillator tick
    const _: () = core::assert!(TICKS_PER_LPOSC_TICK * LPOSC_TICK == embassy_time_driver::TICK_HZ);

    pub fn initialize_aon_timer() {
        let timer_reg = TIMER.timer();
        let mut reset_timer = regs::Timer(0);
        reset_timer.set_nonsec_write(true);
        timer_reg.write_value_key(reset_timer);

        let mut clear_timer = Timer(0);
        clear_timer.set_clear(true);
        clear_timer.set_nonsec_write(true);
        timer_reg.write_value_key(clear_timer);

        let mut timer_reg_value = timer_reg.read();
        timer_reg_value.set_use_lposc(true);
        timer_reg_value.set_nonsec_write(true);
        timer_reg.write_value_key(timer_reg_value);
        timer_reg_value.set_run(true);
        timer_reg_value.set_alarm_enab(true); // enable alarm
        timer_reg_value.set_pwrup_on_alarm(true);
        timer_reg.write_value_key(timer_reg_value);
    }

    use critical_section::CriticalSection;
    use embassy_time_driver::Driver;

    use super::TimerDriver;
    impl TimerDriver {
        pub fn set_aon_alarm_value(&self, timestamp_ticks: u64) {
            let timestamp_lposc_ticks = timestamp_ticks / TICKS_PER_LPOSC_TICK;

            let timer_reg = TIMER.timer();
            let mut timer_reg_value = timer_reg.read();
            let timer_reg_value_o = timer_reg_value;
            timer_reg_value.set_alarm_enab(false); // disable alarm
            timer_reg_value.set_nonsec_write(true);
            timer_reg.write_value_key(timer_reg_value);

            let timestamp_15to0 = (timestamp_lposc_ticks & 0xFFFF) as u16;
            let timestamp_31to16 = ((timestamp_lposc_ticks >> 16) & 0xFFFF) as u16;
            let timestamp_47to32 = ((timestamp_lposc_ticks >> 32) & 0xFFFF) as u16;
            let timestamp_64to48 = ((timestamp_lposc_ticks >> 48) & 0xFFFF) as u16;
            let mut a = AlarmTime15to0(POWMAN_KEY);
            a.set_alarm_time_15to0(timestamp_15to0);
            TIMER.alarm_time_15to0().write_value(a);
            let mut a = AlarmTime31to16(POWMAN_KEY);
            a.set_alarm_time_31to16(timestamp_31to16);
            TIMER.alarm_time_31to16().write_value(a);
            let mut a = AlarmTime47to32(POWMAN_KEY);
            a.set_alarm_time_47to32(timestamp_47to32);
            TIMER.alarm_time_47to32().write_value(a);
            let mut a = AlarmTime63to48(POWMAN_KEY);
            a.set_alarm_time_63to48(timestamp_64to48);
            TIMER.alarm_time_63to48().write_value(a);

            timer_reg.write_value_key(timer_reg_value_o);
        }

        pub fn check_alarm(&self) {
            critical_section::with(|cs| {
                let alarm = &self.alarms.borrow(cs);
                let timestamp = alarm.timestamp.get();
                if timestamp <= self.now() {
                    self.trigger_alarm(cs)
                } else {
                    // Not elapsed, arm it again.
                    self.set_aon_alarm_value(timestamp);
                }
            });

            // clear the irq
            let timer_reg = TIMER.timer();
            let mut timer_reg_value = timer_reg.read();
            timer_reg_value.set_alarm_enab(true); // enable alarm
            timer_reg_value.set_alarm(true); // reset alarm
            timer_reg_value.set_nonsec_write(true);
            timer_reg.write_value_key(timer_reg_value);

            let inte = TIMER.inte();
            let mut inte_value = inte.read();
            inte_value.set_timer(true);
            inte.write_value_key(inte_value);
        }

        pub fn set_alarm(&self, cs: CriticalSection, timestamp: u64) -> bool {
            let alarm = &self.alarms.borrow(cs);
            alarm.timestamp.set(timestamp);

            // Arm it.
            self.set_aon_alarm_value(timestamp);

            let now = self.now();
            if timestamp <= now {
                // If alarm timestamp has passed the alarm will not fire.
                let timer_reg = TIMER.timer();
                // Disarm the alarm and return `false` to indicate that.
                let mut timer_reg_value = timer_reg.read();
                timer_reg_value.set_alarm_enab(true); // enable alarm
                timer_reg_value.set_pwrup_on_alarm(true);
                timer_reg_value.set_alarm(true); // reset alarm (just in case)
                timer_reg_value.set_nonsec_write(true);
                timer_reg.write_value_key(timer_reg_value);
                alarm.timestamp.set(u64::MAX);
                false
            } else {
                true
            }
        }
    }

    pub trait PowmanTimerValue {
        fn write_value_key(&self, val: Timer);
    }

    impl<A> PowmanTimerValue for crate::pac::common::Reg<Timer, A>
    where
        A: crate::pac::common::Write,
    {
        #[inline(always)]
        fn write_value_key(&self, val: Timer) {
            let timer_val = Timer(val.0 | POWMAN_KEY);
            self.write_value(timer_val);
        }
    }

    pub trait PowmanIntValue {
        fn write_value_key(&self, val: Int);
    }

    impl<A> PowmanIntValue for crate::pac::common::Reg<Int, A>
    where
        A: crate::pac::common::Write,
    {
        #[inline(always)]
        fn write_value_key(&self, val: Int) {
            let int_val = Int(val.0 | POWMAN_KEY);
            self.write_value(int_val);
        }
    }
}
