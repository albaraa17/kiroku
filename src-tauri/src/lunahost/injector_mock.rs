//! Non-Windows mock of `injector`.
//!
//! DLL injection is Windows-only. On other platforms these are no-ops so the
//! backend compiles and the non-injection logic can be tested.

use anyhow::Result;
use std::path::Path;

pub fn inject_lunahook_dll(_lunahook_dir: &Path, _pid: u32, _is_64bit: bool) -> Result<()> {
    Ok(())
}

pub fn inject_bginput_dll(_lunahook_dir: &Path, _pid: u32, _is_64bit: bool) -> Result<()> {
    Ok(())
}