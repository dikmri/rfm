use std::ffi::OsString;
use std::io::{self, Read};
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile, STGM_READ,
};
use windows::Win32::System::SystemServices::{SFGAO_FILESYSTEM, SFGAO_FOLDER};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    IDO_SHGIOI_LINK, IShellItem, IShellLinkDataList, IShellLinkW, SHCreateItemFromIDList,
    SIGDN_FILESYSPATH, SLDF_RUNAS_USER, SLR_NO_UI, SLR_NOSEARCH, SLR_NOTRACK, SLR_NOUPDATE,
    ShellLink,
};
use windows::core::{Interface, PCWSTR};
use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, HGLOBAL, HWND, SetLastError};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::{CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_MOVE};
use windows_sys::Win32::UI::Controls::HIMAGELIST;
use windows_sys::Win32::UI::Shell::{
    DROPFILES, DragQueryFileW, FO_DELETE, FOF_ALLOWUNDO, SEE_MASK_DOENVSUBST, SEE_MASK_IDLIST,
    SEE_MASK_INVOKEIDLIST, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SHFILEINFOW, SHFILEOPSTRUCTW,
    SHFileOperationW, SHGFI_ADDOVERLAYS, SHGFI_ICON, SHGFI_OVERLAYINDEX, SHGFI_PIDL,
    SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
    SHGetIconOverlayIndexW, Shell_GetCachedImageIndexW, ShellExecuteExW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, SW_SHOWNORMAL};

fn last_error(operation: &str) -> io::Error {
    let code = unsafe { GetLastError() };
    if code == 0 {
        io::Error::other(tr_format!(
            "{operation} に失敗しました。",
            "{operation} failed."
        ))
    } else {
        let source = io::Error::from_raw_os_error(code as i32);
        io::Error::new(
            source.kind(),
            format!("{operation}: {source} (Win32 {code})"),
        )
    }
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut text: Vec<u16> = path.as_os_str().encode_wide().collect();
    if text.is_empty() || text.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "パスが空か、NUL 文字を含んでいます。",
                "The path is empty or contains a NUL character."
            ),
        ));
    }
    text.push(0);
    Ok(text)
}

// Shell file lists use absolute paths and an additional NUL after the last entry.
fn path_list(paths: &[PathBuf]) -> io::Result<Vec<u16>> {
    let mut list = Vec::new();
    for path in paths {
        let absolute = std::path::absolute(path)?;
        list.extend(wide_path(&absolute)?);
    }
    if list.is_empty() {
        list.push(0);
    }
    list.push(0);
    Ok(list)
}

fn shortcut_error(error: windows::core::Error) -> io::Error {
    io::Error::other(tr_format!(
        "ショートカットを読み取れません: {error}",
        "Could not read the shortcut: {error}"
    ))
}

pub fn is_shortcut_extension(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("lnk") || extension.eq_ignore_ascii_case("link")
    })
}

