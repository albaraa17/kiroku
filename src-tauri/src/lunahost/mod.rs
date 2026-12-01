pub mod ffi;
pub mod host_manager;

#[cfg(windows)]
pub mod injector;

#[cfg(not(windows))]
#[path = "injector_mock.rs"]
pub mod injector;