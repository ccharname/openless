use std::sync::{Mutex, OnceLock};

struct MuteController<G> {
    active_count: usize,
    guard: Option<G>,
}

impl<G> Default for MuteController<G> {
    fn default() -> Self {
        Self {
            active_count: 0,
            guard: None,
        }
    }
}

impl<G> MuteController<G> {
    fn acquire<E>(&mut self, activate: impl FnOnce() -> Result<G, E>) -> Result<(), E> {
        if self.active_count == 0 {
            let guard = activate()?;
            self.guard = Some(guard);
        }
        self.active_count += 1;
        Ok(())
    }

    fn release(&mut self) -> Option<G> {
        if self.active_count == 0 {
            return None;
        }
        self.active_count -= 1;
        if self.active_count == 0 {
            self.guard.take()
        } else {
            None
        }
    }
}

fn mute_controller() -> &'static Mutex<MuteController<platform::PlatformMuteGuard>> {
    static CONTROLLER: OnceLock<Mutex<MuteController<platform::PlatformMuteGuard>>> =
        OnceLock::new();
    CONTROLLER.get_or_init(|| Mutex::new(MuteController::default()))
}

pub struct AudioMuteGuard {
    active: bool,
}

impl AudioMuteGuard {
    pub fn activate() -> Result<Self, String> {
        let mut controller = mute_controller()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        controller.acquire(platform::activate)?;
        Ok(Self { active: true })
    }
}

impl Drop for AudioMuteGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let guard = {
            let mut controller = mute_controller()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            controller.release()
        };
        if let Some(guard) = guard {
            guard.restore();
        }
    }
}

