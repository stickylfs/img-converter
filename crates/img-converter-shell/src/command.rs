use crate::enum_commands::create_enum_explorer_command;
use crate::process::spawn_converter;
use crate::utils::{
    alloc_co_task_str, config, get_app_icon_bitmap, get_available_targets_for_files,
    get_paths_from_item_array, is_same_selection, wide,
};
use img_converter_common::{ImageFormat, IniConfig};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use windows::Win32::Foundation::{
    BOOL, E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, LPARAM, LRESULT, S_OK, WPARAM,
};
use windows::Win32::System::Com::{
    IDataObject, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    DragQueryFileW, IContextMenu, IContextMenu2, IContextMenu2_Vtbl, IContextMenu3,
    IContextMenu3_Vtbl, IContextMenu_Vtbl, IEnumExplorerCommand, IExplorerCommand,
    IExplorerCommand_Vtbl, IShellExtInit, IShellExtInit_Vtbl, IShellItemArray, CMF_DEFAULTONLY,
    CMINVOKECOMMANDINFO, ECF_DEFAULT, ECF_HASSUBCOMMANDS, ECS_ENABLED, ECS_HIDDEN, HDROP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, InsertMenuItemW, HMENU, MENUITEMINFOW, MFT_SEPARATOR, MIIM_BITMAP, MIIM_FTYPE,
    MIIM_ID, MIIM_STRING, MIIM_SUBMENU,
};
use windows_core::{IUnknown, Interface, GUID, HRESULT, PSTR, PWSTR};

#[link(name = "ole32")]
extern "system" {
    fn ReleaseStgMedium(pmedium: *mut STGMEDIUM);
}

const CF_HDROP_ID: u16 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubCommandTarget {
    Format(ImageFormat),
    Configure,
}

/// Files selected in Explorer, shared by the root command and its submenu.
pub type Selection = Arc<[PathBuf]>;

/// One object with the interfaces of the modern menu (`IExplorerCommand`) and
/// the classic one (`IShellExtInit` + `IContextMenu3`). Each interface pointer is
/// the address of its vtable field.
#[repr(C)]
pub struct UnifiedShellExtension {
    vtbl_explorer_command: *const IExplorerCommand_Vtbl,
    vtbl_shell_ext_init: *const IShellExtInit_Vtbl,
    vtbl_context_menu: *const IContextMenu3_Vtbl,
    ref_count: AtomicU32,
    /// `None` for the root command.
    target: Option<SubCommandTarget>,
    selected_files: Mutex<Selection>,
    sub_commands: Mutex<Vec<ImageFormat>>,
}

/// The object an interface pointer belongs to.
macro_rules! object {
    ($this:expr, $field:ident) => {
        $this
            .cast::<u8>()
            .sub(std::mem::offset_of!(UnifiedShellExtension, $field))
            .cast::<UnifiedShellExtension>()
    };
}

/// `IUnknown` methods of the interface whose vtable is stored in `$field`.
macro_rules! unknown_vtbl {
    ($field:ident) => {{
        unsafe extern "system" fn query_interface(
            this: *mut c_void,
            riid: *const GUID,
            ppv: *mut *mut c_void,
        ) -> HRESULT {
            unified_query_interface(object!(this, $field), riid, ppv)
        }
        unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
            (*object!(this, $field))
                .ref_count
                .fetch_add(1, Ordering::Relaxed)
                + 1
        }
        unsafe extern "system" fn release(this: *mut c_void) -> u32 {
            unified_release(object!(this, $field))
        }
        windows_core::IUnknown_Vtbl {
            QueryInterface: query_interface,
            AddRef: add_ref,
            Release: release,
        }
    }};
}

static EXPLORER_COMMAND_VTBL: IExplorerCommand_Vtbl = IExplorerCommand_Vtbl {
    base__: unknown_vtbl!(vtbl_explorer_command),
    GetTitle: cmd_get_title,
    GetIcon: cmd_get_icon,
    GetToolTip: cmd_get_tooltip,
    GetCanonicalName: cmd_get_canonical_name,
    GetState: cmd_get_state,
    Invoke: cmd_invoke,
    GetFlags: cmd_get_flags,
    EnumSubCommands: cmd_enum_sub_commands,
};