fn has_shell_link_header(path: &Path) -> io::Result<bool> {
    let mut header = [0u8; 20];
    match std::fs::File::open(path)?.read_exact(&mut header) {
        Ok(()) => Ok(header
            == [
                0x4c, 0, 0, 0, 0x01, 0x14, 0x02, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46,
            ]),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

// The caller owns an STA (the UI already initialized OLE). Loading a .link
// through IPersistFile validates its contents, not its unregistered extension.
fn load_shortcut(path: &Path) -> io::Result<Option<IShellLinkW>> {
    if !is_shortcut_extension(path) {
        return Ok(None);
    }
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("link"))
        && !has_shell_link_header(path)?
    {
        return Ok(None);
    }
    let text = wide_path(path)?;
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
        .map_err(shortcut_error)?;
    let persist: IPersistFile = link.cast().map_err(shortcut_error)?;
    unsafe { persist.Load(PCWSTR(text.as_ptr()), STGM_READ) }.map_err(shortcut_error)?;
    Ok(Some(link))
}

struct Pidl(*mut ITEMIDLIST);

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

// Resolve only for opening. Never rewrite Entry.path or save the resolved link:
// all file operations must continue to act on the original shortcut.
pub fn folder_shortcut_target(path: &Path) -> io::Result<Option<PathBuf>> {
    let Some(link) = load_shortcut(path)? else {
        return Ok(None);
    };
    unsafe {
        link.Resolve(
            windows::Win32::Foundation::HWND::default(),
            (SLR_NO_UI | SLR_NOSEARCH | SLR_NOTRACK | SLR_NOUPDATE).0 as u32,
        )
    }
    .map_err(shortcut_error)?;
    let pidl = Pidl(unsafe { link.GetIDList() }.map_err(shortcut_error)?);
    if pidl.0.is_null() {
        return Ok(None);
    }
    let item: IShellItem = unsafe { SHCreateItemFromIDList(pidl.0) }.map_err(shortcut_error)?;
    let required = SFGAO_FILESYSTEM | SFGAO_FOLDER;
    let attributes = unsafe { item.GetAttributes(required) }.map_err(shortcut_error)?;
    if attributes.0 & required.0 != required.0 {
        // Files, applications and non-filesystem Shell targets belong to ShellExecute.
        return Ok(None);
    }
    let text = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.map_err(shortcut_error)?;
    if text.is_null() {
        return Err(io::Error::other(tr!(
            "ショートカットのリンク先パスを取得できません。",
            "Could not get the shortcut target path."
        )));
    }
    let target = PathBuf::from(unsafe { OsString::from_wide(text.as_wide()) });
    unsafe { CoTaskMemFree(Some(text.0.cast())) };
    Ok(std::fs::metadata(&target)?.is_dir().then_some(target))
}

pub struct ShortcutInfo {
    pub icon: i32,
    pub overlay: u32,
}

// Shortcut artwork is per item, never per extension. Call on a background STA,
// like folder_icon_index: loading icons may invoke slow shell extensions.
pub fn shortcut_info(path: &Path) -> Option<ShortcutInfo> {
    if !is_shortcut_extension(path) {
        return None;
    }
    let standard = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("lnk"));
    let loaded = if standard {
        None
    } else {
        load_shortcut(path).ok().flatten()
    };
    if !standard && loaded.is_none() {
        return None;
    }
    let mut icon = -1;
    let mut overlay = 0;
    if standard {
        let wide = wide_path(path).ok()?;
        let mut info = SHFILEINFOW::default();
        let result = unsafe {
            SHGetFileInfoW(
                wide.as_ptr(),
                0,
                &mut info,
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX
                    | SHGFI_SMALLICON
                    | SHGFI_ICON
                    | SHGFI_ADDOVERLAYS
                    | SHGFI_OVERLAYINDEX,
            )
        };
        // SHGFI_ICON is required for overlays even though we draw from the
        // borrowed system image list. Its separate HICON belongs to this call.
        if !info.hIcon.is_null() {
            unsafe { DestroyIcon(info.hIcon) };
        }
        if result != 0 {
            icon = info.iIcon & 0x00ff_ffff;
            overlay = (info.iIcon as u32 >> 24) & 0xff;
        }
    }
    if !standard {
        let link = loaded.as_ref()?;
        let mut location = [0u16; 260];
        let mut index = 0;
        if unsafe { link.GetIconLocation(&mut location, &mut index) }.is_ok() && location[0] != 0 {
            let cached = unsafe { Shell_GetCachedImageIndexW(location.as_ptr(), index, 0) };
            if cached >= 0 {
                icon = cached;
            }
        } else if let Ok(raw) = unsafe { link.GetIDList() } {
            let pidl = Pidl(raw);
            if !pidl.0.is_null() {
                let mut target = SHFILEINFOW::default();
                if unsafe {
                    SHGetFileInfoW(
                        pidl.0.cast(),
                        0,
                        &mut target,
                        size_of::<SHFILEINFOW>() as u32,
                        SHGFI_PIDL | SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
                    )
                } != 0
                {
                    icon = target.iIcon;
                }
            }
        }
    }
    if icon < 0 {
        icon = icon_index(Path::new("shortcut.lnk"), false);
    }
    if overlay == 0 {
        let index = unsafe { SHGetIconOverlayIndexW(null(), IDO_SHGIOI_LINK as i32) };
        if index > 0 {
            overlay = index as u32;
        }
    }
    Some(ShortcutInfo {
        icon,
        overlay: (overlay << 8) & 0x0f00,
    })
}

