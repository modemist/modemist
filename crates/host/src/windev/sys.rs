//! The Windows calls behind `windev`: listing USB device nodes (SetupAPI),
//! the network adapters under a device (SetupAPI + IP Helper), binding
//! WinUSB to an interface (an elevated copy of this program), and opening
//! pages with the shell.

use std::io;
use std::net::IpAddr;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, CR_SUCCESS, DI_ENUMSINGLEINF, DI_FLAGSEX_ALLOWEXCLUDEDDRVS, DICS_FLAG_GLOBAL, DICS_PROPCHANGE, DIF_PROPERTYCHANGE,
    DIGCF_ALLCLASSES, DIGCF_PRESENT, DIREG_DEV, DIREG_DRV, DiInstallDevice, GUID_DEVCLASS_NET, HDEVINFO, SP_CLASSINSTALL_HEADER, SP_DEVINFO_DATA,
    SP_DEVINSTALL_PARAMS_W, SP_DRVINFO_DATA_V2_W, SP_PROPCHANGE_PARAMS, SPDIT_CLASSDRIVER, SPDRP_CLASSGUID, SPDRP_COMPATIBLEIDS, SPDRP_DEVICEDESC,
    SPDRP_FRIENDLYNAME, SPDRP_SERVICE, SetupDiBuildDriverInfoList, SetupDiCallClassInstaller, SetupDiCreateDevRegKeyW, SetupDiCreateDeviceInfoList,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiEnumDriverInfoW, SetupDiGetClassDevsW, SetupDiGetDeviceInstallParamsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDevRegKey, SetupDiOpenDeviceInfoW, SetupDiSetClassInstallParamsW,
    SetupDiSetDeviceInstallParamsW, SetupDiSetDeviceRegistryPropertyW, SetupDiSetSelectedDriverW,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BUFFER_OVERFLOW, ERROR_CANCELLED, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, GetLastError, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC};
use windows_sys::Win32::System::Registry::{HKEY, KEY_READ, REG_MULTI_SZ, REG_SZ, RegCloseKey, RegQueryValueExW, RegSetValueExW};
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

use super::{HELPER_ARG, Node, helper_args_ok, parse_class, parse_instance_id, strip_port};

