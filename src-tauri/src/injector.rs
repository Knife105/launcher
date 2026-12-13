#[cfg(target_os = "windows")]
use log::info;
#[cfg(target_os = "windows")]
use std::path::PathBuf;
#[cfg(target_os = "windows")]
use std::process::{Command, Stdio};

#[cfg(target_os = "windows")]
use crate::{constants::*, errors::*};

#[cfg(not(target_os = "windows"))]
pub async fn run_samp(
    _name: &str,
    _ip: &str,
    _port: i32,
    _executable_dir: &str,
    _dll_path: &str,
    _omp_file: &str,
    _password: &str,
    _custom_game_exe: &str,
) -> crate::errors::Result<()> {
    Ok(())
}

#[cfg(target_os = "windows")]
pub async fn run_samp(
    name: &str,
    ip: &str,
    port: i32,
    executable_dir: &str,
    dll_path: &str,
    omp_file: &str,
    password: &str,
    custom_game_exe: &str,
) -> Result<()> {
    // Prepare the command to spawn the executable
    let target_game_exe = if custom_game_exe.len() > 0 {
        custom_game_exe.to_string()
    } else {
        GTA_SA_EXECUTABLE.to_string()
    };

    let exe_path = PathBuf::from(executable_dir).join(&target_game_exe);

    let exe_path = exe_path.canonicalize().map_err(|e| {
        LauncherError::Process(format!("Invalid executable path {:?}: {}", exe_path, e))
    })?;

    let mut cmd = Command::new(&exe_path);

    let mut ready_for_exec = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(executable_dir)
        .arg("-c")
        .arg("-n")
        .arg(name)
        .arg("-h")
        .arg(ip)
        .arg("-p")
        .arg(format!("{}", port));

    if !password.is_empty() {
        ready_for_exec = ready_for_exec.arg("-z").arg(password);
    }

    let process = ready_for_exec.current_dir(executable_dir).spawn();

    match process {
        Ok(p) => {
            inject_dll(p.id(), dll_path)?;
            info!("[run_samp] omp_file.is_empty(): {}", omp_file.is_empty());
            if !omp_file.is_empty() {
                inject_dll(p.id(), omp_file)
            } else {
                Ok(())
            }
        }
        Err(e) => {
            info!("[injector.rs] Process creation failed: {}", e);

            match e.raw_os_error() {
                Some(ERROR_ELEVATION_REQUIRED) => Err(LauncherError::AccessDenied(
                    "Unable to open game process".to_string(),
                )),
                Some(ERROR_ACCESS_DENIED) => Err(LauncherError::AccessDenied(
                    "Unable to open game process".to_string(),
                )),
                _ => Err(LauncherError::Process(format!(
                    "Failed to spawn process: {}",
                    e
                ))),
            }
        }
    }
}

