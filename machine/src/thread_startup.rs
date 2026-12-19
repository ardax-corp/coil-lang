//! Whether the runtime starts worker threads and how many: decided in Coil
//! (`thread/startup.coil`, compiled into the bootstrap object by
//! `machine/build.rs`). This module only packs the host facts for it and
//! unpacks the answer; reading the facts, starting threads and catching
//! their panics stay in Rust ([`crate::thread`], [`crate::host_threads`]).

unsafe extern "C" {
    fn coil_bootstrap_thread_worker_plan(ctx: *const u64, facts: u64, env: u64) -> u64;
}

/// The facts the plan decides by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkerFacts {
    /// The target can start OS threads.
    pub target: bool,
    /// The embedding host's `coil_set_worker_threads`, when it called it.
    pub host: Option<u32>,
    /// `COIL_MAX_WORKER_THREADS`, when it parsed as a count.
    pub env: Option<i64>,
    /// The machine's available parallelism, when it could be read.
    pub parallelism: Option<u16>,
}

/// The plan: the pool size, and whether its workers start at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkerPlan {
    pub count: usize,
    pub start: bool,
}

pub(crate) fn plan(f: WorkerFacts) -> WorkerPlan {
    let facts = u64::from(f.target)
        | u64::from(f.host.is_some()) << 1
        | u64::from(f.env.is_some()) << 2
        | u64::from(f.parallelism.is_some()) << 3
        | u64::from(f.host.unwrap_or(0)) << 8
        | u64::from(f.parallelism.unwrap_or(0)) << 40;
    let env = f.env.unwrap_or(0) as u64;
    // SAFETY: a pure scalar hook of the bootstrap object; it reads no context.
    let raw = unsafe { coil_bootstrap_thread_worker_plan(std::ptr::null(), facts, env) };
    WorkerPlan { count: (raw & 0xffff_ffff) as usize, start: raw >> 32 & 1 == 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(host: Option<u32>, env: Option<i64>, parallelism: Option<u16>) -> WorkerFacts {
        WorkerFacts { target: true, host, env, parallelism }
    }

    /// The rules the Rust code had: the host's count (0 = none, at least 1
    /// in the pool), else the variable clamped to 1..=512, else the
    /// machine's parallelism at least 2 (8 unknown), at most 512.
    fn rust_rules(f: WorkerFacts) -> WorkerPlan {
        let count = match (f.host, f.env) {
            (Some(n), _) => (n as usize).clamp(1, 512),
            (None, Some(n)) => n.clamp(1, 512) as usize,
            (None, None) => f.parallelism.map(|p| usize::from(p).max(2)).unwrap_or(8).min(512),
        };
        WorkerPlan { count, start: f.target && f.host != Some(0) }
    }

    #[test]
    fn the_coil_plan_matches_the_rust_rules() {
        let hosts = [None, Some(0), Some(1), Some(3), Some(512), Some(513), Some(u32::MAX)];
        let envs = [None, Some(i64::MIN), Some(-1), Some(0), Some(1), Some(7), Some(512), Some(513), Some(i64::MAX)];
        let machines = [None, Some(0), Some(1), Some(2), Some(4), Some(512), Some(513), Some(u16::MAX)];
        for target in [false, true] {
            for host in hosts {
                for env in envs {
                    for parallelism in machines {
                        let f = WorkerFacts { target, host, env, parallelism };
                        assert_eq!(plan(f), rust_rules(f), "{f:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn named_cases() {
        assert_eq!(plan(facts(None, None, Some(4))), WorkerPlan { count: 4, start: true });
        assert_eq!(plan(facts(None, Some(0), Some(4))), WorkerPlan { count: 1, start: true });
        assert_eq!(plan(facts(Some(3), Some(5), Some(4))), WorkerPlan { count: 3, start: true });
        assert_eq!(plan(facts(Some(0), Some(5), Some(4))), WorkerPlan { count: 1, start: false });
        assert_eq!(plan(facts(None, None, None)), WorkerPlan { count: 8, start: true });
        assert_eq!(plan(WorkerFacts { target: false, ..facts(None, None, Some(4)) }), WorkerPlan { count: 4, start: false });
    }

    /// `start` is the wait table's `POOL` ([`crate::thread_policy`]) for
    /// the same facts, so a pool that starts is one the waits count on.
    #[test]
    fn start_agrees_with_the_wait_policy() {
        for target in [false, true] {
            for host in [None, Some(0), Some(2)] {
                let started = plan(WorkerFacts { target, host, env: None, parallelism: Some(4) }).start;
                assert_eq!(started, crate::thread_policy::pool(target, host != Some(0)));
            }
        }
    }
}
