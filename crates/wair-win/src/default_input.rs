//! Follow the attached pair's Headset (A2DP or HD) on the app's audio feeding thread.

use windows::Win32::Media::Audio::{ERole, eCommunications, eConsole, eMultimedia};

use crate::audio;

const ROLES: [ERole; 3] = [eConsole, eMultimedia, eCommunications];
type Defaults = [Option<String>; ROLES.len()];
type Readings = [std::io::Result<Option<String>>; ROLES.len()];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum RoleState {
    #[default]
    Unmanaged,
    /// Windows may leave the first fallback selected even after the mic comes back.
    Managed { endpoint: String, available: bool, fallback: Option<String> },
    /// Leave this role to the user until the next attachment or opt-in.
    UserSelected,
}

type States = [RoleState; ROLES.len()];

impl RoleState {
    fn managed(endpoint: &str) -> Self {
        Self::Managed { endpoint: endpoint.to_owned(), available: true, fallback: None }
    }

    /// A change away from a still-usable default takes precedence over our next write.
    fn manual_choice(
        &self,
        previous: Option<&str>,
        current: Option<&str>,
        mut active: impl FnMut(&str) -> std::io::Result<bool>,
    ) -> std::io::Result<bool> {
        let Some(now) = current else { return Ok(false) };
        let expected = match self {
            Self::Unmanaged => previous,
            Self::UserSelected => return Ok(true),
            Self::Managed { endpoint, .. } if now == endpoint => return Ok(false),
            Self::Managed { fallback: Some(id), .. } => Some(id.as_str()),
            Self::Managed { endpoint, available: true, .. } => Some(endpoint.as_str()),
            Self::Managed { .. } => None,
        };
        match expected {
            Some(id) if now != id => active(id),
            _ => Ok(false),
        }
    }
}

/// Capture all roles together. Windows can change more than one role in a single write.
fn defaults() -> Readings {
    ROLES.map(audio::default_input)
}

/// Detach consumes the guard. Retry once with a fresh snapshot in case another role
/// changed while Windows was settling.
fn restore_readings(mut read: impl FnMut(ERole) -> std::io::Result<Option<String>>) -> Readings {
    let current = ROLES.map(&mut read);
    let Some(error) = current.iter().find_map(|result| result.as_ref().err()) else { return current };
    log::warn!("default input: retrying restore snapshot after read error: {error}");
    std::thread::sleep(std::time::Duration::from_millis(25));
    ROLES.map(read)
}

/// One guard per attached pair. Dropping it on detach, mic disable or app exit restores
/// the inputs we took over, including the separate communications default.
pub struct DefaultInput {
    previous: Defaults,
    /// Per-role ownership: failed writes retry, while an explicit user choice is never reclaimed.
    states: States,
}

impl DefaultInput {
    /// Run before asking the service for the mic: USB arrival can itself change the defaults.
    pub fn capture() -> Self {
        let current = defaults();
        let previous = std::array::from_fn(|i| match &current[i] {
            Ok(id) => id.clone(),
            Err(e) => {
                log::warn!("default input: reading {:?} failed: {e}", ROLES[i]);
                None
            }
        });
        Self { previous, states: States::default() }
    }

    /// A Windows default-input notification arrived while its old endpoint may still be active.
    /// Once the user picks another endpoint, this guard leaves that role to the user.
    pub fn input_changed(&mut self, role: ERole, endpoint: Option<&str>) {
        input_changed(&mut self.states, role, endpoint);
    }

    pub fn endpoint_state_changed(&mut self, endpoint: &str, active: bool) {
        endpoint_state_changed(&mut self.states, endpoint, active);
    }

    /// Called at attach and on the mixer's endpoint notifications. A late or renamed USB
    /// endpoint can appear at any time. Never reselect the same one over a user's choice.
    pub fn follow(&mut self, address: u64) {
        let endpoint = match audio::virtual_mic_input(address) {
            Ok(Some(id)) => id,
            Ok(None) => return,
            Err(e) => {
                log::warn!("default input: virtual mic lookup failed: {e}");
                return;
            }
        };
        let current = defaults();
        switch(
            &mut self.previous,
            &mut self.states,
            &endpoint,
            &current,
            audio::input_active,
            audio::set_default_input,
        );
    }
}