/// Loads `dll_path` into the game. Tries straight away a few times; if the game
/// is not ready yet, waits until it has loaded its vorbis libraries (its own
/// imports are then in place) and tries again. That wait has no time limit, as
/// before, since a game may be slow to start; it ends when the game exits.
#[cfg(target_os = "windows")]
pub fn inject_dll(child: u32, dll_path: &str) -> Result<()> {
    let mut last_error = None;

    for attempt in 0..=INJECTION_MAX_RETRIES {
        match load_library_into(child, dll_path) {
            Ok(()) => return Ok(()),
            Err(e @ LauncherError::AccessDenied(_)) => return Err(e),
            Err(e) => {
                info!(
                    "[injector.rs] {} attempt {} failed: {}",
                    dll_path,
                    attempt + 1,
                    e
                );
                last_error = Some(e);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(INJECTION_RETRY_DELAY_MS));
    }

    info!(
        "[injector.rs] {} failed after {} attempts; waiting for the game to load vorbis",
        dll_path,
        INJECTION_MAX_RETRIES + 1
    );

    // A loop, not recursion: the old recursive wait grew the stack on every
    // retry and crashed the launcher after a minute or two
    loop {
        match game_has_loaded_vorbis(child) {
            Ok(true) => return load_library_into(child, dll_path),
            Ok(false) => {
                std::thread::sleep(std::time::Duration::from_millis(INJECTION_RETRY_DELAY_MS))
            }
            Err(e) => {
                info!("[injector.rs] stopped waiting for {}: {}", dll_path, e);
                return Err(last_error.unwrap_or(e));
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod win {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};

    /// Closes the handle when dropped, on every return path.
    pub struct OwnedHandle(pub HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// Memory allocated inside the game, released when dropped unless leaked.
    pub struct RemoteAlloc {
        pub process: HANDLE,
        pub address: *mut c_void,
    }

    impl Drop for RemoteAlloc {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Memory::{VirtualFreeEx, MEM_RELEASE};
            if !self.address.is_null() {
                unsafe { VirtualFreeEx(self.process, self.address, 0, MEM_RELEASE) };
            }
        }
    }

    pub fn last_error() -> u32 {
        unsafe { GetLastError() }
    }
}

#[cfg(target_os = "windows")]
fn open_game(pid: u32, access: u32) -> Result<win::OwnedHandle> {
    use windows_sys::Win32::System::Threading::OpenProcess;

    let handle = unsafe { OpenProcess(access, 0, pid) };
    if handle != 0 {
        return Ok(win::OwnedHandle(handle));
    }

    let code = win::last_error() as i32;
    info!("[injector.rs] OpenProcess({}) failed: error {}", pid, code);
    match code {
        ERROR_ACCESS_DENIED | ERROR_ELEVATION_REQUIRED => Err(LauncherError::AccessDenied(
            "Unable to open game process".to_string(),
        )),
        _ => Err(LauncherError::Process(format!(
            "Failed to access process {}: error {}",
            pid, code
        ))),
    }
}

/// The plain LoadLibraryW technique, the same one samp.exe uses: the DLL path
/// is copied into the game as data (read/write, never executable) and a thread
/// is started at kernel32's LoadLibraryW. No machine code is written into the
/// game, unlike dll-syringe, which builds a stub in executable memory there.
///
/// Both the launcher and gta_sa.exe are 32-bit, so kernel32 sits at the same
/// address in both and the thread's exit code is the whole module handle.
#[cfg(target_os = "windows")]
pub fn load_library_into(pid: u32, dll_path: impl AsRef<std::path::Path>) -> Result<()> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::Memory::{
        VirtualAllocEx, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateRemoteThread, GetExitCodeThread, WaitForSingleObject, INFINITE,
        PROCESS_CREATE_THREAD, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
        PROCESS_VM_WRITE,
    };

    let dll_path = dll_path.as_ref();
    if !dll_path.is_file() {
        return Err(LauncherError::NotFound(format!(
            "DLL not found: {}",
            dll_path.display()
        )));
    }

    // Only the rights CreateRemoteThread documents, not PROCESS_ALL_ACCESS
    let process = open_game(
        pid,
        PROCESS_CREATE_THREAD
            | PROCESS_QUERY_INFORMATION
            | PROCESS_VM_OPERATION
            | PROCESS_VM_WRITE
            | PROCESS_VM_READ,
    )?;

    let wide: Vec<u16> = dll_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let size = wide.len() * std::mem::size_of::<u16>();

    let load_library = unsafe {
        let kernel32: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        let module = GetModuleHandleW(kernel32.as_ptr());
        if module == 0 {
            return Err(LauncherError::Injection(
                "kernel32.dll is not loaded".to_string(),
            ));
        }
        match GetProcAddress(module, b"LoadLibraryW\0".as_ptr()) {
            Some(function) => function,
            None => {
                return Err(LauncherError::Injection(
                    "LoadLibraryW was not found".to_string(),
                ))
            }
        }
    };

    let mut remote = win::RemoteAlloc {
        process: process.0,
        address: unsafe {
            VirtualAllocEx(
                process.0,
                std::ptr::null(),
                size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        },
    };
    if remote.address.is_null() {
        return Err(LauncherError::Injection(format!(
            "VirtualAllocEx failed: error {}",
            win::last_error()
        )));
    }

    let mut written = 0usize;
    let ok = unsafe {
        WriteProcessMemory(
            process.0,
            remote.address,
            wide.as_ptr() as *const c_void,
            size,
            &mut written,
        )
    };
    if ok == 0 || written != size {
        return Err(LauncherError::Injection(format!(
            "WriteProcessMemory failed: error {}",
            win::last_error()
        )));
    }

    let thread = unsafe {
        let start: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(load_library);
        CreateRemoteThread(
            process.0,
            std::ptr::null(),
            0,
            Some(start),
            remote.address,
            0,
            std::ptr::null_mut(),
        )
    };
    if thread == 0 {
        return Err(LauncherError::Injection(format!(
            "CreateRemoteThread failed: error {}",
            win::last_error()
        )));
    }
    let thread = win::OwnedHandle(thread);

    if unsafe { WaitForSingleObject(thread.0, INFINITE) } != WAIT_OBJECT_0 {
        // The thread may still read the path: leave the memory in the game
        remote.address = std::ptr::null_mut();
        return Err(LauncherError::Injection(format!(
            "waiting for LoadLibraryW failed: error {}",
            win::last_error()
        )));
    }

    let mut module = 0u32;
    if unsafe { GetExitCodeThread(thread.0, &mut module) } == 0 {
        return Err(LauncherError::Injection(format!(
            "GetExitCodeThread failed: error {}",
            win::last_error()
        )));
    }
    if module == 0 {
        return Err(LauncherError::Injection(format!(
            "LoadLibraryW could not load {} in the game",
            dll_path.display()
        )));
    }

    info!(
        "[injector.rs] {} loaded in process {} at {:#x}",
        dll_path.display(),
        pid,
        module
    );
    Ok(())
}

/// True once gta_sa.exe has loaded a vorbis library. Fails once the game has
/// exited or can no longer be opened.
#[cfg(target_os = "windows")]
fn game_has_loaded_vorbis(pid: u32) -> Result<bool> {
    use windows_sys::Win32::Foundation::{HMODULE, STILL_ACTIVE};
    use windows_sys::Win32::System::ProcessStatus::{
        EnumProcessModulesEx, GetModuleFileNameExW, LIST_MODULES_ALL,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
    };

    let process = open_game(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;

    // An exited game can still be opened while anyone holds a handle to it
    let mut exit_code = 0u32;
    if unsafe { GetExitCodeProcess(process.0, &mut exit_code) } != 0
        && exit_code != STILL_ACTIVE as u32
    {
        return Err(LauncherError::Process(format!(
            "the game (process {}) exited with code {:#x} before it finished starting",
            pid, exit_code
        )));
    }

    let mut modules: Vec<HMODULE> = vec![0; PROCESS_MODULE_BUFFER_SIZE];
    let mut needed = 0u32;
    let ok = unsafe {
        EnumProcessModulesEx(
            process.0,
            modules.as_mut_ptr(),
            (modules.len() * std::mem::size_of::<HMODULE>()) as u32,
            &mut needed,
            LIST_MODULES_ALL,
        )
    };
    if ok == 0 {
        // Still starting up: its module list cannot be read yet
        return Ok(false);
    }

    let count = (needed as usize / std::mem::size_of::<HMODULE>()).min(modules.len());
    let mut name = vec![0u16; PROCESS_MODULE_BUFFER_SIZE];
    for module in &modules[..count] {
        let len = unsafe {
            GetModuleFileNameExW(process.0, *module, name.as_mut_ptr(), name.len() as u32)
        } as usize;
        if len > 0
            && String::from_utf16_lossy(&name[..len])
                .to_lowercase()
                .contains("vorbis")
        {
            return Ok(true);
        }
    }
    Ok(false)
}
