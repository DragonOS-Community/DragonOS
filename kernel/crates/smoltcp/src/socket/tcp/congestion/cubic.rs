use crate::time::Instant;

use super::Controller;

// Constants for the Cubic congestion control algorithm.
// See RFC 8312.
const BETA_CUBIC: f64 = 0.7;
const C: f64 = 0.4;

const INITIAL_WINDOW: usize = 2048;

// Evaluated with the same tolerance as recovery_offset. Avoid repeating
// the Newton iterations on every update before the first loss.
const INITIAL_OFFSET: f64 = 13.857114666370379;

fn recovery_offset(w_max: usize) -> Option<f64> {
    cube_root((w_max as f64) * (1.0 - BETA_CUBIC) / C)
}

#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
enum Epoch {
    SlowStart,
    Recovery(Instant),
    Running(Instant),
    // Active time accumulated up to the ACK that drained the send queue.
    Paused(i64),
}

#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Cubic {
    cwnd: usize,     // Congestion window
    min_cwnd: usize, // The minimum size of congestion window
    w_max: usize,    // Window size just before congestion
    epoch: Epoch,
    rwnd: usize,         // Remote window
    last_update_ms: i64, // Active time within this epoch
    ssthresh: usize,
}

impl Cubic {
    pub(super) fn active_epoch(&self) -> Option<Instant> {
        match self.epoch {
            Epoch::SlowStart | Epoch::Paused(_) => None,
            Epoch::Running(start) | Epoch::Recovery(start) => Some(start),
        }
    }

    pub(super) fn pause(&mut self, now: Instant) {
        // An ACK can drain the queue after a retransmission but before
        // the next dispatch has applied the loss response.
        if let Epoch::Recovery(start) = self.epoch {
            self.pre_transmit(now.max(start));
        }
        if let Epoch::Running(start) = self.epoch {
            let elapsed = now.total_micros().saturating_sub(start.total_micros());
            self.epoch = Epoch::Paused(elapsed.max(0));
        }
    }

    pub fn new() -> Cubic {
        Cubic {
            cwnd: INITIAL_WINDOW,
            min_cwnd: INITIAL_WINDOW,
            w_max: INITIAL_WINDOW,
            epoch: Epoch::SlowStart,
            rwnd: 64 * 1024,
            last_update_ms: 0,
            ssthresh: usize::MAX,
        }
    }
}

impl Controller for Cubic {
    fn window(&self) -> usize {
        self.cwnd
    }

    fn cwnd(&self) -> usize {
        self.cwnd
    }

    fn ssthresh(&self) -> usize {
        self.ssthresh
    }

    // Both fast retransmit and timeout reach this hook. A duplicate
    // ACK alone can be caused by reordering and is not a loss signal.
    fn on_retransmit(&mut self, now: Instant) {
        self.w_max = self.cwnd;
        self.ssthresh = self.cwnd >> 1;
        self.epoch = Epoch::Recovery(now);
        self.last_update_ms = 0;
    }

    fn set_remote_window(&mut self, remote_window: usize) {
        if self.rwnd < remote_window {
            self.rwnd = remote_window;
        }
    }

    fn on_ack(&mut self, _now: Instant, len: usize, _rtt: &crate::socket::tcp::RttEstimator) {
        // Slow start.
        if self.cwnd < self.ssthresh {
            self.cwnd = self
                .cwnd
                .saturating_add(len)
                .min(self.rwnd)
                .max(self.min_cwnd);
        }
    }

    fn post_transmit(&mut self, now: Instant, _len: usize) {
        // Like Linux CA_EVENT_TX_START, exclude application idle time.
        // Only an admitted data segment starts or resumes the clock.
        // Before the first loss, ACKs alone grow the window. Starting
        // the curve here would overwrite that growth with the initial
        // window as soon as the first update interval expires.
        let Epoch::Paused(elapsed) = self.epoch else {
            return;
        };
        self.epoch = Epoch::Running(Instant::from_micros(
            now.total_micros().saturating_sub(elapsed),
        ));
        // Short bursts can each finish within one update interval.
        // Credit their accumulated active time on the next admission.
        if elapsed > 0 {
            self.pre_transmit(now);
        }
    }

