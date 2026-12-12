// MIT OR Apache-2.0
// A time constraint for the live network worker only. CoreAudio manages
// its own callback. Never change the GUI, logging or capture threads.
use mach2::mach_init::mach_thread_self;
use mach2::mach_port::mach_port_deallocate;
use mach2::mach_time::{mach_timebase_info, mach_timebase_info_data_t};
use mach2::thread_policy::{
    thread_policy_set, thread_time_constraint_policy, THREAD_STANDARD_POLICY,
    THREAD_STANDARD_POLICY_COUNT, THREAD_TIME_CONSTRAINT_POLICY,
    THREAD_TIME_CONSTRAINT_POLICY_COUNT,
};
use mach2::traps::mach_task_self;

pub struct LivePolicy(u32);

impl LivePolicy {
    pub fn request() -> Option<Self> {
        let mut timebase = mach_timebase_info_data_t::default();
        // SAFETY: valid Mach timebase output. The policy is a C structure
        // with a count in integer units, as required by thread_policy_set.
        // The send right belongs to this guard until failure or drop.
        unsafe {
            if mach_timebase_info(&mut timebase) != 0 || timebase.numer == 0 || timebase.denom == 0
            {
                return None;
            }
            let ticks = |us: u64| {
                (us * 1000 * u64::from(timebase.denom) / u64::from(timebase.numer)) as u32
            };
            let mut policy = thread_time_constraint_policy {
                period: ticks(1000),
                computation: ticks(100),
                constraint: ticks(200),
                preemptible: 1,
            };
            let port = mach_thread_self();
            if port == 0 {
                return None;
            }
            let status = thread_policy_set(
                port,
                THREAD_TIME_CONSTRAINT_POLICY,
                std::ptr::addr_of_mut!(policy).cast(),
                THREAD_TIME_CONSTRAINT_POLICY_COUNT,
            );
            if status != 0 {
                mach_port_deallocate(mach_task_self(), port);
                return None;
            }
            Some(Self(port))
        }
    }
}

impl Drop for LivePolicy {
    fn drop(&mut self) {
        // SAFETY: the standard policy has zero fields. Release the
        // retained thread send right even if reverting the policy fails.
        unsafe {
            thread_policy_set(
                self.0,
                THREAD_STANDARD_POLICY,
                std::ptr::null_mut(),
                THREAD_STANDARD_POLICY_COUNT,
            );
            mach_port_deallocate(mach_task_self(), self.0);
        }
    }
}