/// The setup class of WinUSB devices ("Universal Serial Bus devices").
const USBDEVICE_CLASS: &str = "{88BAE032-5A81-49F0-BC3D-A4FF138216D6}";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The strings of a REG_SZ / REG_MULTI_SZ buffer.
fn strings(buf: &[u16]) -> Vec<String> {
    buf.split(|c| *c == 0).take_while(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

fn last_error(what: &str) -> String {
    format!("{what}: {}", io::Error::last_os_error())
}

/// A device information list, destroyed on drop.
struct Set(HDEVINFO);

impl Drop for Set {
    fn drop(&mut self) {
        // SAFETY: a list we created and destroy once.
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

/// A registry key, closed on drop.
struct Key(HKEY);

impl Key {
    fn valid(h: HKEY) -> Option<Key> {
        (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(Key(h))
    }

    /// A string value (REG_SZ or REG_MULTI_SZ: the first string).
    fn string(&self, name: &str) -> Option<String> {
        let name = wide(name);
        let mut buf = [0u16; 512];
        let mut len = (buf.len() * 2 - 4) as u32;
        let mut ty = 0u32;
        // SAFETY: buf has room for len bytes (two u16 kept for the NULs).
        let r = unsafe { RegQueryValueExW(self.0, name.as_ptr(), null(), &mut ty, buf.as_mut_ptr().cast(), &mut len) };
        if r != ERROR_SUCCESS || (ty != REG_SZ && ty != REG_MULTI_SZ) {
            return None;
        }
        strings(&buf).into_iter().next()
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: a key we opened and close once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// A device registry property as strings.
fn property(set: &Set, data: &SP_DEVINFO_DATA, prop: u32) -> Vec<String> {
    let mut buf = vec![0u16; 256];
    let mut need = 0u32;
    loop {
        // SAFETY: buf is writable for its length in bytes.
        let ok = unsafe { SetupDiGetDeviceRegistryPropertyW(set.0, data, prop, null_mut(), buf.as_mut_ptr().cast(), (buf.len() * 2) as u32, &mut need) };
        if ok != 0 {
            return strings(&buf);
        }
        // SAFETY: plain call.
        if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || need as usize <= buf.len() * 2 {
            return vec![];
        }
        buf = vec![0u16; need as usize / 2 + 1];
    }
}

/// The device's hardware key ("Device Parameters") or driver key.
fn dev_key(set: &Set, data: &SP_DEVINFO_DATA, which: u32) -> Option<Key> {
    // SAFETY: a key of this device, opened for reading; closed by Key.
    Key::valid(unsafe { SetupDiOpenDevRegKey(set.0, data, DICS_FLAG_GLOBAL, 0, which, KEY_READ) })
}

/// The instance ID of a device node.
fn device_id(devinst: u32) -> Option<String> {
    let mut buf = [0u16; 512];
    // SAFETY: buf is writable for its length.
    if unsafe { CM_Get_Device_IDW(devinst, buf.as_mut_ptr(), buf.len() as u32 - 1, 0) } != CR_SUCCESS {
        return None;
    }
    strings(&buf).into_iter().next()
}

/// The parent of a device node.
fn parent(devinst: u32) -> Option<u32> {
    let mut p = 0u32;
    // SAFETY: plain call with a pointer to our local.
    (unsafe { CM_Get_Parent(&mut p, devinst, 0) } == CR_SUCCESS).then_some(p)
}

/// Every present device of `class` (None: under the USB enumerator, any
/// class), with its SP_DEVINFO_DATA.
fn each(class: Option<&windows_sys::core::GUID>, mut f: impl FnMut(&Set, &SP_DEVINFO_DATA)) -> io::Result<()> {
    let usb = wide("USB");
    // SAFETY: plain call; the list is destroyed by Set.
    let h = unsafe {
        match class {
            Some(g) => SetupDiGetClassDevsW(g, null(), null_mut(), DIGCF_PRESENT),
            None => SetupDiGetClassDevsW(null(), usb.as_ptr(), null_mut(), DIGCF_PRESENT | DIGCF_ALLCLASSES),
        }
    };
    if h == INVALID_HANDLE_VALUE as HDEVINFO {
        return Err(io::Error::last_os_error());
    }
    let set = Set(h);
    for i in 0.. {
        // SAFETY: an all-zero SP_DEVINFO_DATA is valid once its size is set.
        let mut data: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        // SAFETY: valid pointer to our data.
        if unsafe { SetupDiEnumDeviceInfo(set.0, i, &mut data) } == 0 {
            // SAFETY: plain call.
            if unsafe { GetLastError() } == ERROR_NO_MORE_ITEMS {
                break;
            }
            continue;
        }
        f(&set, &data);
    }
    Ok(())
}

/// The present USB device nodes, each with its driver, interface GUID and
/// COM port.
pub fn list_nodes() -> io::Result<Vec<Node>> {
    let mut out = vec![];
    each(None, |set, data| {
        let mut id = [0u16; 512];
        // SAFETY: id is writable for its length.
        if unsafe { SetupDiGetDeviceInstanceIdW(set.0, data, id.as_mut_ptr(), id.len() as u32 - 1, null_mut()) } == 0 {
            return;
        }
        let Some(mut n) = strings(&id).first().and_then(|s| parse_instance_id(s)) else { return };
        if n.mi.is_some()
            && let Some(p) = parent(data.DevInst).and_then(device_id)
        {
            n.parent = p.to_ascii_uppercase();
        }
        n.class = parse_class(&property(set, data, SPDRP_COMPATIBLEIDS));
        n.service = property(set, data, SPDRP_SERVICE).into_iter().next().unwrap_or_default();
        let label = property(set, data, SPDRP_FRIENDLYNAME).into_iter().next().or_else(|| property(set, data, SPDRP_DEVICEDESC).into_iter().next());
        n.label = strip_port(&label.unwrap_or_default());
        if let Some(k) = dev_key(set, data, DIREG_DEV) {
            n.port = k.string("PortName").and_then(|s| modemist_at::port::com_port_name(&s)).unwrap_or_default();
            n.guid = k.string("DeviceInterfaceGUIDs").or_else(|| k.string("DeviceInterfaceGUID")).is_some();
        }
        out.push(n);
    })?;
    Ok(out)
}

/// The adapters under the device with this instance ID: (adapter GUID).
fn adapter_ids(instance: &str) -> io::Result<Vec<String>> {
    let mut out = vec![];
    each(Some(&GUID_DEVCLASS_NET), |set, data| {
        // The adapter is the device's interface (MBIM, RNDIS, NCM, the
        // vendor's network driver) or a node a level or two below it.
        let mut at = Some(data.DevInst);
        let mut ours = false;
        for _ in 0..4 {
            let Some(d) = at else { break };
            if device_id(d).is_some_and(|id| id.eq_ignore_ascii_case(instance)) {
                ours = true;
                break;
            }
            at = parent(d);
        }
        if ours && let Some(id) = dev_key(set, data, DIREG_DRV).and_then(|k| k.string("NetCfgInstanceId")) {
            out.push(id);
        }
    })?;
    Ok(out)
}

/// (adapter name, up, address) for every address of the network adapters
/// under the device with this instance ID; an adapter without addresses
/// gives one row with 0.0.0.0.
pub fn nic_rows(instance: &str) -> Result<Vec<(String, bool, IpAddr)>, String> {
    let ids = adapter_ids(instance).map_err(|e| e.to_string())?;
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let mut size = 16 * 1024u32;
    let mut buf: Vec<u64>;
    loop {
        buf = vec![0u64; size as usize / 8 + 1];
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        // SAFETY: buf is writable for `size` bytes and 8-byte aligned.
        let r = unsafe { GetAdaptersAddresses(AF_UNSPEC as u32, flags, null(), buf.as_mut_ptr().cast(), &mut size) };
        match r {
            ERROR_SUCCESS => break,
            ERROR_BUFFER_OVERFLOW => continue,
            e => return Err(format!("GetAdaptersAddresses: {}", io::Error::from_raw_os_error(e as i32))),
        }
    }
    let mut out = vec![];
    let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    // SAFETY: walking the list GetAdaptersAddresses wrote into buf, which
    // lives until the end of this function; every pointer in it points
    // into buf or is null.
    unsafe {
        while !p.is_null() {
            let a = &*p;
            p = a.Next;
            if a.AdapterName.is_null() {
                continue;
            }
            let guid = std::ffi::CStr::from_ptr(a.AdapterName.cast()).to_string_lossy();
            if !ids.iter().any(|id| id.eq_ignore_ascii_case(&guid)) {
                continue;
            }
            let name = if a.FriendlyName.is_null() {
                guid.to_string()
            } else {
                let mut n = 0;
                while *a.FriendlyName.add(n) != 0 {
                    n += 1;
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(a.FriendlyName, n))
            };
            let up = a.OperStatus == IfOperStatusUp;
            out.push((name.clone(), up, IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)));
            let mut u = a.FirstUnicastAddress;
            while !u.is_null() {
                let ua = &*u;
                u = ua.Next;
                let sa = ua.Address.lpSockaddr as *const u8;
                if sa.is_null() {
                    continue;
                }
                // sockaddr_in: family, port, 4 address bytes; sockaddr_in6:
                // family, port, flow info, 16 address bytes.
                let family = u16::from_ne_bytes([*sa, *sa.add(1)]);
                let ip = if family == AF_INET {
                    let b = std::slice::from_raw_parts(sa.add(4), 4);
                    IpAddr::from([b[0], b[1], b[2], b[3]])
                } else if family == AF_INET6 {
                    let mut b = [0u8; 16];
                    b.copy_from_slice(std::slice::from_raw_parts(sa.add(8), 16));
                    IpAddr::from(b)
                } else {
                    continue;
                };
                out.push((name.clone(), up, ip));
            }
        }
    }
    Ok(out)
}

/// Binds WinUSB to the interface with this instance ID and gives it the
/// interface GUID (needs administrator rights). Steps, as Device Manager
/// does them when a driver is picked by hand: the GUID into the
/// interface's "Device Parameters"; unless WinUSB is already its driver,
/// its setup class set to "Universal Serial Bus devices" and the WinUSB
/// driver from Windows' own winusb.inf installed; then the interface
/// restarted so WinUSB reads the GUID.
pub fn bind_winusb(instance: &str, guid: &str) -> Result<String, String> {
    // SAFETY: a new empty list, destroyed by Set.
    let h = unsafe { SetupDiCreateDeviceInfoList(null(), null_mut()) };
    if h == INVALID_HANDLE_VALUE as HDEVINFO {
        return Err(last_error("SetupDiCreateDeviceInfoList"));
    }
    let set = Set(h);
    // SAFETY: as in each().
    let mut data: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
    let id = wide(instance);
    // SAFETY: id is NUL-terminated; data is ours.
    if unsafe { SetupDiOpenDeviceInfoW(set.0, id.as_ptr(), null_mut(), 0, &mut data) } == 0 {
        return Err(last_error(&format!("{instance} is not here")));
    }

    // 1. The interface GUID.
    // SAFETY: creates or opens the device's hardware key; closed by Key.
    let key = Key::valid(unsafe { SetupDiCreateDevRegKeyW(set.0, &data, DICS_FLAG_GLOBAL, 0, DIREG_DEV, null(), null()) })
        .ok_or_else(|| last_error("opening the interface's Device Parameters"))?;
    let mut multi: Vec<u16> = guid.encode_utf16().collect();
    multi.extend([0, 0]);
    let name = wide("DeviceInterfaceGUIDs");
    // SAFETY: multi is a valid REG_MULTI_SZ of the given byte length.
    let r = unsafe { RegSetValueExW(key.0, name.as_ptr(), 0, REG_MULTI_SZ, multi.as_ptr().cast(), (multi.len() * 2) as u32) };
    drop(key);
    if r != ERROR_SUCCESS {
        return Err(format!("writing DeviceInterfaceGUIDs: {}", io::Error::from_raw_os_error(r as i32)));
    }
    let mut steps = vec![format!("interface GUID {guid} set")];

    // 2. The WinUSB driver.
    let service = property(&set, &data, SPDRP_SERVICE).into_iter().next().unwrap_or_default();
    if !service.eq_ignore_ascii_case("winusb") {
        let class: Vec<u16> = wide(USBDEVICE_CLASS);
        // SAFETY: class is a NUL-terminated string of the given byte length.
        if unsafe { SetupDiSetDeviceRegistryPropertyW(set.0, &mut data, SPDRP_CLASSGUID, class.as_ptr().cast(), (class.len() * 2) as u32) } == 0 {
            return Err(last_error("setting the interface's setup class"));
        }
        // SAFETY: an all-zero SP_DEVINSTALL_PARAMS_W is valid once its size is set.
        let mut p: SP_DEVINSTALL_PARAMS_W = unsafe { std::mem::zeroed() };
        p.cbSize = std::mem::size_of::<SP_DEVINSTALL_PARAMS_W>() as u32;
        // SAFETY: valid pointers.
        if unsafe { SetupDiGetDeviceInstallParamsW(set.0, &data, &mut p) } == 0 {
            return Err(last_error("SetupDiGetDeviceInstallParams"));
        }
        let windir = std::env::var("SystemRoot").or_else(|_| std::env::var("windir")).unwrap_or_else(|_| r"C:\Windows".into());
        let inf: Vec<u16> = format!(r"{windir}\INF\winusb.inf").encode_utf16().collect();
        if inf.len() >= p.DriverPath.len() {
            return Err("the Windows folder path is too long".into());
        }
        p.DriverPath[..inf.len()].copy_from_slice(&inf);
        p.DriverPath[inf.len()] = 0;
        p.Flags |= DI_ENUMSINGLEINF;
        p.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
        // SAFETY: valid pointers.
        if unsafe { SetupDiSetDeviceInstallParamsW(set.0, &data, &p) } == 0 {
            return Err(last_error("SetupDiSetDeviceInstallParams"));
        }
        // SAFETY: valid pointers.
        if unsafe { SetupDiBuildDriverInfoList(set.0, &mut data, SPDIT_CLASSDRIVER) } == 0 {
            return Err(last_error("reading winusb.inf"));
        }
        // SAFETY: an all-zero SP_DRVINFO_DATA_V2_W is valid once its size is set.
        let mut drv: SP_DRVINFO_DATA_V2_W = unsafe { std::mem::zeroed() };
        drv.cbSize = std::mem::size_of::<SP_DRVINFO_DATA_V2_W>() as u32;
        // SAFETY: valid pointers.
        if unsafe { SetupDiEnumDriverInfoW(set.0, &data, SPDIT_CLASSDRIVER, 0, &mut drv) } == 0 {
            return Err(last_error("winusb.inf offers no driver"));
        }
        // SAFETY: valid pointers.
        if unsafe { SetupDiSetSelectedDriverW(set.0, &mut data, &mut drv) } == 0 {
            return Err(last_error("selecting the WinUSB driver"));
        }
        let mut reboot = 0;
        // SAFETY: valid pointers; no parent window.
        if unsafe { DiInstallDevice(null_mut(), set.0, &data, &drv, 0, &mut reboot) } == 0 {
            return Err(last_error("installing the WinUSB driver"));
        }
        steps.push(format!("WinUSB driver installed (was {})", if service.is_empty() { "none".into() } else { service }));
        if reboot != 0 {
            steps.push("Windows wants a restart".into());
        }
    }

    // 3. Restart the interface.
    let pc = SP_PROPCHANGE_PARAMS {
        ClassInstallHeader: SP_CLASSINSTALL_HEADER { cbSize: std::mem::size_of::<SP_CLASSINSTALL_HEADER>() as u32, InstallFunction: DIF_PROPERTYCHANGE },
        StateChange: DICS_PROPCHANGE,
        Scope: DICS_FLAG_GLOBAL,
        HwProfile: 0,
    };
    // SAFETY: pc is a valid SP_PROPCHANGE_PARAMS of the given size.
    let restarted = unsafe {
        SetupDiSetClassInstallParamsW(set.0, &data, &pc.ClassInstallHeader, std::mem::size_of::<SP_PROPCHANGE_PARAMS>() as u32) != 0
            && SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, &data) != 0
    };
    steps.push(if restarted { "interface restarted".into() } else { "unplug the module and plug it in again".into() });
    Ok(steps.join("; "))
}

/// The elevated helper: `--modemist-bind-winusb INSTANCE GUID RESULTFILE`.
pub fn helper(args: &[String]) -> i32 {
    let [instance, guid, out] = args else { return 2 };
    if !helper_args_ok(instance, guid) {
        let _ = std::fs::write(out, "bad arguments");
        return 2;
    }
    let (code, msg) = match bind_winusb(instance, guid) {
        Ok(m) => (0, m),
        Err(e) => (1, e),
    };
    let _ = std::fs::write(out, msg);
    code
}

/// Runs this program elevated as the helper and waits for it.
pub fn bind_winusb_elevated(instance: &str, guid: &str) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let out = std::env::temp_dir().join(format!("modemist-driver-{}-{stamp}.txt", std::process::id()));
    let params = format!("{HELPER_ARG} \"{instance}\" {guid} \"{}\"", out.display());
    let (verb, file, params) = (wide("runas"), wide(&exe.to_string_lossy()), wide(&params));
    // SAFETY: an all-zero SHELLEXECUTEINFOW is valid once its size is set.
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = file.as_ptr();
    sei.lpParameters = params.as_ptr();
    sei.nShow = SW_HIDE;
    // SAFETY: sei and the strings it points to live through the call.
    if unsafe { ShellExecuteExW(&mut sei) } == 0 {
        // SAFETY: plain call.
        let e = unsafe { GetLastError() };
        return Err(if e == ERROR_CANCELLED {
            "administrator approval was declined".into()
        } else {
            format!("could not start the driver helper: {}", io::Error::from_raw_os_error(e as i32))
        });
    }
    let mut code = 1u32;
    // SAFETY: hProcess is the helper's process handle; closed once.
    unsafe {
        WaitForSingleObject(sei.hProcess, 120_000);
        GetExitCodeProcess(sei.hProcess, &mut code);
        CloseHandle(sei.hProcess);
    }
    let msg = std::fs::read_to_string(&out).unwrap_or_default();
    let _ = std::fs::remove_file(&out);
    match code {
        0 => Ok(msg),
        259 => Err("the driver helper is still running".into()),
        _ => Err(if msg.is_empty() { format!("the driver helper failed ({code})") } else { msg }),
    }
}

/// Opens a page or console with the shell.
pub fn open_target(target: &str) -> Result<(), String> {
    let (verb, file) = (wide("open"), wide(target));
    // SAFETY: NUL-terminated strings; no parent window.
    let r = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    if (r as isize) <= 32 {
        return Err(format!("{target}: could not open it ({})", r as isize));
    }
    Ok(())
}