    fn pre_transmit(&mut self, now: Instant) {
        let Some(recovery_start) = self.active_epoch() else {
            return;
        };

        // Elapsed time since the start of the recovery phase.
        let t = now
            .total_micros()
            .saturating_sub(recovery_start.total_micros())
            / 1000;
        if now < recovery_start
            || (matches!(self.epoch, Epoch::Running(_)) && t - self.last_update_ms < 100)
        {
            return;
        }

        // K = (w_max * (1 - beta) / C)^(1/3)
        let k = if self.w_max == INITIAL_WINDOW {
            INITIAL_OFFSET
        } else if let Some(k) = recovery_offset(self.w_max) {
            k
        } else {
            return;
        };

        // cwnd = C(T - K)^3 + w_max
        let s = t as f64 / 1000.0 - k;
        let s = s * s * s;
        let cwnd = C * s + self.w_max as f64;

        self.epoch = Epoch::Running(recovery_start);
        self.last_update_ms = t;

        self.cwnd = (cwnd as usize).max(self.min_cwnd).min(self.rwnd);
    }

    fn set_mss(&mut self, mss: usize) {
        self.min_cwnd = mss;
    }
}

#[inline]
fn abs(a: f64) -> f64 {
    if a < 0.0 {
        -a
    } else {
        a
    }
}

/// Calculate cube root by using the Newton-Raphson method.
fn cube_root(a: f64) -> Option<f64> {
    if a <= 0.0 {
        return None;
    }

    let (tolerance, init) = if a < 1_000.0 {
        (1.0, 8.879040017426005) // cube_root(700.0)
    } else if a < 1_000_000.0 {
        (5.0, 88.79040017426004) // cube_root(700_000.0)
    } else if a < 1_000_000_000.0 {
        (50.0, 887.9040017426004) // cube_root(700_000_000.0)
    } else if a < 1_000_000_000_000.0 {
        (500.0, 8879.040017426003) // cube_root(700_000_000_000.0)
    } else if a < 1_000_000_000_000_000.0 {
        (5000.0, 88790.40017426001) // cube_root(700_000_000_000.0)
    } else {
        (50000.0, 887904.0017426) // cube_root(700_000_000_000_000.0)
    };

    let mut x = init; // initial value
    let mut n = 20; // The maximum iteration
    loop {
        let next_x = (2.0 * x + a / (x * x)) / 3.0;
        if abs(next_x - x) < tolerance {
            return Some(next_x);
        }
        x = next_x;

        if n == 0 {
            return Some(next_x);
        }

        n -= 1;
    }
}

#[cfg(test)]
mod test {
    use crate::{socket::tcp::RttEstimator, time::Instant};

    use super::*;

    #[test]
    fn initial_offset_matches_iterative_calculation() {
        assert_eq!(
            INITIAL_OFFSET.to_bits(),
            recovery_offset(INITIAL_WINDOW).unwrap().to_bits()
        );
    }

    #[test]
    fn test_cubic() {
        let remote_window = 64 * 1024 * 1024;
        let now = Instant::from_millis(0);

        for i in 0..10 {
            for j in 0..9 {
                let mut cubic = Cubic::new();
                // Set remote window.
                cubic.set_remote_window(remote_window);

                cubic.set_mss(1480);

                cubic.on_retransmit(now);

                cubic.pre_transmit(now);

                let mut n = i;
                for _ in 0..j {
                    n *= i;
                }

                let elapsed = Instant::from_millis(n);
                cubic.pre_transmit(elapsed);

                let cwnd = cubic.window();
                println!("Cubic: elapsed = {}, cwnd = {}", elapsed, cwnd);

                assert!(cwnd >= cubic.min_cwnd);
                assert!(cubic.window() <= remote_window);
            }
        }
    }

    #[test]
    fn cubic_time_inversion() {
        let mut cubic = Cubic::new();

        let t1 = Instant::from_micros(0);
        let t2 = Instant::from_micros(i64::MAX);

        cubic.on_retransmit(t2);
        cubic.pre_transmit(t1);

        let cwnd = cubic.window();
        println!("Cubic:time_inversion: cwnd: {}, cubic: {cubic:?}", cwnd);

        assert!(cwnd >= cubic.min_cwnd);
        assert!(cwnd <= cubic.rwnd);
    }

    #[test]
    fn cubic_long_elapsed_time() {
        let mut cubic = Cubic::new();

        let t1 = Instant::from_millis(0);
        let t2 = Instant::from_micros(i64::MAX);

        cubic.on_retransmit(t1);
        cubic.pre_transmit(t2);

        let cwnd = cubic.window();
        println!("Cubic:long_elapsed_time: cwnd: {}", cwnd);

        assert!(cwnd >= cubic.min_cwnd);
        assert!(cwnd <= cubic.rwnd);
    }