mod platform {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;
    use std::time::Duration;

    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};
    use coreaudio_sys::{
        kAudioDevicePropertyDeviceIsAlive, kAudioDevicePropertyDeviceUID, kAudioDevicePropertyMute,
        kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
        kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject, kAudioObjectUnknown,
        AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectHasProperty,
        AudioObjectID, AudioObjectIsPropertySettable, AudioObjectPropertyAddress,
        AudioObjectPropertyElement, AudioObjectSetPropertyData, Boolean, OSStatus, UInt32,
    };

    const RESTORE_RETRY_ATTEMPTS: usize = 5;
    const RESTORE_RETRY_DELAY: Duration = Duration::from_millis(50);

    pub trait MuteBackend {
        fn default_output_device(&self) -> Result<AudioObjectID, String>;
        fn output_devices(&self) -> Vec<AudioObjectID>;
        fn device_uid(&self, device_id: AudioObjectID) -> Option<String>;
        fn is_device_alive(&self, device_id: AudioObjectID) -> bool;
        fn is_mute_settable(
            &self,
            device_id: AudioObjectID,
            element: AudioObjectPropertyElement,
        ) -> bool;
        fn controllable_mute_elements(
            &self,
            device_id: AudioObjectID,
        ) -> Vec<AudioObjectPropertyElement>;
        fn get_muted(
            &self,
            device_id: AudioObjectID,
            element: AudioObjectPropertyElement,
        ) -> Result<bool, String>;
        fn set_muted(
            &self,
            device_id: AudioObjectID,
            element: AudioObjectPropertyElement,
            muted: bool,
        ) -> Result<(), String>;
        fn sleep(&self, duration: Duration);
    }

    struct CoreAudioBackend;

    impl MuteBackend for CoreAudioBackend {
        fn default_output_device(&self) -> Result<AudioObjectID, String> {
            default_output_device()
        }

        fn output_devices(&self) -> Vec<AudioObjectID> {
            all_devices()
        }

        fn device_uid(&self, device_id: AudioObjectID) -> Option<String> {
            query_device_uid(device_id)
        }

        fn is_device_alive(&self, device_id: AudioObjectID) -> bool {
            device_is_alive(device_id)
        }

        fn is_mute_settable(
            &self,
            device_id: AudioObjectID,
            element: AudioObjectPropertyElement,
        ) -> bool {
            is_mute_settable(device_id, element)
        }

        fn controllable_mute_elements(
            &self,
            device_id: AudioObjectID,
        ) -> Vec<AudioObjectPropertyElement> {
            controllable_mute_elements(device_id)
        }

        fn get_muted(
            &self,
            device_id: AudioObjectID,
            element: AudioObjectPropertyElement,
        ) -> Result<bool, String> {
            get_element_muted(device_id, element)
        }

        fn set_muted(
            &self,
            device_id: AudioObjectID,
            element: AudioObjectPropertyElement,
            muted: bool,
        ) -> Result<(), String> {
            set_element_muted(device_id, element, muted)
        }

        fn sleep(&self, duration: Duration) {
            std::thread::sleep(duration);
        }
    }

    pub struct PlatformMuteGuard {
        device_id: AudioObjectID,
        device_uid: Option<String>,
        channels: Vec<(AudioObjectPropertyElement, bool)>,
    }

    pub fn activate() -> Result<PlatformMuteGuard, String> {
        activate_with(&CoreAudioBackend)
    }

    pub(crate) fn activate_with(backend: &impl MuteBackend) -> Result<PlatformMuteGuard, String> {
        let device_id = backend.default_output_device()?;
        let device_uid = backend.device_uid(device_id);
        let elements = backend.controllable_mute_elements(device_id);
        if elements.is_empty() {
            return Ok(PlatformMuteGuard {
                device_id,
                device_uid,
                channels: Vec::new(),
            });
        }
        let mut channels = Vec::with_capacity(elements.len());
        for element in elements {
            let was_muted = match backend.get_muted(device_id, element) {
                Ok(muted) => muted,
                Err(err) => {
                    rollback_muted(backend, device_id, &channels);
                    return Err(err);
                }
            };
            if !was_muted {
                if let Err(err) = backend.set_muted(device_id, element, true) {
                    rollback_muted(backend, device_id, &channels);
                    return Err(err);
                }
            }
            channels.push((element, was_muted));
        }
        Ok(PlatformMuteGuard {
            device_id,
            device_uid,
            channels,
        })
    }

    fn rollback_muted(
        backend: &impl MuteBackend,
        device_id: AudioObjectID,
        channels: &[(AudioObjectPropertyElement, bool)],
    ) {
        for &(element, was_muted) in channels {
            if !was_muted {
                let _ = backend.set_muted(device_id, element, false);
            }
        }
    }

    impl PlatformMuteGuard {
        pub fn restore(self) {
            self.restore_with(&CoreAudioBackend);
        }

        pub(crate) fn restore_with(self, backend: &impl MuteBackend) {
            let elements_to_unmute: Vec<AudioObjectPropertyElement> = self
                .channels
                .iter()
                .filter(|(_, was_muted)| !*was_muted)
                .map(|(element, _)| *element)
                .collect();
            if elements_to_unmute.is_empty() {
                return;
            }

            let mut targets = Vec::new();
            if backend.is_device_alive(self.device_id) {
                targets.push((self.device_id, elements_to_unmute.clone()));
            } else {
                log::info!(
                    "[audio-mute] original output device {} disconnected before restore",
                    self.device_id
                );
            }

            if let Some(ref uid) = self.device_uid {
                if let Ok(current_default) = backend.default_output_device() {
                    if current_default != self.device_id
                        && backend.is_device_alive(current_default)
                        && backend.device_uid(current_default).as_deref() == Some(uid.as_str())
                    {
                        let elements = backend.controllable_mute_elements(current_default);
                        if !elements.is_empty() {
                            targets.push((current_default, elements));
                        }
                    }
                }
                if !backend.is_device_alive(self.device_id) {
                    for candidate in backend.output_devices() {
                        if candidate != self.device_id
                            && !targets.iter().any(|(id, _)| *id == candidate)
                            && backend.is_device_alive(candidate)
                            && backend.device_uid(candidate).as_deref() == Some(uid.as_str())
                        {
                            let elements = backend.controllable_mute_elements(candidate);
                            if !elements.is_empty() {
                                targets.push((candidate, elements));
                            }
                        }
                    }
                }
            }

            for (target_id, saved_elements) in targets {
                unmute_device_with_retries(backend, target_id, &saved_elements);
            }
        }
    }

    fn unmute_device_with_retries(
        backend: &impl MuteBackend,
        device_id: AudioObjectID,
        saved_elements: &[AudioObjectPropertyElement],
    ) {
        let mut last_error: Option<String> = None;
        for attempt in 0..RESTORE_RETRY_ATTEMPTS {
            if !backend.is_device_alive(device_id) {
                return;
            }
            let elements: Vec<AudioObjectPropertyElement> = {
                let direct: Vec<_> = saved_elements
                    .iter()
                    .copied()
                    .filter(|&el| backend.is_mute_settable(device_id, el))
                    .collect();
                if direct.is_empty() {
                    backend.controllable_mute_elements(device_id)
                } else {
                    direct
                }
            };
            let mut all_unmuted = !elements.is_empty();
            for element in elements {
                match backend.get_muted(device_id, element) {
                    Ok(false) => continue,
                    Ok(true) | Err(_) => {}
                }
                if let Err(err) = backend.set_muted(device_id, element, false) {
                    last_error = Some(err);
                    all_unmuted = false;
                } else if matches!(backend.get_muted(device_id, element), Ok(true)) {
                    all_unmuted = false;
                }
            }
            if all_unmuted {
                return;
            }
            if attempt + 1 < RESTORE_RETRY_ATTEMPTS {
                backend.sleep(RESTORE_RETRY_DELAY);
            }
        }
        if let Some(err) = last_error {
            log::warn!(
                "[audio-mute] restore CoreAudio mute (device={device_id}) failed after retries: {err}"
            );
        } else {
            log::warn!(
                "[audio-mute] restore CoreAudio mute (device={device_id}) left channel muted or non-settable"
            );
        }
    }

    fn default_output_device() -> Result<AudioObjectID, String> {
        let address = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyDefaultOutputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut device_id: AudioObjectID = kAudioObjectUnknown;
        let mut size = size_of::<AudioObjectID>() as UInt32;
        let status: OSStatus = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as AudioObjectID,
                &address,
                0,
                ptr::null(),
                &mut size,
                &mut device_id as *mut AudioObjectID as *mut c_void,
            )
        };
        if status != 0 {
            return Err(format!(
                "query default output device failed: OSStatus({status})"
            ));
        }
        if device_id == kAudioObjectUnknown {
            return Err("no default output device".to_string());
        }
        Ok(device_id)
    }

    fn all_devices() -> Vec<AudioObjectID> {
        let address = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyDevices,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut size: UInt32 = 0;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                kAudioObjectSystemObject as AudioObjectID,
                &address,
                0,
                ptr::null(),
                &mut size,
            )
        };
        if status != 0 || size == 0 {
            return Vec::new();
        }
        let count = size as usize / size_of::<AudioObjectID>();
        let mut devices = vec![kAudioObjectUnknown; count];
        let status = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as AudioObjectID,
                &address,
                0,
                ptr::null(),
                &mut size,
                devices.as_mut_ptr().cast::<c_void>(),
            )
        };
        if status != 0 {
            return Vec::new();
        }
        let actual = size as usize / size_of::<AudioObjectID>();
        devices.truncate(actual);
        devices
    }

    fn query_device_uid(device_id: AudioObjectID) -> Option<String> {
        let address = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyDeviceUID,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        if unsafe { AudioObjectHasProperty(device_id, &address) } == 0 {
            return None;
        }
        let mut uid_ref: CFStringRef = ptr::null();
        let mut size = size_of::<CFStringRef>() as UInt32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                &address,
                0,
                ptr::null(),
                &mut size,
                (&mut uid_ref as *mut CFStringRef).cast::<c_void>(),
            )
        };
        if status != 0 || uid_ref.is_null() {
            return None;
        }
        let cf_str = unsafe { CFString::wrap_under_create_rule(uid_ref) };
        Some(cf_str.to_string())
    }

    fn device_is_alive(device_id: AudioObjectID) -> bool {
        let address = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyDeviceIsAlive,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        if unsafe { AudioObjectHasProperty(device_id, &address) } == 0 {
            return false;
        }
        let mut alive: UInt32 = 0;
        let mut size = size_of::<UInt32>() as UInt32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                &address,
                0,
                ptr::null(),
                &mut size,
                &mut alive as *mut UInt32 as *mut c_void,
            )
        };
        status == 0 && alive != 0
    }

    fn mute_address(element: AudioObjectPropertyElement) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyMute,
            mScope: kAudioObjectPropertyScopeOutput,
            mElement: element,
        }
    }

    fn is_mute_settable(device_id: AudioObjectID, element: AudioObjectPropertyElement) -> bool {
        let address = mute_address(element);
        if unsafe { AudioObjectHasProperty(device_id, &address) } == 0 {
            return false;
        }
        let mut settable: Boolean = 0;
        let status = unsafe { AudioObjectIsPropertySettable(device_id, &address, &mut settable) };
        status == 0 && settable != 0
    }

    fn controllable_mute_elements(device_id: AudioObjectID) -> Vec<AudioObjectPropertyElement> {
        if is_mute_settable(device_id, kAudioObjectPropertyElementMain) {
            return vec![kAudioObjectPropertyElementMain];
        }
        [1u32, 2u32]
            .into_iter()
            .filter(|&channel| is_mute_settable(device_id, channel))
            .collect()
    }

    fn get_element_muted(
        device_id: AudioObjectID,
        element: AudioObjectPropertyElement,
    ) -> Result<bool, String> {
        let address = mute_address(element);
        let mut muted: UInt32 = 0;
        let mut size = size_of::<UInt32>() as UInt32;
        let status: OSStatus = unsafe {
            AudioObjectGetPropertyData(
                device_id,
                &address,
                0,
                ptr::null(),
                &mut size,
                &mut muted as *mut UInt32 as *mut c_void,
            )
        };
        if status != 0 {
            return Err(format!(
                "query CoreAudio mute (element={element}) failed: OSStatus({status})"
            ));
        }
        Ok(muted != 0)
    }

    fn set_element_muted(
        device_id: AudioObjectID,
        element: AudioObjectPropertyElement,
        muted: bool,
    ) -> Result<(), String> {
        let address = mute_address(element);
        let value: UInt32 = u32::from(muted);
        let status: OSStatus = unsafe {
            AudioObjectSetPropertyData(
                device_id,
                &address,
                0,
                ptr::null(),
                size_of::<UInt32>() as UInt32,
                &value as *const UInt32 as *const c_void,
            )
        };
        if status != 0 {
            return Err(format!(
                "set CoreAudio mute={muted} (element={element}) failed: OSStatus({status})"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::time::Duration;

    #[derive(Clone)]
    struct FakeDevice {
        uid: String,
        alive: bool,
        elements: HashMap<u32, bool>,
        fail_unmute_attempts: usize,
        fail_mute_element: Option<u32>,
    }

    struct FakeAudioBackend {
        default_device: RefCell<u32>,
        devices: RefCell<HashMap<u32, FakeDevice>>,
    }

    impl FakeAudioBackend {
        fn new(default_id: u32, devices: Vec<(u32, FakeDevice)>) -> Self {
            Self {
                default_device: RefCell::new(default_id),
                devices: RefCell::new(devices.into_iter().collect()),
            }
        }
    }

    impl platform::MuteBackend for FakeAudioBackend {
        fn default_output_device(&self) -> Result<u32, String> {
            Ok(*self.default_device.borrow())
        }

        fn output_devices(&self) -> Vec<u32> {
            self.devices.borrow().keys().copied().collect()
        }

        fn device_uid(&self, device_id: u32) -> Option<String> {
            self.devices.borrow().get(&device_id).map(|d| d.uid.clone())
        }

        fn is_device_alive(&self, device_id: u32) -> bool {
            self.devices
                .borrow()
                .get(&device_id)
                .is_some_and(|d| d.alive)
        }

        fn is_mute_settable(&self, device_id: u32, element: u32) -> bool {
            self.devices
                .borrow()
                .get(&device_id)
                .is_some_and(|d| d.alive && d.elements.contains_key(&element))
        }

        fn controllable_mute_elements(&self, device_id: u32) -> Vec<u32> {
            let devices = self.devices.borrow();
            let Some(dev) = devices.get(&device_id) else {
                return Vec::new();
            };
            if !dev.alive {
                return Vec::new();
            }
            if dev.elements.contains_key(&0) {
                return vec![0];
            }
            [1, 2]
                .into_iter()
                .filter(|el| dev.elements.contains_key(el))
                .collect()
        }

        fn get_muted(&self, device_id: u32, element: u32) -> Result<bool, String> {
            self.devices
                .borrow()
                .get(&device_id)
                .filter(|d| d.alive)
                .and_then(|d| d.elements.get(&element).copied())
                .ok_or_else(|| "device/element missing".to_string())
        }

        fn set_muted(&self, device_id: u32, element: u32, muted: bool) -> Result<(), String> {
            let mut devices = self.devices.borrow_mut();
            let dev = devices
                .get_mut(&device_id)
                .filter(|d| d.alive)
                .ok_or_else(|| "device missing".to_string())?;
            if muted && dev.fail_mute_element == Some(element) {
                return Err("transient mute failure".into());
            }
            if !muted && dev.fail_unmute_attempts > 0 {
                dev.fail_unmute_attempts -= 1;
                return Err("transient profile switch".into());
            }
            let slot = dev
                .elements
                .get_mut(&element)
                .ok_or_else(|| "element missing".to_string())?;
            *slot = muted;
            Ok(())
        }

        fn sleep(&self, _duration: Duration) {}
    }

    #[test]
    fn mute_controller_refcounts_overlapping_recordings_without_duplicate_activation() {
        let mut controller = MuteController::<usize>::default();
        let mut activations = 0usize;

        controller
            .acquire(|| -> Result<usize, String> {
                activations += 1;
                Ok(activations)
            })
            .unwrap();
        assert_eq!(activations, 1);

        controller
            .acquire(|| -> Result<usize, String> {
                activations += 1;
                Ok(activations)
            })
            .unwrap();
        assert_eq!(activations, 1);

        assert_eq!(controller.release(), None);
        assert_eq!(controller.release(), Some(1));
        assert_eq!(controller.release(), None);
    }

    #[test]
    fn mute_controller_failed_activation_does_not_leak_refcount() {
        let mut controller = MuteController::<usize>::default();
        assert!(controller.acquire(|| Err::<usize, _>("boom")).is_err());
        assert_eq!(controller.active_count, 0);
        assert_eq!(controller.release(), None);
    }

    #[test]
    fn restore_unmutes_reenumerated_airpods_with_same_uid_after_device_switch() {
        let backend = FakeAudioBackend::new(
            10,
            vec![(
                10,
                FakeDevice {
                    uid: "AA-BB-CC-DD:output".into(),
                    alive: true,
                    elements: HashMap::from([(0, false)]),
                    fail_unmute_attempts: 0,
                    fail_mute_element: None,
                },
            )],
        );
        let guard = platform::activate_with(&backend).unwrap();
        assert!(backend.devices.borrow()[&10].elements[&0]);

        // Simulate AirPods switching profile / re-enumerating to device 20 while still muted.
        backend.devices.borrow_mut().get_mut(&10).unwrap().alive = false;
        backend.devices.borrow_mut().insert(
            20,
            FakeDevice {
                uid: "AA-BB-CC-DD:output".into(),
                alive: true,
                elements: HashMap::from([(1, true), (2, true)]),
                fail_unmute_attempts: 0,
                fail_mute_element: None,
            },
        );
        *backend.default_device.borrow_mut() = 20;

        guard.restore_with(&backend);
        assert!(!backend.devices.borrow()[&20].elements[&1]);
        assert!(!backend.devices.borrow()[&20].elements[&2]);
    }

    #[test]
    fn restore_retries_transient_bluetooth_transition_errors_and_leaves_unrelated_device_alone() {
        let backend = FakeAudioBackend::new(
            10,
            vec![
                (
                    10,
                    FakeDevice {
                        uid: "airpods-uid".into(),
                        alive: true,
                        elements: HashMap::from([(0, false)]),
                        fail_unmute_attempts: 2,
                        fail_mute_element: None,
                    },
                ),
                (
                    30,
                    FakeDevice {
                        uid: "speakers-uid".into(),
                        alive: true,
                        elements: HashMap::from([(0, true)]),
                        fail_unmute_attempts: 0,
                        fail_mute_element: None,
                    },
                ),
            ],
        );
        let guard = platform::activate_with(&backend).unwrap();
        assert!(backend.devices.borrow()[&10].elements[&0]);

        // Default switched to speakers (already muted by user), original AirPods still alive.
        *backend.default_device.borrow_mut() = 30;
        guard.restore_with(&backend);

        assert!(
            !backend.devices.borrow()[&10].elements[&0],
            "AirPods must be unmuted after transient errors clear"
        );
        assert!(
            backend.devices.borrow()[&30].elements[&0],
            "unrelated pre-muted speakers must not be unmuted"
        );
    }

    #[test]
    fn activate_rolls_back_first_channel_if_second_channel_fails() {
        let backend = FakeAudioBackend::new(
            10,
            vec![(
                10,
                FakeDevice {
                    uid: "split-channels".into(),
                    alive: true,
                    elements: HashMap::from([(1, false), (2, false)]),
                    fail_unmute_attempts: 0,
                    fail_mute_element: Some(2),
                },
            )],
        );
        assert!(platform::activate_with(&backend).is_err());
        assert!(!backend.devices.borrow()[&10].elements[&1]);
    }
}
