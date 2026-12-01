//! Process memory footprint, for benchmarks.

/// Physical memory attributed to this process (macOS `phys_footprint`, which matches Activity
/// Monitor's "Memory"), or `None` where unsupported.
#[cfg(target_os = "macos")]
pub fn process_memory_footprint_bytes() -> Option<u64> {
    #[repr(C)]
    struct TaskVmInfo {
        virtual_size: u64,
        region_count: i32,
        page_size: i32,
        resident_size: u64,
        resident_size_peak: u64,
        device: u64,
        device_peak: u64,
        internal: u64,
        internal_peak: u64,
        external: u64,
        external_peak: u64,
        reusable: u64,
        reusable_peak: u64,
        purgeable_volatile_pmap: u64,
        purgeable_volatile_resident: u64,
        purgeable_volatile_virtual: u64,
        compressed: u64,
        compressed_peak: u64,
        compressed_lifetime: u64,
        phys_footprint: u64,
        min_address: u64,
        max_address: u64,
        _pad: [u64; 16],
    }
    extern "C" {
        static mach_task_self_: u32;
        fn task_info(
            target_task: u32,
            flavor: i32,
            task_info_out: *mut i32,
            task_info_out_cnt: *mut u32,
        ) -> i32;
    }
    const TASK_VM_INFO: i32 = 22;
    // SAFETY: `TaskVmInfo` is plain old data; all-zero is a valid value.
    let mut info: TaskVmInfo = unsafe { std::mem::zeroed() };
    let mut count = (std::mem::size_of::<TaskVmInfo>() / std::mem::size_of::<i32>()) as u32;
    // SAFETY: `info` is writable for `count` 32-bit words; the kernel writes at most that many.
    let kr = unsafe {
        task_info(
            mach_task_self_,
            TASK_VM_INFO,
            (&mut info as *mut TaskVmInfo).cast::<i32>(),
            &mut count,
        )
    };
    (kr == 0).then_some(info.phys_footprint)
}

#[cfg(not(target_os = "macos"))]
pub fn process_memory_footprint_bytes() -> Option<u64> {
    None
}
