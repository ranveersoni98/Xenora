// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-local platform services for original guest fixtures.

use super::{ERROR_INVALID_PARAMETER, ERROR_NOACCESS, ERROR_NOT_ENOUGH_MEMORY, ServicesState};
use std::collections::{BTreeMap, VecDeque};

const FIXTURE_APP_ID: u64 = 0x5845_4e4f_5241_0001;
const ERROR_NOT_FOUND: u32 = 1168;
const ERROR_INVALID_STATE: u32 = 5023;
const MAX_SETTINGS: usize = 32;
const MAX_SAVE_SLOTS: usize = 32;
const MAX_SAVE_BYTES: usize = 4096;
const SAVE_QUOTA: usize = 16 * 1024;
const ERROR_DISK_FULL: u32 = 112;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const CAP_LOCAL_SETTINGS: u64 = 1 << 0;
const CAP_LOCAL_SAVES: u64 = 1 << 1;
const CAP_LOCAL_PROFILES: u64 = 1 << 2;
const CAP_PROFILE_NOTIFICATIONS: u64 = 1 << 3;
const MAX_PROFILES: u64 = 8;
const MAX_NOTIFICATIONS: usize = 16;

#[derive(Default)]
pub(super) struct PlatformFixture {
    active: bool,
    settings: BTreeMap<u32, u64>,
    saves: BTreeMap<u32, Vec<u8>>,
    profile_count: u64,
    selected_profile: u64,
    profile_changes: VecDeque<(u64, u64)>,
}

impl PlatformFixture {
    fn used_save_bytes(&self) -> usize {
        self.saves.values().map(Vec::len).sum()
    }
}

type FixtureResult = Result<u64, crate::cpu::ExitReason>;

fn platform_state(state: &ServicesState) -> std::sync::MutexGuard<'_, PlatformFixture> {
    state.platform_fixture.lock().expect("fixture platform")
}

/// OpenFixturePlatform / CloseFixturePlatform: flip the lifecycle flag,
/// rejecting a redundant transition as invalid state.
pub(super) fn set_fixture_platform_active(
    state: &ServicesState,
    teb: u64,
    active: bool,
) -> FixtureResult {
    let mut platform = platform_state(state);
    if platform.active == active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    platform.active = active;
    Ok(1)
}

/// GetFixtureApplicationId: the fixture application identifier while open.
pub(super) fn get_fixture_application_id(state: &ServicesState, teb: u64) -> FixtureResult {
    let platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    Ok(FIXTURE_APP_ID)
}

/// SetFixtureSetting: store one setting value within the bounded table.
pub(super) fn set_fixture_setting(
    state: &ServicesState,
    teb: u64,
    key: u64,
    value: u64,
) -> FixtureResult {
    let mut platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    let key = key as u32;
    if key == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    if platform.settings.len() >= MAX_SETTINGS && !platform.settings.contains_key(&key) {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    }
    platform.settings.insert(key, value);
    Ok(1)
}

