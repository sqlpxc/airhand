//! Prevents Windows from hijacking default Playback / Capture endpoints when the
//! virtual DualSense (`DualSense Wireless Controller`) USB audio device attaches.
//! Uses the undocumented `IPolicyConfig::SetDefaultEndpoint` COM interface (slot 13).
use std::ffi::c_void;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
    eCommunications, eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{GUID, HRESULT, IUnknown, Interface, PCWSTR};

const PKEY_DEVICE_INTERFACE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x026e516e_b814_414b_83cd_856d6fef4822),
    pid: 2,
};

const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
const DUALSENSE_IFACE_NAMES: [&str; 2] = ["DualSense Wireless Controller", "Wireless Controller"];

#[repr(C)]
struct PolicyConfigVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    _reserved: [*const c_void; 10],
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, u32) -> HRESULT,
}

struct PolicyConfig(*mut c_void);

impl PolicyConfig {
    fn open() -> Option<Self> {
        unsafe {
            let unk: IUnknown =
                CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL).ok()?;
            let mut raw = std::ptr::null_mut();
            let hr = unk.query(&IID_IPOLICY_CONFIG, &mut raw);
            if hr.is_ok() && !raw.is_null() {
                Some(Self(raw))
            } else {
                tracing::debug!(?hr, "IPolicyConfig query failed");
                None
            }
        }
    }

    fn set_default_endpoint(&self, id: PCWSTR, role: ERole) -> HRESULT {
        unsafe {
            let vtbl = *(self.0 as *const *const PolicyConfigVtbl);
            ((*vtbl).set_default_endpoint)(self.0, id, role.0 as u32)
        }
    }
}

impl Drop for PolicyConfig {
    fn drop(&mut self) {
        unsafe {
            let vtbl = *(self.0 as *const *const PolicyConfigVtbl);
            ((*vtbl).release)(self.0);
        }
    }
}

// COM apartments must be initialized and released on the same thread.
pub(super) struct Com(std::marker::PhantomData<*mut ()>);

impl Com {
    pub(super) fn init() -> Option<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Some(Self(std::marker::PhantomData))
        } else {
            tracing::warn!(?hr, "DualSense audio endpoint protection unavailable");
            None
        }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

pub(super) struct AudioDefaultGuard {
    saved: Vec<(EDataFlow, ERole, String)>,
}

impl AudioDefaultGuard {
    pub(super) fn capture(_com: &Com) -> Self {
        let mut saved = Vec::new();
        unsafe {
            let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return Self { saved };
            };
            for flow in [eRender, eCapture] {
                for role in [eConsole, eMultimedia, eCommunications] {
                    let Ok(device) = enumerator.GetDefaultAudioEndpoint(flow, role) else {
                        continue;
                    };
                    let Some(id) = endpoint_id(&device) else {
                        continue;
                    };
                    let friendly = interface_friendly_name(&device).unwrap_or_default();
                    if !is_dualsense_name(&friendly) {
                        saved.push((flow, role, id));
                    }
                }
            }
        }
        Self { saved }
    }

    pub(super) fn restore_if_hijacked(&self) {
        if self.saved.is_empty() {
            return;
        }
        unsafe {
            let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return;
            };
            let mut policy: Option<PolicyConfig> = None;
            for (flow, role, saved_id) in &self.saved {
                let Ok(device) = enumerator.GetDefaultAudioEndpoint(*flow, *role) else {
                    continue;
                };
                let friendly = interface_friendly_name(&device).unwrap_or_default();
                if !is_dualsense_name(&friendly) {
                    continue;
                }
                let p = match policy.as_ref() {
                    Some(p) => p,
                    None => {
                        let Some(created) = PolicyConfig::open() else {
                            return;
                        };
                        policy.insert(created)
                    }
                };
                let wide: Vec<u16> = saved_id.encode_utf16().chain(std::iter::once(0)).collect();
                let hr = p.set_default_endpoint(PCWSTR(wide.as_ptr()), *role);
                if hr.is_ok() {
                    tracing::info!(
                        flow = flow.0,
                        role = role.0,
                        "restored default audio endpoint after DualSense attach"
                    );
                } else {
                    tracing::debug!(
                        flow = flow.0,
                        role = role.0,
                        ?hr,
                        "failed to restore default audio endpoint"
                    );
                }
            }
        }
    }
}

fn is_dualsense_name(found: &str) -> bool {
    DUALSENSE_IFACE_NAMES.iter().any(|&name| {
        found == name
            || found
                .strip_suffix(name)
                .and_then(|p| p.strip_suffix("- "))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

unsafe fn endpoint_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let p = device.GetId().ok()?;
        let id = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        id
    }
}

unsafe fn interface_friendly_name(device: &IMMDevice) -> Option<String> {
    unsafe {
        let store: IPropertyStore = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut v = store.GetValue(&PKEY_DEVICE_INTERFACE_FRIENDLY_NAME).ok()?;
        let s = (v.Anonymous.Anonymous.vt == VT_LPWSTR)
            .then(|| v.Anonymous.Anonymous.Anonymous.pwszVal.to_string().ok())
            .flatten();
        let _ = PropVariantClear(&mut v);
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_dualsense_interface_names() {
        assert!(is_dualsense_name("DualSense Wireless Controller"));
        assert!(is_dualsense_name("2- DualSense Wireless Controller"));
        assert!(is_dualsense_name("12- DualSense Wireless Controller"));
        assert!(is_dualsense_name("Wireless Controller"));
        assert!(is_dualsense_name("2- Wireless Controller"));
        assert!(is_dualsense_name("12- Wireless Controller"));
        assert!(!is_dualsense_name("Realtek(R) Audio"));
        assert!(!is_dualsense_name("My DualSense Wireless Controller"));
        assert!(!is_dualsense_name("- DualSense Wireless Controller"));
        assert!(!is_dualsense_name("My Wireless Controller"));
        assert!(!is_dualsense_name("- Wireless Controller"));
    }
}
