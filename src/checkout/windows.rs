//! Narrow Windows host contract: fixed local NTFS and ordinary DOS names.
use anyhow::{ensure, Context, Result};
use std::{
    env, fs, io, mem,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    ptr::null_mut,
};
use tokio::process::Command;
use windows_sys::Win32::Storage::FileSystem::*;

pub(super) const HOST: &str = "x86_64-pc-windows-msvc";
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn open_metadata(p: &Path, access: u32) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(p)
}
fn info(p: &Path) -> Result<BY_HANDLE_FILE_INFORMATION> {
    let file = open_metadata(p, FILE_READ_ATTRIBUTES)?;
    handle_info(&file)
}
fn handle_info(file: &fs::File) -> Result<BY_HANDLE_FILE_INFORMATION> {
    unsafe {
        let mut i = mem::zeroed();
        check(GetFileInformationByHandle(file.as_raw_handle(), &mut i))?;
        ensure!(
            i.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "reparse point unsupported"
        );
        Ok(i)
    }
}
fn id(i: &BY_HANDLE_FILE_INFORMATION) -> (u64, u64) {
    (
        i.dwVolumeSerialNumber.into(),
        ((i.nFileIndexHigh as u64) << 32) | i.nFileIndexLow as u64,
    )
}
pub(super) fn workspace_id(p: &Path) -> Result<(u64, u64)> {
    Ok(id(&info(p)?))
}
pub(super) fn regular(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.is_file()) && info(p).is_ok_and(|i| i.nNumberOfLinks == 1)
}
pub(super) fn directory(p: &Path) -> bool {
    p.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
}
pub(super) fn executable(p: &Path) -> bool {
    p.extension().is_some_and(|s| s.eq_ignore_ascii_case("exe")) && regular(p)
}

pub(super) fn normal_path(p: &Path) -> Result<PathBuf> {
    let text = p.to_str().context("unsupported non-Unicode path")?;
    let s = text.strip_prefix(r"\\?\").unwrap_or(text);
    ensure!(
        s.is_ascii()
            && s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && s.as_bytes().get(1..3) == Some(b":\\"),
        "expected absolute local DOS path"
    );
    if !s[3..].is_empty() {
        for c in s[3..].split('\\') {
            let stem = c.split('.').next().unwrap().trim_end().to_ascii_uppercase();
            ensure!(
                !c.is_empty()
                    && !c.ends_with([' ', '.'])
                    && !c.bytes().any(|b| b < 32 || b"<>:\"/|?*".contains(&b))
                    && !matches!(
                        stem.as_str(),
                        "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
                    )
                    && !(stem.len() == 4
                        && (stem.starts_with("COM") || stem.starts_with("LPT"))
                        && stem.as_bytes()[3].is_ascii_digit()),
                "unsupported DOS path component"
            );
        }
    }
    let path = PathBuf::from(s);
    for component in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        ensure!(
            component.symlink_metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "reparse point unsupported"
        );
    }
    let canonical = path.canonicalize()?;
    ensure!(
        canonical
            .to_str()
            .and_then(|v| v.strip_prefix(r"\\?\"))
            .is_some_and(|v| v.eq_ignore_ascii_case(s)),
        "aliased path unsupported"
    );
    let drive = wide(&s[..3]);
    let mut name = [0u16; 32];
    unsafe {
        ensure!(
            GetDriveTypeW(drive.as_ptr()) == 3,
            "requires local fixed disk"
        );
        check(GetVolumeInformationW(
            drive.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        ))?;
    }
    ensure!(name.starts_with(&[78, 84, 70, 83, 0]), "requires NTFS");
    Ok(PathBuf::from(
        canonical.to_str().unwrap().strip_prefix(r"\\?\").unwrap(),
    ))
}
pub(super) fn separate(a: &Path, b: &Path) -> Result<()> {
    for (a, b) in [(a, b), (b, a)] {
        let wanted = workspace_id(&normal_path(a)?)?;
        for parent in normal_path(b)?.ancestors() {
            ensure!(
                workspace_id(parent)? != wanted,
                "cache must be outside checkout"
            );
        }
    }
    Ok(())
}

pub(super) fn cargo_home() -> Result<PathBuf> {
    Ok(env::var_os("CARGO_HOME").map(PathBuf::from).unwrap_or(
        PathBuf::from(env::var_os("USERPROFILE").context("missing user profile")?).join(".cargo"),
    ))
}
// Machine-wide Visual Studio Installer discovery uses its ProgramData catalog.
// Resolve machine folders via the shell, never through caller-provided tool paths.
fn machine_folder(id: u32) -> Result<PathBuf> {
    use windows_sys::Win32::UI::Shell::SHGetFolderPathW;
    let mut buf = [0u16; 260]; // SHGetFolderPathW requires a MAX_PATH buffer
    let hr = unsafe { SHGetFolderPathW(null_mut(), id as i32, null_mut(), 0, buf.as_mut_ptr()) };
    ensure!(hr == 0, "machine folder unavailable ({hr:#x})");
    let end = buf
        .iter()
        .position(|&c| c == 0)
        .context("folder path too long")?;
    normal_path(Path::new(&String::from_utf16(&buf[..end])?))
}
pub(super) fn host_tool(name: &str) -> Result<Command> {
    use windows_sys::Win32::UI::Shell::{
        CSIDL_COMMON_APPDATA, CSIDL_PROGRAM_FILES, CSIDL_PROGRAM_FILESX86,
    };
    ensure!(
        matches!(name, "cargo" | "rustc" | "rustdoc"),
        "unsupported host executable"
    );
    let paths = env::var_os("PATH").context("missing PATH")?;
    let bin = normal_path(&env::split_paths(&paths).next().context("empty PATH")?)?;
    for tool in ["cargo.exe", "rustc.exe", "rustdoc.exe"] {
        ensure!(
            executable(&bin.join(tool)),
            "put the direct native toolchain bin first on PATH"
        );
    }
    let exe = bin.join(format!("{name}.exe"));
    let mut cmd = super::base_tool(exe.to_str().context("unsupported tool path")?);
    for key in [
        "SystemRoot",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    let data = machine_folder(CSIDL_COMMON_APPDATA)?;
    let programs = machine_folder(CSIDL_PROGRAM_FILES)?;
    cmd.env("ProgramData", &data)
        .env("ALLUSERSPROFILE", data)
        .env("ProgramFiles", &programs)
        .env("ProgramW6432", programs)
        .env("ProgramFiles(x86)", machine_folder(CSIDL_PROGRAM_FILESX86)?);
    // Cargo must not resolve the compiler from the project directory or a
    // package-provided PATH entry. MSVC discovery is native (not a vcvars shell).
    let os = normal_path(&PathBuf::from(
        env::var_os("SystemRoot").context("missing SystemRoot")?,
    ))?;
    cmd.env(
        "PATH",
        env::join_paths([bin.clone(), normal_path(&os.join("System32"))?, os])?,
    );
    cmd.env("RUSTC", bin.join("rustc.exe"))
        .env("RUSTDOC", bin.join("rustdoc.exe"));
    Ok(cmd)
}
