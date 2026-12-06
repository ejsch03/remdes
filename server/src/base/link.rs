use crate::*;
use common::udp::Udp;
use std::sync::mpsc;

/// How much the simulated link's buffer holds, in time to send it: about what a home
/// router queues. Datagrams that don't fit are dropped.
const BUFFER: Duration = Duration::from_millis(250);

/// How long each capacity of the schedule lasts.
const STEP: Duration = Duration::from_secs(10);

/// A simulated bottleneck, to test congestion control without a slow network: datagrams
/// queue up and leave at the link's capacity, from a thread of its own. The capacity
/// follows a schedule, each step lasting [`STEP`], and the last one stays.
pub struct SimulatedLink {
    /// Capacities in bits per second.
    schedule: Vec<f64>,
    start: Instant,
    /// When the link is done sending everything queued.
    free_at: Instant,
    queue: mpsc::Sender<(Instant, Vec<u8>, SocketAddr)>,
}

impl SimulatedLink {
    pub fn new(schedule_mbps: &[f32], udp: Arc<Udp>) -> Self {
        let (queue, datagrams) = mpsc::channel::<(Instant, Vec<u8>, SocketAddr)>();
        // Ends once the link is dropped and everything queued is sent.
        thread::spawn(move || {
            for (at, datagram, addr) in datagrams {
                thread::sleep(at.saturating_duration_since(Instant::now()));
                let _ = udp.send_to(&datagram, addr);
            }
        });
        let now = Instant::now();
        Self {
            schedule: schedule_mbps
                .iter()
                .map(|&mbps| f64::from(mbps) * 1e6)
                .collect(),
            start: now,
            free_at: now,
            queue,
        }
    }

    /// Queues `datagram` for `addr`, or drops it if the buffer is full.
    pub fn send(&mut self, datagram: &[u8], addr: SocketAddr) {
        let now = Instant::now();
        let step = (now - self.start).as_secs() / STEP.as_secs();
        let capacity = self.schedule[(step as usize).min(self.schedule.len() - 1)];
        let start = self.free_at.max(now);
        if start - now > BUFFER {
            return;
        }
        self.free_at = start + Duration::from_secs_f64(datagram.len() as f64 * 8.0 / capacity);
        let _ = self.queue.send((self.free_at, datagram.to_vec(), addr));
    }
}