fn input_changed(states: &mut States, role: ERole, endpoint: Option<&str>) {
    let Some(new) = endpoint else { return };
    let Some(i) = ROLES.iter().position(|candidate| *candidate == role) else { return };
    let RoleState::Managed { endpoint: old, available, fallback } = &mut states[i] else { return };
    if new == old {
        *available = true;
        *fallback = None;
        return;
    }
    // A subsequent change may be a replacement mic. Compare with the first fallback
    // once follow() knows the new mic ID, or on detach if that happens first.
    if fallback.is_some() { return; }
    if *available {
        log::info!("default input: keeping the user-selected {role:?} input");
        states[i] = RoleState::UserSelected;
    } else {
        *fallback = Some(new.to_owned());
    }
}

fn endpoint_state_changed(states: &mut States, endpoint: &str, active: bool) {
    for state in states {
        let RoleState::Managed { endpoint: target, available, fallback } = state else { continue };
        if target == endpoint {
            *available = active;
        } else if !active && fallback.as_deref() == Some(endpoint) {
            *fallback = None;
        }
    }
}

fn switch(
    previous: &mut Defaults,
    states: &mut States,
    endpoint: &str,
    current: &Readings,
    mut active: impl FnMut(&str) -> std::io::Result<bool>,
    mut set: impl FnMut(ERole, &str) -> std::io::Result<()>,
) {
    for (i, role) in ROLES.into_iter().enumerate() {
        if matches!(states[i], RoleState::UserSelected) { continue; }
        let reading = match &current[i] {
            Ok(id) => id.as_deref(),
            Err(e) => {
                log::warn!("default input: reading {role:?} failed; keeping its management: {e}");
                continue;
            }
        };
        // A default missing during USB arrival may have become readable since capture.
        if previous[i].is_none() {
            let Some(now) = reading else { continue };
            previous[i] = Some(now.to_owned());
        }
        if reading != Some(endpoint) {
            match states[i].manual_choice(previous[i].as_deref(), reading, &mut active) {
                Ok(true) => {
                    states[i] = RoleState::UserSelected;
                    continue;
                }
                Ok(false) => {}
                Err(e) => {
                    log::warn!("default input: checking {role:?} for a user change failed: {e}");
                    continue;
                }
            }
            if let Err(e) = set(role, endpoint) {
                log::warn!("default input: switching {role:?} failed: {e}");
                continue;
            }
            log::info!("default input: {role:?} -> {endpoint}");
        }
        states[i] = RoleState::managed(endpoint);
    }
}

/// Keep a manual selection while the headset is active. Once unplugged Windows may
/// already have picked a fallback, so restore the saved role if it is still available.
fn restore_ids<'a>(
    previous: &'a Defaults,
    states: &States,
    current: &Readings,
    active: impl Fn(&str) -> std::io::Result<bool>,
) -> [Option<&'a str>; ROLES.len()] {
    let available = |id: &str| active(id).inspect_err(|e| log::warn!("default input: checking {id} failed: {e}"));
    std::array::from_fn(|i| {
        let saved = previous[i].as_deref()?;
        let RoleState::Managed { endpoint: target, .. } = &states[i] else { return None };
        let target = target.as_str();
        let now = match &current[i] {
            Ok(id) => id.as_deref(),
            Err(e) => {
                log::warn!("default input: reading {:?} failed; leaving it unchanged: {e}", ROLES[i]);
                return None;
            }
        };
        if saved == target || now == Some(saved) { return None; }
        if states[i].manual_choice(Some(saved), now, available).ok()? { return None; }
        if !available(saved).ok()? {
            log::info!("default input: previous {:?} input is unavailable", ROLES[i]);
            return None;
        }
        Some(saved)
    })
}

