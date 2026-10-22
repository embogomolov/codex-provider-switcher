use crate::{app::Stamp, engine::Result};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

pub fn clipboard_text() -> Result<String> {
    use windows_sys::Win32::System::{
        DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        },
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Ole::CF_UNICODETEXT,
    };
    unsafe {
        for attempt in 0..5 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                break;
            }
            if attempt == 4 {
                return Err(std::io::Error::last_os_error().into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let result = (|| -> Result<String> {
            if IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) == 0 {
                return Ok(String::new());
            }
            let handle = GetClipboardData(u32::from(CF_UNICODETEXT));
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let size = GlobalSize(handle);
            if size < 2 || size > isize::MAX as usize {
                return Err("Invalid clipboard text size".into());
            }
            let pointer = GlobalLock(handle);
            if pointer.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            let text = std::slice::from_raw_parts(pointer.cast::<u16>(), size / 2);
            let result = match text.iter().position(|&c| c == 0) {
                Some(end) => String::from_utf16(&text[..end]).map_err(Into::into),
                None => Err("Clipboard text is not terminated".into()),
            };
            GlobalUnlock(handle);
            result
        })();
        CloseClipboard();
        result
    }
}

pub fn codex_pids() -> Result<Vec<u32>> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_NO_MORE_FILES, GetLastError, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::*,
    };
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &mut entry);
        let mut pids = vec![];
        while more != 0 {
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            if super::is_codex_executable(
                String::from_utf16_lossy(&entry.szExeFile[..end]).as_bytes(),
            ) {
                pids.push(entry.th32ProcessID);
            }
            more = Process32NextW(snapshot, &mut entry);
        }
        let error = GetLastError();
        CloseHandle(snapshot);
        if error != ERROR_NO_MORE_FILES {
            return Err(std::io::Error::from_raw_os_error(error as i32).into());
        }
        Ok(pids)
    }
}

