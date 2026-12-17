//! Thread-group adapters for the common CPU event domain.
use crate::time::{cpu_clock::CpuClockKind, cpu_events::CpuEventDomain};
use alloc::sync::Arc;

impl super::ProcessSignalState {
    pub(crate) fn cpu_event_domain(&self) -> Arc<CpuEventDomain> {
        self.body.cpu_events.clone()
    }
    pub(crate) fn account_cpu_time<const N: usize>(
        &self,
        thread: &CpuEventDomain,
        kinds: [CpuClockKind; N],
        delta: u64,
    ) {
        thread.account_pair(&self.body.cpu_events, kinds, delta);
    }
    pub(crate) fn cpu_runtime(&self) -> u64 {
        self.body.cpu_events.sample(CpuClockKind::Sched)
    }
}