static SHELL_EXT_INIT_VTBL: IShellExtInit_Vtbl = IShellExtInit_Vtbl {
    base__: unknown_vtbl!(vtbl_shell_ext_init),
    Initialize: shell_ext_initialize,
};

static CONTEXT_MENU_VTBL: IContextMenu3_Vtbl = IContextMenu3_Vtbl {
    base__: IContextMenu2_Vtbl {
        base__: IContextMenu_Vtbl {
            base__: unknown_vtbl!(vtbl_context_menu),
            QueryContextMenu: context_menu_query_context_menu,
            InvokeCommand: context_menu_invoke_command,
            GetCommandString: context_menu_get_command_string,
        },
        HandleMenuMsg: context_menu_handle_menu_msg,
    },
    HandleMenuMsg2: context_menu_handle_menu_msg2,
};

/// Last selection seen by any root command: Explorer may query a new object
/// without passing it.
static GLOBAL_SELECTED_FILES: Mutex<Option<Selection>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl UnifiedShellExtension {
    fn selection(&self) -> Selection {
        lock(&self.selected_files).clone()
    }

    /// The files in `items`, or the ones already known when it is empty.
    unsafe fn update_selection(&self, items: Option<&IShellItemArray>) -> Selection {
        let known = self.selection();
        // Explorer passes the same items to every submenu entry.
        if items.is_some_and(|items| is_same_selection(items, &known)) {
            return known;
        }
        let files = get_paths_from_item_array(items);
        if files.is_empty() {
            return known;
        }
        let files = Selection::from(files);
        *lock(&self.selected_files) = files.clone();
        files
    }
}

pub unsafe fn create_unified_extension(
    target: Option<SubCommandTarget>,
    files: Selection,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    crate::inc_object_count();
    let obj = Box::into_raw(Box::new(UnifiedShellExtension {
        vtbl_explorer_command: &EXPLORER_COMMAND_VTBL,
        vtbl_shell_ext_init: &SHELL_EXT_INIT_VTBL,
        vtbl_context_menu: &CONTEXT_MENU_VTBL,
        ref_count: AtomicU32::new(1),
        target,
        selected_files: Mutex::new(files),
        sub_commands: Mutex::new(Vec::new()),
    }));
    let hr = unified_query_interface(obj, riid, ppv);
    unified_release(obj);
    hr
}

fn open_config_file() {
    let config_path = IniConfig::config_path();
    if !config_path.exists() {
        let _ = IniConfig::load_or_default();
    }
    let _ = Command::new("notepad.exe").arg(&config_path).spawn();
}

unsafe fn unified_query_interface(
    this: *mut UnifiedShellExtension,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    *ppv = std::ptr::null_mut();
    // Only interfaces whose vtable layout is actually implemented may be returned.
    let iid = *riid;
    *ppv = if iid == IUnknown::IID || iid == IExplorerCommand::IID {
        (&raw mut (*this).vtbl_explorer_command).cast()
    } else if iid == IShellExtInit::IID {
        (&raw mut (*this).vtbl_shell_ext_init).cast()
    } else if [IContextMenu::IID, IContextMenu2::IID, IContextMenu3::IID].contains(&iid) {
        (&raw mut (*this).vtbl_context_menu).cast()
    } else {
        return E_NOINTERFACE;
    };
    (*this).ref_count.fetch_add(1, Ordering::Relaxed);
    S_OK
}

unsafe fn unified_release(this: *mut UnifiedShellExtension) -> u32 {
    let count = (*this).ref_count.fetch_sub(1, Ordering::Relaxed) - 1;
    if count == 0 {
        crate::dec_object_count();
        drop(Box::from_raw(this));
    }
    count
}

/// Borrows an interface pointer owned by the caller.
unsafe fn borrow<T: Interface>(ptr: *mut c_void) -> Option<ManuallyDrop<T>> {
    (!ptr.is_null()).then(|| ManuallyDrop::new(T::from_raw(ptr)))
}