pub fn replace(src: &Path, dst: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let a: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let b: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe {
        MoveFileExW(
            a.as_ptr(),
            b.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
pub fn stamp_file(f: &File) -> Result<Stamp> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let ns = |v: windows_sys::Win32::Foundation::FILETIME| -> Result<i64> {
        let ticks = ((v.dwHighDateTime as u64) << 32) | v.dwLowDateTime as u64;
        Ok(((ticks as i128 - 116_444_736_000_000_000) * 100).try_into()?)
    };
    Ok(Stamp {
        size: ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64,
        mtime: ns(info.ftLastWriteTime)?,
        atime: ns(info.ftLastAccessTime)?,
        links: info.nNumberOfLinks as u64,
    })
}
pub fn available_space(path: &Path) -> Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0;
    if unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(available)
}

pub fn volume(path: &Path) -> Result<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut mount = vec![0u16; 32768];
    if unsafe { GetVolumePathNameW(path.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    mount.truncate(
        mount
            .iter()
            .position(|&c| c == 0)
            .ok_or("Invalid volume path")?,
    );
    Ok(std::ffi::OsString::from_wide(&mount).into())
}

pub fn is_sparse(file: &File) -> Result<bool> {
    use std::os::windows::fs::MetadataExt;
    Ok(file.metadata()?.file_attributes() & 0x200 != 0)
}

pub fn sparse(file: &File, enabled: bool) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{
        IO::DeviceIoControl,
        Ioctl::{FILE_SET_SPARSE_BUFFER, FSCTL_SET_SPARSE},
    };
    let state = FILE_SET_SPARSE_BUFFER { SetSparse: enabled };
    let mut returned = 0;
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            (&state as *const FILE_SET_SPARSE_BUFFER).cast(),
            std::mem::size_of_val(&state) as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn allocated_bytes(path: &Path) -> Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{GetLastError, SetLastError},
        Storage::FileSystem::GetCompressedFileSizeW,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut high = 0;
    unsafe { SetLastError(0) };
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == u32::MAX && unsafe { GetLastError() } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((u64::from(high) << 32) | u64::from(low))
}

pub fn discard(file: &File, begin: u64, end: u64) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::{
        IO::DeviceIoControl,
        Ioctl::{FILE_ZERO_DATA_INFORMATION, FSCTL_SET_ZERO_DATA},
    };
    if begin >= end {
        return Ok(());
    }
    let range = FILE_ZERO_DATA_INFORMATION {
        FileOffset: begin.try_into()?,
        BeyondFinalZero: end.try_into()?,
    };
    let mut returned = 0;
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_ZERO_DATA,
            (&range as *const FILE_ZERO_DATA_INFORMATION).cast(),
            std::mem::size_of_val(&range) as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn allocation_unit(file: &File) -> Result<u64> {
    use std::os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::AsRawHandle,
    };
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceW, GetFinalPathNameByHandleW};
    let mut name = vec![0u16; 32768];
    let count = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            name.as_mut_ptr(),
            name.len() as u32,
            0,
        )
    };
    if count == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if count as usize >= name.len() {
        return Err("Allocation-unit path exceeds native limit".into());
    }
    name.truncate(count as usize);
    let root = volume(Path::new(&std::ffi::OsString::from_wide(&name)))?;
    let root: Vec<_> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut sectors, mut bytes, mut free, mut total) = (0, 0, 0, 0);
    if unsafe {
        GetDiskFreeSpaceW(
            root.as_ptr(),
            &mut sectors,
            &mut bytes,
            &mut free,
            &mut total,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    let unit = u64::from(sectors) * u64::from(bytes);
    if unit == 0 {
        return Err("Empty filesystem allocation unit".into());
    }
    Ok(unit)
}

pub fn space_diagnostics(path: &Path) -> serde_json::Value {
    use serde_json::json;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    let returned =
        unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, &mut total, &mut free) };
    let error = (returned == 0).then(std::io::Error::last_os_error);
    let mut result = json!({
        "api":"GetDiskFreeSpaceExW","return_value":returned,
        "path_utf16":path,
        "available_bytes":(returned != 0).then_some(available),
        "total_bytes":(returned != 0).then_some(total),
        "total_free_bytes":(returned != 0).then_some(free),
        "error_code":error.as_ref().and_then(|e|e.raw_os_error()),
        "error":error.map(|e|e.to_string()),
    });
    let mut mount = vec![0u16; 32768];
    let returned =
        unsafe { GetVolumePathNameW(path.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) };
    if returned == 0 {
        let error = std::io::Error::last_os_error();
        result["mount"] = json!({"return_value":returned,"error_code":error.raw_os_error(),"error":error.to_string()});
    } else {
        let name = String::from_utf16_lossy(
            &mount[..mount.iter().position(|&c| c == 0).unwrap_or(mount.len())],
        );
        result["mount"] = json!({"return_value":returned,"path":name});
        let mut guid = [0u16; 64];
        let returned = unsafe {
            GetVolumeNameForVolumeMountPointW(mount.as_ptr(), guid.as_mut_ptr(), guid.len() as u32)
        };
        result["volume_name"] = if returned != 0 {
            json!({"return_value":returned,"name":String::from_utf16_lossy(&guid[..guid.iter().position(|&c|c==0).unwrap_or(guid.len())])})
        } else {
            let error = std::io::Error::last_os_error();
            json!({"return_value":returned,"error_code":error.raw_os_error(),"error":error.to_string()})
        };
    }
    result
}

pub fn process_diagnostics() -> serde_json::Value {
    use serde_json::json;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE},
        Storage::FileSystem::GetDiskFreeSpaceExW,
        System::Diagnostics::ToolHelp::*,
    };
    unsafe {
        let snapshot =
            CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, std::process::id());
        if snapshot == INVALID_HANDLE_VALUE {
            let error = std::io::Error::last_os_error();
            return json!({"error_code":error.raw_os_error(),"error":error.to_string()});
        }
        let mut entry = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Module32FirstW(snapshot, &mut entry);
        let mut modules = vec![];
        while more != 0 {
            let end = entry
                .szExePath
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExePath.len());
            modules.push(json!({"path":String::from_utf16_lossy(&entry.szExePath[..end]),"base":format!("{:#x}",entry.modBaseAddr as usize),"size":entry.modBaseSize}));
            more = Module32NextW(snapshot, &mut entry);
        }
        let error = std::io::Error::last_os_error();
        CloseHandle(snapshot);
        json!({"modules":modules,"enumeration_error":(error.raw_os_error()!=Some(ERROR_NO_MORE_FILES as i32)).then(||error.to_string()),"GetDiskFreeSpaceExW_address":format!("{:#x}",GetDiskFreeSpaceExW as *const () as usize)})
    }
}
