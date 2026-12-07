#![forbid(unsafe_code)]

pub struct System;

impl System {
    pub fn os_version() -> Option<String> {
        #[cfg(not(target_os = "ios"))]
        {
            sysinfo_upstream::System::os_version().ok()
        }
        #[cfg(target_os = "ios")]
        {
            None
        }
    }

    pub fn kernel_version() -> Option<String> {
        #[cfg(not(target_os = "ios"))]
        {
            sysinfo_upstream::System::kernel_version().ok()
        }
        #[cfg(target_os = "ios")]
        {
            None
        }
    }
}