pub fn open(path: &Path) -> io::Result<()> {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("link"))
        && let Some(link) = load_shortcut(path)?
    {
        // .link has no Windows association. Launch its resolved target while
        // retaining the Shell Link's arguments, working directory and show mode.
        unsafe {
            link.Resolve(
                windows::Win32::Foundation::HWND::default(),
                (SLR_NO_UI | SLR_NOSEARCH | SLR_NOTRACK | SLR_NOUPDATE).0 as u32,
            )
        }
        .map_err(shortcut_error)?;
        let pidl = Pidl(unsafe { link.GetIDList() }.map_err(shortcut_error)?);
        if pidl.0.is_null() {
            return Err(io::Error::other(tr!(
                "ショートカットのリンク先を取得できません。",
                "Could not get the shortcut target."
            )));
        }
        // Shell Link arguments can exceed MAX_PATH; do not silently truncate
        // either them or an extended-length working directory.
        let mut arguments = [0u16; 32768];
        let mut directory = [0u16; 32768];
        unsafe { link.GetArguments(&mut arguments) }.map_err(shortcut_error)?;
        unsafe { link.GetWorkingDirectory(&mut directory) }.map_err(shortcut_error)?;
        let show = unsafe { link.GetShowCmd() }.map_err(shortcut_error)?;
        let data: IShellLinkDataList = link.cast().map_err(shortcut_error)?;
        let flags = unsafe { data.GetFlags() }.map_err(shortcut_error)?;
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_IDLIST | SEE_MASK_NOASYNC | SEE_MASK_DOENVSUBST,
            lpIDList: pidl.0.cast(),
            lpVerb: if flags & SLDF_RUNAS_USER.0 as u32 != 0 {
                windows_sys::w!("runas")
            } else {
                null()
            },
            lpParameters: arguments.as_ptr(),
            lpDirectory: if directory[0] == 0 {
                null()
            } else {
                directory.as_ptr()
            },
            nShow: show.0,
            ..Default::default()
        };
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            return Err(last_error(tr!("ショートカットを開く", "Open shortcut")));
        }
        return Ok(());
    }
    let path = wide_path(path)?;
    unsafe {
        SetLastError(0);
        let result = ShellExecuteW(
            null_mut(),
            null(),
            path.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        ) as isize;
        if result <= 32 {
            let error = last_error(tr!("ファイルを開く", "Open file"));
            return Err(io::Error::new(
                error.kind(),
                format!("{error} (ShellExecuteW {result})"),
            ));
        }
    }
    Ok(())
}

pub fn properties(owner: HWND, path: &Path) -> io::Result<()> {
    let path = wide_path(path)?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC,
        hwnd: owner,
        lpVerb: windows_sys::w!("properties"),
        lpFile: path.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(last_error(tr!("プロパティを表示", "Show properties")));
    }
    Ok(())
}

pub fn recycle(owner: HWND, paths: &[PathBuf]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let list = path_list(paths)?;
    let mut operation = SHFILEOPSTRUCTW {
        hwnd: owner,
        wFunc: FO_DELETE,
        pFrom: list.as_ptr(),
        fFlags: FOF_ALLOWUNDO as u16,
        ..Default::default()
    };
    let result = unsafe { SHFileOperationW(&mut operation) };
    if operation.fAnyOperationsAborted != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            tr!(
                "ごみ箱への移動がキャンセルされました。",
                "Moving to the Recycle Bin was canceled."
            ),
        ));
    }
    if result != 0 {
        // SHFileOperation returns its own error codes, not GetLastError values.
        return Err(io::Error::other(tr_format!(
            "ごみ箱への移動に失敗しました (SHFileOperationW 0x{result:04X})。",
            "Could not move to the Recycle Bin (SHFileOperationW 0x{result:04X})."
        )));
    }
    Ok(())
}

struct Clipboard;