/// Returns a string to the caller, which frees it with `CoTaskMemFree`.
unsafe fn return_string(out: *mut PWSTR, text: &str) -> HRESULT {
    match alloc_co_task_str(text) {
        Ok(pwstr) => {
            *out = pwstr;
            S_OK
        }
        Err(hr) => hr,
    }
}

unsafe extern "system" fn cmd_get_title(
    this: *mut c_void,
    psi_item_array: *mut c_void,
    ppsz_name: *mut PWSTR,
) -> HRESULT {
    if ppsz_name.is_null() {
        return E_POINTER;
    }
    let obj = &*object!(this, vtbl_explorer_command);
    match obj.target {
        None => {
            let items = borrow::<IShellItemArray>(psi_item_array);
            let count = obj.update_selection(items.as_deref()).len();
            return_string(
                ppsz_name,
                &config().resolved_language().convert_title(count),
            )
        }
        Some(SubCommandTarget::Format(format)) => return_string(ppsz_name, format.display_name()),
        Some(SubCommandTarget::Configure) => {
            return_string(ppsz_name, config().resolved_language().configure_title())
        }
    }
}

unsafe extern "system" fn cmd_get_icon(
    this: *mut c_void,
    _psi_item_array: *mut c_void,
    ppsz_icon: *mut PWSTR,
) -> HRESULT {
    if ppsz_icon.is_null() {
        return E_POINTER;
    }
    *ppsz_icon = PWSTR::null();
    if (*object!(this, vtbl_explorer_command)).target.is_some() {
        return E_NOTIMPL;
    }
    let dir = crate::module_dir().unwrap_or_else(crate::default_install_dir);
    let ico_path = dir.join("app.ico");
    if ico_path.exists() {
        return_string(ppsz_icon, &ico_path.display().to_string())
    } else {
        let exe = dir.join("img-converter.exe");
        return_string(ppsz_icon, &format!("{},0", exe.display()))
    }
}

unsafe extern "system" fn cmd_get_tooltip(
    this: *mut c_void,
    _psi_item_array: *mut c_void,
    ppsz_infotip: *mut PWSTR,
) -> HRESULT {
    if ppsz_infotip.is_null() {
        return E_POINTER;
    }
    let lang = config().resolved_language();
    let tip = match (*object!(this, vtbl_explorer_command)).target {
        None => lang.root_tooltip(),
        Some(SubCommandTarget::Format(format)) => format.display_name(),
        Some(SubCommandTarget::Configure) => lang.configure_tooltip(),
    };
    return_string(ppsz_infotip, tip)
}

unsafe extern "system" fn cmd_get_canonical_name(
    _this: *mut c_void,
    pguid_command_name: *mut GUID,
) -> HRESULT {
    if pguid_command_name.is_null() {
        return E_POINTER;
    }
    *pguid_command_name = crate::CLSID_IMAGE_CONVERTER;
    S_OK
}

unsafe extern "system" fn cmd_get_state(
    this: *mut c_void,
    psi_item_array: *mut c_void,
    _f_ok_to_be_slow: BOOL,
    pdw_cmd_state: *mut u32,
) -> HRESULT {
    if pdw_cmd_state.is_null() {
        return E_POINTER;
    }

    let obj = &*object!(this, vtbl_explorer_command);
    let visible = obj.target == Some(SubCommandTarget::Configure) || {
        let items = borrow::<IShellItemArray>(psi_item_array);
        let mut files = obj.update_selection(items.as_deref());
        if !files.is_empty() {
            *lock(&GLOBAL_SELECTED_FILES) = Some(files.clone());
        } else if let Some(last) = &*lock(&GLOBAL_SELECTED_FILES) {
            files = last.clone();
        }
        let available = get_available_targets_for_files(&files);
        match obj.target {
            Some(SubCommandTarget::Format(format)) => available.contains(&format),
            _ => !available.is_empty(),
        }
    };
    let state = if visible { ECS_ENABLED } else { ECS_HIDDEN };
    *pdw_cmd_state = state.0 as u32;
    S_OK
}

