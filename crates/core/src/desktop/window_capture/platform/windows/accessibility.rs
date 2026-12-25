use super::{c_void, null, null_mut, TextRow, HWND};
use std::ptr::NonNull;
use windows_sys::core::{BSTR, GUID, HRESULT};
use windows_sys::Win32::Foundation::{SysFreeString, SysStringLen};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

const CLSID_AUTOMATION: GUID = GUID::from_u128(0xff48dba4_60ef_4201_aa87_54103eef594e);
const IID_AUTOMATION: GUID = GUID::from_u128(0x30cbe57d_d9d0_452a_ab13_7ac5ac4825ee);
const BUTTON: i32 = 50000;
const COMBO_BOX: i32 = 50003;
const EDIT: i32 = 50004;
const HYPERLINK: i32 = 50005;
const TEXT: i32 = 50020;

type RawCom = *mut c_void;
type GetObject = unsafe extern "system" fn(RawCom, *mut RawCom) -> HRESULT;
type GetInt = unsafe extern "system" fn(RawCom, *mut i32) -> HRESULT;
type MoveTo = unsafe extern "system" fn(RawCom, RawCom, *mut RawCom) -> HRESULT;

// Partial UIAutomationClient.h vtables. The unused slots preserve the Windows ABI.
#[repr(C)]
struct Unknown {
    query_interface_and_add_ref: [usize; 2],
    release: unsafe extern "system" fn(RawCom) -> u32,
}

#[repr(C)]
struct Automation {
    unknown: Unknown,
    before_element_from_handle: [usize; 3],
    element_from_handle: unsafe extern "system" fn(RawCom, HWND, *mut RawCom) -> HRESULT,
    before_raw_view_walker: [usize; 9],
    raw_view_walker: GetObject,
}

#[repr(C)]
struct TreeWalker {
    unknown: Unknown,
    parent: usize,
    first_child: MoveTo,
    last_child: usize,
    next_sibling: MoveTo,
}

#[repr(C)]
struct Element {
    unknown: Unknown,
    before_control_type: [usize; 18],
    control_type: GetInt,
    localized_control_type: usize,
    name: unsafe extern "system" fn(RawCom, *mut BSTR) -> HRESULT,
    before_is_password: [usize; 11],
    is_password: GetInt,
    before_is_offscreen: [usize; 2],
    is_offscreen: GetInt,
}

struct Com(NonNull<c_void>);

impl Com {
    fn get(call: impl FnOnce(*mut RawCom) -> HRESULT) -> Option<Self> {
        let mut result = null_mut();
        let status = call(&mut result);
        (status >= 0)
            .then(|| NonNull::new(result).map(Self))
            .flatten()
    }

    fn raw(&self) -> RawCom {
        self.0.as_ptr()
    }

    // Only use the vtable corresponding to the COM interface returned by the API.
    unsafe fn vtable<T>(&self) -> &T {
        unsafe { &**self.0.cast::<*const T>().as_ptr() }
    }

    fn int(&self, get: GetInt) -> Option<i32> {
        let mut number = 0;
        (unsafe { get(self.raw(), &mut number) } >= 0).then_some(number)
    }

    fn name(&self, element: &Element) -> Option<String> {
        let mut name = null();
        let status = unsafe { (element.name)(self.raw(), &mut name) };
        if status < 0 || name.is_null() {
            return None;
        }
        let text = unsafe {
            let len = SysStringLen(name).min(1000);
            let value = String::from_utf16_lossy(std::slice::from_raw_parts(name, len as usize));
            SysFreeString(name);
            value
        };
        (!text.is_empty()).then_some(text)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { (self.vtable::<Unknown>().release)(self.raw()) };
    }
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(super) fn text(hwnd: HWND) -> Option<Vec<TextRow>> {
    if unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) } < 0 {
        return None;
    }
    let _apartment = Apartment;
    let automation = Com::get(|out| unsafe {
        CoCreateInstance(
            &CLSID_AUTOMATION,
            null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_AUTOMATION,
            out,
        )
    })?;
    let client = unsafe { automation.vtable::<Automation>() };
    let root =
        Com::get(|out| unsafe { (client.element_from_handle)(automation.raw(), hwnd, out) })?;
    let walker = Com::get(|out| unsafe { (client.raw_view_walker)(automation.raw(), out) })?;
    let tree = unsafe { walker.vtable::<TreeWalker>() };
    let mut rows = Vec::new();
    let mut pending = vec![(root, 0)];
    for _ in 0..400 {
        let Some((node, depth)) = pending.pop() else {
            break;
        };
        let element = unsafe { node.vtable::<Element>() };
        let Some(role) = node.int(element.control_type) else {
            continue;
        };
        let is_password = node.int(element.is_password);
        if is_password == Some(1) && node.int(element.is_offscreen) == Some(0) {
            rows.push(TextRow {
                text: String::new(),
                protected: true,
            });
        }
        if matches!(role, EDIT | COMBO_BOX) || is_password != Some(0) {
            continue;
        }
        if matches!(role, BUTTON | HYPERLINK | TEXT) && node.int(element.is_offscreen) == Some(0) {
            if let Some(text) = node.name(element) {
                rows.push(TextRow {
                    text,
                    protected: false,
                });
                if rows.len() == 32 {
                    break;
                }
            }
        }
        if depth < 12 {
            let mut children = Vec::new();
            let mut child =
                Com::get(|out| unsafe { (tree.first_child)(walker.raw(), node.raw(), out) });
            while let Some(current) = child {
                if children.len() == 80 {
                    break;
                }
                child = Com::get(|out| unsafe {
                    (tree.next_sibling)(walker.raw(), current.raw(), out)
                });
                children.push((current, depth + 1));
            }
            pending.extend(children.into_iter().rev());
        }
    }
    Some(rows)
}