impl Clipboard {
    fn open(owner: HWND) -> io::Result<Self> {
        if unsafe { OpenClipboard(owner) } == 0 {
            return Err(last_error(tr!("クリップボードを開く", "Open clipboard")));
        }
        Ok(Self)
    }

    fn empty(&self) -> io::Result<()> {
        if unsafe { EmptyClipboard() } == 0 {
            return Err(last_error(tr!(
                "クリップボードを空にする",
                "Empty clipboard"
            )));
        }
        Ok(())
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

struct GlobalBlock(HGLOBAL);

impl GlobalBlock {
    fn allocate(bytes: usize) -> io::Result<Self> {
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes) };
        if handle.is_null() {
            return Err(last_error(tr!(
                "クリップボード用メモリを確保",
                "Allocate clipboard memory"
            )));
        }
        Ok(Self(handle))
    }

    fn publish(mut self, format: u32) -> io::Result<()> {
        if unsafe { SetClipboardData(format, self.0) }.is_null() {
            return Err(last_error(tr!(
                "クリップボードに書き込む",
                "Write to clipboard"
            )));
        }
        // A successful SetClipboardData transfers ownership to Windows.
        self.0 = null_mut();
        Ok(())
    }
}

impl Drop for GlobalBlock {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}

struct GlobalLockGuard {
    handle: HGLOBAL,
    pointer: *mut u8,
}

impl GlobalLockGuard {
    fn new(handle: HGLOBAL) -> io::Result<Self> {
        let pointer = unsafe { GlobalLock(handle) }.cast::<u8>();
        if pointer.is_null() {
            return Err(last_error(tr!(
                "クリップボード用メモリをロック",
                "Lock clipboard memory"
            )));
        }
        Ok(Self { handle, pointer })
    }
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        unsafe { GlobalUnlock(self.handle) };
    }
}

fn drop_effect_format() -> io::Result<u32> {
    let format = unsafe { RegisterClipboardFormatW(windows_sys::w!("Preferred DropEffect")) };
    if format == 0 {
        return Err(last_error(tr!(
            "ファイル操作用クリップボード形式を登録",
            "Register file operation clipboard format"
        )));
    }
    Ok(format)
}

pub fn set_clipboard(owner: HWND, paths: &[PathBuf], cut: bool) -> io::Result<()> {
    if owner.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "クリップボードの所有者ウィンドウが必要です。",
                "A clipboard owner window is required."
            ),
        ));
    }
    if paths.is_empty() {
        return clear_clipboard(owner);
    }
    let list = path_list(paths)?;
    let bytes = list
        .len()
        .checked_mul(size_of::<u16>())
        .and_then(|bytes| bytes.checked_add(size_of::<DROPFILES>()))
        .ok_or_else(|| {
            io::Error::other(tr!(
                "クリップボードのデータが大きすぎます。",
                "The clipboard data is too large."
            ))
        })?;
    let files = GlobalBlock::allocate(bytes)?;
    {
        let lock = GlobalLockGuard::new(files.0)?;
        let header = DROPFILES {
            pFiles: size_of::<DROPFILES>() as u32,
            fWide: 1,
            ..Default::default()
        };
        unsafe {
            lock.pointer.cast::<DROPFILES>().write_unaligned(header);
            std::ptr::copy_nonoverlapping(
                list.as_ptr().cast::<u8>(),
                lock.pointer.add(size_of::<DROPFILES>()),
                list.len() * size_of::<u16>(),
            );
        }
    }
    let effect_format = drop_effect_format()?;
    let effect = GlobalBlock::allocate(size_of::<u32>())?;
    {
        let lock = GlobalLockGuard::new(effect.0)?;
        unsafe {
            lock.pointer.cast::<u32>().write_unaligned(if cut {
                DROPEFFECT_MOVE
            } else {
                DROPEFFECT_COPY
            });
        }
    }
    let clipboard = Clipboard::open(owner)?;
    clipboard.empty()?;
    files.publish(CF_HDROP as u32)?;
    if let Err(error) = effect.publish(effect_format) {
        // Never leave a cut operation advertised as a copy after partial failure.
        let _ = clipboard.empty();
        return Err(error);
    }
    Ok(())
}