unsafe extern "system" fn cmd_invoke(
    this: *mut c_void,
    psi_item_array: *mut c_void,
    _pbc: *mut c_void,
) -> HRESULT {
    let obj = &*object!(this, vtbl_explorer_command);
    match obj.target {
        None => S_OK,
        Some(SubCommandTarget::Configure) => {
            open_config_file();
            S_OK
        }
        Some(SubCommandTarget::Format(format)) => {
            // Always read the items passed for the conversion itself, and never fall
            // back to the process-wide selection: it may belong to another Explorer
            // window and would convert the wrong files.
            let items = borrow::<IShellItemArray>(psi_item_array);
            let files = get_paths_from_item_array(items.as_deref());
            let result = if files.is_empty() {
                spawn_converter(&obj.selection(), format)
            } else {
                spawn_converter(&files, format)
            };
            result.map_or_else(|e| e.code(), |()| S_OK)
        }
    }
}

unsafe extern "system" fn cmd_get_flags(this: *mut c_void, pdw_flags: *mut u32) -> HRESULT {
    if pdw_flags.is_null() {
        return E_POINTER;
    }
    let is_root = (*object!(this, vtbl_explorer_command)).target.is_none();
    let flags = if is_root {
        ECF_HASSUBCOMMANDS
    } else {
        ECF_DEFAULT
    };
    *pdw_flags = flags.0 as u32;
    S_OK
}

unsafe extern "system" fn cmd_enum_sub_commands(
    this: *mut c_void,
    pp_enum: *mut *mut c_void,
) -> HRESULT {
    if pp_enum.is_null() {
        return E_POINTER;
    }
    *pp_enum = std::ptr::null_mut();

    let obj = &*object!(this, vtbl_explorer_command);
    if obj.target.is_some() {
        return E_NOTIMPL;
    }

    let config = config();
    let targets = ImageFormat::OUTPUT_FORMATS
        .iter()
        .filter(|&&format| config.is_format_enabled(format))
        .map(|&format| SubCommandTarget::Format(format))
        .chain([SubCommandTarget::Configure])
        .collect();

    let mut files = obj.selection();
    if files.is_empty() {
        files = lock(&GLOBAL_SELECTED_FILES).clone().unwrap_or(files);
    }
    create_enum_explorer_command(targets, files, &IEnumExplorerCommand::IID, pp_enum)
}

unsafe extern "system" fn shell_ext_initialize(
    this: *mut c_void,
    _pidl_folder: *const ITEMIDLIST,
    pdtobj: *mut c_void,
    _hkey_prog_id: windows::Win32::System::Registry::HKEY,
) -> HRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(data_obj) = borrow::<IDataObject>(pdtobj) else {
            return E_INVALIDARG;
        };

        let format_etc = FORMATETC {
            cfFormat: CF_HDROP_ID,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };

        let mut medium = match data_obj.GetData(&format_etc) {
            Ok(m) => m,
            Err(_) => return E_FAIL,
        };

        let hglobal = windows::Win32::Foundation::HGLOBAL(medium.u.hGlobal.0);
        let lock_ptr = GlobalLock(hglobal);
        if lock_ptr.is_null() {
            ReleaseStgMedium(&mut medium);
            return E_FAIL;
        }

        let hdrop = HDROP(lock_ptr);
        let file_count = DragQueryFileW(hdrop, 0xFFFFFFFF, None);
        let mut paths = Vec::with_capacity(file_count as usize);

        for i in 0..file_count {
            let len = DragQueryFileW(hdrop, i, None);
            if len > 0 {
                let mut buffer = vec![0u16; (len + 1) as usize];
                DragQueryFileW(hdrop, i, Some(&mut buffer));
                let path_str = String::from_utf16_lossy(&buffer[..len as usize]);
                paths.push(PathBuf::from(path_str));
            }
        }

        let _ = GlobalUnlock(hglobal);
        ReleaseStgMedium(&mut medium);

        *lock(&(*object!(this, vtbl_shell_ext_init)).selected_files) = paths.into();
        S_OK
    }));

    result.unwrap_or(E_FAIL)
}