impl Drop for DefaultInput {
    fn drop(&mut self) {
        if self.states.iter().all(|state| !matches!(state, RoleState::Managed { .. })) { return; }
        let current = restore_readings(audio::default_input);
        let restore = restore_ids(&self.previous, &self.states, &current, audio::input_active);
        for (i, id) in restore.into_iter().enumerate() {
            let Some(id) = id else { continue };
            let role = ROLES[i];
            match audio::set_default_input(role, id) {
                Ok(()) => log::info!("default input: restored {role:?} -> {id}"),
                Err(e) => log::warn!("default input: restoring {role:?} failed: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(values: [&str; 3]) -> Defaults { values.map(|v| (!v.is_empty()).then(|| v.to_owned())) }
    fn reads(values: [&str; 3]) -> Readings { values.map(|v| Ok((!v.is_empty()).then(|| v.to_owned()))) }
    fn managed(values: [&str; 3]) -> States { values.map(RoleState::managed) }

    #[test]
    fn restores_every_role_still_on_the_virtual_mic() {
        let mut previous = ids(["a", "a", ""]);
        let mut states = States::default();
        // Windows switched the console role itself as the USB endpoint appeared.
        let mut writes = Vec::new();
        switch(&mut previous, &mut states, "mic", &reads(["mic", "a", "communications"]), |_| Ok(false), |role, _| {
            writes.push(role);
            Ok(())
        });
        assert_eq!(writes, [eMultimedia, eCommunications]);
        assert_eq!(restore_ids(&previous, &states, &reads(["mic"; 3]), |_| Ok(true)), [Some("a"), Some("a"), Some("communications")]);
    }

    #[test]
    fn keeps_a_default_the_user_changed_while_the_mic_was_active() {
        let mut previous = ids(["a", "b", "c"]);
        let mut states = managed(["mic"; 3]);
        let current = reads(["mic", "usb", "mic"]);
        switch(&mut previous, &mut states, "mic", &current, |_| Ok(true), |_, _| panic!("reselected the mic"));
        assert_eq!(states, [RoleState::managed("mic"), RoleState::UserSelected, RoleState::managed("mic")]);
        assert_eq!(restore_ids(&previous, &states, &current, |_| Ok(true)), [Some("a"), None, Some("c")]);
    }

    #[test]
    fn restores_when_the_virtual_mic_is_already_gone() {
        let previous = ids(["a", "b", "c"]);
        let states = managed(["mic"; 3]);
        assert_eq!(restore_ids(&previous, &states, &reads(["x", "", "c"]), |id| Ok(id != "mic")), [Some("a"), Some("b"), None]);
    }

    #[test]
    fn skips_missing_already_selected_and_unplugged_inputs() {
        let previous = ids(["", "mic", "usb"]);
        let states = managed(["mic"; 3]);
        let current = reads(["mic"; 3]);
        assert_eq!(restore_ids(&previous, &states, &current, |id| Ok(id != "usb")), [None; 3]);
    }

    #[test]
    fn retries_only_failed_roles_and_keeps_the_originals_across_a_rename() {
        let mut previous = ids(["a", "a", "usb"]);
        let mut states = States::default();
        let current = reads(["mic", "mic", "usb"]);
        switch(&mut previous, &mut states, "mic", &current, |_| Ok(false), |role, _| {
            assert_eq!(role, eCommunications);
            Err(std::io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(restore_ids(&previous, &states, &reads(["x"; 3]), |id| Ok(id != "mic")), [Some("a"), Some("a"), None]);
        switch(&mut previous, &mut states, "mic", &reads(["mic", "mic", "usb"]), |_| Ok(false), |role, _| {
            assert_eq!(role, eCommunications);
            Ok(())
        });
        assert_eq!(states, managed(["mic"; 3]));
        switch(&mut previous, &mut states, "renamed", &reads(["mic"; 3]), |_| Ok(false), |_, _| Ok(()));
        assert_eq!(restore_ids(&previous, &states, &reads(["renamed"; 3]), |_| Ok(true)), [Some("a"), Some("a"), Some("usb")]);
    }

    #[test]
    fn keeps_a_user_choice_after_the_virtual_mic_disappears() {
        let mut previous = ids(["laptop"; 3]);
        let mut states = managed(["mic"; 3]);
        let usb = reads(["usb"; 3]);
        switch(&mut previous, &mut states, "mic", &usb, |_| Ok(true), |_, _| panic!("reselected the mic"));
        assert_eq!(states, [RoleState::UserSelected, RoleState::UserSelected, RoleState::UserSelected]);
        assert_eq!(restore_ids(&previous, &states, &reads(["laptop"; 3]), |id| Ok(id != "mic")), [None; 3]);
    }

    #[test]
    fn does_not_claim_a_renamed_virtual_mic_after_a_user_choice() {
        let mut previous = ids(["laptop"; 3]);
        let mut states = managed(["mic"; 3]);
        let usb = reads(["usb"; 3]);
        switch(&mut previous, &mut states, "mic", &usb, |_| Ok(true), |_, _| panic!("reselected the mic"));
        switch(&mut previous, &mut states, "renamed", &usb, |_| panic!("rechecked a user-selected role"), |_, _| {
            panic!("reselected the renamed mic")
        });
        assert_eq!(states, [RoleState::UserSelected, RoleState::UserSelected, RoleState::UserSelected]);
    }

    #[test]
    fn a_temporary_read_failure_does_not_release_a_managed_role() {
        let mut previous = ids(["laptop"; 3]);
        let mut states = managed(["buds"; 3]);
        let failed: Readings = [
            Err(std::io::Error::other("temporary read failure")),
            Ok(Some("buds".into())),
            Ok(Some("buds".into())),
        ];
        switch(&mut previous, &mut states, "buds", &failed, |_| panic!("unknown value checked"), |_, _| {
            panic!("unknown value rewritten")
        });
        assert_eq!(states, managed(["buds"; 3]));
        let current = reads(["buds"; 3]);
        switch(&mut previous, &mut states, "buds", &current, |_| panic!("known value checked"), |_, _| {
            panic!("already on the virtual mic")
        });
        assert_eq!(restore_ids(&previous, &states, &current, |_| Ok(true)), [Some("laptop"); 3]);
    }

    #[test]
    fn a_missing_default_device_does_not_release_a_managed_role() {
        let mut previous = ids(["laptop"; 3]);
        let mut states = managed(["buds"; 3]);
        let mut writes = Vec::new();
        switch(&mut previous, &mut states, "buds", &reads([""; 3]), |_| Ok(false), |role, _| {
            writes.push(role);
            Ok(())
        });
        assert_eq!(writes, ROLES);
        assert_eq!(states, managed(["buds"; 3]));
        assert_eq!(restore_ids(&previous, &states, &reads(["buds"; 3]), |_| Ok(true)), [Some("laptop"); 3]);
    }

    #[test]
    fn a_user_choice_made_immediately_before_removal_survives_disappearance() {
        let previous = ids(["laptop"; 3]);
        let mut states = managed(["buds"; 3]);
        for role in ROLES {
            input_changed(&mut states, role, Some("usb"));
        }
        endpoint_state_changed(&mut states, "buds", false);
        assert_eq!(states, [RoleState::UserSelected, RoleState::UserSelected, RoleState::UserSelected]);
        assert_eq!(restore_ids(&previous, &states, &reads(["usb"; 3]), |id| Ok(id != "buds")), [None; 3]);
    }

    #[test]
    fn a_fallback_after_removal_still_restores_the_saved_inputs() {
        let previous = ids(["laptop"; 3]);
        let mut states = managed(["buds"; 3]);
        endpoint_state_changed(&mut states, "buds", false);
        for role in ROLES {
            input_changed(&mut states, role, Some("other"));
        }
        assert!(states.iter().all(|state| matches!(
            state,
            RoleState::Managed { endpoint, available: false, .. } if endpoint == "buds"
        )));
        assert_eq!(restore_ids(&previous, &states, &reads(["other"; 3]), |id| Ok(id != "buds")), [Some("laptop"); 3]);
    }

    #[test]
    fn a_manual_choice_while_waiting_for_the_mic_wins_only_for_that_role() {
        let mut previous = ids(["laptop"; 3]);
        let mut states = States::default();
        input_changed(&mut states, eCommunications, Some("usb"));
        let mut writes = Vec::new();
        switch(&mut previous, &mut states, "buds", &reads(["buds", "laptop", "usb"]), |_| Ok(true), |role, _| {
            writes.push(role);
            Ok(())
        });
        assert_eq!(writes, [eMultimedia]);
        assert_eq!(restore_ids(&previous, &states, &reads(["buds", "buds", "usb"]), |_| Ok(true)), [Some("laptop"), Some("laptop"), None]);
    }

    #[test]
    fn a_manual_choice_after_windows_falls_back_survives_detach() {
        let previous = ids(["laptop"; 3]);
        let mut states = managed(["buds"; 3]);
        endpoint_state_changed(&mut states, "buds", false);
        for role in ROLES {
            input_changed(&mut states, role, Some("fallback"));
        }
        input_changed(&mut states, eCommunications, Some("usb"));
        let current = reads(["fallback", "fallback", "usb"]);
        assert_eq!(restore_ids(&previous, &states, &current, |id| Ok(id != "buds")), [Some("laptop"), Some("laptop"), None]);
    }

    #[test]
    fn losing_the_fallback_allows_windows_to_pick_another_one() {
        let previous = ids(["laptop"; 3]);
        let mut states = managed(["buds"; 3]);
        endpoint_state_changed(&mut states, "buds", false);
        input_changed(&mut states, eConsole, Some("dock"));
        endpoint_state_changed(&mut states, "dock", false);
        input_changed(&mut states, eConsole, Some("other"));
        endpoint_state_changed(&mut states, "dock", true);
        let current = reads(["other", "laptop", "laptop"]);
        assert_eq!(restore_ids(&previous, &states, &current, |id| Ok(id != "buds")), [Some("laptop"), None, None]);
    }

    #[test]
    fn reactivated_mic_respects_a_manual_choice_before_the_list_refreshes() {
        let mut previous = ids(["laptop"; 3]);
        let mut states = managed(["buds"; 3]);
        endpoint_state_changed(&mut states, "buds", false);
        for role in ROLES {
            input_changed(&mut states, role, Some("fallback"));
            input_changed(&mut states, role, Some("buds"));
        }
        input_changed(&mut states, eCommunications, Some("usb"));
        let current = reads(["buds", "buds", "usb"]);
        switch(&mut previous, &mut states, "buds", &current, |_| Ok(true), |_, _| panic!("overwrote USB"));
        assert_eq!(states[2], RoleState::UserSelected);
    }

    #[test]
    fn reactivation_without_a_default_notification_protects_a_new_choice() {
        let previous = ids(["laptop"; 3]);
        let mut states = managed(["buds"; 3]);
        endpoint_state_changed(&mut states, "buds", false);
        endpoint_state_changed(&mut states, "buds", true);
        input_changed(&mut states, eCommunications, Some("usb"));
        endpoint_state_changed(&mut states, "buds", false);
        let current = reads(["other", "other", "usb"]);
        assert_eq!(restore_ids(&previous, &states, &current, |id| Ok(id != "buds")), [Some("laptop"), Some("laptop"), None]);
    }

    #[test]
    fn detach_retries_once_and_respects_changes_during_the_retry() {
        let mut attempts = [0; 3];
        let current = restore_readings(|role| {
            let count = &mut attempts[role.0 as usize];
            *count += 1;
            if role == eCommunications || (role == eConsole && *count == 1) {
                return Err(std::io::Error::other("read failed"));
            }
            if role == eMultimedia && *count == 2 { return Ok(Some("usb".into())); }
            Ok(Some("buds".into()))
        });
        assert_eq!(attempts, [2, 2, 2]);
        let previous = ids(["laptop"; 3]);
        assert_eq!(restore_ids(&previous, &managed(["buds"; 3]), &current, |_| Ok(true)), [Some("laptop"), None, None]);
    }
}
