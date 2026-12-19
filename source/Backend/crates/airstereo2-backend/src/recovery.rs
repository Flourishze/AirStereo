use crate::commands::{parse_command, BackendCommand};
use crate::events::EventEmitter;
use airplay_core::FrontendEndpointSelection;
use std::collections::VecDeque;
use std::future::Future;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, Lines};

const NETWORK_DELAYS: [u64; 5] = [1, 2, 4, 8, 15];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Network,
    Takeover(u32),
}

pub struct RecoverySession {
    pub endpoints: Vec<FrontendEndpointSelection>,
    pub cause: Cause,
    pub attempts: usize,
    next: Instant,
}

impl RecoverySession {
    pub fn new(endpoints: Vec<FrontendEndpointSelection>, cause: Cause) -> Self {
        Self {
            endpoints,
            cause,
            attempts: 0,
            next: Instant::now() + Duration::from_secs(NETWORK_DELAYS[0]),
        }
    }

    pub fn due(&self, now: Instant) -> bool {
        now >= self.next && self.attempts < NETWORK_DELAYS.len()
    }

    pub fn retry(&mut self, started: Instant, finished: Instant) -> bool {
        let Some(&delay) = NETWORK_DELAYS.get(self.attempts) else { return false };
        self.next = match self.cause {
            Cause::Network => finished + Duration::from_secs(delay),
            Cause::Takeover(_) => started + Duration::from_secs(3),
        };
        true
    }

    pub fn status(&self, emitter: &EventEmitter, kind: &str, reason: Option<&str>) {
        for ep in &self.endpoints {
            emitter.status(kind, &ep.ip, reason);
        }
    }

    pub fn cancelled_by(&self, command: &BackendCommand) -> bool {
        use BackendCommand::*;
        match command {
            Quit | RemoveAll | CancelRecovery | AutoReceiverRecovery(false)
            | Add(_) | AddHinted(_) | AddGroup(_) | AddGroupHinted(_) => true,
            Remove(ip) => self.endpoints.iter().any(|ep| ep.ip == *ip),
            RemoveHinted(sel) => self.endpoints.iter().any(|ep| ep.ip == sel.ip),
            _ => false,
        }
    }
}

// During a network outage a single setup can block for several RTSP timeouts.
// Keep reading the control pipe and replay commands in order on the main loop.
pub async fn network_attempt(
    session: &RecoverySession,
    lines: &mut Lines<impl AsyncBufRead + Unpin>,
    queued: &mut VecDeque<String>,
    connect: impl Future<Output = ()>,
) -> bool {
    let attempt = tokio::time::timeout(Duration::from_secs(15), connect);
    tokio::pin!(attempt);
    loop {
        tokio::select! {
            biased;
            line = lines.next_line() => {
                let Ok(Some(line)) = line else {
                    queued.push_back("QUIT".into());
                    return false;
                };
                let command = parse_command(&line);
                if matches!(command, BackendCommand::NowPlaying) { continue; }
                queued.push_back(line);
                if session.cancelled_by(&command) { return false; }
            }
            result = &mut attempt => {
                if result.is_err() { tracing::warn!("Network recovery setup timed out"); }
                return true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn pair() -> RecoverySession {
        let endpoints = ["127.0.0.1", "127.0.0.2"].map(|ip| FrontendEndpointSelection {
            ip: ip.into(), instance_name: String::new(), is_raop: false,
        });
        RecoverySession::new(endpoints.to_vec(), Cause::Network)
    }

    #[test]
    fn network_backoff_stops_after_five_attempts() {
        let mut s = pair();
        let mut now = s.next - Duration::from_secs(1);
        for delay in [1, 2, 4, 8, 15] {
            now += Duration::from_secs(delay);
            assert!(!s.due(now - Duration::from_millis(1)));
            assert!(s.due(now));
            s.attempts += 1;
            let start = now;
            now += Duration::from_secs(7);
            assert_eq!(s.retry(start, now), s.attempts < 5);
        }
        assert!(!s.due(now + Duration::from_secs(300)));
    }

    #[tokio::test]
    async fn stop_interrupts_setup_and_preserves_command_order() {
        for stop in ["REMOVE_ALL", "REMOVE 127.0.0.2", "CANCEL_RECOVERY", "AUTO_RECEIVER_RECOVERY false", "ADD 127.0.0.3", "QUIT"] {
            let input = format!("LATENCY 200\n{stop}\n");
            let mut lines = BufReader::new(input.as_bytes()).lines();
            let mut queued = VecDeque::new();
            assert!(!network_attempt(&pair(), &mut lines, &mut queued, std::future::pending()).await);
            assert_eq!(queued, ["LATENCY 200", stop]);
        }
        assert!(!pair().cancelled_by(&parse_command("REMOVE 127.0.0.3")));
    }
}
