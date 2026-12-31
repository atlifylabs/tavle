use std::cmp::Ordering;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Hybrid Logical Clock timestamp ensuring causal monotonicity without relying solely on wall clocks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct HlcTimestamp {
    pub wall_ms: u64,
    pub logical: u32,
    pub node: String,
}

impl Ord for HlcTimestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.wall_ms
            .cmp(&other.wall_ms)
            .then_with(|| self.logical.cmp(&other.logical))
            .then_with(|| self.node.cmp(&other.node))
    }
}

impl PartialOrd for HlcTimestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug)]
pub struct HlcClock {
    node: String,
    state: Mutex<(u64, u32)>,
}

impl HlcClock {
    pub fn new(node: String) -> Self {
        Self {
            node,
            state: Mutex::new((0, 0)),
        }
    }

    pub fn now_ms() -> u64 {
        chrono::Utc::now().timestamp_millis().max(0) as u64
    }

    pub fn tick(&self) -> HlcTimestamp {
        self.tick_at(Self::now_ms())
    }

    pub fn tick_at(&self, physical_ms: u64) -> HlcTimestamp {
        let mut guard = self.state.lock().unwrap();
        let (last_wall, last_logical) = *guard;
        let next = if physical_ms > last_wall {
            (physical_ms, 0)
        } else {
            (last_wall, last_logical.saturating_add(1))
        };
        *guard = next;
        HlcTimestamp {
            wall_ms: next.0,
            logical: next.1,
            node: self.node.clone(),
        }
    }

    pub fn observe(&self, remote: &HlcTimestamp) -> HlcTimestamp {
        self.observe_at(remote, Self::now_ms())
    }

    pub fn observe_at(&self, remote: &HlcTimestamp, physical_ms: u64) -> HlcTimestamp {
        let mut guard = self.state.lock().unwrap();
        let (last_wall, last_logical) = *guard;
        let max_wall = physical_ms.max(last_wall).max(remote.wall_ms);
        let next_logical = if max_wall == last_wall && max_wall == remote.wall_ms {
            last_logical.max(remote.logical).saturating_add(1)
        } else if max_wall == last_wall {
            last_logical.saturating_add(1)
        } else if max_wall == remote.wall_ms {
            remote.logical.saturating_add(1)
        } else {
            0
        };
        *guard = (max_wall, next_logical);
        HlcTimestamp {
            wall_ms: max_wall,
            logical: next_logical,
            node: self.node.clone(),
        }
    }
}
