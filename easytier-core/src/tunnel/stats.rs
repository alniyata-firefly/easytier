use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

pub struct WindowLatency {
    latency_us_window: Vec<AtomicU32>,
    latency_us_window_index: AtomicU32,
    latency_us_window_size: u32,

    sum: AtomicU32,
    count: AtomicU32,
    last_latency_us: AtomicU32,
    jitter_us: AtomicU32,
}

impl std::fmt::Debug for WindowLatency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowLatency")
            .field("count", &self.count)
            .field("window_size", &self.latency_us_window_size)
            .field("window_latency", &self.get_latency_us::<u32>())
            .field("jitter_us", &self.get_jitter_us())
            .finish()
    }
}

impl WindowLatency {
    pub fn new(window_size: u32) -> Self {
        Self {
            latency_us_window: (0..window_size).map(|_| AtomicU32::new(0)).collect(),
            latency_us_window_index: AtomicU32::new(0),
            latency_us_window_size: window_size,

            sum: AtomicU32::new(0),
            count: AtomicU32::new(0),
            last_latency_us: AtomicU32::new(0),
            jitter_us: AtomicU32::new(0),
        }
    }

    pub fn record_latency(&self, latency_us: u32) {
        let index = self.latency_us_window_index.fetch_add(1, Relaxed);
        let prev_count = self.count.load(Relaxed);
        if prev_count < self.latency_us_window_size {
            self.count.fetch_add(1, Relaxed);
        }

        let prev_sample = self.last_latency_us.swap(latency_us, Relaxed);
        if prev_count > 0 {
            let delta = latency_us.abs_diff(prev_sample);
            let prev_jitter = self.jitter_us.load(Relaxed);
            // RFC 3550-style EWMA jitter: J <- J + (|D| - J) / 4
            let next_jitter = prev_jitter
                .saturating_mul(3)
                .saturating_add(delta)
                / 4;
            self.jitter_us.store(next_jitter, Relaxed);
        }

        let index = index % self.latency_us_window_size;
        let old_lat = self.latency_us_window[index as usize].swap(latency_us, Relaxed);

        if old_lat < latency_us {
            self.sum.fetch_add(latency_us - old_lat, Relaxed);
        } else {
            self.sum.fetch_sub(old_lat - latency_us, Relaxed);
        }
    }

    pub fn get_latency_us<T: From<u32> + std::ops::Div<Output = T>>(&self) -> T {
        let count = self.count.load(Relaxed);
        let sum = self.sum.load(Relaxed);
        if count == 0 {
            0.into()
        } else {
            (T::from(sum)) / T::from(count)
        }
    }

    pub fn get_jitter_us(&self) -> u32 {
        if self.count.load(Relaxed) < 2 {
            0
        } else {
            self.jitter_us.load(Relaxed)
        }
    }

    pub(crate) fn has_samples(&self) -> bool {
        self.count.load(Relaxed) != 0
    }
}

#[derive(Debug, Default)]
pub struct Throughput {
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
    tx_packets: AtomicU64,
    rx_packets: AtomicU64,
}

impl Clone for Throughput {
    fn clone(&self) -> Self {
        Self {
            tx_bytes: AtomicU64::new(self.tx_bytes.load(Relaxed)),
            rx_bytes: AtomicU64::new(self.rx_bytes.load(Relaxed)),
            tx_packets: AtomicU64::new(self.tx_packets.load(Relaxed)),
            rx_packets: AtomicU64::new(self.rx_packets.load(Relaxed)),
        }
    }
}

impl Throughput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tx_bytes(&self) -> u64 {
        self.tx_bytes.load(Relaxed)
    }

    pub fn rx_bytes(&self) -> u64 {
        self.rx_bytes.load(Relaxed)
    }

    pub fn tx_packets(&self) -> u64 {
        self.tx_packets.load(Relaxed)
    }

    pub fn rx_packets(&self) -> u64 {
        self.rx_packets.load(Relaxed)
    }

    pub fn record_tx_bytes(&self, bytes: u64) {
        self.tx_bytes.fetch_add(bytes, Relaxed);
        self.tx_packets.fetch_add(1, Relaxed);
    }

    pub fn record_rx_bytes(&self, bytes: u64) {
        self.rx_bytes.fetch_add(bytes, Relaxed);
        self.rx_packets.fetch_add(1, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_latency_tracks_ewma_jitter() {
        let wl = WindowLatency::new(15);
        wl.record_latency(20_000);
        assert_eq!(wl.get_jitter_us(), 0);
        wl.record_latency(20_000);
        assert_eq!(wl.get_jitter_us(), 0);
        wl.record_latency(60_000);
        assert!(wl.get_jitter_us() >= 10_000);
        wl.record_latency(20_000);
        assert!(wl.get_jitter_us() >= 15_000);
    }
}
