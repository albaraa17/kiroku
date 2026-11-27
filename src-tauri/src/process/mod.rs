#[cfg(windows)]
pub mod window_list;

#[cfg(not(windows))]
#[path = "window_list_mock.rs"]
pub mod window_list;