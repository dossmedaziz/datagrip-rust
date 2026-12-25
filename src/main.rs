#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> eframe::Result {
    // Keep glibc from reserving a separate heap for every thread.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
    burrow::ui::launch()
}