/// GetFixtureSetting: read one setting value through the out pointer.
pub(super) fn get_fixture_setting(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    key: u64,
    output: u64,
) -> FixtureResult {
    let platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    let key = key as u32;
    if key == 0 {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let Some(&value) = platform.settings.get(&key) else {
        return state.fail(teb, ERROR_NOT_FOUND, 0);
    };
    if output == 0 || memory.write_u64(output, value).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    Ok(1)
}

/// GetFixturePlatformCapabilities: the local settings, saves, profiles and
/// notification bits while open.
pub(super) fn get_fixture_platform_capabilities(state: &ServicesState, teb: u64) -> FixtureResult {
    let platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    Ok(CAP_LOCAL_SETTINGS | CAP_LOCAL_SAVES | CAP_LOCAL_PROFILES | CAP_PROFILE_NOTIFICATIONS)
}

/// GetFixtureSaveQuota: the byte quota and the bytes in use, written as one
//  record or left untouched.
pub(super) fn get_fixture_save_quota(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    output: u64,
) -> FixtureResult {
    let platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    let mut record = [0; 16];
    record[..8].copy_from_slice(&(SAVE_QUOTA as u64).to_le_bytes());
    record[8..].copy_from_slice(&(platform.used_save_bytes() as u64).to_le_bytes());
    if output == 0 || memory.write_bytes(output, &record).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    Ok(1)
}

/// WriteFixtureSave: store one slot payload within the slot and byte quotas.
pub(super) fn write_fixture_save(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    slot: u64,
    source: u64,
    size: u64,
) -> FixtureResult {
    let mut platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    let slot = slot as u32;
    if slot == 0 || !(1..=MAX_SAVE_BYTES as u64).contains(&size) {
        return state.fail(teb, ERROR_INVALID_PARAMETER, 0);
    }
    let previous = platform.saves.get(&slot);
    let used = platform.used_save_bytes();
    let size = size as usize;
    if (previous.is_none() && platform.saves.len() == MAX_SAVE_SLOTS)
        || used - previous.map_or(0, Vec::len) + size > SAVE_QUOTA
    {
        return state.fail(teb, ERROR_DISK_FULL, 0);
    }
    let mut contents = vec![0; size];
    if source == 0 || memory.read_bytes(source, &mut contents).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    platform.saves.insert(slot, contents);
    Ok(1)
}

/// GetFixtureSaveSize: the payload byte count without reading into guest
/// memory or changing the save.
pub(super) fn get_fixture_save_size(state: &ServicesState, teb: u64, slot: u64) -> FixtureResult {
    let platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    let Some(contents) = platform.saves.get(&(slot as u32)) else {
        return state.fail(teb, ERROR_NOT_FOUND, 0);
    };
    Ok(contents.len() as u64)
}

/// ReadFixtureSave: copy the slot payload into the caller's buffer.
pub(super) fn read_fixture_save(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    slot: u64,
    output: u64,
    capacity: u64,
) -> FixtureResult {
    let platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    let Some(contents) = platform.saves.get(&(slot as u32)) else {
        return state.fail(teb, ERROR_NOT_FOUND, 0);
    };
    if capacity < contents.len() as u64 {
        return state.fail(teb, ERROR_INSUFFICIENT_BUFFER, 0);
    }
    if output == 0 || memory.write_bytes(output, contents).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    Ok(contents.len() as u64)
}

/// DeleteFixtureSave: drop the slot, not-found when it carries nothing.
pub(super) fn delete_fixture_save(state: &ServicesState, teb: u64, slot: u64) -> FixtureResult {
    let mut platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    if platform.saves.remove(&(slot as u32)).is_none() {
        return state.fail(teb, ERROR_NOT_FOUND, 0);
    }
    Ok(1)
}

/// CreateFixtureProfile: mint the next profile identifier within the bound.
pub(super) fn create_fixture_profile(state: &ServicesState, teb: u64) -> FixtureResult {
    let mut platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    if platform.profile_count == MAX_PROFILES {
        return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
    }
    platform.profile_count += 1;
    Ok(platform.profile_count)
}

/// SelectFixtureProfile: select an existing profile, queueing the change
/// notification when the selection moves.
pub(super) fn select_fixture_profile(state: &ServicesState, teb: u64, next: u64) -> FixtureResult {
    let mut platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    if next > platform.profile_count {
        return state.fail(teb, ERROR_NOT_FOUND, 0);
    }
    let previous = platform.selected_profile;
    if previous != next {
        if platform.profile_changes.len() == MAX_NOTIFICATIONS {
            return state.fail(teb, ERROR_NOT_ENOUGH_MEMORY, 0);
        }
        platform.profile_changes.push_back((previous, next));
        platform.selected_profile = next;
    }
    Ok(1)
}

/// GetSelectedFixtureProfile: the current selection while open.
pub(super) fn get_selected_fixture_profile(state: &ServicesState, teb: u64) -> FixtureResult {
    let platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    Ok(platform.selected_profile)
}

/// PollFixtureProfileChange: deliver the oldest queued change record,
/// consuming it, or zero when the queue is empty.
pub(super) fn poll_fixture_profile_change(
    state: &ServicesState,
    memory: &mut crate::memory::GuestMemory,
    teb: u64,
    output: u64,
) -> FixtureResult {
    let mut platform = platform_state(state);
    if !platform.active {
        return state.fail(teb, ERROR_INVALID_STATE, 0);
    }
    let Some(&(previous, next)) = platform.profile_changes.front() else {
        return Ok(0);
    };
    let mut record = [0; 16];
    record[..8].copy_from_slice(&previous.to_le_bytes());
    record[8..].copy_from_slice(&next.to_le_bytes());
    if output == 0 || memory.write_bytes(output, &record).is_err() {
        return state.fail(teb, ERROR_NOACCESS, 0);
    }
    platform.profile_changes.pop_front();
    Ok(1)
}
