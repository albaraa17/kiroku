//! Non-Windows mock of `window_list`.
//!
//! Provides the same public surface as the Win32 implementation so the rest of
//! the backend (and the Svelte UI) compiles and runs on Linux for testing the
//! WebSocket server, Knife ingest, cleaning pipeline, scorer and backlog
//! detector. Real process enumeration / icon capture is Windows-only.
//!
//! A single fake `knife.exe` entry is reported so the Knife-ingest path (which
//! does not require the LunaHook DLL) can be exercised end-to-end.

use serde::{Deserialize, Serialize};

/// PID of the synthetic Knife process reported on non-Windows hosts.
pub const MOCK_KNIFE_PID: u32 = 4242;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessEntry {
    pub pid: u32,
    pub name: String,
    pub title: String,
    pub exe_path: String,
    pub is_64bit: bool,
    pub is_saved: bool,
    pub is_knife: bool,
    pub icon_data_url: Option<String>,
}

pub fn query_process_info(pid: u32) -> Option<(String, bool)> {
    if pid == MOCK_KNIFE_PID {
        Some((r"C:\mock\knife.exe".to_string(), true))
    } else {
        None
    }
}

pub fn get_icon_cached(_exe_path: &str) -> Option<String> {
    None
}

pub fn list_windowed_processes(_saved_exes: &[String]) -> Vec<ProcessEntry> {
    vec![ProcessEntry {
        pid: MOCK_KNIFE_PID,
        name: "knife.exe".to_string(),
        title: "Knife (mock)".to_string(),
        exe_path: r"C:\mock\knife.exe".to_string(),
        is_64bit: true,
        is_saved: false,
        is_knife: true,
        icon_data_url: None,
    }]
}

pub fn list_windowed_processes_fast(saved_exes: &[String]) -> Vec<ProcessEntry> {
    list_windowed_processes(saved_exes)
}

pub fn get_window_title_for_pid(target_pid: u32) -> Option<String> {
    if target_pid == MOCK_KNIFE_PID {
        Some("Knife (mock)".to_string())
    } else {
        None
    }
}

pub fn write_luna_game_bridge_json(_pid: u32, _exe: &str, _title: &str) {}

pub fn is_skip_key_held_for_pid(_target_pid: u32) -> bool {
    false
}