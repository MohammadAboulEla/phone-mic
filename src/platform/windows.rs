//! Windows-only helpers: default audio endpoints (MMDevice / IPolicyConfig) and elevated launches.

use anyhow::{Context, Result};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eRender, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// CLSID of the undocumented `CPolicyConfigClient` coclass.
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// Minimal binding for the undocumented `IPolicyConfig` interface (Windows 7+).
#[repr(transparent)]
#[derive(Clone)]
struct IPolicyConfig(IUnknown);

unsafe impl Interface for IPolicyConfig {
    type Vtable = IPolicyConfigVtbl;
    const IID: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
}

#[repr(C)]
struct IPolicyConfigVtbl {
    base: IUnknown_Vtbl,
    // GetMixFormat, GetDeviceFormat, ResetDeviceFormat, SetDeviceFormat, GetProcessingPeriod,
    // SetProcessingPeriod, GetShareMode, SetShareMode, GetPropertyValue, SetPropertyValue.
    _unused: [usize; 10],
    set_default_endpoint:
        unsafe extern "system" fn(this: *mut c_void, device_id: PCWSTR, role: ERole) -> HRESULT,
    _set_endpoint_visibility: usize,
}

/// Initializes COM for the current thread and balances it on drop.
struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    fn new() -> Self {
        // RPC_E_CHANGED_MODE (already STA, e.g. by cpal) is fine: COM is usable either way.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            initialized: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

fn device_enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .context("failed to create MMDeviceEnumerator")
}

fn friendly_name(device: &IMMDevice) -> Result<String> {
    unsafe {
        let store = device
            .OpenPropertyStore(STGM_READ)
            .context("failed to open device property store")?;
        let value = store
            .GetValue(&PKEY_Device_FriendlyName)
            .context("failed to read device friendly name")?;
        Ok(value.to_string())
    }
}

fn default_device_name(flow: EDataFlow) -> Result<String> {
    let _com = ComGuard::new();
    let enumerator = device_enumerator()?;
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
        .context("no default audio endpoint")?;
    friendly_name(&device)
}

/// Friendly name of the default recording device (Console role).
pub fn default_capture_device_name() -> Result<String> {
    default_device_name(eCapture)
}

/// Friendly name of the default playback device (Console role).
pub fn default_playback_device_name() -> Result<String> {
    default_device_name(eRender)
}

/// Sets the first active recording device whose name contains `name_contains`
/// (case-insensitive) as default for both the Console and Communications roles.
pub fn set_default_capture_device(name_contains: &str) -> Result<()> {
    let _com = ComGuard::new();
    let needle = name_contains.to_lowercase();
    let enumerator = device_enumerator()?;

    unsafe {
        let collection = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .context("failed to enumerate recording devices")?;
        let count = collection.GetCount().context("failed to count devices")?;

        for index in 0..count {
            let device = collection.Item(index).context("failed to read device")?;
            if !friendly_name(&device)
                .map(|name| name.to_lowercase().contains(&needle))
                .unwrap_or(false)
            {
                continue;
            }

            let id = device.GetId().context("failed to read device id")?;
            let result = set_default_endpoint(PCWSTR(id.0));
            CoTaskMemFree(Some(id.0 as *const c_void));
            return result;
        }
    }

    anyhow::bail!("no active recording device matching '{name_contains}'")
}

unsafe fn set_default_endpoint(device_id: PCWSTR) -> Result<()> {
    let policy: IPolicyConfig = CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)
        .context("failed to create IPolicyConfig")?;
    for role in [eConsole, eCommunications] {
        (policy.vtable().set_default_endpoint)(policy.as_raw(), device_id, role)
            .ok()
            .with_context(|| {
                format!(
                    "IPolicyConfig::SetDefaultEndpoint failed for role {}",
                    role.0
                )
            })?;
    }
    Ok(())
}

/// Finds a VB-CABLE installer (`VBCABLE_Setup*.exe`) in `dir` or one level below it.
pub fn find_vb_cable_installer(dir: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(dir) {
        dirs.extend(entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
    }
    for d in dirs {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for path in entries.flatten().map(|e| e.path()) {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if name.starts_with("vbcable_setup") && name.ends_with(".exe") {
                candidates.push(path);
            }
        }
    }
    // Prefer the x64 installer on 64-bit Windows.
    let x64 = candidates.iter().position(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().to_lowercase().contains("x64"))
    });
    match x64 {
        Some(index) if cfg!(target_pointer_width = "64") => Some(candidates.swap_remove(index)),
        _ => candidates.into_iter().next(),
    }
}

/// Runs `exe` elevated (UAC `runas`) with its own directory as working dir and waits for it.
/// Returns the process exit code. Blocks the calling thread.
pub fn run_elevated_and_wait(exe: &Path) -> Result<u32> {
    let file = HSTRING::from(exe.as_os_str());
    let directory = HSTRING::from(exe.parent().unwrap_or(Path::new(".")).as_os_str());
    let verb = HSTRING::from("runas");

    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpDirectory: PCWSTR(directory.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    unsafe {
        ShellExecuteExW(&mut info)
            .with_context(|| format!("failed to launch {} elevated", exe.display()))?;
        if info.hProcess.is_invalid() {
            return Ok(0);
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 0u32;
        let exit = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        exit.context("failed to read installer exit code")?;
        Ok(code)
    }
}