unsafe extern "system" fn context_menu_query_context_menu(
    this: *mut c_void,
    hmenu: HMENU,
    index_menu: u32,
    id_cmd_first: u32,
    _id_cmd_last: u32,
    u_flags: u32,
) -> HRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if (u_flags & CMF_DEFAULTONLY) != 0 {
            return S_OK;
        }

        let obj = &*object!(this, vtbl_context_menu);
        let files = obj.selection();
        let targets = get_available_targets_for_files(&files);
        if targets.is_empty() {
            return S_OK;
        }
        let Ok(submenu) = CreatePopupMenu() else {
            return E_FAIL;
        };

        let insert = |menu: HMENU, index: u32, text: &str, mut item: MENUITEMINFOW| {
            let mut text = wide(text);
            item.cbSize = std::mem::size_of::<MENUITEMINFOW>() as u32;
            item.dwTypeData = PWSTR(text.as_mut_ptr());
            let _ = InsertMenuItemW(menu, index, true, &item);
        };
        let command = |id: usize| MENUITEMINFOW {
            fMask: MIIM_STRING | MIIM_ID,
            wID: id_cmd_first + id as u32,
            ..Default::default()
        };

        let count = targets.len();
        let lang = config().resolved_language();
        for (id, target) in targets.iter().enumerate() {
            insert(submenu, id as u32, target.display_name(), command(id));
        }
        let separator = MENUITEMINFOW {
            fMask: MIIM_FTYPE,
            fType: MFT_SEPARATOR,
            ..Default::default()
        };
        insert(submenu, count as u32, "", separator);
        insert(
            submenu,
            count as u32 + 1,
            lang.configure_title(),
            command(count),
        );

        // The submenu parent needs no command ID (assigning one would collide with
        // the first format item).
        let icon = get_app_icon_bitmap();
        let mut root = MENUITEMINFOW {
            fMask: MIIM_STRING | MIIM_SUBMENU,
            hSubMenu: submenu,
            hbmpItem: icon,
            ..Default::default()
        };
        if !icon.0.is_null() {
            root.fMask |= MIIM_BITMAP;
        }
        insert(hmenu, index_menu, &lang.convert_title(files.len()), root);

        *lock(&obj.sub_commands) = targets;

        // Number of command IDs used (formats + configure).
        HRESULT(((count + 1) as i32) & 0xFFFF)
    }));

    result.unwrap_or(E_FAIL)
}

unsafe extern "system" fn context_menu_invoke_command(
    this: *mut c_void,
    pici: *const CMINVOKECOMMANDINFO,
) -> HRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if pici.is_null() {
            return E_INVALIDARG;
        }

        // Above 0xFFFF it is a pointer to a verb name, not a command ID.
        let id = (*pici).lpVerb.0 as usize;
        if id > 0xFFFF {
            return E_NOTIMPL;
        }

        let obj = &*object!(this, vtbl_context_menu);
        let (count, target) = {
            let formats = lock(&obj.sub_commands);
            (formats.len(), formats.get(id).copied())
        };
        match target {
            Some(format) => {
                spawn_converter(&obj.selection(), format).map_or_else(|e| e.code(), |()| S_OK)
            }
            None if id == count => {
                open_config_file();
                S_OK
            }
            None => E_FAIL,
        }
    }));

    result.unwrap_or(E_FAIL)
}

unsafe extern "system" fn context_menu_get_command_string(
    _this: *mut c_void,
    _id_cmd: usize,
    _u_type: u32,
    _p_reserved: *const u32,
    _psz_name: PSTR,
    _cch_max: u32,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn context_menu_handle_menu_msg(
    _this: *mut c_void,
    _u_msg: u32,
    _w_param: WPARAM,
    _l_param: LPARAM,
) -> HRESULT {
    S_OK
}

unsafe extern "system" fn context_menu_handle_menu_msg2(
    _this: *mut c_void,
    _u_msg: u32,
    _w_param: WPARAM,
    _l_param: LPARAM,
    _pl_result: *mut LRESULT,
) -> HRESULT {
    S_OK
}