pub fn get_clipboard(owner: HWND) -> io::Result<(Vec<PathBuf>, bool)> {
    let effect_format = drop_effect_format()?;
    let _clipboard = Clipboard::open(owner)?;
    if unsafe { IsClipboardFormatAvailable(CF_HDROP as u32) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            tr!(
                "クリップボードにファイルがありません。",
                "The clipboard contains no files."
            ),
        ));
    }
    let files = unsafe { GetClipboardData(CF_HDROP as u32) };
    if files.is_null() {
        return Err(last_error(tr!(
            "クリップボードからファイルを取得",
            "Get files from clipboard"
        )));
    }
    // DragQueryFileW also converts an ANSI DROPFILES list to Unicode.
    // The HDROP belongs to the clipboard: neither DragFinish nor GlobalFree applies.
    let count = unsafe { DragQueryFileW(files, u32::MAX, null_mut(), 0) };
    let mut paths = Vec::new();
    for index in 0..count {
        let length = unsafe { DragQueryFileW(files, index, null_mut(), 0) };
        if length == 0 || length == u32::MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "クリップボードのパスが不正です。",
                    "The clipboard path is invalid."
                ),
            ));
        }
        let mut text = vec![0u16; length as usize + 1];
        let copied = unsafe { DragQueryFileW(files, index, text.as_mut_ptr(), length + 1) };
        if copied != length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "クリップボードのパスを読み取れません。",
                    "Could not read the clipboard path."
                ),
            ));
        }
        paths.push(PathBuf::from(OsString::from_wide(&text[..length as usize])));
    }
    let mut cut = false;
    if unsafe { IsClipboardFormatAvailable(effect_format) } != 0 {
        let effect = unsafe { GetClipboardData(effect_format) };
        if effect.is_null() {
            return Err(last_error(tr!(
                "クリップボードから操作種別を取得",
                "Get operation type from clipboard"
            )));
        }
        if unsafe { GlobalSize(effect) } < size_of::<u32>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(
                    "クリップボードの操作種別が不正です。",
                    "The clipboard operation type is invalid."
                ),
            ));
        }
        let lock = GlobalLockGuard::new(effect)?;
        cut = unsafe { lock.pointer.cast::<u32>().read_unaligned() } & DROPEFFECT_MOVE != 0;
    }
    Ok((paths, cut))
}

pub fn clear_clipboard(owner: HWND) -> io::Result<()> {
    Clipboard::open(owner)?.empty()
}

pub fn system_image_list() -> HIMAGELIST {
    let mut info = SHFILEINFOW::default();
    // This is a borrowed system-owned image list; callers must not destroy it.
    unsafe {
        SHGetFileInfoW(
            windows_sys::w!("file"),
            FILE_ATTRIBUTE_NORMAL,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
        ) as HIMAGELIST
    }
}

