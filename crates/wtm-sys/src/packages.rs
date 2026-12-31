//! App packages (Microsoft Store and MSIX) of the current user: which
//! version is installed, where its files are and the texts its manifest only
//! refers to.

use std::path::PathBuf;

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::Storage::Packaging::Appx::{
    GetPackagePathByFullName, GetPackagesByPackageFamily, PackagePathType,
    PackagePathType_Effective,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::Shell::SHLoadIndirectString;
use windows::core::{PCWSTR, PWSTR, s, w};

/// Longest folder or text read.
const MAX_CHARS: usize = 1024;
/// Most packages of one family considered, and the room for their names.
const MAX_PACKAGES: u32 = 64;
const MAX_NAMES: u32 = 64 * 1024;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// The text before the first NUL of a fixed UTF-16 buffer.
fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    crate::utf16_lossy(&buf[..end])
}

/// The full names of the packages of `family` installed for the current
/// user, normally one. Versions left over from an update are not among them.
pub fn installed(family: &str) -> Vec<String> {
    let family = to_wide(family);
    let family = PCWSTR(family.as_ptr());
    let (mut count, mut len) = (0u32, 0u32);
    // SAFETY: `family` ends in NUL; without buffers only the sizes are written.
    let sizes = unsafe { GetPackagesByPackageFamily(family, &mut count, None, &mut len, None) };
    if sizes != ERROR_INSUFFICIENT_BUFFER || count > MAX_PACKAGES || len > MAX_NAMES {
        return Vec::new();
    }
    let mut names = vec![PWSTR::null(); count as usize];
    let mut buffer = vec![0u16; len as usize];
    // SAFETY: `names` and `buffer` are writable for the sizes passed in.
    let found = unsafe {
        GetPackagesByPackageFamily(
            family,
            &mut count,
            Some(names.as_mut_ptr()),
            &mut len,
            Some(PWSTR(buffer.as_mut_ptr())),
        )
    };
    if found != ERROR_SUCCESS {
        return Vec::new();
    }
    names
        .iter()
        .take(count as usize)
        .filter(|name| !name.is_null())
        // SAFETY: on success each name points to NUL-terminated text in `buffer`.
        .filter_map(|name| unsafe { name.to_string() }.ok())
        .collect()
}

/// The folder a package was installed to, which holds its manifest.
pub fn folder(full_name: &str) -> Option<PathBuf> {
    let name = to_wide(full_name);
    folder_from(|len, buffer| {
        // SAFETY: `name` ends in NUL; `buffer` is writable for `len` characters.
        unsafe { GetPackagePathByFullName(PCWSTR(name.as_ptr()), len, Some(buffer)) }
    })
}

/// The folder a package runs its programs from. Usually [`folder`]; an app
/// may keep them in a folder of its own outside the package.
pub fn program_folder(full_name: &str) -> Option<PathBuf> {
    let Some(path_by_type) = path_by_type() else {
        // Before Windows 10 1903 a package's programs are always inside it.
        return folder(full_name);
    };
    let name = to_wide(full_name);
    folder_from(|len, buffer| {
        // SAFETY: `name` ends in NUL; `buffer` is writable for `len` characters.
        unsafe {
            path_by_type(
                PCWSTR(name.as_ptr()),
                PackagePathType_Effective,
                len,
                buffer,
            )
        }
    })
    .or_else(|| folder(full_name))
}

fn folder_from(read: impl FnOnce(&mut u32, PWSTR) -> WIN32_ERROR) -> Option<PathBuf> {
    let mut buffer = [0u16; MAX_CHARS];
    let mut len = buffer.len() as u32;
    let found = read(&mut len, PWSTR(buffer.as_mut_ptr()));
    let path = from_wide(&buffer);
    (found == ERROR_SUCCESS && !path.is_empty()).then(|| path.into())
}

type PathByType =
    unsafe extern "system" fn(PCWSTR, PackagePathType, *mut u32, PWSTR) -> WIN32_ERROR;

/// `GetPackagePathByFullName2`, looked up only when asked for: Windows 10
/// 1809 does not have it, and an import would keep the program from starting
/// there.
fn path_by_type() -> Option<PathByType> {
    static FOUND: std::sync::OnceLock<Option<PathByType>> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        // SAFETY: a system DLL, searched only in System32 and never freed, so
        // its function stays valid. The signature is the documented one.
        unsafe {
            let dll =
                LoadLibraryExW(w!("kernelbase.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let f = GetProcAddress(dll, s!("GetPackagePathByFullName2"))?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                PathByType,
            >(f))
        }
    })
}

/// The text a package's manifest refers to as `ms-resource://…`, in the
/// user's language.
pub fn resource_text(full_name: &str, reference: &str) -> Option<String> {
    let source = to_wide(&format!("@{{{full_name}?{reference}}}"));
    let mut buffer = [0u16; MAX_CHARS];
    // SAFETY: `source` ends in NUL; `buffer` is writable for its length.
    unsafe { SHLoadIndirectString(PCWSTR(source.as_ptr()), &mut buffer, None) }.ok()?;
    let text = from_wide(&buffer).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_packages_have_nothing() {
        for family in ["", "RustWTM.Test_0123456789abc", "not a family"] {
            assert!(installed(family).is_empty(), "{family}");
        }
        let full = "RustWTM.Test_1.0.0.0_x64__0123456789abc";
        assert_eq!(folder(full), None);
        assert_eq!(program_folder(full), None);
        assert_eq!(resource_text(full, "ms-resource://RustWTM.Test/a"), None);
    }

    #[test]
    fn a_folder_needs_success_and_a_path() {
        let write = |text: &str, code| {
            folder_from(|len, buffer| {
                let wide = to_wide(text);
                assert!(wide.len() <= *len as usize);
                // SAFETY: `buffer` holds `len` characters, checked above.
                unsafe { std::ptr::copy_nonoverlapping(wide.as_ptr(), buffer.0, wide.len()) };
                code
            })
        };
        assert_eq!(write(r"C:\Apps", ERROR_SUCCESS), Some(r"C:\Apps".into()));
        assert_eq!(write("", ERROR_SUCCESS), None);
        assert_eq!(write(r"C:\Apps", ERROR_INSUFFICIENT_BUFFER), None);
    }
}
