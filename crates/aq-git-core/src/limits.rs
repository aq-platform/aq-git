use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
/// A bounded number of concurrent holders. A limit of 0 means no limit. The limit
/// can change while permits are held; a lower one admits again once enough are returned.
pub struct Budget {
    limit: AtomicUsize,
    active: AtomicUsize,
}
pub struct Permit {
    budget: Arc<Budget>,
}
impl Budget {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: AtomicUsize::new(limit),
            active: AtomicUsize::new(0),
        })
    }
    pub fn acquire(self: &Arc<Self>) -> Result<Permit> {
        let mut active = self.active.load(Ordering::Acquire);
        loop {
            let limit = self.limit();
            if limit != 0 && active >= limit {
                return Err(Error::new(
                    "overloaded",
                    "heavy operation execution budget exhausted",
                ));
            }
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(Permit {
                        budget: self.clone(),
                    });
                }
                Err(current) => active = current,
            }
        }
    }
    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
    pub fn limit(&self) -> usize {
        self.limit.load(Ordering::Acquire)
    }
    fn set_limit(&self, limit: usize) {
        self.limit.store(limit, Ordering::Release);
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.budget.active.fetch_sub(1, Ordering::Release);
    }
}

/// Admission limits, handed over by aq-server with `service.limits` and kept in
/// memory only. 0 means no limit; an omitted field has its default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdmissionLimits {
    /// Callers queued for a Git child.
    pub max_child_waiters: usize,
    /// Socket connections served at once.
    pub max_connections: usize,
    /// Socket requests admitted at once, of any kind.
    pub max_admitted_requests: usize,
    /// Admitted read requests.
    pub max_read_requests: usize,
    /// Admitted `repo.sync` and ref-retention requests.
    pub max_sync_requests: usize,
    /// Admitted other mutations.
    pub max_mutation_requests: usize,
    /// Heavy Git work (fetches, pushes received, gc, hydration) running at once.
    pub max_heavy_operations: usize,
}
impl Default for AdmissionLimits {
    fn default() -> Self {
        Self {
            max_child_waiters: 64,
            max_connections: 64,
            max_admitted_requests: 64,
            max_read_requests: 32,
            max_sync_requests: 32,
            max_mutation_requests: 4,
            max_heavy_operations: 4,
        }
    }
}

/// The budgets the admission limits bound.
pub struct Admission {
    pub connections: Arc<Budget>,
    pub requests: Arc<Budget>,
    pub reads: Arc<Budget>,
    pub syncs: Arc<Budget>,
    pub mutations: Arc<Budget>,
    pub heavy: Arc<Budget>,
    child_waiters: AtomicUsize,
}
impl Default for Admission {
    fn default() -> Self {
        let limits = AdmissionLimits::default();
        Self {
            connections: Budget::new(limits.max_connections),
            requests: Budget::new(limits.max_admitted_requests),
            reads: Budget::new(limits.max_read_requests),
            syncs: Budget::new(limits.max_sync_requests),
            mutations: Budget::new(limits.max_mutation_requests),
            heavy: Budget::new(limits.max_heavy_operations),
            child_waiters: AtomicUsize::new(limits.max_child_waiters),
        }
    }
}
impl Admission {
    pub fn set_limits(&self, limits: AdmissionLimits) {
        self.connections.set_limit(limits.max_connections);
        self.requests.set_limit(limits.max_admitted_requests);
        self.reads.set_limit(limits.max_read_requests);
        self.syncs.set_limit(limits.max_sync_requests);
        self.mutations.set_limit(limits.max_mutation_requests);
        self.heavy.set_limit(limits.max_heavy_operations);
        self.child_waiters
            .store(limits.max_child_waiters, Ordering::Release);
    }
    pub fn limits(&self) -> AdmissionLimits {
        AdmissionLimits {
            max_child_waiters: self.child_waiters.load(Ordering::Acquire),
            max_connections: self.connections.limit(),
            max_admitted_requests: self.requests.limit(),
            max_read_requests: self.reads.limit(),
            max_sync_requests: self.syncs.limit(),
            max_mutation_requests: self.mutations.limit(),
            max_heavy_operations: self.heavy.limit(),
        }
    }
}