    #[test]
    fn cubic_last_update() {
        let mut cubic = Cubic::new();

        let t1 = Instant::from_millis(0);
        let t2 = Instant::from_millis(100);
        let t3 = Instant::from_millis(199);
        let t4 = Instant::from_millis(20000);

        cubic.on_retransmit(t1);

        cubic.pre_transmit(t2);
        let cwnd2 = cubic.window();

        cubic.pre_transmit(t3);
        let cwnd3 = cubic.window();

        cubic.pre_transmit(t4);
        let cwnd4 = cubic.window();

        println!(
            "Cubic:last_update: cwnd2: {}, cwnd3: {}, cwnd4: {}",
            cwnd2, cwnd3, cwnd4
        );

        assert_eq!(cwnd2, cwnd3);
        assert_ne!(cwnd2, cwnd4);
    }

    #[test]
    fn cubic_slow_start() {
        let mut cubic = Cubic::new();

        let t1 = Instant::from_micros(0);

        let cwnd = cubic.window();
        let ack_len = 1024;

        cubic.on_ack(t1, ack_len, &RttEstimator::default());

        assert!(cubic.window() > cwnd);

        for i in 1..1000 {
            let t2 = Instant::from_micros(i);
            cubic.on_ack(t2, ack_len * 100, &RttEstimator::default());
            assert!(cubic.window() <= cubic.rwnd);
        }

        let t3 = Instant::from_micros(2000);

        let cwnd = cubic.window();
        cubic.on_retransmit(t3);
        assert_eq!(cwnd >> 1, cubic.ssthresh);
    }

    #[test]
    fn slow_start_keeps_ack_growth_across_active_and_idle_intervals() {
        let mut c = Cubic::new();
        let rtt = RttEstimator::default();
        c.post_transmit(Instant::ZERO, 1024);
        c.on_ack(Instant::from_millis(50), 512, &rtt);
        let window = c.window();
        c.pre_transmit(Instant::from_millis(100));
        assert_eq!(c.window(), window);
        c.on_ack(Instant::from_millis(150), 512, &rtt);
        c.pause(Instant::from_millis(150));
        let resume = Instant::from_millis(120000);
        c.post_transmit(resume, 1024);
        assert_eq!(c.window(), window + 512);
        c.on_retransmit(resume);
        c.pre_transmit(resume);
        assert!(c.window() < window + 512);
    }

    #[test]
    fn cubic_pauses_once_and_preserves_active_time() {
        let mut c = Cubic::new();
        c.on_retransmit(Instant::ZERO);
        c.pre_transmit(Instant::ZERO);
        c.pause(Instant::from_millis(15));
        c.pause(Instant::from_millis(2000));
        let now = Instant::from_millis(120000);
        c.pre_transmit(now);
        assert!(matches!(c.epoch, Epoch::Paused(15000)));
        c.post_transmit(now, 8);
        assert!(matches!(c.epoch, Epoch::Running(start) if start == Instant::from_millis(119985)));
        c.on_retransmit(now);
        c.pre_transmit(now);
        assert!(matches!(c.epoch, Epoch::Running(start) if start == now));
    }

    #[test]
    fn final_ack_settles_pending_recovery_before_pause() {
        let loss = Instant::from_millis(1000);
        let ack = Instant::from_millis(1010);
        let recovering = || {
            let mut c = Cubic::new();
            c.on_ack(loss, 1682, &RttEstimator::default());
            c.on_retransmit(loss);
            c
        };
        let mut reference = recovering();
        reference.pre_transmit(ack);
        let mut c = recovering();
        assert!(reference.window() < c.window());
        c.pause(ack);
        assert_eq!(c.window(), reference.window());
        c.post_transmit(Instant::from_millis(120000), 8);
        assert_eq!(c.window(), reference.window());
        assert_eq!(c.last_update_ms, 10);
    }

    #[test]
    fn short_bursts_accumulate_active_time() {
        let mut c = Cubic::new();
        c.on_retransmit(Instant::ZERO);
        c.pre_transmit(Instant::ZERO);
        for i in 0..5 {
            c.pause(Instant::from_millis(i * 1000 + 20));
            c.post_transmit(Instant::from_millis((i + 1) * 1000), 1);
            assert_eq!(c.last_update_ms, if i == 4 { 100 } else { 0 });
        }
    }

    #[test]
    fn cubic_pre_transmit() {
        let mut cubic = Cubic::new();
        cubic.pre_transmit(Instant::from_micros(2000));
    }

    #[test]
    fn test_cube_root() {
        for n in (1..1000000).step_by(99) {
            let a = n as f64;
            let a = a * a * a;
            let result = cube_root(a);
            println!("cube_root({a}) = {}", result.unwrap());
        }
    }

    #[test]
    #[should_panic]
    fn cube_root_zero() {
        cube_root(0.0).unwrap();
    }
}