pub fn icon_index(path: &Path, directory: bool) -> i32 {
    let Ok(path) = wide_path(path) else {
        return 0;
    };
    let mut info = SHFILEINFOW::default();
    let result = unsafe {
        SHGetFileInfoW(
            path.as_ptr(),
            if directory {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            },
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if result == 0 { 0 } else { info.iIcon }
}

/// Preserves known-folder and desktop.ini artwork instead of guessing by file
/// attributes. Call on a background STA: shell extensions may perform slow I/O.
pub fn folder_icon_index(path: &Path) -> i32 {
    let Ok(wide) = wide_path(path) else {
        return icon_index(path, true);
    };
    let mut info = SHFILEINFOW::default();
    let result = unsafe {
        SHGetFileInfoW(
            wide.as_ptr(),
            0,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
        )
    };
    if result == 0 {
        icon_index(path, true)
    } else {
        info.iIcon
    }
}

pub fn system_large_image_list() -> HIMAGELIST {
    let mut info = SHFILEINFOW::default();
    unsafe {
        SHGetFileInfoW(
            windows_sys::w!("file"),
            FILE_ATTRIBUTE_NORMAL,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
        ) as HIMAGELIST
    }
}

pub fn file_type(path: &Path, directory: bool) -> Vec<u16> {
    let Ok(path) = wide_path(path) else {
        return vec![0];
    };
    let mut info = SHFILEINFOW::default();
    unsafe {
        SHGetFileInfoW(
            path.as_ptr(),
            if directory {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            },
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            windows_sys::Win32::UI::Shell::SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES,
        );
    }
    let length = info
        .szTypeName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szTypeName.len() - 1);
    info.szTypeName[..=length].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            loop {
                let path = std::env::temp_dir().join(format!(
                    "rfm-shortcuts-{}-{}-{}",
                    std::process::id(),
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                    NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
                ));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("temporary directory: {error}"),
                }
            }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn save_link(path: &Path, target: &Path) {
        let link: IShellLinkW =
            unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let target = wide_path(target).unwrap();
        let working = wide_path(path.parent().unwrap()).unwrap();
        let path = wide_path(path).unwrap();
        unsafe {
            link.SetPath(PCWSTR(target.as_ptr())).unwrap();
            link.SetArguments(windows::core::w!("--rfm-shortcut-test \"two words\""))
                .unwrap();
            link.SetWorkingDirectory(PCWSTR(working.as_ptr())).unwrap();
            link.cast::<IPersistFile>()
                .unwrap()
                .Save(PCWSTR(path.as_ptr()), true)
                .unwrap();
        }
    }

    #[test]
    fn folder_shortcuts_resolve_and_keep_file_operations_on_the_link() {
        let _apartment = crate::quick_access::Apartment::sta().unwrap();
        let temp = Temp::new();
        let target = temp.0.join("target folder");
        std::fs::create_dir(&target).unwrap();
        let standard = temp.0.join("folder.lnk");
        let renamed = temp.0.join("folder.link");
        save_link(&standard, &target);
        std::fs::copy(&standard, &renamed).unwrap();

        let target_icon = folder_icon_index(&target);
        for path in [&standard, &renamed] {
            let resolved = folder_shortcut_target(path).unwrap().unwrap();
            assert_eq!(
                std::fs::canonicalize(resolved).unwrap(),
                std::fs::canonicalize(&target).unwrap(),
            );
            let info = shortcut_info(path).unwrap();
            assert_eq!(info.icon, target_icon);
            assert_ne!(info.overlay, 0);
            let entries = crate::fs::list_dir(&temp.0, true).unwrap();
            let entry = entries.iter().find(|entry| entry.path == *path).unwrap();
            assert_eq!(entry.name, path.file_name().unwrap());
            assert!(!entry.is_dir);
        }

        crate::fs::rename(&standard, "renamed.lnk").unwrap();
        assert!(target.is_dir());
        assert!(!standard.exists());
        crate::fs::delete_permanently(&[temp.0.join("renamed.lnk"), renamed]).unwrap();
        assert!(target.is_dir());
    }

    #[test]
    fn application_links_keep_launch_data_and_invalid_links_are_not_reinterpreted() {
        let _apartment = crate::quick_access::Apartment::sta().unwrap();
        let temp = Temp::new();
        let application = temp.0.join("application.lnk");
        save_link(&application, &std::env::current_exe().unwrap());
        let original = std::fs::read(&application).unwrap();
        assert!(folder_shortcut_target(&application).unwrap().is_none());
        assert_eq!(std::fs::read(&application).unwrap(), original);

        let unrelated = temp.0.join("unrelated.link");
        std::fs::write(&unrelated, b"not a Shell Link").unwrap();
        assert!(folder_shortcut_target(&unrelated).unwrap().is_none());
        assert!(shortcut_info(&unrelated).is_none());

        let broken = temp.0.join("broken.lnk");
        let missing = temp.0.join("missing folder");
        std::fs::create_dir(&missing).unwrap();
        save_link(&broken, &missing);
        std::fs::remove_dir(&missing).unwrap();
        assert!(folder_shortcut_target(&broken).is_err());
        let renamed_broken = temp.0.join("broken.link");
        std::fs::copy(&broken, &renamed_broken).unwrap();
        assert!(folder_shortcut_target(&renamed_broken).is_err());

        let corrupt = temp.0.join("corrupt.link");
        std::fs::write(&corrupt, &original[..20]).unwrap();
        assert!(folder_shortcut_target(&corrupt).is_err());
    }
}
