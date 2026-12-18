//! The thread wait policy, written in Coil (`thread/wait_policy.coil`) and
//! folded into [`TABLE`] by `machine/build.rs`: whether the runtime has
//! worker threads, where a host wait (`join`, `recv`, the joins after
//! `main`) runs queued jobs, and what it does after. The effects (running a
//! job, sleeping, starting a thread) stay with their callers and
//! [`crate::host_threads`].

/// One row per input: `TARGET << 2 | HOST << 1 | HELPED`, each row
/// `[POOL, HELP, AFTER]`.
const TABLE: [[u8; 3]; 8] = {
    let raw = *include_bytes!(concat!(env!("OUT_DIR"), "/thread_wait_policy.bin"));
    let mut rows = [[0u8; 3]; 8];
    let mut i = 0;
    while i < 8 {
        rows[i] = [raw[i * 3], raw[i * 3 + 1], raw[i * 3 + 2]];
        i += 1;
    }
    rows
};

/// Where a waiting thread helps with queued jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Help {
    /// Run one queued job on this thread.
    RunHere,
    /// Hand queued jobs to spare threads ([`crate::reactor::Reactor::help_off_stack`]).
    OffStack,
}

/// What a wait does after helping, when its result is still out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum After {
    LookAgain,
    /// Wait a slice for another thread to finish the job.
    Sleep,
    /// Nothing can finish the job: the wait fails.
    GiveUp,
}

fn row(target: bool, host: bool, helped: bool) -> [u8; 3] {
    TABLE[(usize::from(target) << 2) | (usize::from(host) << 1) | usize::from(helped)]
}

/// Whether the runtime starts worker threads.
pub(crate) fn pool(target: bool, host: bool) -> bool {
    row(target, host, false)[0] == 1
}

pub(crate) fn help(target: bool, host: bool) -> Help {
    match row(target, host, false)[1] {
        1 => Help::RunHere,
        _ => Help::OffStack,
    }
}

pub(crate) fn after(target: bool, host: bool, helped: bool) -> After {
    match row(target, host, helped)[2] {
        0 => After::LookAgain,
        1 => After::Sleep,
        _ => After::GiveUp,
    }
}

/// [`help`] for this process.
pub(crate) fn help_now() -> Help {
    let (target, host) = crate::host_threads::thread_facts();
    help(target, host)
}

/// [`after`] for this process.
pub(crate) fn after_now(helped: bool) -> After {
    let (target, host) = crate::host_threads::thread_facts();
    after(target, host, helped)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Coil policy decides as the Rust rules it replaced did, for
    /// every input.
    #[test]
    fn the_coil_policy_matches_the_rust_rules() {
        for target in [false, true] {
            for host in [false, true] {
                let no_threads = !target || !host;
                assert_eq!(pool(target, host), !no_threads, "pool {target} {host}");
                let want_help = if no_threads { Help::RunHere } else { Help::OffStack };
                assert_eq!(help(target, host), want_help, "help {target} {host}");
                for helped in [false, true] {
                    let want = match (no_threads, helped) {
                        (false, _) => After::Sleep,
                        (true, true) => After::LookAgain,
                        (true, false) => After::GiveUp,
                    };
                    assert_eq!(after(target, host, helped), want, "after {target} {host} {helped}");
                }
            }
        }
    }
}
